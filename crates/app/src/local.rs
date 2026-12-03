use crate::loaders::{ImageLoader, LoadRequest, LoadSource, LoadedKind};
use crate::util;
use crate::PictureMobverApp;
use egui::{Color32, RichText};
use picturemobver_core::gallery::ImageSourceProvider;
use picturemobver_core::duplicates::DuplicateGroupKind;
use picturemobver_core::models::{
    file_stem, ImageFile, ImageSourceRequest, SortDestination, SortMode,
};
use picturemobver_core::sort::FileSortService;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

pub enum ScanMessage {
    Batch(Vec<ImageFile>),
    Done(Result<(), String>),
}

pub struct LocalState {
    pub source: Option<PathBuf>,
    pub images: Vec<ImageFile>,
    pub filtered: Vec<usize>,
    pub selected: Option<usize>,
    pub search: String,
    pub destinations: Vec<SortDestination>,
    pub active_destination: Option<usize>,
    pub mode_copy: bool,
    pub undo: Vec<picturemobver_core::models::SortOperation>,
    pub loader: ImageLoader,
    pub preview_texture: Option<egui::TextureHandle>,
    pub preview_key: Option<String>,
    pub preview_error: Option<String>,
    pub scan_rx: Option<Receiver<ScanMessage>>,
    pub scan_cancel: Arc<AtomicBool>,
    pub scanning: bool,
    pub list_font_size: f32,
    pub file_info: String,
    pub filter_dirty: bool,
}

impl LocalState {
    pub fn new(settings: &crate::settings::AppSettings) -> Self {
        let destinations: Vec<SortDestination> = settings
            .local_destinations
            .iter()
            .map(|path| SortDestination {
                name: path
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string()),
                directory_path: path.clone(),
            })
            .collect();
        let active_destination = if destinations.is_empty() {
            None
        } else {
            Some(0)
        };
        let mut state = Self {
            source: settings.local_source.clone(),
            images: Vec::new(),
            filtered: Vec::new(),
            selected: None,
            search: String::new(),
            destinations,
            active_destination,
            mode_copy: settings.local_mode_copy,
            undo: Vec::new(),
            loader: ImageLoader::new(2),
            preview_texture: None,
            preview_key: None,
            preview_error: None,
            scan_rx: None,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            scanning: false,
            list_font_size: settings.list_font_size.clamp(10.0, 22.0),
            file_info: String::new(),
            filter_dirty: true,
        };
        state.rebuild_filter();
        state
    }

    pub fn choose_source(&mut self, ctx: &egui::Context) {
        let Some(path) = util::pick_folder("Choose source folder") else {
            return;
        };
        self.source = Some(path);
        self.start_scan(ctx);
    }

    pub fn start_scan(&mut self, _ctx: &egui::Context) {
        let Some(source) = self.source.clone() else {
            return;
        };
        self.scan_cancel.store(true, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        self.scan_cancel = cancel.clone();
        self.images.clear();
        self.filtered.clear();
        self.selected = None;
        self.preview_texture = None;
        self.preview_key = None;
        self.preview_error = None;
        self.scanning = true;
        self.file_info.clear();
        self.filter_dirty = true;

        let (tx, rx) = channel();
        self.scan_rx = Some(rx);
        std::thread::spawn(move || {
            let provider = picturemobver_infrastructure::sources::LocalFolderImageSourceProvider::new();
            let request = ImageSourceRequest::new(
                format!("local-folder:{}", source.display()),
                source.clone(),
            );
            let mut batch = Vec::with_capacity(128);
            let tx_batch = tx.clone();
            let mut callback = |asset: picturemobver_core::models::ImageAsset| {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(path) = asset.local_path {
                    batch.push(ImageFile {
                        full_path: path,
                        size_bytes: asset.size_bytes.unwrap_or(0),
                        last_modified_utc: asset.last_modified.unwrap_or_else(chrono::Utc::now),
                    });
                }
                if batch.len() >= 128 {
                    let values = std::mem::take(&mut batch);
                    let _ = tx_batch.send(ScanMessage::Batch(values));
                }
            };
            let result = provider.enumerate(&request, &mut callback);
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            if !batch.is_empty() {
                let _ = tx.send(ScanMessage::Batch(batch));
            }
            let _ = tx.send(ScanMessage::Done(result));
        });
    }

    pub fn rebuild_filter(&mut self) {
        self.filtered.clear();
        let query = self.search.trim().to_string();
        for (index, image) in self.images.iter().enumerate() {
            if query.is_empty() || matches_query(image, &query) {
                self.filtered.push(index);
            }
        }
        if self.filtered.is_empty() {
            self.selected = None;
        } else {
            let current = self.selected.unwrap_or(0).min(self.filtered.len() - 1);
            self.selected = Some(current);
        }
        self.filter_dirty = false;
    }

    pub fn selected_image(&self) -> Option<&ImageFile> {
        let selected = self.selected?;
        let image_index = *self.filtered.get(selected)?;
        self.images.get(image_index)
    }

    fn drain_scan(&mut self) {
        let mut finished = None;
        if let Some(rx) = &self.scan_rx {
            while let Ok(message) = rx.try_recv() {
                match message {
                    ScanMessage::Batch(batch) => {
                        let was_empty = self.images.is_empty();
                        self.images.extend(batch);
                        self.filter_dirty = true;
                        if was_empty && !self.images.is_empty() {
                            self.selected = Some(0);
                        }
                    }
                    ScanMessage::Done(result) => finished = Some(result),
                }
            }
        }
        if let Some(result) = finished {
            self.scanning = false;
            self.scan_rx = None;
            self.filter_dirty = true;
            match result {
                Ok(()) => {}
                Err(error) => self.file_info = format!("Scan failed: {error}"),
            }
        }
        if self.filter_dirty {
            self.rebuild_filter();
        }
    }

    pub fn ensure_preview(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.loader.try_recv() {
            match loaded.kind {
                LoadedKind::Preview(preview) => {
                    self.preview_texture = Some(util::texture_from_preview(
                        ctx,
                        format!("local-preview-{}", loaded.key),
                        &preview,
                    ));
                    self.preview_error = None;
                }
                LoadedKind::Error(error) => {
                    self.preview_texture = None;
                    self.preview_error = Some(error);
                }
                _ => {}
            }
        }

        let Some(image) = self.selected_image().cloned() else {
            return;
        };
        let key = image.full_path.to_string_lossy().to_string();
        if self.preview_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.preview_key = Some(key.clone());
        self.preview_texture = None;
        self.preview_error = None;
        self.file_info = format!(
            "{} · {}",
            image.file_name(),
            util::format_byte_count(image.size_bytes)
        );
        if !self.loader.request(LoadRequest::Preview {
            key,
            source: LoadSource::File(image.full_path),
            max_width: 2560,
            max_height: 1600,
            max_bytes: 512 * 1024 * 1024,
        }) {
            self.preview_key = None;
            self.preview_error = Some("Image loader is busy. Try selecting the image again.".into());
        }
    }

    pub fn sort_current(&mut self, ctx: &egui::Context, mode_override: Option<SortMode>) {
        let Some(destination_index) = self.active_destination else {
            self.file_info = "Choose a destination folder first".into();
            return;
        };
        let Some(destination) = self.destinations.get(destination_index).cloned() else {
            return;
        };
        let Some(selected) = self.selected else {
            return;
        };
        let Some(&image_index) = self.filtered.get(selected) else {
            return;
        };
        let Some(image) = self.images.get(image_index).cloned() else {
            return;
        };
        let mode = mode_override.unwrap_or(if self.mode_copy {
            SortMode::Copy
        } else {
            SortMode::Move
        });
        let sorter = FileSortService;
        match sorter.sort(&image.full_path, &destination.directory_path, mode) {
            Ok(operation) => {
                self.undo.push(operation);
                if mode == SortMode::Move {
                    self.images.remove(image_index);
                    self.filter_dirty = true;
                    self.rebuild_filter();
                    if self.filtered.is_empty() {
                        self.selected = None;
                    } else {
                        self.selected =
                            Some(selected.min(self.filtered.len().saturating_sub(1)));
                    }
                } else if !self.filtered.is_empty() {
                    self.selected = Some((selected + 1).min(self.filtered.len() - 1));
                }
                self.preview_key = None;
                self.file_info = format!(
                    "{}: {} → {}",
                    if mode == SortMode::Copy { "Copy" } else { "Move" },
                    image.file_name(),
                    destination.name
                );
                self.ensure_preview(ctx);
            }
            Err(error) => {
                self.file_info = format!("Sort failed: {error}");
            }
        }
    }

    pub fn undo(&mut self, ctx: &egui::Context) {
        let Some(operation) = self.undo.pop() else {
            return;
        };
        let sorter = FileSortService;
        match sorter.undo(&operation) {
            Ok(()) => {
                if operation.mode == SortMode::Move && operation.source_path.is_file() {
                    if let Ok(metadata) = std::fs::metadata(&operation.source_path) {
                        let last_modified = metadata
                            .modified()
                            .map(chrono::DateTime::<chrono::Utc>::from)
                            .unwrap_or_else(|_| chrono::Utc::now());
                        self.images.insert(
                            0,
                            ImageFile {
                                full_path: operation.source_path.clone(),
                                size_bytes: metadata.len() as i64,
                                last_modified_utc: last_modified,
                            },
                        );
                        self.filter_dirty = true;
                        self.rebuild_filter();
                        self.selected = Some(0);
                    }
                }
                self.preview_key = None;
                self.file_info = "Last operation undone".into();
                self.ensure_preview(ctx);
            }
            Err(error) => self.file_info = format!("Undo failed: {error}"),
        }
    }

    pub fn navigate(&mut self, ctx: &egui::Context, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let current = self.selected.unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.filtered.len() as isize - 1) as usize;
        self.selected = Some(next);
        self.ensure_preview(ctx);
    }
}

impl PictureMobverApp {
    pub fn local_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        self.local.drain_scan();
        self.local.ensure_preview(ctx);

        egui::TopBottomPanel::top("local_toolbar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(255, 255, 255))
                    .inner_margin(10.0),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("PICTUREMOBVER · LOCAL BROWSER")
                                .size(17.0)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(
                                self.local
                                    .source
                                    .as_ref()
                                    .map(|path| path.display().to_string())
                                    .unwrap_or_else(|| "Select source folder".into()),
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Settings").clicked() {
                            self.settings_open = true;
                        }
                        if ui.button("Find duplicates").clicked() {
                            if let Some(source) = self.local.source.clone() {
                                self.duplicates.open_with_root(source);
                            } else {
                                self.duplicates.open = true;
                            }
                        }
                        if ui.button("Retouch selected").clicked() {
                            if let Some(image) = self.local.selected_image().cloned() {
                                self.open_retouch(image.full_path, ctx);
                            } else {
                                self.status = "Select an image before opening Retouch".into();
                            }
                        }
                        if ui.button("Rescan").clicked() {
                            self.local.start_scan(ctx);
                        }
                        if ui.button("Open source").clicked() {
                            self.local.choose_source(ctx);
                        }
                    });
                });
            });

        egui::TopBottomPanel::bottom("local_footer")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(255, 255, 255))
                    .inner_margin(8.0),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.local.file_info)
                            .size(11.0)
                            .color(Color32::from_rgb(65, 65, 65)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} / {} images",
                                self.local.selected.map(|value| value + 1).unwrap_or(0),
                                self.local.filtered.len()
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                });
            });

        egui::SidePanel::left("local_list")
            .resizable(true)
            .default_width(270.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(248, 248, 248))
                    .inner_margin(10.0),
            )
            .show_inside(ui, |ui| {
                ui.label(
                    RichText::new("IMAGE LIBRARY")
                        .strong()
                        .color(Color32::from_rgb(82, 82, 82)),
                );
                let mut changed = false;
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.local.search)
                            .hint_text("Name, .jpg, ext:png, re:pattern…"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if changed {
                    self.local.filter_dirty = true;
                    self.local.rebuild_filter();
                    self.local.preview_key = None;
                    self.local.ensure_preview(ctx);
                }
                ui.label(
                    RichText::new("Search: name · extension · regex")
                        .size(10.0)
                        .color(Color32::from_rgb(95, 95, 95)),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} images", self.local.filtered.len()))
                            .color(Color32::from_rgb(65, 65, 65)),
                    );
                    if self.local.scanning {
                        ui.spinner();
                    }
                });
                ui.add_space(4.0);
                let mut duplicate_markers: HashMap<PathBuf, (String, Color32, DuplicateGroupKind, usize)> = HashMap::new();
                let mut scanned_paths = std::collections::HashSet::new();
                if let Some(result) = self.duplicates.result.as_ref() {
                    for file in &result.files {
                        scanned_paths.insert(file.full_path.clone());
                    }
                    for (group_index, group) in result.exact_groups.iter().enumerate() {
                        let label = format!("EXACT · {} copies · recoverable {}", group.files.len(), util::format_byte_count(group.wasted_bytes()));
                        for file in &group.files {
                            duplicate_markers.insert(file.full_path.clone(), (label.clone(), Color32::from_rgb(190, 55, 55), DuplicateGroupKind::Exact, group_index));
                        }
                    }
                    for (group_index, group) in result.visual_groups.iter().enumerate() {
                        let label = format!("VISUAL · {} copies · recoverable {}", group.files.len(), util::format_byte_count(group.wasted_bytes()));
                        for file in &group.files {
                            duplicate_markers.entry(file.full_path.clone()).or_insert_with(|| (label.clone(), Color32::from_rgb(190, 125, 35), DuplicateGroupKind::Visual, group_index));
                        }
                    }
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut clicked = None;
                        let mut review_request = None;
                        for (position, image_index) in self.local.filtered.iter().enumerate() {
                            let Some(image) = self.local.images.get(*image_index) else {
                                continue;
                            };
                            let selected = self.local.selected == Some(position);
                            let response = ui.horizontal(|ui| {
                                let label = RichText::new(image.file_name()).size(self.local.list_font_size);
                                let response = ui.selectable_label(selected, label);
                                if let Some((marker, color, kind, group_index)) = duplicate_markers.get(&image.full_path) {
                                    ui.colored_label(*color, marker.split('·').next().unwrap_or("DUPLICATE"));
                                    if ui.small_button("Review").on_hover_text("Review every file in this duplicate group").clicked() {
                                        review_request = Some((*kind, *group_index));
                                    }
                                } else if scanned_paths.contains(&image.full_path) {
                                    ui.colored_label(Color32::from_rgb(40, 135, 75), "UNIQUE");
                                }
                                response
                            }).inner;
                            if response.clicked() {
                                clicked = Some(position);
                            }
                            let tooltip = duplicate_markers.get(&image.full_path)
                                .map(|(marker, _, _, _)| format!("{}\n{}\n{}", image.full_path.display(), marker, "Use Review to inspect the complete group."))
                                .unwrap_or_else(|| image.full_path.display().to_string());
                            response.on_hover_text(tooltip);
                        }
                        if let Some(position) = clicked {
                            self.local.selected = Some(position);
                            self.local.preview_key = None;
                            self.local.ensure_preview(ctx);
                        }
                        if let Some((kind, group_index)) = review_request {
                            self.duplicates.open_review(kind, group_index);
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("List size")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    if ui
                        .add(egui::Slider::new(&mut self.local.list_font_size, 10.0..=22.0))
                        .changed()
                    {
                        self.save_settings();
                    }
                });
            });

        egui::SidePanel::right("local_destinations")
            .resizable(true)
            .default_width(310.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(248, 248, 248))
                    .inner_margin(12.0),
            )
            .show_inside(ui, |ui| {
                ui.label(
                    RichText::new("SORT TO")
                        .strong()
                        .color(Color32::from_rgb(82, 82, 82)),
                );
                if ui.button("+ Add destination").clicked() {
                    if let Some(path) = util::pick_folder("Choose destination folder") {
                        if !self
                            .local
                            .destinations
                            .iter()
                            .any(|value| value.directory_path == path)
                        {
                            let name = path
                                .file_name()
                                .map(|value| value.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string());
                            self.local.destinations.push(SortDestination {
                                name,
                                directory_path: path,
                            });
                            if self.local.active_destination.is_none() {
                                self.local.active_destination =
                                    Some(self.local.destinations.len() - 1);
                            }
                            self.save_settings();
                        }
                    }
                }
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut clicked = None;
                        for (index, destination) in self.local.destinations.iter().enumerate() {
                            let active = self.local.active_destination == Some(index);
                            let label = if active {
                                format!("▶ {}", destination.name)
                            } else {
                                destination.name.clone()
                            };
                            if ui
                                .add_sized(
                                    [ui.available_width(), 34.0],
                                    egui::Button::new(label).selected(active),
                                )
                                .on_hover_text(destination.directory_path.display().to_string())
                                .clicked()
                            {
                                clicked = Some(index);
                            }
                        }
                        if let Some(index) = clicked {
                            self.local.active_destination = Some(index);
                            self.local.sort_current(ctx, None);
                        }
                    });
                ui.add_space(8.0);
                ui.separator();
                ui.label(
                    RichText::new("FILE OPERATION")
                        .size(10.0)
                        .color(Color32::from_rgb(82, 82, 82)),
                );
                egui::ComboBox::from_id_salt("local_mode")
                    .selected_text(if self.local.mode_copy {
                        "Copy file"
                    } else {
                        "Move file"
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.local.mode_copy, false, "Move file");
                        ui.selectable_value(&mut self.local.mode_copy, true, "Copy file");
                    });
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Keyboard: ←/→ navigate · C copy · M move · Enter sort · Ctrl+Z undo")
                        .size(9.0)
                        .color(Color32::from_rgb(95, 95, 95)),
                );
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(10.0))
            .show_inside(ui, |ui| {
                let available = ui.available_size();
                let preview_size = egui::vec2(available.x, (available.y - 52.0).max(80.0));
                egui::Frame::new()
                    .fill(Color32::from_rgb(242, 242, 242))
                    .corner_radius(8.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.set_min_size(preview_size);
                        ui.centered_and_justified(|ui| {
                            if let Some(texture) = self.local.preview_texture.clone() {
                                let image_size = texture.size_vec2();
                                let scale = (preview_size.x / image_size.x)
                                    .min(preview_size.y / image_size.y)
                                    .min(1.0);
                                ui.add(
                                    egui::Image::new(&texture)
                                        .fit_to_exact_size(image_size * scale),
                                );
                            } else if let Some(error) = &self.local.preview_error {
                                ui.label(
                                    RichText::new(error)
                                        .color(Color32::from_rgb(170, 40, 40)),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Select an image to preview")
                                        .color(Color32::from_rgb(82, 82, 82)),
                                );
                            }
                        });
                    });
                ui.add_space(6.0);
                ui.horizontal_centered(|ui| {
                    if ui.button("◀ Previous").clicked() {
                        self.local.navigate(ctx, -1);
                    }
                    if ui.button("Skip ▶").clicked() {
                        self.local.navigate(ctx, 1);
                    }
                    if ui.button("↶ Undo").clicked() {
                        self.local.undo(ctx);
                    }
                    if ui.button("Retouch").clicked() {
                        if let Some(image) = self.local.selected_image().cloned() {
                            self.open_retouch(image.full_path, ctx);
                        }
                    }
                    if ui.button("Full size").clicked() {
                        if self.local.selected.is_some() {
                            self.viewer.open_local(&self.local, ctx);
                        }
                    }
                });
            });

        if !ctx.wants_keyboard_input() {
            let undo = ctx.input(|input| {
                input.modifiers.command && input.key_pressed(egui::Key::Z)
            });
            if undo {
                self.local.undo(ctx);
            } else if ctx.input(|input| input.key_pressed(egui::Key::ArrowLeft)) {
                self.local.navigate(ctx, -1);
            } else if ctx.input(|input| input.key_pressed(egui::Key::ArrowRight)) {
                self.local.navigate(ctx, 1);
            } else if ctx.input(|input| input.key_pressed(egui::Key::C)) {
                self.local.sort_current(ctx, Some(SortMode::Copy));
            } else if ctx.input(|input| input.key_pressed(egui::Key::M)) {
                self.local.sort_current(ctx, Some(SortMode::Move));
            } else if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
                self.local.sort_current(ctx, None);
            }
        }
    }
}

fn matches_query(file: &ImageFile, query: &str) -> bool {
    let name = file.file_name().to_ascii_lowercase();
    let extension = file
        .full_path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    for token in query.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let matched = if let Some(pattern) = token.strip_prefix("re:") {
            regex::Regex::new(pattern)
                .map(|regex| regex.is_match(&file.file_name()))
                .unwrap_or_else(|_| name.contains(&pattern.to_ascii_lowercase()))
        } else if let Some(value) = lower.strip_prefix("ext:") {
            extension == value.trim_start_matches('.')
        } else if let Some(value) = lower.strip_prefix("name:") {
            name.contains(value)
        } else if let Some(value) = lower.strip_prefix("*.") {
            extension == value
        } else if lower.starts_with('.') {
            extension == lower.trim_start_matches('.')
        } else {
            name.contains(&lower)
                || file
                    .full_path
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(&lower)
        };
        if !matched {
            return false;
        }
    }
    true
}

#[allow(dead_code)]
fn stem_of(path: &std::path::Path) -> String {
    file_stem(path)
}
