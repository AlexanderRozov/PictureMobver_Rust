use crate::util;
use crate::PictureMobverApp;
use crossbeam_channel::{unbounded, Receiver, Sender};
use egui::{Color32, RichText};
use picturemobver_core::gallery::{DownloadProgress, GallerySourceProviderRegistry};
use picturemobver_infrastructure::downloads::{
    GalleryDownloadOrder, GalleryDownloadQueue, GalleryDownloadQueueItem, GalleryDownloadStatus,
    QueueEvent,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone)]
pub struct QueueLaneState {
    pub number: usize,
    pub title: String,
    pub progress: f32,
    pub indeterminate: bool,
}

pub struct DownloadsState {
    pub queue: Arc<GalleryDownloadQueue>,
    pub items: Vec<GalleryDownloadQueueItem>,
    pub selected: HashSet<(String, i64)>,
    pub order: GalleryDownloadOrder,
    pub running: bool,
    pub cancel: Arc<AtomicBool>,
    pub rx: Option<Receiver<QueueEvent>>,
    pub status: String,
    pub current_label: String,
    pub current_speed: String,
    pub progress: f32,
    pub indeterminate: bool,
    pub lanes: Vec<QueueLaneState>,
}

impl DownloadsState {
    pub fn new(queue: Arc<GalleryDownloadQueue>) -> Self {
        let _ = queue.load();
        let items = queue.items();
        let order = queue.queue_order();
        Self {
            queue,
            items,
            selected: HashSet::new(),
            order,
            running: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            status: "Queue is saved automatically and restored when the application starts.".into(),
            current_label: "Waiting for downloads".into(),
            current_speed: "0 B/s".into(),
            progress: 0.0,
            indeterminate: false,
            lanes: Vec::new(),
        }
    }

    pub fn refresh(&mut self) {
        self.items = self.queue.items();
        self.order = self.queue.queue_order();
    }

    pub fn set_concurrency_limit(&mut self, maximum: usize) {
        self.queue.set_concurrency_limit(maximum);
    }

    pub fn start(&mut self, registry: &GallerySourceProviderRegistry) {
        if self.running {
            return;
        }
        self.refresh();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (tx, rx) = unbounded();
        self.rx = Some(rx);
        self.running = true;
        let lane_count = self.queue.get_concurrency_status().0;
        self.lanes = (1..=lane_count).map(|number| QueueLaneState {
            number,
            title: format!("Lane {number} · idle"),
            progress: 0.0,
            indeterminate: false,
        }).collect();
        self.status = "Starting downloads…".into();

        let queue = self.queue.clone();
        let providers: Vec<_> = registry
            .providers()
            .iter()
            .filter(|provider| {
                queue.items().iter().any(|item| {
                    item.status == GalleryDownloadStatus::Pending
                        && item.source_id.eq_ignore_ascii_case(provider.source_id())
                })
            })
            .cloned()
            .collect();
        if providers.is_empty() {
            self.running = false;
            self.status = "There are no pending downloads.".into();
            return;
        }
        std::thread::spawn(move || {
            let mut handles = Vec::new();
            for provider in providers {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                let queue = queue.clone();
                let tx: Sender<QueueEvent> = tx.clone();
                let cancel = cancel.clone();
                handles.push(std::thread::spawn(move || {
                    let _ = queue.process_pending(provider, Some(tx), cancel);
                }));
            }
            for handle in handles {
                let _ = handle.join();
            }
            let _ = tx.send(QueueEvent::Finished);
        });
    }

    pub fn pause(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.running = false;
        self.status = "Downloads paused.".into();
        self.refresh();
    }

    pub fn drain_events(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        let mut finished = false;
        for event in events {
            match event {
                    QueueEvent::Lane { lane, title, progress, indeterminate } => {
                        if let Some(state) = self.lanes.iter_mut().find(|state| state.number == lane) {
                            state.title = title;
                            state.progress = progress;
                            state.indeterminate = indeterminate;
                        }
                    }
                    QueueEvent::Progress(progress) => {
                        self.apply_progress(progress);
                    }
                    QueueEvent::ItemUpdated(item) => {
                        let key = (item.source_id.clone(), item.post_id);
                        if let Some(existing) = self
                            .items
                            .iter_mut()
                            .find(|value| (value.source_id.clone(), value.post_id) == key)
                        {
                            *existing = item.clone();
                        } else {
                            self.items.push(item.clone());
                        }
                        if item.status == GalleryDownloadStatus::Downloading {
                            self.current_label = format!(
                                "{} #{} · {}",
                                item.source_id,
                                item.post_id,
                                item.post
                                    .file_name_hint()
                            );
                            self.indeterminate = true;
                        }
                    }
                    QueueEvent::Finished => finished = true,
                }
        }
        if finished {
            self.refresh();
            if self.queue.pending_count() == 0 {
                self.running = false;
                self.rx = None;
                for lane in &mut self.lanes {
                lane.title = format!("Lane {} · idle", lane.number);
                lane.progress = 0.0;
                lane.indeterminate = false;
            }
            self.current_label = "All downloads finished".into();
                self.current_speed = "0 B/s".into();
                self.progress = 1.0;
                self.indeterminate = false;
                self.status = "Download queue finished.".into();
            }
        }
    }

    fn apply_progress(&mut self, progress: DownloadProgress) {
        if let (Some(source), Some(post)) = (progress.source_id, progress.post_id) {
            self.current_label = format!("{source} #{post}");
        }
        self.current_speed = util::format_rate(progress.bytes_per_second);
        if let Some(total) = progress.total_bytes.filter(|value| *value > 0) {
            self.progress = (progress.bytes_received as f32 / total as f32).clamp(0.0, 1.0);
            self.indeterminate = false;
        } else {
            self.indeterminate = !progress.is_completed;
        }
        if progress.is_completed {
            self.progress = 1.0;
            self.indeterminate = false;
        }
    }

    pub fn remove_selected(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        let keys: Vec<(String, i64)> = self.selected.iter().cloned().collect();
        match self.queue.remove(&keys) {
            Ok(count) => self.status = format!("Removed {count} queue item(s)."),
            Err(error) => self.status = format!("Could not remove items: {error}"),
        }
        self.selected.clear();
        self.refresh();
    }

    pub fn clear_completed(&mut self) {
        let keys: Vec<(String, i64)> = self
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.status,
                    GalleryDownloadStatus::Completed | GalleryDownloadStatus::Unavailable
                )
            })
            .map(|item| (item.source_id.clone(), item.post_id))
            .collect();
        match self.queue.remove(&keys) {
            Ok(count) => self.status = format!("Cleared {count} finished item(s)."),
            Err(error) => self.status = format!("Could not clear completed items: {error}"),
        }
        self.refresh();
    }

    pub fn clear_all(&mut self) {
        match self.queue.clear() {
            Ok(count) => self.status = format!("Cleared {count} queue item(s)."),
            Err(error) => self.status = format!("Could not clear the queue: {error}"),
        }
        self.selected.clear();
        self.refresh();
    }

    pub fn retry_failed(&mut self) {
        match self.queue.retry_failed() {
            Ok(count) => self.status = format!("Queued {count} failed item(s) for retry."),
            Err(error) => self.status = format!("Could not retry failed items: {error}"),
        }
        self.refresh();
    }

    pub fn set_order(&mut self, order: GalleryDownloadOrder) {
        if let Err(error) = self.queue.set_order(order) {
            self.status = format!("Could not save queue order: {error}");
            return;
        }
        self.order = order;
        self.refresh();
    }
}

impl PictureMobverApp {
    pub fn start_gallery_downloads(&mut self) {
        self.downloads.set_concurrency_limit(self.gallery.download_lanes);
        self.downloads.start(&self.gallery.providers);
    }

    pub fn downloads_ui(&mut self, _ctx: &egui::Context, ui: &mut egui::Ui) {
        self.downloads.drain_events();
        if self.downloads.rx.is_some() && self.downloads.running {
            self.downloads.refresh();
        }

        ui.heading("DOWNLOAD MANAGER");
        ui.label(
            RichText::new("Persistent queue · per-file progress · live throughput")
                .color(Color32::from_rgb(82, 82, 82))
                .size(11.0),
        );
        ui.add_space(10.0);

        let pending = self
            .downloads
            .items
            .iter()
            .filter(|item| item.status == GalleryDownloadStatus::Pending)
            .count();
        let downloading = self
            .downloads
            .items
            .iter()
            .filter(|item| item.status == GalleryDownloadStatus::Downloading)
            .count();
        let completed = self
            .downloads
            .items
            .iter()
            .filter(|item| item.status == GalleryDownloadStatus::Completed)
            .count();
        let failed = self
            .downloads
            .items
            .iter()
            .filter(|item| item.status == GalleryDownloadStatus::Failed)
            .count();
        let unavailable = self
            .downloads
            .items
            .iter()
            .filter(|item| item.status == GalleryDownloadStatus::Unavailable)
            .count();

        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "{pending} pending · {downloading} downloading · {completed} completed · {failed} failed · {unavailable} unavailable"
            ));
            ui.add_space(12.0);
            if ui
                .add_enabled(self.downloads.running, egui::Button::new("Pause"))
                .clicked()
            {
                self.downloads.pause();
            }
            if ui
                .add_enabled(!self.downloads.running, egui::Button::new("Start downloads"))
                .clicked()
            {
                self.start_gallery_downloads();
            }
            if ui.button("Retry failed").clicked() {
                self.downloads.retry_failed();
            }
            if ui.button("Remove selected").clicked() {
                self.downloads.remove_selected();
            }
            if ui.button("Clear completed").clicked() {
                self.downloads.clear_completed();
            }
            if ui.button("Clear queue").clicked() {
                self.downloads.clear_all();
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label("Queue order");
            let current = self.downloads.order;
            egui::ComboBox::from_id_salt("queue_order")
                .selected_text(current.label())
                .show_ui(ui, |ui| {
                    for order in GalleryDownloadOrder::ALL {
                        if ui
                            .selectable_label(current == order, order.label())
                            .clicked()
                        {
                            self.downloads.set_order(order);
                        }
                    }
                });
        });
        ui.add_space(8.0);

        egui::Frame::new()
            .fill(Color32::from_rgb(255, 255, 255))
            .corner_radius(6.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&self.downloads.current_label).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(&self.downloads.current_speed)
                                .color(Color32::from_rgb(65, 65, 65)),
                        );
                    });
                });
                let bar = egui::ProgressBar::new(self.downloads.progress)
                    .desired_height(10.0)
                    .show_percentage();
                if self.downloads.indeterminate {
                    ui.add(egui::ProgressBar::new(0.0).desired_height(10.0).animate(true));
                } else {
                    ui.add(bar);
                }
                ui.label(
                    RichText::new(&self.downloads.status)
                        .size(10.0)
                        .color(Color32::from_rgb(82, 82, 82)),
                );
            });
        for lane in &self.downloads.lanes {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&lane.title).size(10.0));
                let bar = egui::ProgressBar::new(lane.progress).desired_height(7.0);
                if lane.indeterminate {
                    ui.add(egui::ProgressBar::new(0.0).desired_height(7.0).animate(true));
                } else {
                    ui.add(bar);
                }
            });
        }
        ui.add_space(8.0);

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let items = self.downloads.items.clone();
                for item in items {
                    let key = (item.source_id.clone(), item.post_id);
                    let selected = self.downloads.selected.contains(&key);
                    let color = match item.status {
                        GalleryDownloadStatus::Completed => Color32::from_rgb(30, 125, 55),
                        GalleryDownloadStatus::Failed => Color32::from_rgb(180, 30, 40),
                        GalleryDownloadStatus::Unavailable => Color32::from_rgb(145, 90, 0),
                        GalleryDownloadStatus::Downloading => Color32::from_rgb(30, 90, 180),
                        GalleryDownloadStatus::Pending => Color32::from_rgb(20, 20, 20),
                    };
                    let response = ui.add(
                        egui::Button::new(
                            RichText::new(item.display_label()).color(color).size(11.0),
                        )
                        .selected(selected)
                        .min_size(egui::vec2(ui.available_width(), 24.0)),
                    );
                    if response.clicked() {
                        if selected {
                            self.downloads.selected.remove(&key);
                        } else {
                            self.downloads.selected.insert(key);
                        }
                    }
                    if let Some(path) = &item.downloaded_path {
                        response.on_hover_text(path.display().to_string());
                    }
                }
            });

        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "{} total · queue is saved automatically",
                self.downloads.items.len()
            ))
            .size(10.0)
            .color(Color32::from_rgb(95, 95, 95)),
        );
    }
}

trait PostFileNameHint {
    fn file_name_hint(&self) -> String;
}

impl PostFileNameHint for picturemobver_core::models::GalleryPost {
    fn file_name_hint(&self) -> String {
        format!(
            "{}_{}{}",
            self.source_id, self.id, self.file_extension
        )
    }
}
