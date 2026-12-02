use crate::loaders::{ImageLoader, LoadRequest, LoadSource, LoadedKind};
use crate::settings::AppSettings;
use crate::util;
use crate::PictureMobverApp;
use crossbeam_channel::{unbounded, Receiver, Sender};
use egui::{Color32, RichText};
use picturemobver_core::duplicates::{
    DuplicateFileRecord, DuplicateGroup, DuplicateGroupKind, DuplicateIndexRepository,
    DuplicateScanOptions, DuplicateScanProgress, DuplicateScanResult,
};
use picturemobver_infrastructure::duplicates::{
    DuplicateScannerImpl, SqliteDuplicateIndexRepository,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub enum DuplicateEvent {
    Progress(DuplicateScanProgress),
    Done(Box<DuplicateScanResult>),
    Error(String),
}

pub struct DuplicatesState {
    pub open: bool,
    pub repository: Arc<SqliteDuplicateIndexRepository>,
    pub persistent_roots: Vec<PathBuf>,
    pub temporary_roots: Vec<PathBuf>,
    pub persistent_selected: Option<usize>,
    pub temporary_selected: Option<usize>,
    pub recursive: bool,
    pub include_visual: bool,
    pub force_rescan: bool,
    pub p_threshold: u32,
    pub d_threshold: u32,
    pub max_concurrency: usize,
    pub scanning: bool,
    pub cancel: Arc<AtomicBool>,
    pub rx: Option<Receiver<DuplicateEvent>>,
    pub progress: DuplicateScanProgress,
    pub result: Option<DuplicateScanResult>,
    pub status: String,
    pub review_files: Vec<DuplicateFileRecord>,
    pub review_title: String,
    pub review_selected: HashSet<PathBuf>,
    pub review_confirm: bool,
    pub review_loader: ImageLoader,
    pub review_texture: Option<egui::TextureHandle>,
    pub review_key: Option<PathBuf>,
    pub review_error: Option<String>,
    pub review_open: bool,
    pub show_errors: bool,
}

impl DuplicatesState {
    pub fn new(settings: &AppSettings) -> Self {
        let repository = Arc::new(SqliteDuplicateIndexRepository::new(None));
        let persistent_roots = repository
            .get_persistent_roots()
            .unwrap_or_default()
            .into_iter()
            .map(|root| root.path)
            .collect::<Vec<_>>();
        let result = repository.load_last_completed_scan().ok().flatten();
        let p_threshold = result
            .as_ref()
            .and_then(|scan| scan.p_hash_distance_threshold)
            .unwrap_or(settings.duplicate_p_hash_threshold);
        let d_threshold = result
            .as_ref()
            .and_then(|scan| scan.d_hash_distance_threshold)
            .unwrap_or(settings.duplicate_d_hash_threshold);
        let status = match &result {
            Some(scan) => format!(
                "Showing last completed scan from {}.",
                scan.completed_at_utc.format("%Y-%m-%d %H:%M")
            ),
            None => "Ready. No scan is running.".into(),
        };
        Self {
            open: false,
            repository,
            persistent_roots,
            temporary_roots: Vec::new(),
            persistent_selected: None,
            temporary_selected: None,
            recursive: settings.duplicate_recursive,
            include_visual: settings.duplicate_include_visual,
            force_rescan: settings.duplicate_force_rescan,
            p_threshold,
            d_threshold,
            max_concurrency: 4,
            scanning: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            progress: DuplicateScanProgress {
                discovered_files: 0,
                processed_files: 0,
                failed_files: 0,
                current_path: None,
            },
            result,
            status,
            review_files: Vec::new(),
            review_title: String::new(),
            review_selected: HashSet::new(),
            review_confirm: false,
            review_loader: ImageLoader::new(2),
            review_texture: None,
            review_key: None,
            review_error: None,
            review_open: false,
            show_errors: false,
        }
    }

    pub fn open_with_root(&mut self, root: PathBuf) {
        self.open = true;
        if self.persistent_roots.iter().any(|path| path == &root)
            || self.temporary_roots.iter().any(|path| path == &root)
        {
            return;
        }
        self.temporary_roots.push(root);
    }

    pub fn add_persistent_root(&mut self, path: PathBuf) {
        if self.persistent_roots.iter().any(|value| value == &path) {
            return;
        }
        match self.repository.add_persistent_root(&path) {
            Ok(()) => {
                self.persistent_roots.push(path);
                self.status = "Permanent folder added. Scanning has not started.".into();
            }
            Err(error) => self.status = format!("Could not save permanent folder: {error}"),
        }
    }

    pub fn remove_persistent_root(&mut self) {
        let Some(index) = self.persistent_selected else {
            return;
        };
        let Some(path) = self.persistent_roots.get(index).cloned() else {
            return;
        };
        match self.repository.remove_persistent_root(&path) {
            Ok(()) => {
                self.persistent_roots.remove(index);
                self.persistent_selected = None;
                self.status =
                    "Folder removed from the permanent list. Existing files were not changed."
                        .into();
            }
            Err(error) => self.status = format!("Could not remove folder: {error}"),
        }
    }

    pub fn start_scan(&mut self, force: bool) {
        if self.scanning {
            return;
        }
        let mut directories: Vec<PathBuf> = self
            .persistent_roots
            .iter()
            .chain(self.temporary_roots.iter())
            .cloned()
            .collect();
        directories.sort_by_key(|path| path.to_string_lossy().to_ascii_lowercase());
        directories.dedup();
        if directories.is_empty() {
            self.status = "Add at least one permanent or one-time folder first.".into();
            return;
        }
        self.force_rescan = force;
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (tx, rx): (Sender<DuplicateEvent>, Receiver<DuplicateEvent>) = unbounded();
        self.rx = Some(rx);
        self.scanning = true;
        self.progress = DuplicateScanProgress {
            discovered_files: 0,
            processed_files: 0,
            failed_files: 0,
            current_path: None,
        };
        self.status = "Scanning…".into();

        let options = DuplicateScanOptions {
            directories,
            recursive: self.recursive,
            include_visual_duplicates: self.include_visual,
            force_rescan: force,
            max_concurrency: self.max_concurrency.clamp(1, 32),
            p_hash_distance_threshold: self.p_threshold,
            d_hash_distance_threshold: self.d_threshold,
            persistent_directories: Some(self.persistent_roots.clone()),
        };
        let repository = self.repository.clone();
        let session_only = self.temporary_roots.is_empty();
        std::thread::spawn(move || {
            let scanner = DuplicateScannerImpl::new(Some(repository.clone())).with_cancel(cancel);
            let mut progress = |value: DuplicateScanProgress| {
                let _ = tx.send(DuplicateEvent::Progress(value));
            };
            match scanner.scan_with_progress(&options, Some(&mut progress)) {
                Ok(result) => {
                    if session_only {
                        let _ = repository.save_last_completed_scan(&result);
                    }
                    let _ = tx.send(DuplicateEvent::Done(Box::new(result)));
                }
                Err(error) => {
                    if error != "Scan cancelled." {
                        let _ = tx.send(DuplicateEvent::Error(error));
                    }
                }
            }
        });
    }

    pub fn cancel_scan(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.scanning = false;
        self.rx = None;
        self.status = "Scan cancelled. Completed hashes were cached.".into();
    }

    pub fn drain(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            match event {
                DuplicateEvent::Progress(progress) => {
                    self.progress = progress;
                }
                DuplicateEvent::Done(result) => {
                    self.scanning = false;
                    self.rx = None;
                    self.p_threshold = result
                        .p_hash_distance_threshold
                        .unwrap_or(self.p_threshold);
                    self.d_threshold = result
                        .d_hash_distance_threshold
                        .unwrap_or(self.d_threshold);
                    let wasted: i64 = result
                        .exact_groups
                        .iter()
                        .chain(result.visual_groups.iter())
                        .map(DuplicateGroup::wasted_bytes)
                        .sum();
                    self.status = format!(
                        "Completed · {} files · {} exact groups · {} visual groups · {} errors · recoverable {}",
                        result.files.len(),
                        result.exact_groups.len(),
                        result.visual_groups.len(),
                        result.errors.len(),
                        util::format_byte_count(wasted)
                    );
                    self.result = Some(*result);
                }
                DuplicateEvent::Error(error) => {
                    self.scanning = false;
                    self.rx = None;
                    self.status = format!("Scan failed: {error}");
                }
            }
        }
    }

    pub fn open_review(&mut self, kind: DuplicateGroupKind, index: usize) {
        let Some(result) = &self.result else {
            return;
        };
        let groups = match kind {
            DuplicateGroupKind::Exact => &result.exact_groups,
            DuplicateGroupKind::Visual => &result.visual_groups,
        };
        let Some(group) = groups.get(index) else {
            return;
        };
        self.review_files = group.files.clone();
        self.review_title = format!(
            "{} group · {} files · recoverable {}",
            match kind {
                DuplicateGroupKind::Exact => "Exact",
                DuplicateGroupKind::Visual => "Visual",
            },
            group.files.len(),
            util::format_byte_count(group.wasted_bytes())
        );
        self.review_selected.clear();
        self.review_confirm = false;
        self.review_texture = None;
        self.review_key = None;
        self.review_error = None;
        self.review_open = true;
    }

    pub fn delete_review_selection(&mut self) {
        if self.review_selected.is_empty() {
            self.review_error = Some("Select the copies you want to remove.".into());
            return;
        }
        if self.review_selected.len() >= self.review_files.len() {
            self.review_error =
                Some("At least one file must remain in the group.".into());
            return;
        }
        if !self.review_confirm {
            self.review_error =
                Some("Confirm that files will be moved to the Recycle Bin.".into());
            return;
        }
        let selected: Vec<PathBuf> = self.review_selected.iter().cloned().collect();
        let mut moved = 0usize;
        let mut errors = Vec::new();
        for path in &selected {
            match trash::delete(path) {
                Ok(()) => moved += 1,
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }
        let deleted: HashSet<PathBuf> = selected
            .into_iter()
            .filter(|path| !path.exists())
            .collect();
        self.remove_deleted(&deleted);
        self.review_open = false;
        self.review_selected.clear();
        self.review_confirm = false;
        self.status = format!(
            "Moved to Recycle Bin: {moved}. Failed: {}. Run a new scan to refresh results.",
            errors.len()
        );
        if let Some(result) = &self.result {
            let _ = self.repository.save_last_completed_scan(result);
        }
        if !errors.is_empty() {
            self.status.push_str(&format!(" {}", errors.join("; ")));
        }
    }

    fn remove_deleted(&mut self, deleted: &HashSet<PathBuf>) {
        let Some(result) = &mut self.result else {
            return;
        };
        for groups in [&mut result.exact_groups, &mut result.visual_groups] {
            for group in groups.iter_mut() {
                group.files.retain(|file| !deleted.contains(&file.full_path));
            }
            groups.retain(|group| group.files.len() >= 2);
        }
        result
            .files
            .retain(|file| !deleted.contains(&file.full_path));
        self.review_files
            .retain(|file| !deleted.contains(&file.full_path));
    }

    fn drain_review_preview(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.review_loader.try_recv() {
            if self
                .review_key
                .as_ref()
                .map(|path| path.to_string_lossy().to_string())
                .as_deref()
                != Some(loaded.key.as_str())
            {
                continue;
            }
            match loaded.kind {
                LoadedKind::Preview(preview) => {
                    self.review_texture = Some(util::texture_from_preview(
                        ctx,
                        format!("duplicate-preview-{}", loaded.key),
                        &preview,
                    ));
                    self.review_error = None;
                }
                LoadedKind::Error(error) => {
                    self.review_texture = None;
                    self.review_error = Some(error);
                }
                _ => {}
            }
        }
    }

    fn ensure_review_preview(&mut self) {
        let Some(path) = self.review_selected.iter().next().cloned() else {
            self.review_texture = None;
            self.review_key = None;
            return;
        };
        if self.review_key.as_ref() == Some(&path) {
            return;
        }
        self.review_key = Some(path.clone());
        self.review_texture = None;
        self.review_error = None;
        self.review_loader.request(LoadRequest::Viewer {
            key: path.to_string_lossy().to_string(),
            source: LoadSource::File(path),
            max_width: 1200,
            max_height: 1200,
            max_bytes: 512 * 1024 * 1024,
        });
    }
}

impl PictureMobverApp {
    pub fn duplicates_ui(&mut self, ctx: &egui::Context) {
        self.duplicates.drain();
        self.duplicates.drain_review_preview(ctx);
        if !self.duplicates.open {
            return;
        }

        let mut open = self.duplicates.open;
        egui::Window::new("Duplicate Finder")
            .open(&mut open)
            .default_size([1120.0, 780.0])
            .min_size([900.0, 650.0])
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("DUPLICATE FINDER");
                    ui.label(
                        RichText::new(
                            "Choose folders and start a scan manually. Animated GIF/WebP files are checked by SHA-256 only.",
                        )
                        .size(11.0)
                        .color(Color32::from_rgb(170, 176, 188)),
                    );
                    ui.add_space(6.0);

                    let mut add_persistent = false;
                    let mut remove_persistent = false;
                    let mut add_temporary = false;
                    let mut clear_temporary = false;
                    ui.columns(2, |columns| {
                        egui::Frame::new()
                            .fill(Color32::from_rgb(32, 35, 41))
                            .corner_radius(6.0)
                            .inner_margin(10.0)
                            .show(&mut columns[0], |ui| {
                                ui.label(
                                    RichText::new("PERMANENT FOLDERS")
                                        .strong()
                                        .color(Color32::from_rgb(146, 153, 166)),
                                );
                                egui::ScrollArea::vertical()
                                    .max_height(150.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if self.duplicates.persistent_roots.is_empty() {
                                            ui.label(
                                                RichText::new("No folders")
                                                    .size(10.0)
                                                    .color(Color32::from_rgb(114, 123, 138)),
                                            );
                                        }
                                        let roots = self.duplicates.persistent_roots.clone();
                                        for (index, root) in roots.iter().enumerate() {
                                            if ui
                                                .selectable_label(
                                                    self.duplicates.persistent_selected
                                                        == Some(index),
                                                    root.display().to_string(),
                                                )
                                                .clicked()
                                            {
                                                self.duplicates.persistent_selected =
                                                    Some(index);
                                            }
                                        }
                                    });
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("Add folder").clicked() {
                                        add_persistent = true;
                                    }
                                    if ui.button("Remove selected").clicked() {
                                        remove_persistent = true;
                                    }
                                });
                            });
                        egui::Frame::new()
                            .fill(Color32::from_rgb(32, 35, 41))
                            .corner_radius(6.0)
                            .inner_margin(10.0)
                            .show(&mut columns[1], |ui| {
                                ui.label(
                                    RichText::new("ONE-TIME FOLDERS")
                                        .strong()
                                        .color(Color32::from_rgb(146, 153, 166)),
                                );
                                egui::ScrollArea::vertical()
                                    .max_height(150.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if self.duplicates.temporary_roots.is_empty() {
                                            ui.label(
                                                RichText::new("No folders")
                                                    .size(10.0)
                                                    .color(Color32::from_rgb(114, 123, 138)),
                                            );
                                        }
                                        let roots = self.duplicates.temporary_roots.clone();
                                        for (index, root) in roots.iter().enumerate() {
                                            if ui
                                                .selectable_label(
                                                    self.duplicates.temporary_selected
                                                        == Some(index),
                                                    root.display().to_string(),
                                                )
                                                .clicked()
                                            {
                                                self.duplicates.temporary_selected =
                                                    Some(index);
                                            }
                                        }
                                    });
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("Add temporary folder").clicked() {
                                        add_temporary = true;
                                    }
                                    if ui.button("Clear temporary").clicked() {
                                        clear_temporary = true;
                                    }
                                });
                            });
                    });
                    if add_persistent {
                        if let Some(path) = util::pick_folder("Add permanent folder") {
                            self.duplicates.add_persistent_root(path);
                        }
                    }
                    if remove_persistent {
                        self.duplicates.remove_persistent_root();
                    }
                    if add_temporary {
                        if let Some(path) = util::pick_folder("Add one-time folder") {
                            if !self
                                .duplicates
                                .temporary_roots
                                .iter()
                                .any(|value| value == &path)
                            {
                                self.duplicates.temporary_roots.push(path);
                                self.duplicates.status =
                                    "Temporary folder added. It will not be saved between runs."
                                        .into();
                            }
                        }
                    }
                    if clear_temporary {
                        self.duplicates.temporary_roots.clear();
                        self.duplicates.temporary_selected = None;
                    }

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                !self.duplicates.scanning,
                                egui::Button::new("Scan (reuse cache)"),
                            )
                            .clicked()
                        {
                            self.duplicates.start_scan(false);
                        }
                        if ui
                            .add_enabled(
                                !self.duplicates.scanning,
                                egui::Button::new("Force rescan"),
                            )
                            .clicked()
                        {
                            self.duplicates.start_scan(true);
                        }
                        if ui
                            .add_enabled(
                                self.duplicates.scanning,
                                egui::Button::new("Cancel"),
                            )
                            .clicked()
                        {
                            self.duplicates.cancel_scan();
                        }
                        ui.checkbox(&mut self.duplicates.recursive, "Recursive");
                        ui.checkbox(
                            &mut self.duplicates.include_visual,
                            "Include visual duplicates",
                        );
                        if self.duplicates.scanning {
                            ui.spinner();
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("pHash");
                        ui.add(
                            egui::Slider::new(&mut self.duplicates.p_threshold, 0..=24)
                                .show_value(true),
                        );
                        ui.label("dHash");
                        ui.add(
                            egui::Slider::new(&mut self.duplicates.d_threshold, 0..=24)
                                .show_value(true),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Visual thresholds · pHash ≤ {} · dHash ≤ {}",
                                self.duplicates.p_threshold, self.duplicates.d_threshold
                            ))
                            .size(10.0)
                            .color(Color32::from_rgb(146, 153, 166)),
                        );
                    });

                    let fraction = if self.duplicates.progress.discovered_files == 0 {
                        0.0
                    } else {
                        (self.duplicates.progress.processed_files as f32
                            / self.duplicates.progress.discovered_files as f32)
                            .clamp(0.0, 1.0)
                    };
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .desired_height(8.0)
                            .show_percentage(),
                    );
                    ui.label(
                        RichText::new(&self.duplicates.status)
                            .size(11.0)
                            .color(Color32::from_rgb(170, 176, 188)),
                    );

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("RESULTS · EXACT DUPLICATES FIRST, VISUAL MATCHES SECOND")
                            .strong()
                            .color(Color32::from_rgb(146, 153, 166)),
                    );

                    let mut review_request: Option<(DuplicateGroupKind, usize)> = None;
                    if let Some(result) = &self.duplicates.result {
                        let exact = result.exact_groups.clone();
                        let visual = result.visual_groups.clone();
                        for (kind, groups) in [
                            (DuplicateGroupKind::Exact, exact),
                            (DuplicateGroupKind::Visual, visual),
                        ] {
                            for (index, group) in groups.iter().enumerate() {
                                let label = format!(
                                    "[{}] {} files · recoverable {}{}",
                                    match kind {
                                        DuplicateGroupKind::Exact => "EXACT",
                                        DuplicateGroupKind::Visual => "VISUAL",
                                    },
                                    group.files.len(),
                                    util::format_byte_count(group.wasted_bytes()),
                                    match (
                                        group.maximum_p_hash_distance,
                                        group.maximum_d_hash_distance,
                                    ) {
                                        (Some(p), Some(d)) => format!(
                                            " · pHash ≤ {p} / dHash ≤ {d}"
                                        ),
                                        _ => String::new(),
                                    }
                                );
                                ui.horizontal(|ui| {
                                    if ui
                                        .button(label)
                                        .on_hover_text("Open review window")
                                        .clicked()
                                    {
                                        review_request = Some((kind, index));
                                    }
                                });
                                for file in &group.files {
                                    ui.label(
                                        RichText::new(format!(
                                            "    {}  ({}, {}×{}, {})",
                                            file.full_path.display(),
                                            util::format_byte_count(file.size_bytes),
                                            file.width,
                                            file.height,
                                            file.format
                                        ))
                                        .size(10.0)
                                        .color(Color32::from_rgb(170, 176, 188)),
                                    );
                                }
                                ui.add_space(3.0);
                            }
                        }
                        if !result.errors.is_empty() {
                            if ui
                                .button(format!(
                                    "{} scan error(s) — show details",
                                    result.errors.len()
                                ))
                                .clicked()
                            {
                                self.duplicates.show_errors = !self.duplicates.show_errors;
                            }
                            if self.duplicates.show_errors {
                                for error in result.errors.iter().take(40) {
                                    ui.label(
                                        RichText::new(format!(
                                            "[SCAN ERROR] {} — {}",
                                            error.path.display(),
                                            error.message
                                        ))
                                        .size(10.0)
                                        .color(Color32::from_rgb(240, 160, 160)),
                                    );
                                }
                            }
                        }
                    } else {
                        ui.label(
                            RichText::new("No completed scan yet.")
                                .color(Color32::from_rgb(146, 153, 166)),
                        );
                    }
                    if let Some((kind, index)) = review_request {
                        self.duplicates.open_review(kind, index);
                    }
                });
            });
        self.duplicates.open = open;

        self.duplicate_review_ui(ctx);
    }

    fn duplicate_review_ui(&mut self, ctx: &egui::Context) {
        if !self.duplicates.review_open {
            return;
        }
        self.duplicates.ensure_review_preview();
        let mut open = self.duplicates.review_open;
        egui::Window::new("Duplicate Review")
            .open(&mut open)
            .default_size([980.0, 700.0])
            .min_size([760.0, 540.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(&self.duplicates.review_title)
                        .strong()
                        .color(Color32::from_rgb(232, 234, 240)),
                );
                ui.label(
                    RichText::new(
                        "Mark only the copies you want to remove; one file must remain in the group. Removal sends files to the Recycle Bin.",
                    )
                    .size(10.0)
                    .color(Color32::from_rgb(170, 176, 188)),
                );
                ui.add_space(4.0);

                ui.columns(2, |columns| {
                    egui::ScrollArea::vertical()
                        .max_height(420.0)
                        .auto_shrink([false, false])
                        .show(&mut columns[0], |ui| {
                            let files = self.duplicates.review_files.clone();
                            for file in files {
                                let path = file.full_path.clone();
                                let mut checked =
                                    self.duplicates.review_selected.contains(&path);
                                let label = format!(
                                    "{}  ({}, {}×{}, {})",
                                    path.display(),
                                    util::format_byte_count(file.size_bytes),
                                    file.width,
                                    file.height,
                                    file.format
                                );
                                if ui.checkbox(&mut checked, label).changed() {
                                    if checked {
                                        self.duplicates.review_selected.insert(path);
                                    } else {
                                        self.duplicates.review_selected.remove(&path);
                                    }
                                }
                            }
                        });

                    egui::Frame::new()
                        .fill(Color32::from_rgb(13, 15, 18))
                        .corner_radius(6.0)
                        .inner_margin(6.0)
                        .show(&mut columns[1], |ui| {
                            ui.set_min_height(380.0);
                            ui.centered_and_justified(|ui| {
                                if let Some(texture) = self.duplicates.review_texture.clone() {
                                    let size = texture.size_vec2();
                                    let available = ui.available_size();
                                    let scale = (available.x / size.x)
                                        .min(available.y / size.y)
                                        .min(1.0)
                                        .max(0.05);
                                    ui.add(
                                        egui::Image::new(&texture)
                                            .fit_to_exact_size(size * scale),
                                    );
                                } else if let Some(error) = &self.duplicates.review_error {
                                    ui.label(
                                        RichText::new(error)
                                            .color(Color32::from_rgb(240, 160, 160)),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("Select a file to preview it")
                                            .color(Color32::from_rgb(146, 153, 166)),
                                    );
                                }
                            });
                        });
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open file").clicked() {
                        if let Some(path) = self.duplicates.review_selected.iter().next() {
                            util::open_in_file_manager(path);
                        }
                    }
                    ui.checkbox(
                        &mut self.duplicates.review_confirm,
                        "I understand these files will be moved to the Recycle Bin",
                    );
                    if ui
                        .add_enabled(
                            !self.duplicates.review_selected.is_empty(),
                            egui::Button::new("Move selected to Recycle Bin"),
                        )
                        .clicked()
                    {
                        self.duplicates.delete_review_selection();
                    }
                });
                if let Some(error) = &self.duplicates.review_error {
                    ui.label(RichText::new(error).color(Color32::from_rgb(240, 160, 160)));
                }
            });
        self.duplicates.review_open = open;
        if !open {
            self.duplicates.review_selected.clear();
            self.duplicates.review_texture = None;
            self.duplicates.review_key = None;
        }
    }
}
