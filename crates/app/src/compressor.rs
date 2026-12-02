use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use picturemobver_infrastructure::imaging::compressor::{
    CompressionOptions, CompressionResult, CompressionStatus, ImageCompressor,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

enum WorkerEvent {
    Item(usize, CompressionResult),
    Finished(bool),
}

#[derive(Clone)]
struct CompressionRow {
    path: PathBuf,
    original_size: u64,
    compressed_size: u64,
    saved_bytes: u64,
    status: String,
    ready: bool,
}

pub struct CompressorState {
    source: Option<PathBuf>,
    output: Option<PathBuf>,
    output_custom: bool,
    threshold_mib: f32,
    jpeg_quality: u8,
    rows: Vec<CompressionRow>,
    summary: String,
    progress: f32,
    completed: usize,
    total: usize,
    total_saved: u64,
    pub running: bool,
    paused: bool,
    cancel: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    rx: Option<Receiver<WorkerEvent>>,
}

impl Default for CompressorState {
    fn default() -> Self {
        Self {
            source: None,
            output: None,
            output_custom: false,
            threshold_mib: 10.0,
            jpeg_quality: 85,
            rows: Vec::new(),
            summary: "Choose a source folder and scan it.".into(),
            progress: 0.0,
            completed: 0,
            total: 0,
            total_saved: 0,
            running: false,
            paused: false,
            cancel: Arc::new(AtomicBool::new(false)),
            pause_flag: Arc::new(AtomicBool::new(false)),
            rx: None,
        }
    }
}

impl CompressorState {
    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.drain_events(ctx);
        ui.heading("Image compressor");
        ui.label("Creates smaller copies. Original images are never modified.");
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            if ui.add_enabled(!self.running, egui::Button::new("Choose source")).clicked() {
                if let Some(path) = rfd::FileDialog::new().pick_folder() {
                    self.source = Some(path);
                    if !self.output_custom {
                        self.output = self.source.as_ref().map(|source| default_output_directory(source.as_path()));
                    }
                    self.scan();
                }
            }
            if ui.add_enabled(!self.running, egui::Button::new("Choose output")).clicked() {
                if let Some(path) = rfd::FileDialog::new().pick_folder() {
                    self.output = Some(path);
                    self.output_custom = true;
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Source:");
            ui.label(self.source.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "Not selected".into()));
        });
        ui.horizontal(|ui| {
            ui.label("Output:");
            ui.label(self.output.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "Automatic sibling folder".into()));
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Minimum file size (MiB)");
            ui.add_enabled(!self.running, egui::DragValue::new(&mut self.threshold_mib).range(0.1..=1024.0).speed(0.5));
            ui.label("JPEG quality");
            ui.add_enabled(!self.running, egui::Slider::new(&mut self.jpeg_quality, 40..=100).suffix("%"));
            ui.label("PNG/WebP use lossless encoding.");
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.running && self.source.is_some(), egui::Button::new("Scan")).clicked() {
                self.scan();
            }
            if ui.add_enabled(!self.running && self.rows.iter().any(|row| row.ready), egui::Button::new("Start")).clicked() {
                self.start();
            }
            if ui.add_enabled(self.running, egui::Button::new(if self.paused { "Resume" } else { "Pause" })).clicked() {
                self.paused = !self.paused;
                self.pause_flag.store(self.paused, Ordering::SeqCst);
            }
            if ui.add_enabled(self.running, egui::Button::new("Cancel")).clicked() {
                self.cancel.store(true, Ordering::SeqCst);
                self.pause_flag.store(false, Ordering::SeqCst);
                self.paused = false;
            }
        });

        ui.label(&self.summary);
        ui.horizontal(|ui| {
            ui.label(format!("Progress: {} / {}", self.completed, self.total));
            ui.label(format!("Saved: {}", format_bytes(self.total_saved)));
        });
        ui.add(egui::ProgressBar::new(self.progress).show_percentage());

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("compressor_rows").striped(true).num_columns(5).show(ui, |ui| {
                ui.strong("File");
                ui.strong("Original");
                ui.strong("Compressed");
                ui.strong("Saved");
                ui.strong("Status");
                ui.end_row();
                for row in &self.rows {
                    ui.label(row.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default());
                    ui.label(format_bytes(row.original_size));
                    ui.label(if row.compressed_size > 0 { format_bytes(row.compressed_size) } else { "—".into() });
                    ui.label(if row.saved_bytes > 0 { format_bytes(row.saved_bytes) } else { "—".into() });
                    ui.label(&row.status);
                    ui.end_row();
                }
            });
        });
        if self.running {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn scan(&mut self) {
        if self.running { return; }
        let Some(source) = self.source.clone() else {
            self.summary = "Select a source folder first.".into();
            return;
        };
        if !source.is_dir() {
            self.summary = "The source folder does not exist.".into();
            return;
        }
        let output = self.output.clone().unwrap_or_else(|| default_output_directory(&source));
        if source == output || source.starts_with(&output) {
            self.summary = "Output folder cannot be the source folder or one of its parents.".into();
            return;
        }
        self.output = Some(output.clone());
        let threshold = (self.threshold_mib.max(0.1) as f64 * 1024.0 * 1024.0) as u64;
        let mut paths = Vec::new();
        collect_images(&source, &output, &mut paths);
        paths.sort_by(|a, b| a.to_string_lossy().to_lowercase().cmp(&b.to_string_lossy().to_lowercase()));

        self.rows.clear();
        let mut eligible = 0usize;
        for path in paths {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let extension = path.extension().and_then(|v| v.to_str()).unwrap_or("").to_ascii_lowercase();
            let supported = ImageCompressor::is_supported(&path);
            let ready = supported && size > threshold;
            if ready { eligible += 1; }
            let status = if ready {
                "Ready".to_string()
            } else if size <= threshold {
                "Below threshold".to_string()
            } else if extension == "gif" {
                "Animated · skipped".to_string()
            } else {
                "Unsupported".to_string()
            };
            self.rows.push(CompressionRow {
                path,
                original_size: size,
                compressed_size: 0,
                saved_bytes: 0,
                status,
                ready,
            });
        }
        self.completed = 0;
        self.total = 0;
        self.total_saved = 0;
        self.progress = 0.0;
        self.summary = format!("{} images found · {} ready · originals will be kept", self.rows.len(), eligible);
    }

    fn start(&mut self) {
        if self.running { return; }
        let (Some(source), Some(output)) = (self.source.clone(), self.output.clone()) else { return; };
        let candidates: Vec<(usize, PathBuf)> = self.rows.iter().enumerate()
            .filter(|(_, row)| row.ready)
            .map(|(index, row)| (index, row.path.clone()))
            .collect();
        if candidates.is_empty() { return; }

        let options = CompressionOptions {
            minimum_size_bytes: (self.threshold_mib.max(0.1) as f64 * 1024.0 * 1024.0) as u64,
            jpeg_quality: self.jpeg_quality,
        };
        self.cancel = Arc::new(AtomicBool::new(false));
        self.pause_flag = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let paused = self.pause_flag.clone();
        let (tx, rx): (Sender<WorkerEvent>, Receiver<WorkerEvent>) = unbounded();
        self.rx = Some(rx);
        self.running = true;
        self.paused = false;
        self.completed = 0;
        self.total = candidates.len();
        self.total_saved = 0;
        self.progress = 0.0;
        self.summary = "Compression started.".into();

        std::thread::spawn(move || {
            for (index, path) in candidates {
                while paused.load(Ordering::SeqCst) && !cancel.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                if cancel.load(Ordering::SeqCst) { break; }
                let relative = path.strip_prefix(&source).unwrap_or(&path);
                let destination = relative.parent().filter(|p| !p.as_os_str().is_empty())
                    .map(|parent| output.join(parent))
                    .unwrap_or_else(|| output.clone());
                let result = ImageCompressor::compress(&path, &destination, &options);
                if tx.send(WorkerEvent::Item(index, result)).is_err() { return; }
            }
            let _ = tx.send(WorkerEvent::Finished(cancel.load(Ordering::SeqCst)));
        });
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.rx else { return; };
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() { events.push(event); }
        for event in events {
            match event {
                WorkerEvent::Item(index, result) => {
                    if let Some(row) = self.rows.get_mut(index) {
                        row.ready = false;
                        row.compressed_size = result.compressed_size;
                        row.saved_bytes = result.saved_bytes();
                        row.status = status_text(&result);
                    }
                    self.completed += 1;
                    self.total_saved += result.saved_bytes();
                    self.progress = if self.total == 0 { 0.0 } else { self.completed as f32 / self.total as f32 };
                    self.summary = format!("Processed {} of {} files", self.completed, self.total);
                }
                WorkerEvent::Finished(cancelled) => {
                    self.running = false;
                    self.paused = false;
                    self.rx = None;
                    self.summary = if cancelled {
                        format!("Cancelled · {} of {} files processed", self.completed, self.total)
                    } else {
                        "Compression completed.".into()
                    };
                }
            }
        }
        if self.running { ctx.request_repaint(); }
    }
}

fn status_text(result: &CompressionResult) -> String {
    let label = match result.status {
        CompressionStatus::Compressed => return format!("Compressed · {:.1}% smaller", result.saved_percent()),
        CompressionStatus::BelowThreshold => "Below threshold",
        CompressionStatus::Unsupported => "Skipped",
        CompressionStatus::AnimatedSkipped => "Animated · skipped",
        CompressionStatus::ExistingCopy => "Already exists",
        CompressionStatus::NoSavings => "No savings",
        CompressionStatus::Failed => "Failed",
    };
    match &result.message {
        Some(message) => format!("{label} · {message}"),
        None => label.into(),
    }
}

fn default_output_directory(source: &Path) -> PathBuf {
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    source.parent().unwrap_or(source).join(format!("{name}_compressed"))
}

fn collect_images(source: &Path, output: &Path, paths: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(source) else { return; };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == output || path.starts_with(output) { continue; }
        if path.is_dir() {
            collect_images(&path, output, paths);
        } else {
            let extension = path.extension().and_then(|v| v.to_str()).unwrap_or("").to_ascii_lowercase();
            if matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "tif" | "tiff") {
                paths.push(path);
            }
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}


impl Drop for CompressorState {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.pause_flag.store(false, Ordering::SeqCst);
    }
}
