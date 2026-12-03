use crate::PictureMobverApp;
use picturemobver_core::gallery::GallerySourceProvider;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub ui_scale: f32,
    pub local_source: Option<PathBuf>,
    pub local_destinations: Vec<PathBuf>,
    pub local_mode_copy: bool,
    pub list_font_size: f32,
    pub gallery_destination: Option<PathBuf>,
    pub rule34_api_key: String,
    pub rule34_user_id: String,
    pub selected_sources: Vec<String>,
    pub gallery_page_size: u32,
    pub download_lanes: usize,
    pub download_extensions: Vec<String>,
    pub ignored_extensions: Vec<String>,
    pub download_start_page: u32,
    pub download_image_limit: u32,
    pub download_page_limit: u32,
    pub download_session_active: bool,
    pub download_session_tags: Vec<String>,
    pub download_session_advanced: String,
    pub download_session_sources: Vec<String>,
    pub download_session_page: u32,
    pub download_session_page_size: u32,
    pub duplicate_roots: Vec<PathBuf>,
    pub duplicate_recursive: bool,
    pub duplicate_include_visual: bool,
    pub duplicate_force_rescan: bool,
    pub duplicate_p_hash_threshold: u32,
    pub duplicate_d_hash_threshold: u32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            ui_scale: 1.0,
            local_source: None,
            local_destinations: Vec::new(),
            local_mode_copy: false,
            list_font_size: 12.0,
            gallery_destination: None,
            rule34_api_key: String::new(),
            rule34_user_id: String::new(),
            selected_sources: vec!["danbooru".into()],
            gallery_page_size: 50,
            download_lanes: 3,
            download_extensions: vec![".jpg".into(), ".jpeg".into(), ".png".into(), ".gif".into(), ".webp".into(), ".avif".into(), ".bmp".into(), ".tif".into(), ".tiff".into()],
            ignored_extensions: Vec::new(),
            download_start_page: 1,
            download_image_limit: 0,
            download_page_limit: 0,
            download_session_active: false,
            download_session_tags: Vec::new(),
            download_session_advanced: String::new(),
            download_session_sources: Vec::new(),
            download_session_page: 1,
            download_session_page_size: 50,
            duplicate_roots: Vec::new(),
            duplicate_recursive: true,
            duplicate_include_visual: true,
            duplicate_force_rescan: false,
            duplicate_p_hash_threshold: 8,
            duplicate_d_hash_threshold: 10,
        }
    }
}

impl AppSettings {
    pub fn path() -> PathBuf {
        picturemobver_infrastructure::ensure_app_data_directory().join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                let mut settings = Self::default();
                settings.import_legacy_download_all();
                settings
            }),
            Err(_) => {
                let mut settings = Self::default();
                settings.import_legacy_download_all();
                settings
            }
        }
    }

    /// One-time migration from the C# app's `gallery-download-all.json`.
    /// It carried the destination, Rule34 credentials, lane count, and the
    /// resumable Download-all session; nothing else was persisted by the C# app.
    fn import_legacy_download_all(&mut self) {
        let path = picturemobver_infrastructure::ensure_app_data_directory()
            .join("gallery-download-all.json");
        self.import_legacy_download_all_from(&path);
    }

    fn import_legacy_download_all_from(&mut self, path: &std::path::Path) {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct LegacySession {
            #[serde(default)]
            active: bool,
            #[serde(default)]
            tags: Vec<String>,
            #[serde(default)]
            advanced_query: Option<String>,
            #[serde(default)]
            source_ids: Vec<String>,
            #[serde(default = "default_page")]
            page: u32,
            #[serde(default = "default_page_size")]
            page_size: u32,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct LegacySettings {
            #[serde(default)]
            destination: Option<PathBuf>,
            #[serde(default)]
            rule34_api_key: Option<String>,
            #[serde(default)]
            rule34_user_id: Option<String>,
            #[serde(default = "default_lanes")]
            lanes: usize,
            #[serde(default)]
            session: Option<LegacySession>,
        }
        fn default_page() -> u32 {
            1
        }
        fn default_page_size() -> u32 {
            50
        }
        fn default_lanes() -> usize {
            3
        }

        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(legacy) = serde_json::from_slice::<LegacySettings>(&bytes) else {
            return;
        };
        if let Some(destination) = legacy.destination {
            self.gallery_destination = Some(destination);
        }
        if let Some(key) = legacy.rule34_api_key.filter(|value| !value.trim().is_empty()) {
            self.rule34_api_key = key;
        }
        if let Some(id) = legacy.rule34_user_id.filter(|value| !value.trim().is_empty()) {
            self.rule34_user_id = id;
        }
        if legacy.lanes > 0 {
            self.download_lanes = legacy.lanes.clamp(1, 4);
        }
        if let Some(session) = legacy.session {
            self.download_session_active = session.active;
            self.download_session_tags = session.tags;
            self.download_session_advanced = session.advanced_query.unwrap_or_default();
            self.download_session_sources = session.source_ids;
            self.download_session_page = session.page.max(1);
            self.download_session_page_size = session.page_size.max(1);
            if self.gallery_page_size == 50 {
                self.gallery_page_size = session.page_size.max(1);
            }
        }
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let temporary = path.with_extension("json.tmp");
            if std::fs::write(&temporary, json).is_ok() {
                let _ = std::fs::rename(&temporary, &path);
            }
        }
    }
}

impl PictureMobverApp {
    pub fn save_settings(&mut self) {
        self.settings.ui_scale = self.ui_scale;
        self.settings.local_source = self.local.source.clone();
        self.settings.local_destinations = self
            .local
            .destinations
            .iter()
            .map(|destination| destination.directory_path.clone())
            .collect();
        self.settings.local_mode_copy = self.local.mode_copy;
        self.settings.list_font_size = self.local.list_font_size;
        self.settings.gallery_destination = self.gallery.destination.clone();
        self.settings.rule34_api_key = self.gallery.rule34_api_key.clone();
        self.settings.rule34_user_id = self.gallery.rule34_user_id.clone();
        self.settings.selected_sources = self.gallery.selected_sources.iter().cloned().collect();
        self.settings.gallery_page_size = self.gallery.page_size;
        self.settings.download_lanes = self.gallery.download_lanes;
        self.settings.download_extensions = self.gallery.download_extensions.clone();
        self.settings.ignored_extensions = self.gallery.ignored_extensions.clone();
        self.settings.download_start_page = self.gallery.download_start_page;
        self.settings.download_image_limit = self.gallery.download_image_limit;
        self.settings.download_page_limit = self.gallery.download_page_limit;
        self.settings.download_session_active = self.gallery.download_session_active;
        self.settings.download_session_tags = self.gallery.include_tags.clone();
        self.settings.download_session_advanced = self.gallery.advanced_query.clone();
        self.settings.download_session_sources =
            self.gallery.selected_sources.iter().cloned().collect();
        self.settings.download_session_page = self.gallery.page;
        self.settings.download_session_page_size = self.gallery.page_size;
        self.settings.duplicate_roots = self.duplicates.persistent_roots.clone();
        self.settings.duplicate_recursive = self.duplicates.recursive;
        self.settings.duplicate_include_visual = self.duplicates.include_visual;
        self.settings.duplicate_force_rescan = self.duplicates.force_rescan;
        self.settings.duplicate_p_hash_threshold = self.duplicates.p_threshold;
        self.settings.duplicate_d_hash_threshold = self.duplicates.d_threshold;
        self.settings.save();
    }

    pub fn apply_credentials(&self) {
        crate::sources_apply_credentials(
            self.gallery.providers.providers(),
            &self.gallery.rule34_api_key,
            &self.gallery.rule34_user_id,
        );
    }

    pub fn settings_ui(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        egui::Window::new("Settings")
            .open(&mut open)
            .default_width(460.0)
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("Interface");
                    let mut scale = self.ui_scale;
                    if ui
                        .add(
                            egui::Slider::new(&mut scale, 0.8..=1.2)
                                .text("UI scale")
                                .step_by(0.01),
                        )
                        .changed()
                    {
                        self.ui_scale = scale;
                        ctx.set_zoom_factor(scale);
                        self.save_settings();
                    }

                    ui.separator();
                    ui.heading("Local browser");
                    ui.horizontal(|ui| {
                        ui.label(
                            self.local
                                .source
                                .as_ref()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "No source folder".into()),
                        );
                        if ui.button("Open source").clicked() {
                            self.local.choose_source(ctx);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("List size");
                        if ui
                            .add(egui::Slider::new(&mut self.local.list_font_size, 10.0..=22.0))
                            .changed()
                        {
                            self.save_settings();
                        }
                    });

                    ui.separator();
                    ui.heading("Gallery");
                    ui.horizontal(|ui| {
                        ui.label("Destination:");
                        ui.label(
                            self.gallery
                                .destination
                                .as_ref()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "Not selected".into()),
                        );
                        if ui.button("Set destination").clicked() {
                            if let Some(path) =
                                crate::util::pick_folder("Choose gallery download folder")
                            {
                                self.gallery.set_destination(path.clone());
                                self.save_settings();
                            }
                        }
                    });
                    ui.label("Sources");
                    let mut changed = false;
                    for provider in self.gallery.providers.providers() {
                        let source_id = provider.source_id().to_string();
                        let mut selected =
                            self.gallery.selected_sources.contains(&source_id);
                        if ui
                            .checkbox(&mut selected, provider.display_name())
                            .changed()
                        {
                            changed = true;
                            if selected {
                                self.gallery.selected_sources.insert(source_id);
                            } else {
                                self.gallery.selected_sources.remove(&source_id);
                            }
                        }
                    }
                    if changed {
                        self.save_settings();
                    }

                    ui.add_space(6.0);
                    ui.heading("Rule34 credentials");
                    let mut key = self.gallery.rule34_api_key.clone();
                    let mut user = self.gallery.rule34_user_id.clone();
                    if ui
                        .add(egui::TextEdit::singleline(&mut key).hint_text("API key"))
                        .changed()
                    {
                        self.gallery.rule34_api_key = key;
                        self.apply_credentials();
                        self.save_settings();
                    }
                    if ui
                        .add(egui::TextEdit::singleline(&mut user).hint_text("User ID"))
                        .changed()
                    {
                        self.gallery.rule34_user_id = user;
                        self.apply_credentials();
                        self.save_settings();
                    }
                    ui.small("Rule34 requires both values. They are stored in the app data folder.");

                    ui.separator();
                    ui.heading("Download extensions");
                    ui.small("Only checked extensions are downloaded. Ignore takes priority.");
                    let mut extensions = self.gallery.download_extensions.clone();
                    extensions.extend(self.gallery.ignored_extensions.iter().cloned());
                    for extension in [".jpg", ".jpeg", ".png", ".gif", ".webp", ".avif", ".bmp", ".tif", ".tiff"] {
                        if !extensions.iter().any(|value| value.eq_ignore_ascii_case(extension)) {
                            extensions.push(extension.to_string());
                        }
                    }
                    extensions.sort();
                    extensions.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
                    let mut extension_changed = false;
                    for extension in extensions {
                        ui.horizontal(|ui| {
                            ui.label(extension.as_str());
                            let mut download = self.gallery.download_extensions.iter().any(|value| value.eq_ignore_ascii_case(&extension));
                            let mut ignore = self.gallery.ignored_extensions.iter().any(|value| value.eq_ignore_ascii_case(&extension));
                            if ui.checkbox(&mut download, "Download").changed() {
                                extension_changed = true;
                                self.gallery.download_extensions.retain(|value| !value.eq_ignore_ascii_case(&extension));
                                self.gallery.ignored_extensions.retain(|value| !value.eq_ignore_ascii_case(&extension));
                                if download { self.gallery.download_extensions.push(extension.clone()); }
                            }
                            if ui.checkbox(&mut ignore, "Ignore").changed() {
                                extension_changed = true;
                                self.gallery.download_extensions.retain(|value| !value.eq_ignore_ascii_case(&extension));
                                self.gallery.ignored_extensions.retain(|value| !value.eq_ignore_ascii_case(&extension));
                                if ignore { self.gallery.ignored_extensions.push(extension.clone()); }
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut self.gallery.extension_input);
                        if ui.button("Add extension").clicked() {
                            let mut value = self.gallery.extension_input.trim().to_ascii_lowercase();
                            if !value.is_empty() {
                                if !value.starts_with('.') { value.insert(0, '.'); }
                                if value.len() <= 16 && value[1..].chars().all(|ch| ch.is_ascii_alphanumeric())
                                    && !self.gallery.download_extensions.iter().chain(self.gallery.ignored_extensions.iter()).any(|x| x.eq_ignore_ascii_case(&value)) {
                                    self.gallery.download_extensions.push(value);
                                    extension_changed = true;
                                }
                                self.gallery.extension_input.clear();
                            }
                        }
                    });
                    if extension_changed { self.save_settings(); }

                    ui.separator();
                    ui.heading("Download all");
                    ui.add(
                        egui::Slider::new(&mut self.gallery.download_lanes, 1..=4)
                            .text("Parallel downloads (lanes)"),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Start page");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_start_page)
                                .range(1..=100_000),
                        );
                        ui.label("Max images (0 = unlimited)");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_image_limit)
                                .range(0..=1_000_000),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("Max pages/source (0 = auto)");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_page_limit)
                                .range(0..=10_000),
                        );
                    });
                    if ui.button("Save settings").clicked() {
                        self.save_settings();
                        ui.close();
                    }

                    ui.separator();
                    ui.heading("Application");
                    ui.label(format!(
                        "App data: {}",
                        picturemobver_infrastructure::app_data_directory().display()
                    ));
                    if ui.button("Quit PictureMobver").clicked() {
                        self.quit_requested = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });
        self.settings_open = open;
    }
}

#[allow(dead_code)]
pub fn sorted_sources(
    providers: &[Arc<dyn GallerySourceProvider>],
) -> Vec<Arc<dyn GallerySourceProvider>> {
    let mut values = providers.to_vec();
    values.sort_by_key(|provider| provider.display_name().to_ascii_lowercase());
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn imports_legacy_download_all_json() {
        let path = std::env::temp_dir().join(format!(
            "picturemobver-legacy-download-all-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{
                "Destination": "C:\\Pictures\\out",
                "Rule34ApiKey": "key",
                "Rule34UserId": "42",
                "Lanes": 2,
                "Session": {
                    "Active": true,
                    "Tags": ["solo"],
                    "AdvancedQuery": "solo -bad",
                    "SourceIds": ["danbooru"],
                    "Page": 7,
                    "PageSize": 50
                }
            }"#,
        )
        .unwrap();

        let mut settings = AppSettings::default();
        settings.import_legacy_download_all_from(&path);

        assert_eq!(
            settings.gallery_destination.as_deref(),
            Some(Path::new("C:\\Pictures\\out"))
        );
        assert_eq!(settings.rule34_api_key, "key");
        assert_eq!(settings.rule34_user_id, "42");
        assert_eq!(settings.download_lanes, 2);
        assert!(settings.download_session_active);
        assert_eq!(settings.download_session_tags, vec!["solo"]);
        assert_eq!(settings.download_session_advanced, "solo -bad");
        assert_eq!(settings.download_session_sources, vec!["danbooru"]);
        assert_eq!(settings.download_session_page, 7);
        assert_eq!(settings.download_session_page_size, 50);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_legacy_file_leaves_defaults_untouched() {
        let mut settings = AppSettings::default();
        settings.import_legacy_download_all_from(Path::new(
            "definitely-not-a-real-picturemobver-legacy-file.json",
        ));
        assert!(settings.gallery_destination.is_none());
        assert_eq!(settings.download_lanes, 3);
        assert!(!settings.download_session_active);
    }
}
