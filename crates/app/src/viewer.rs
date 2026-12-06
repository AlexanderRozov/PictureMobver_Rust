use crate::gallery::GalleryState;
use crate::loaders::{ImageLoader, LoadRequest, LoadSource, LoadedKind};
use crate::local::LocalState;
use crate::util;
use crate::PictureMobverApp;
use egui::{Color32, RichText};
use picturemobver_core::gallery::GallerySourceProvider;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct ViewerItem {
    pub title: String,
    pub source: LoadSource,
    pub key: String,
}

pub struct ViewerState {
    pub open: bool,
    pub items: Vec<ViewerItem>,
    pub index: usize,
    pub media_index: usize,
    pub media_count: usize,
    pub loader: ImageLoader,
    pub texture: Option<egui::TextureHandle>,
    pub frames: Vec<(egui::TextureHandle, u32)>,
    pub frame_index: usize,
    pub frame_started: Instant,
    pub error: Option<String>,
    pub zoom: f32,
    pub fit_on_load: bool,
    pub requested_key: Option<String>,
    pub title: String,
    pub animated: bool,
    pub original_bytes: Option<Vec<u8>>,
    pub output_format: String,
    pub sequential_active: bool,
    pub sequential_paused: bool,
    pub sequential_saved: usize,
    pub sequential_failed: usize,
    pub sequential_processed_index: Option<(usize, usize)>,
    pub load_pending: bool,
    pub load_request_queued: bool,
    pub sequential_ready_at: Option<Instant>,
}

impl ViewerState {
    pub fn new() -> Self {
        Self {
            open: false,
            items: Vec::new(),
            index: 0,
            media_index: 0,
            media_count: 1,
            loader: ImageLoader::new(2),
            texture: None,
            frames: Vec::new(),
            frame_index: 0,
            frame_started: Instant::now(),
            error: None,
            zoom: 1.0,
            fit_on_load: false,
            requested_key: None,
            title: String::new(),
            animated: false,
            original_bytes: None,
            output_format: "Original".into(),
            sequential_active: false,
            sequential_paused: false,
            sequential_saved: 0,
            sequential_failed: 0,
            sequential_processed_index: None,
            load_pending: false,
            load_request_queued: false,
            sequential_ready_at: None,
        }
    }

    pub fn open_local(&mut self, local: &LocalState, ctx: &egui::Context) {
        let items: Vec<ViewerItem> = local
            .filtered
            .iter()
            .filter_map(|index| local.images.get(*index))
            .map(|image| ViewerItem {
                title: image.file_name(),
                source: LoadSource::File(image.full_path.clone()),
                key: image.full_path.to_string_lossy().to_string(),
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.items = items;
        self.index = local.selected.unwrap_or(0).min(self.items.len() - 1);
        self.media_index = 0;
        self.media_count = 1;
        self.open = true;
        self.load_current(ctx);
    }

    pub fn open_gallery(
        &mut self,
        gallery: &GalleryState,
        index: usize,
        ctx: &egui::Context,
    ) {
        let items: Vec<ViewerItem> = gallery
            .posts
            .iter()
            .filter_map(|post| {
                let provider = gallery.provider_for(&post.source_id)?;
                Some(ViewerItem {
                    title: post.display_title(),
                    source: LoadSource::GalleryPost(provider, post.clone(), 0),
                    key: format!("{}:{}", post.source_id, post.id),
                })
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.items = items;
        self.index = index.min(self.items.len() - 1);
        self.media_index = 0;
        self.media_count = 1;
        self.open = true;
        self.load_current(ctx);
    }

    pub fn start_sequential(&mut self) {
        self.sequential_active = true;
        self.sequential_paused = false;
        self.sequential_saved = 0;
        self.sequential_failed = 0;
        self.sequential_processed_index = None;
        self.media_index = 0;
    }

    pub fn stop_sequential(&mut self) {
        self.sequential_active = false;
        self.sequential_paused = false;
        self.sequential_processed_index = None;
    }

    pub fn load_current(&mut self, _ctx: &egui::Context) {
        let Some(item) = self.items.get(self.index) else {
            return;
        };
        self.title = if self.media_count > 1 {
            format!("{} · image {}/{}", item.title, self.media_index + 1, self.media_count)
        } else {
            item.title.clone()
        };
        let request_key = format!("{}:media:{}", item.key, self.media_index);
        self.requested_key = Some(request_key.clone());
        self.texture = None;
        self.frames.clear();
        self.original_bytes = None;
        self.sequential_processed_index = None;
        self.sequential_ready_at = None;
        self.frame_index = 0;
        self.error = None;
        self.zoom = 1.0;
        self.fit_on_load = true;
        self.load_pending = true;
        let source = match &item.source {
            LoadSource::GalleryPost(provider, post, _) =>
                LoadSource::GalleryPost(provider.clone(), post.clone(), self.media_index),
            other => other.clone(),
        };
        self.load_request_queued = self.loader.request(LoadRequest::Viewer {
            key: request_key,
            source,
            max_width: 4096,
            max_height: 4096,
            max_bytes: 512 * 1024 * 1024,
        });
        self.error = None;
    }

    pub fn drain(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.loader.try_recv() {
            if self.requested_key.as_deref() != Some(loaded.key.as_str()) {
                continue;
            }
            if let Some(count) = loaded.media_count {
                self.media_count = count.max(1);
                self.media_index = self.media_index.min(self.media_count - 1);
                if let Some(item) = self.items.get(self.index) {
                    self.title = if self.media_count > 1 {
                        format!("{} · image {}/{}", item.title, self.media_index + 1, self.media_count)
                    } else {
                        item.title.clone()
                    };
                }
            }
            match loaded.kind {
                LoadedKind::ViewerStatic { preview, original_bytes } => {
                    self.load_pending = false;
                    self.load_request_queued = false;
                    self.original_bytes = Some(original_bytes);
                    if self.sequential_active { self.sequential_ready_at = Some(Instant::now()); }
                    self.animated = false;
                    self.texture = Some(util::texture_from_preview(ctx, format!("viewer-{}", loaded.key), &preview));
                    self.error = None;
                }
                LoadedKind::Preview(preview) => {
                    self.texture = Some(util::texture_from_preview(
                        ctx,
                        format!("viewer-{}", loaded.key),
                        &preview,
                    ));
                    self.error = None;
                }
                LoadedKind::Animated { frames, original_bytes, .. } => {
                    self.load_pending = false;
                    self.load_request_queued = false;
                    self.original_bytes = Some(original_bytes);
                    if self.sequential_active { self.sequential_ready_at = Some(Instant::now()); }
                    self.frames = frames
                        .into_iter()
                        .enumerate()
                        .map(|(index, (preview, duration))| {
                            (
                                util::texture_from_preview(
                                    ctx,
                                    format!("viewer-frame-{}-{index}", loaded.key),
                                    &preview,
                                ),
                                duration.max(10),
                            )
                        })
                        .collect();
                    self.animated = self.frames.len() > 1;
                    self.frame_index = 0;
                    self.frame_started = Instant::now();
                    self.error = None;
                }
                LoadedKind::Raw(_) => {}
                LoadedKind::Error(error) => {
                    self.load_pending = false;
                    self.load_request_queued = false;
                    self.error = Some(error);
                    self.texture = None;
                    self.frames.clear();
                }
            }
        }
    }

    pub fn next(&mut self, ctx: &egui::Context) {
        if self.items.is_empty() {
            return;
        }
        if self.media_index + 1 < self.media_count {
            self.media_index += 1;
        } else {
            self.index = (self.index + 1).min(self.items.len() - 1);
            self.media_index = 0;
            self.media_count = 1;
        }
        self.load_current(ctx);
    }

    pub fn previous(&mut self, ctx: &egui::Context) {
        if self.items.is_empty() {
            return;
        }
        if self.media_index > 0 {
            self.media_index -= 1;
        } else {
            self.index = self.index.saturating_sub(1);
            self.media_index = 0;
            self.media_count = 1;
        }
        self.load_current(ctx);
    }

    fn advance_animation(&mut self) {
        if self.frames.len() < 2 {
            return;
        }
        let duration = self.frames[self.frame_index].1.max(10);
        if self.frame_started.elapsed() >= Duration::from_millis(duration as u64) {
            self.frame_index = (self.frame_index + 1) % self.frames.len();
            self.frame_started = Instant::now();
        }
    }
}

impl PictureMobverApp {
    pub fn viewer_ui(&mut self, ctx: &egui::Context) {
        self.viewer.drain(ctx);
        if self.viewer.load_pending {
            if !self.viewer.load_request_queued {
                if let Some(item) = self.viewer.items.get(self.viewer.index) {
                    let request_key = format!("{}:media:{}", item.key, self.viewer.media_index);
                    if self.viewer.requested_key.as_deref() == Some(request_key.as_str()) {
                        let source = match &item.source {
                            LoadSource::GalleryPost(provider, post, _) =>
                                LoadSource::GalleryPost(provider.clone(), post.clone(), self.viewer.media_index),
                            other => other.clone(),
                        };
                        self.viewer.load_request_queued = self.viewer.loader.request(LoadRequest::Viewer {
                            key: request_key, source,
                            max_width: 4096, max_height: 4096, max_bytes: 512 * 1024 * 1024,
                        });
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if self.viewer.sequential_active && !self.viewer.sequential_paused {
            let index = self.viewer.index;
            if self.viewer.load_pending {
                ctx.request_repaint_after(Duration::from_millis(50));
            } else if self.viewer.sequential_processed_index != Some((index, self.viewer.media_index)) {
                if self.viewer.original_bytes.is_some() {
                    let ready_at = self.viewer.sequential_ready_at.get_or_insert_with(Instant::now);
                    let visible_for = ready_at.elapsed();
                    if visible_for < Duration::from_millis(300) {
                        ctx.request_repaint_after(Duration::from_millis(50));
                    } else {
                    self.viewer.sequential_processed_index = Some((index, self.viewer.media_index));
                    let result = self.gallery.destination.as_ref()
                        .ok_or_else(|| "Select a destination folder before starting sequential loading".to_string())
                        .and_then(|destination| save_viewer_image_sequential(&self.viewer, destination));
                    match result {
                        Ok(()) => self.viewer.sequential_saved += 1,
                        Err(error) => {
                            self.viewer.sequential_failed += 1;
                            self.viewer.error = Some(format!("Sequential save failed: {error}"));
                        }
                    }
                    if self.viewer.media_index + 1 < self.viewer.media_count {
                        self.viewer.media_index += 1;
                        self.viewer.load_current(ctx);
                    } else if index + 1 < self.viewer.items.len() {
                        self.viewer.index += 1;
                        self.viewer.media_index = 0;
                        self.viewer.media_count = 1;
                        self.viewer.load_current(ctx);
                    } else {
                        self.viewer.stop_sequential();
                        self.status = format!("Sequential gallery loading finished: {} saved, {} failed",
                            self.viewer.sequential_saved, self.viewer.sequential_failed);
                    }
                    }
                } else if self.viewer.error.is_some() {
                    self.viewer.sequential_processed_index = Some((index, self.viewer.media_index));
                    self.viewer.sequential_failed += 1;
                    if self.viewer.media_index + 1 < self.viewer.media_count {
                        self.viewer.media_index += 1;
                        self.viewer.load_current(ctx);
                    } else if index + 1 < self.viewer.items.len() {
                        self.viewer.index += 1;
                        self.viewer.media_index = 0;
                        self.viewer.media_count = 1;
                        self.viewer.load_current(ctx);
                    } else {
                        self.viewer.stop_sequential();
                        self.status = format!("Sequential gallery loading finished: {} saved, {} failed",
                            self.viewer.sequential_saved, self.viewer.sequential_failed);
                    }
                }
            }
        }
        if !self.viewer.open {
            return;
        }
        self.viewer.advance_animation();

        let mut open = self.viewer.open;
        egui::Window::new(format!("Image Viewer · {}", self.viewer.title))
            .open(&mut open)
            .default_size([1100.0, 760.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!self.viewer.sequential_active && (self.viewer.media_index > 0 || self.viewer.index > 0), egui::Button::new("◀ Previous"))
                        .clicked()
                    {
                        self.viewer.previous(ctx);
                    }
                    if ui
                        .add_enabled(
                            !self.viewer.sequential_active &&
                                (self.viewer.media_index + 1 < self.viewer.media_count ||
                                 self.viewer.index + 1 < self.viewer.items.len()),
                            egui::Button::new("Next ▶"),
                        )
                        .clicked()
                    {
                        self.viewer.next(ctx);
                    }
                    ui.separator();
                    if ui.button("−").clicked() {
                        self.viewer.zoom = (self.viewer.zoom - 0.1).max(0.1);
                    }
                    ui.label(format!("{:.0}%", self.viewer.zoom * 100.0));
                    if ui.button("+").clicked() {
                        self.viewer.zoom = (self.viewer.zoom + 0.1).min(8.0);
                    }
                    if ui.button("Reset").clicked() {
                        self.viewer.zoom = 1.0;
                    }
                    if ui.button("Fit").clicked() {
                        self.viewer.fit_on_load = true;
                    }
                    ui.separator();
                    if self.viewer.sequential_active {
                        ui.label(format!(
                            "Sequential: {} saved · {} failed · gallery {}/{} · image {}/{}",
                            self.viewer.sequential_saved,
                            self.viewer.sequential_failed,
                            self.viewer.index + 1,
                            self.viewer.items.len(),
                            self.viewer.media_index + 1,
                            self.viewer.media_count
                        ));
                        if ui.button(if self.viewer.sequential_paused { "Resume" } else { "Pause" }).clicked() {
                            self.viewer.sequential_paused = !self.viewer.sequential_paused;
                        }
                        if ui.button("Stop sequential").clicked() {
                            self.viewer.stop_sequential();
                        }
                    }
                    ui.add_enabled_ui(!self.viewer.sequential_active, |ui| {
                    egui::ComboBox::from_id_salt("viewer-save-format")
                        .selected_text(if self.viewer.animated { "Original (animated)" } else { &self.viewer.output_format })
                        .show_ui(ui, |ui| {
                            for format in ["Original", "PNG", "JPEG", "WebP"] {
                                ui.add_enabled_ui(!self.viewer.animated, |ui| {
                                    if ui.selectable_label(self.viewer.output_format == format, format).clicked() {
                                        self.viewer.output_format = format.to_string();
                                    }
                                });
                            }
                        });
                    });
                    if ui.add_enabled(self.viewer.original_bytes.is_some() && !self.viewer.sequential_active, egui::Button::new("Save to folder")).clicked() {
                        if let Some(destination) = self.gallery.destination.clone() {
                            if let Err(error) = save_viewer_image(&self.viewer, &destination, false) {
                                self.viewer.error = Some(format!("Save failed: {error}"));
                            }
                        } else {
                            self.viewer.error = Some("No destination folder configured. Use Save as…".into());
                        }
                    }
                    if ui.add_enabled(self.viewer.original_bytes.is_some() && !self.viewer.sequential_active, egui::Button::new("Save as…")).clicked() {
                        if let Err(error) = save_viewer_image(&self.viewer, &PathBuf::new(), true) {
                            self.viewer.error = Some(format!("Save failed: {error}"));
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                self.viewer.index + 1,
                                self.viewer.items.len()
                            ))
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                });
                ui.separator();

                let available = ui.available_size();
                let texture = if self.viewer.animated {
                    self.viewer
                        .frames
                        .get(self.viewer.frame_index)
                        .map(|(texture, _)| texture.clone())
                } else {
                    self.viewer.texture.clone()
                };
                if let Some(texture) = texture {
                    let image_size = texture.size_vec2();
                    if self.viewer.fit_on_load {
                        let scale = (available.x / image_size.x)
                            .min(available.y / image_size.y)
                            .min(1.0);
                        self.viewer.zoom = scale.max(0.05);
                        self.viewer.fit_on_load = false;
                    }
                    let display_size = image_size * self.viewer.zoom;
                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add(egui::Image::new(&texture).fit_to_exact_size(display_size));
                        });
                } else if let Some(error) = &self.viewer.error {
                    ui.colored_label(Color32::from_rgb(170, 40, 40), error);
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.spinner();
                    });
                }

                if self.viewer.animated {
                    ui.label(
                        RichText::new(format!(
                            "Animated · frame {} / {}",
                            self.viewer.frame_index + 1,
                            self.viewer.frames.len()
                        ))
                        .size(10.0)
                        .color(Color32::from_rgb(82, 82, 82)),
                    );
                    ctx.request_repaint_after(Duration::from_millis(30));
                }
            });
        self.viewer.open = open;
        if !open {
            self.viewer.texture = None;
            self.viewer.frames.clear();
        }

        if self.viewer.open && !self.viewer.sequential_active && !ctx.wants_keyboard_input() {
            if ctx.input(|input| input.key_pressed(egui::Key::ArrowLeft)) {
                self.viewer.previous(ctx);
            }
            if ctx.input(|input| input.key_pressed(egui::Key::ArrowRight)) {
                self.viewer.next(ctx);
            }
            if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                self.viewer.open = false;
            }
        }
    }
}

#[allow(dead_code)]
fn provider_for_post(
    providers: &[Arc<dyn GallerySourceProvider>],
    source_id: &str,
) -> Option<Arc<dyn GallerySourceProvider>> {
    providers
        .iter()
        .find(|provider| provider.source_id().eq_ignore_ascii_case(source_id))
        .cloned()
}

#[allow(dead_code)]
fn file_item(path: PathBuf) -> ViewerItem {
    ViewerItem {
        title: path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default(),
        source: LoadSource::File(path.clone()),
        key: path.to_string_lossy().into_owned(),
    }
}


fn save_viewer_image_sequential(viewer: &ViewerState, destination: &std::path::Path) -> Result<(), String> {
    use image::{DynamicImage, ImageFormat};
    use std::io::Cursor;

    let bytes = viewer.original_bytes.as_ref().ok_or("Image data is not loaded")?;
    let detected = image::guess_format(bytes).map_err(|error| error.to_string())?;
    let format_name = if viewer.animated { "Original" } else { viewer.output_format.as_str() };
    let (extension, output) = match format_name {
        "Original" => {
            let extension = match detected {
                ImageFormat::Png => "png",
                ImageFormat::Jpeg => "jpg",
                ImageFormat::Gif => "gif",
                ImageFormat::WebP => "webp",
                ImageFormat::Bmp => "bmp",
                ImageFormat::Tiff => "tiff",
                _ => "img",
            };
            (extension, bytes.clone())
        }
        "PNG" | "JPEG" | "WebP" => {
            let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
            let (extension, format) = match format_name {
                "PNG" => ("png", ImageFormat::Png),
                "JPEG" => ("jpg", ImageFormat::Jpeg),
                _ => ("webp", ImageFormat::WebP),
            };
            let mut cursor = Cursor::new(Vec::new());
            match format {
                ImageFormat::Jpeg => DynamicImage::ImageRgb8(image.to_rgb8())
                    .write_to(&mut cursor, format)
                    .map_err(|error| error.to_string())?,
                _ => image.write_to(&mut cursor, format).map_err(|error| error.to_string())?,
            }
            (extension, cursor.into_inner())
        }
        _ => return Err("Unsupported output format".into()),
    };

    let key = viewer.items.get(viewer.index).map(|item| item.key.as_str()).unwrap_or("image");
    let safe_name: String = key.chars().map(|ch| {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' }
    }).collect();
    let media_suffix = if viewer.media_count > 1 {
        format!("_{:04}", viewer.media_index + 1)
    } else {
        String::new()
    };
    let path = destination.join(format!("{safe_name}{media_suffix}.{extension}"));
    std::fs::write(path, output).map_err(|error| error.to_string())
}

fn save_viewer_image(viewer: &ViewerState, destination: &std::path::Path, save_as: bool) -> Result<(), String> {
    use image::{DynamicImage, ImageFormat};
    use std::io::Cursor;

    let bytes = viewer.original_bytes.as_ref().ok_or("Image data is not loaded")?;
    let extension = if viewer.animated {
        match image::guess_format(bytes).map_err(|error| error.to_string())? {
            ImageFormat::Gif => "gif",
            _ => "webp",
        }
    } else {
        match viewer.output_format.as_str() {
            "PNG" => "png",
            "JPEG" => "jpg",
            "WebP" => "webp",
            _ => match image::guess_format(bytes).map_err(|error| error.to_string())? {
                ImageFormat::Png => "png",
                ImageFormat::Jpeg => "jpg",
                ImageFormat::Gif => "gif",
                ImageFormat::WebP => "webp",
                ImageFormat::Bmp => "bmp",
                ImageFormat::Tiff => "tiff",
                _ => "img",
            },
        }
    };
    let base_name = format!("image_{}", viewer.index + 1);
    let file_name = format!("{base_name}.{extension}");
    let path = if save_as {
        let mut dialog = rfd::FileDialog::new().set_file_name(&file_name);
        if !viewer.animated {
            dialog = dialog.add_filter("Image", &[extension]);
        }
        match dialog.save_file() {
            Some(path) => path,
            None => return Ok(()),
        }
    } else {
        if !destination.is_dir() {
            return Err("Configured destination folder does not exist".into());
        }
        destination.join(&file_name)
    };

    let output = if viewer.animated || viewer.output_format == "Original" {
        bytes.clone()
    } else {
        let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
        let format = match viewer.output_format.as_str() {
            "PNG" => ImageFormat::Png,
            "JPEG" => ImageFormat::Jpeg,
            "WebP" => ImageFormat::WebP,
            _ => return Err("Unsupported output format".into()),
        };
        let mut cursor = Cursor::new(Vec::new());
        match format {
            ImageFormat::Jpeg => DynamicImage::ImageRgb8(image.to_rgb8())
                .write_to(&mut cursor, format)
                .map_err(|error| error.to_string())?,
            _ => image.write_to(&mut cursor, format).map_err(|error| error.to_string())?,
        }
        cursor.into_inner()
    };
    std::fs::write(&path, output).map_err(|error| error.to_string())
}
