use crate::loaders::{ImageLoader, LoadRequest, LoadSource, LoadedKind};
use crate::util;
use crate::PictureMobverApp;
use crossbeam_channel::{unbounded, Receiver, Sender};
use egui::{Color32, RichText};
use picturemobver_core::retouch::{
    RetouchMethod, RetouchPoint, RetouchRequest, RetouchResult, RetouchStroke,
};
use picturemobver_infrastructure::retouch::LocalInpaintingEngine;
use std::path::{Path, PathBuf};

pub enum RetouchEvent {
    Done(RetouchResult),
    Error(String),
}

pub struct RetouchState {
    pub open: bool,
    pub source: Option<PathBuf>,
    pub original_size: (u32, u32),
    pub loader: ImageLoader,
    pub texture: Option<egui::TextureHandle>,
    pub loading: bool,
    pub source_key: Option<String>,
    pub load_error: Option<String>,
    pub brush_size: f64,
    pub inpaint_radius: f64,
    pub method: RetouchMethod,
    pub strokes: Vec<RetouchStroke>,
    pub current_stroke: Option<RetouchStroke>,
    pub result_texture: Option<egui::TextureHandle>,
    pub result_path: Option<PathBuf>,
    pub show_result: bool,
    pub saving: bool,
    pub rx: Option<Receiver<RetouchEvent>>,
    pub status: String,
    pub last_output: Option<PathBuf>,
}

impl Default for RetouchState {
    fn default() -> Self {
        Self {
            open: false,
            source: None,
            original_size: (0, 0),
            loader: ImageLoader::new(2),
            texture: None,
            loading: false,
            source_key: None,
            load_error: None,
            brush_size: 28.0,
            inpaint_radius: 3.0,
            method: RetouchMethod::Telea,
            strokes: Vec::new(),
            current_stroke: None,
            result_texture: None,
            result_path: None,
            show_result: false,
            saving: false,
            rx: None,
            status: "Ready. Paint a mask to begin.".into(),
            last_output: None,
        }
    }
}

impl RetouchState {
    pub fn open(&mut self, path: PathBuf, ctx: &egui::Context) -> Result<(), String> {
        if !path.is_file() {
            return Err("The image selected for retouching no longer exists.".into());
        }
        let dimensions = image::image_dimensions(&path)
            .map_err(|error| format!("Could not read image dimensions: {error}"))?;
        self.open = true;
        self.source = Some(path.clone());
        self.original_size = dimensions;
        self.texture = None;
        self.result_texture = None;
        self.result_path = None;
        self.show_result = false;
        self.load_error = None;
        self.loading = true;
        self.strokes.clear();
        self.current_stroke = None;
        self.saving = false;
        self.rx = None;
        self.status = "Ready. Paint a mask to begin.".into();
        self.last_output = None;
        let key = format!("retouch-source:{}", path.display());
        self.source_key = Some(key.clone());
        self.loader.request(LoadRequest::Viewer {
            key,
            source: LoadSource::File(path),
            max_width: 4096,
            max_height: 4096,
            max_bytes: 512 * 1024 * 1024,
        });
        let _ = ctx;
        Ok(())
    }

    pub fn drain(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.loader.try_recv() {
            let is_source = self
                .source_key
                .as_deref()
                .map(|key| key == loaded.key)
                .unwrap_or(false);
            let is_result = self
                .result_path
                .as_ref()
                .map(|path| format!("retouch-result:{}", path.display()) == loaded.key)
                .unwrap_or(false);
            match loaded.kind {
                LoadedKind::Preview(preview) => {
                    let texture = util::texture_from_preview(
                        ctx,
                        format!("retouch-{}", loaded.key),
                        &preview,
                    );
                    if is_source {
                        self.texture = Some(texture);
                        self.loading = false;
                        self.load_error = None;
                    } else if is_result {
                        self.result_texture = Some(texture);
                    }
                }
                LoadedKind::ViewerStatic { preview, .. } => {
                    let texture = util::texture_from_preview(
                        ctx,
                        format!("retouch-{}", loaded.key),
                        &preview,
                    );
                    if is_source {
                        self.texture = Some(texture);
                        self.loading = false;
                        self.load_error = None;
                    } else if is_result {
                        self.result_texture = Some(texture);
                    }
                }
                LoadedKind::Animated { frames, .. } => {
                    if let Some((preview, _)) = frames.into_iter().next() {
                        let texture = util::texture_from_preview(
                            ctx,
                            format!("retouch-{}", loaded.key),
                            &preview,
                        );
                        if is_source {
                            self.texture = Some(texture);
                            self.loading = false;
                            self.load_error = None;
                        } else if is_result {
                            self.result_texture = Some(texture);
                        }
                    }
                }
                LoadedKind::Error(error) => {
                    if is_source {
                        self.loading = false;
                        self.load_error = Some(error);
                    } else {
                        self.status = format!("Could not load result preview: {error}");
                    }
                }
                LoadedKind::Raw(_) => {}
            }
        }

        let mut events = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            match event {
                RetouchEvent::Done(result) => {
                    self.saving = false;
                    self.rx = None;
                    self.last_output = Some(result.output_path.clone());
                    self.result_path = Some(result.output_path.clone());
                    self.show_result = true;
                    self.status = if result.has_alpha {
                        "Done. Alpha channel preserved. Review the result before saving.".into()
                    } else {
                        "Done. Review the result before saving.".into()
                    };
                    self.loader.request(LoadRequest::Viewer {
                        key: format!("retouch-result:{}", result.output_path.display()),
                        source: LoadSource::File(result.output_path),
                        max_width: 4096,
                        max_height: 4096,
                        max_bytes: 512 * 1024 * 1024,
                    });
                }
                RetouchEvent::Error(error) => {
                    self.saving = false;
                    self.rx = None;
                    self.status = format!("Retouch failed: {error}");
                }
            }
        }
    }

    pub fn process(&mut self) {
        if self.saving {
            return;
        }
        let Some(source) = self.source.clone() else {
            return;
        };
        if self.strokes.is_empty() {
            self.status = "Paint over the area you want to remove first.".into();
            return;
        }
        let destination = picturemobver_infrastructure::retouch::default_retouch_destination(
            &source,
        );
        let request = RetouchRequest {
            source_path: source,
            destination_path: destination.clone(),
            strokes: self.strokes.clone(),
            inpaint_radius: self.inpaint_radius,
            method: self.method,
        };
        let (tx, rx): (Sender<RetouchEvent>, Receiver<RetouchEvent>) = unbounded();
        self.rx = Some(rx);
        self.saving = true;
        self.status = "Preparing…".into();
        std::thread::spawn(move || {
            match LocalInpaintingEngine::process(&request) {
                Ok(result) => {
                    let _ = tx.send(RetouchEvent::Done(result));
                }
                Err(error) => {
                    let _ = tx.send(RetouchEvent::Error(error));
                }
            }
        });
    }

    pub fn save_copy(&mut self) {
        let Some(result_path) = self.result_path.clone() else {
            self.status = "There is no processed result to save.".into();
            return;
        };
        let Some(source) = self.source.clone() else {
            return;
        };
        let directory = source
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let base_name = source
            .file_stem()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".into());
        let destination = unique_path(&directory, &format!("{base_name}_retouched"), "png");
        match std::fs::copy(&result_path, &destination) {
            Ok(_) => {
                self.status = format!("Saved copy: {}", destination.display());
                self.last_output = Some(destination);
            }
            Err(error) => self.status = format!("Could not save result: {error}"),
        }
    }

    pub fn undo_stroke(&mut self) {
        self.strokes.pop();
        self.invalidate_result();
    }

    pub fn clear_mask(&mut self) {
        self.strokes.clear();
        self.current_stroke = None;
        self.invalidate_result();
    }

    fn invalidate_result(&mut self) {
        self.result_texture = None;
        self.result_path = None;
        self.show_result = false;
        self.status = "Mask changed. Process again to update the result.".into();
    }

    fn add_point(&mut self, point: RetouchPoint) {
        let stroke = self
            .current_stroke
            .get_or_insert_with(|| RetouchStroke {
                points: Vec::new(),
                brush_size: self.brush_size,
            });
        stroke.brush_size = self.brush_size;
        if let Some(last) = stroke.points.last() {
            let dx = last.x - point.x;
            let dy = last.y - point.y;
            if dx * dx + dy * dy < 0.75 {
                return;
            }
        }
        stroke.points.push(point);
    }

    fn finish_stroke(&mut self) {
        if let Some(stroke) = self.current_stroke.take() {
            if !stroke.points.is_empty() {
                self.strokes.push(stroke);
                self.invalidate_result();
            }
        }
    }
}

fn unique_path(directory: &Path, base_name: &str, extension: &str) -> PathBuf {
    let mut path = directory.join(format!("{base_name}.{extension}"));
    let mut index = 2;
    while path.exists() {
        path = directory.join(format!("{base_name}_{index}.{extension}"));
        index += 1;
    }
    path
}

impl PictureMobverApp {
    pub fn retouch_ui(&mut self, ctx: &egui::Context) {
        self.retouch.drain(ctx);
        if !self.retouch.open {
            return;
        }
        let mut open = self.retouch.open;
        egui::Window::new("Retouch")
            .open(&mut open)
            .default_size([1250.0, 820.0])
            .min_size([850.0, 600.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("RETOUCH").size(17.0).strong());
                        ui.label(
                            RichText::new(
                                self.retouch
                                    .source
                                    .as_ref()
                                    .and_then(|path| path.file_name())
                                    .map(|value| value.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "No image".into()),
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                });
                ui.separator();

                let controls_width = 290.0;
                let available = ui.available_size();
                let image_area = egui::vec2(
                    (available.x - controls_width - 16.0).max(240.0),
                    (available.y - 26.0).max(240.0),
                );
                let mut painting_started = false;
                let mut painting_finished = false;
                let mut paint_position: Option<RetouchPoint> = None;

                ui.horizontal(|ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(242, 242, 242))
                        .corner_radius(6.0)
                        .inner_margin(6.0)
                        .show(ui, |ui| {
                            ui.set_min_size(image_area);
                            let texture = if self.retouch.show_result {
                                self.retouch.result_texture.clone()
                            } else {
                                self.retouch.texture.clone()
                            };
                            let Some(texture) = texture else {
                                ui.centered_and_justified(|ui| {
                                    if self.retouch.loading {
                                        ui.spinner();
                                    } else if let Some(error) = &self.retouch.load_error {
                                        ui.label(
                                            RichText::new(error)
                                                .color(Color32::from_rgb(170, 40, 40)),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new("No image loaded")
                                                .color(Color32::from_rgb(82, 82, 82)),
                                        );
                                    }
                                });
                                return;
                            };
                            let image_size = texture.size_vec2();
                            let scale = (image_area.x / image_size.x)
                                .min(image_area.y / image_size.y)
                                .min(1.0)
                                .max(0.01);
                            let display_size = image_size * scale;
                            let (rect, response) =
                                ui.allocate_exact_size(display_size, egui::Sense::drag());
                            if ui.is_rect_visible(rect) {
                                ui.painter().image(
                                    texture.id(),
                                    rect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                                let original = self.retouch.original_size;
                                if original.0 > 0 && original.1 > 0 {
                                    let sx = rect.width() / original.0 as f32;
                                    let sy = rect.height() / original.1 as f32;
                                    let painter = ui.painter();
                                    let draw = |stroke: &RetouchStroke| {
                                        let radius =
                                            (stroke.brush_size / 2.0) as f32 * sx.max(0.01);
                                        for point in &stroke.points {
                                            let center = egui::pos2(
                                                rect.left() + point.x as f32 * sx,
                                                rect.top() + point.y as f32 * sy,
                                            );
                                            painter.circle_filled(
                                                center,
                                                radius.max(1.0),
                                                Color32::from_rgba_unmultiplied(235, 80, 80, 110),
                                            );
                                        }
                                    };
                                    if !self.retouch.show_result {
                                        for stroke in &self.retouch.strokes {
                                            draw(stroke);
                                        }
                                        if let Some(stroke) = &self.retouch.current_stroke {
                                            draw(stroke);
                                        }
                                    }
                                    if response.dragged() || response.clicked() {
                                        if let Some(pointer) = response.interact_pointer_pos() {
                                            let x = ((pointer.x - rect.left()) / rect.width())
                                                .clamp(0.0, 1.0)
                                                * original.0 as f32;
                                            let y = ((pointer.y - rect.top()) / rect.height())
                                                .clamp(0.0, 1.0)
                                                * original.1 as f32;
                                            paint_position = Some(RetouchPoint {
                                                x: x as f64,
                                                y: y as f64,
                                            });
                                            painting_started = true;
                                        }
                                    }
                                    if response.drag_stopped() || response.clicked() {
                                        painting_finished = true;
                                    }
                                }
                            }
                        });

                    egui::Frame::new()
                        .fill(Color32::from_rgb(248, 248, 248))
                        .corner_radius(6.0)
                        .inner_margin(12.0)
                        .show(ui, |ui| {
                            ui.set_width(controls_width);
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("MASK TOOLS")
                                            .strong()
                                            .color(Color32::from_rgb(82, 82, 82)),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "Paint over the text or watermark you want to remove.",
                                        )
                                        .size(11.0)
                                        .color(Color32::from_rgb(65, 65, 65)),
                                    );
                                    ui.label(
                                        RichText::new("Brush size")
                                            .size(11.0)
                                            .color(Color32::from_rgb(82, 82, 82)),
                                    );
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.retouch.brush_size,
                                            1.0..=180.0,
                                        )
                                        .show_value(true),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{:.0} px",
                                            self.retouch.brush_size
                                        ))
                                        .size(11.0)
                                        .color(Color32::from_rgb(65, 65, 65)),
                                    );
                                    if ui.button("Undo last stroke").clicked() {
                                        self.retouch.undo_stroke();
                                    }
                                    if ui.button("Clear mask").clicked() {
                                        self.retouch.clear_mask();
                                    }

                                    ui.add_space(6.0);
                                    egui::Frame::new()
                                        .fill(Color32::from_rgb(255, 255, 255))
                                        .corner_radius(5.0)
                                        .inner_margin(10.0)
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new("INPAINTING")
                                                    .strong()
                                                    .size(10.0)
                                                    .color(Color32::from_rgb(82, 82, 82)),
                                            );
                                            ui.label(
                                                RichText::new("Method")
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(82, 82, 82)),
                                            );
                                            egui::ComboBox::from_id_salt("retouch_method")
                                                .selected_text(self.retouch.method.label())
                                                .show_ui(ui, |ui| {
                                                    for method in [
                                                        RetouchMethod::Telea,
                                                        RetouchMethod::NavierStokes,
                                                    ] {
                                                        if ui
                                                            .selectable_label(
                                                                self.retouch.method == method,
                                                                method.label(),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.retouch.method = method;
                                                            self.retouch
                                                                .invalidate_result();
                                                        }
                                                    }
                                                });
                                            ui.label(
                                                RichText::new("Inpainting radius")
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(82, 82, 82)),
                                            );
                                            if ui
                                                .add(
                                                    egui::Slider::new(
                                                        &mut self.retouch.inpaint_radius,
                                                        1.0..=15.0,
                                                    )
                                                    .show_value(true),
                                                )
                                                .changed()
                                            {
                                                self.retouch.invalidate_result();
                                            }
                                            ui.label(
                                                RichText::new(format!(
                                                    "{:.0} px",
                                                    self.retouch.inpaint_radius
                                                ))
                                                .size(11.0)
                                                .color(Color32::from_rgb(65, 65, 65)),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !self.retouch.saving,
                                                    egui::Button::new(
                                                        "Remove selected area",
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                self.retouch.process();
                                            }
                                            if ui
                                                .add_enabled(
                                                    self.retouch.result_texture.is_some(),
                                                    egui::Button::new("Show original"),
                                                )
                                                .clicked()
                                            {
                                                self.retouch.show_result = false;
                                            }
                                            if ui
                                                .add_enabled(
                                                    self.retouch.result_texture.is_some(),
                                                    egui::Button::new("Show result"),
                                                )
                                                .clicked()
                                            {
                                                self.retouch.show_result = true;
                                            }
                                            if ui
                                                .add_enabled(
                                                    self.retouch.result_path.is_some(),
                                                    egui::Button::new("Save result copy"),
                                                )
                                                .clicked()
                                            {
                                                self.retouch.save_copy();
                                            }
                                            ui.label(
                                                RichText::new(&self.retouch.status)
                                                    .size(10.0)
                                                    .color(Color32::from_rgb(65, 65, 65)),
                                            );
                                            if let Some(output) = &self.retouch.last_output {
                                                if ui.button("Open result folder").clicked() {
                                                    util::open_in_file_manager(output);
                                                }
                                            }
                                        });

                                    ui.label(
                                        RichText::new(if self.retouch.strokes.is_empty() {
                                            "Mask: empty".to_string()
                                        } else {
                                            format!(
                                                "Mask: {} stroke(s)",
                                                self.retouch.strokes.len()
                                            )
                                        })
                                        .size(11.0)
                                        .color(Color32::from_rgb(65, 65, 65)),
                                    );
                                });
                        });
                });

                if let Some(point) = paint_position {
                    self.retouch.add_point(point);
                }
                let _ = painting_started;
                if painting_finished {
                    self.retouch.finish_stroke();
                }

                ui.separator();
                ui.label(
                    RichText::new(
                        "Left mouse button: paint mask · Undo removes the last stroke · Original image is never overwritten",
                    )
                    .size(10.0)
                    .color(Color32::from_rgb(82, 82, 82)),
                );
            });
        self.retouch.open = open;
        if !open {
            self.retouch.current_stroke = None;
        }
    }
}
