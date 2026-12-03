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
}

impl ViewerState {
    pub fn new() -> Self {
        Self {
            open: false,
            items: Vec::new(),
            index: 0,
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
                    source: LoadSource::Remote(provider, post.file_url.clone()),
                    key: format!("{}:{}", post.source_id, post.id),
                })
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.items = items;
        self.index = index.min(self.items.len() - 1);
        self.open = true;
        self.load_current(ctx);
    }

    pub fn load_current(&mut self, _ctx: &egui::Context) {
        let Some(item) = self.items.get(self.index) else {
            return;
        };
        self.title = item.title.clone();
        self.requested_key = Some(item.key.clone());
        self.texture = None;
        self.frames.clear();
        self.frame_index = 0;
        self.error = None;
        self.zoom = 1.0;
        self.fit_on_load = true;
        if !self.loader.request(LoadRequest::Viewer {
            key: item.key.clone(),
            source: item.source.clone(),
            max_width: 4096,
            max_height: 4096,
            max_bytes: 512 * 1024 * 1024,
        }) {
            self.error = Some("Image loader is busy. Try opening the image again.".into());
        }
    }

    pub fn drain(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.loader.try_recv() {
            if self.requested_key.as_deref() != Some(loaded.key.as_str()) {
                continue;
            }
            match loaded.kind {
                LoadedKind::Preview(preview) => {
                    self.texture = Some(util::texture_from_preview(
                        ctx,
                        format!("viewer-{}", loaded.key),
                        &preview,
                    ));
                    self.error = None;
                }
                LoadedKind::Animated { frames, .. } => {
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
        self.index = (self.index + 1).min(self.items.len() - 1);
        self.load_current(ctx);
    }

    pub fn previous(&mut self, ctx: &egui::Context) {
        if self.items.is_empty() {
            return;
        }
        self.index = self.index.saturating_sub(1);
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
                        .add_enabled(self.viewer.index > 0, egui::Button::new("◀ Previous"))
                        .clicked()
                    {
                        self.viewer.previous(ctx);
                    }
                    if ui
                        .add_enabled(
                            self.viewer.index + 1 < self.viewer.items.len(),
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

        if self.viewer.open && !ctx.wants_keyboard_input() {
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
