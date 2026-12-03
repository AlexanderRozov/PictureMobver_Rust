use crossbeam_channel::{bounded, Receiver, Sender};
use picturemobver_application::SequentialPostDownloader;
use picturemobver_core::gallery::{DownloadProgress, GallerySourceProvider};
use picturemobver_core::models::{
    GalleryFileNaming, GalleryPost, GalleryPostTagFilter, GallerySearchRequest,
};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const MAX_LANES: usize = 4;
const CHANNEL_CAPACITY: usize = 500;
const SAFETY_MAX_PAGES: u32 = 2_500;

#[derive(Debug, Clone)]
pub struct LaneState {
    pub number: usize,
    pub title: String,
    pub progress: f32,
    pub indeterminate: bool,
}

impl LaneState {
    pub fn new(number: usize) -> Self {
        Self {
            number,
            title: format!("{number} · idle"),
            progress: 0.0,
            indeterminate: false,
        }
    }

    pub fn accent(&self) -> egui::Color32 {
        const COLORS: [egui::Color32; 4] = [
            egui::Color32::from_rgb(76, 154, 255),
            egui::Color32::from_rgb(245, 166, 35),
            egui::Color32::from_rgb(178, 122, 255),
            egui::Color32::from_rgb(46, 196, 182),
        ];
        COLORS[(self.number.max(1) - 1) % COLORS.len()]
    }
}

#[derive(Debug, Clone)]
pub enum DownloadAllEvent {
    Lane {
        lane: usize,
        title: String,
        progress: f32,
        indeterminate: bool,
    },
    Progress {
        total: usize,
        downloaded: usize,
        skipped: usize,
        reduced: usize,
        failed: usize,
        current: String,
    },
    Status(String),
    Done {
        cancelled: bool,
        total: usize,
        downloaded: usize,
        skipped: usize,
        reduced: usize,
        failed: usize,
    },
    Error(String),
}

pub struct DownloadAllState {
    pub running: bool,
    pub cancel: Arc<AtomicBool>,
    pub rx: Option<Receiver<DownloadAllEvent>>,
    pub status: String,
    pub progress: f32,
    pub total: usize,
    pub downloaded: usize,
    pub skipped: usize,
    pub reduced: usize,
    pub failed: usize,
    pub lanes: Vec<LaneState>,
    pub failures: Vec<String>,
}

impl Default for DownloadAllState {
    fn default() -> Self {
        Self {
            running: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            status: "Download all is idle".into(),
            progress: 0.0,
            total: 0,
            downloaded: 0,
            skipped: 0,
            reduced: 0,
            failed: 0,
            lanes: Vec::new(),
            failures: Vec::new(),
        }
    }
}

impl DownloadAllState {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        providers: Vec<Arc<dyn GallerySourceProvider>>,
        query: String,
        excluded_tags: Vec<String>,
        page_size: u32,
        start_page: u32,
        page_limit: u32,
        image_limit: u32,
        lanes: usize,
        destination: PathBuf,
        existing: HashSet<String>,
        download_extensions: Vec<String>,
        ignored_extensions: Vec<String>,
    ) {
        if self.running {
            return;
        }
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (tx, rx) = bounded::<DownloadAllEvent>(512);
        self.rx = Some(rx);
        self.running = true;
        self.progress = 0.0;
        self.total = 0;
        self.downloaded = 0;
        self.skipped = 0;
        self.reduced = 0;
        self.failed = 0;
        self.failures.clear();
        let lane_count = lanes.clamp(1, MAX_LANES);
        self.lanes = (1..=lane_count).map(LaneState::new).collect();
        self.status = "Starting downloads while discovery continues…".into();

        let log_path = picturemobver_infrastructure::ensure_app_data_directory()
            .join("download-all-failed.log");
        std::thread::spawn(move || {
            run(
                providers,
                query,
                excluded_tags,
                page_size,
                start_page,
                page_limit,
                image_limit,
                lane_count,
                destination,
                existing,
                download_extensions,
                ignored_extensions,
                tx,
                cancel,
                log_path,
            );
        });
    }

    pub fn pause(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.running = false;
        self.status = "Download all paused. Resume will rediscover from the beginning and skip completed files.".into();
    }

    /// Drains queued events. Returns `Some(cancelled)` when a run just finished,
    /// so the caller can decide whether the session is resumable.
    pub fn drain(&mut self) -> Option<bool> {
        let mut done = None;
        if let Some(rx) = &self.rx {
            while let Ok(event) = rx.try_recv() {
                match event {
                    DownloadAllEvent::Lane {
                        lane,
                        title,
                        progress,
                        indeterminate,
                    } => {
                        if let Some(state) =
                            self.lanes.iter_mut().find(|state| state.number == lane)
                        {
                            state.title = title;
                            state.progress = progress;
                            state.indeterminate = indeterminate;
                        }
                    }
                    DownloadAllEvent::Progress {
                        total,
                        downloaded,
                        skipped,
                        reduced,
                        failed,
                        current,
                    } => {
                        self.total = total;
                        self.downloaded = downloaded;
                        self.skipped = skipped;
                        self.reduced = reduced;
                        self.failed = failed;
                        let completed = downloaded + skipped + reduced + failed;
                        self.progress = if total == 0 {
                            0.0
                        } else {
                            (completed as f32 / total as f32).clamp(0.0, 1.0)
                        };
                        self.status = format!(
                            "Discovered {total} · {completed} completed · {downloaded} new{} · {failed} failed{}",
                            if skipped > 0 {
                                format!(" · {skipped} already on disk")
                            } else {
                                String::new()
                            },
                            if current.is_empty() {
                                String::new()
                            } else {
                                format!(" · {current}")
                            }
                        );
                    }
                    DownloadAllEvent::Status(status) => self.status = status,
                    DownloadAllEvent::Error(error) => {
                        self.status = error.clone();
                        self.failures.push(error);
                    }
                    DownloadAllEvent::Done {
                        cancelled,
                        total,
                        downloaded,
                        skipped,
                        reduced,
                        failed,
                    } => {
                        done = Some((cancelled, total, downloaded, skipped, reduced, failed));
                    }
                }
            }
        }
        if let Some((cancelled, total, downloaded, skipped, reduced, failed)) = done {
            self.running = false;
            self.rx = None;
            self.total = total;
            self.downloaded = downloaded;
            self.skipped = skipped;
            self.reduced = reduced;
            self.failed = failed;
            self.progress = if cancelled { self.progress } else { 1.0 };
            for lane in &mut self.lanes {
                lane.title = format!("{} · idle", lane.number);
                lane.indeterminate = false;
            }
            self.status = if cancelled {
                format!("Stopped · {downloaded} downloaded · saved files are kept")
            } else {
                format!(
                    "Finished · {downloaded} downloaded{} · {failed} failed",
                    if skipped > 0 {
                        format!(" · {skipped} already on disk")
                    } else {
                        String::new()
                    }
                )
            };
            return Some(cancelled);
        }
        None
    }
}

struct WorkItem {
    post: GalleryPost,
    page: u32,
}

#[derive(Default)]
struct Counters {
    total: usize,
    downloaded: usize,
    skipped: usize,
    reduced: usize,
    failed: usize,
}

impl Counters {
    fn discovered(&self) -> usize {
        self.total + self.skipped
    }
}

struct SourceGate {
    active: Mutex<usize>,
    changed: Condvar,
    limit: usize,
}

impl SourceGate {
    fn new(limit: usize) -> Self {
        Self {
            active: Mutex::new(0),
            changed: Condvar::new(),
            limit: limit.max(1),
        }
    }

    fn acquire(&self, cancel: &AtomicBool) -> bool {
        let mut active = self.active.lock().unwrap();
        while *active >= self.limit {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            let (guard, timeout) = self
                .changed
                .wait_timeout(active, Duration::from_millis(100))
                .unwrap();
            active = guard;
            if timeout.timed_out() && cancel.load(Ordering::SeqCst) {
                return false;
            }
        }
        *active += 1;
        true
    }

    fn release(&self) {
        let mut active = self.active.lock().unwrap();
        *active = active.saturating_sub(1);
        self.changed.notify_all();
    }
}

fn normalize_extension(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() { String::new() }
    else if value.starts_with('.') { value }
    else { format!(".{value}") }
}

fn lane_limit(source_id: &str) -> usize {
    match source_id.to_ascii_lowercase().as_str() {
        "danbooru" => 4,
        "gelbooru" => 3,
        "yandere" => 3,
        "rule34" => 2,
        "e621" => 2,
        "e-hentai" => 1,
        _ => 2,
    }
}

fn is_throttling(error: &str) -> bool {
    error.contains("429")
        || error.contains("503")
        || error.to_ascii_lowercase().contains("too many requests")
}

fn send_progress(
    tx: &Sender<DownloadAllEvent>,
    counters: &Arc<Mutex<Counters>>,
    current: &str,
) {
    let counters = counters.lock().unwrap();
    let _ = tx.send(DownloadAllEvent::Progress {
        total: counters.discovered(),
        downloaded: counters.downloaded,
        skipped: counters.skipped,
        reduced: counters.reduced,
        failed: counters.failed,
        current: current.to_string(),
    });
}

#[allow(clippy::too_many_arguments)]
fn run(
    providers: Vec<Arc<dyn GallerySourceProvider>>,
    query: String,
    excluded_tags: Vec<String>,
    page_size: u32,
    start_page: u32,
    page_limit: u32,
    image_limit: u32,
    lane_count: usize,
    destination: PathBuf,
    existing: HashSet<String>,
    download_extensions: Vec<String>,
    ignored_extensions: Vec<String>,
    tx: Sender<DownloadAllEvent>,
    cancel: Arc<AtomicBool>,
    log_path: PathBuf,
) {
    if providers.is_empty() {
        let _ = tx.send(DownloadAllEvent::Error(
            "Select at least one gallery source.".into(),
        ));
        let _ = tx.send(DownloadAllEvent::Done {
            cancelled: false,
            total: 0,
            downloaded: 0,
            skipped: 0,
            reduced: 0,
            failed: 0,
        });
        return;
    }

    let provider_map: Arc<HashMap<String, Arc<dyn GallerySourceProvider>>> = Arc::new(
        providers
            .iter()
            .map(|provider| (provider.source_id().to_ascii_lowercase(), provider.clone()))
            .collect(),
    );
    let gates: Arc<HashMap<String, Arc<SourceGate>>> = Arc::new(
        providers
            .iter()
            .map(|provider| {
                (
                    provider.source_id().to_ascii_lowercase(),
                    Arc::new(SourceGate::new(lane_limit(provider.source_id()))),
                )
            })
            .collect(),
    );

    let (work_tx, work_rx) = bounded::<WorkItem>(CHANNEL_CAPACITY);
    let counters = Arc::new(Mutex::new(Counters::default()));
    let mut worker_handles = Vec::new();
    for lane in 1..=lane_count {
        let rx = work_rx.clone();
        let gates = gates.clone();
        let providers = provider_map.clone();
        let tx = tx.clone();
        let counters = counters.clone();
        let cancel = cancel.clone();
        let destination = destination.clone();
        let log_path = log_path.clone();
        worker_handles.push(std::thread::spawn(move || {
            worker_loop(
                lane,
                rx,
                gates,
                providers,
                tx,
                counters,
                cancel,
                destination,
                log_path,
            );
        }));
    }

    let max_pages = if page_limit == 0 {
        SAFETY_MAX_PAGES
    } else {
        page_limit.min(100_000)
    };
    let mut scheduled: HashSet<String> = HashSet::new();
    let mut discovery_failed = false;

    'providers: for provider in &providers {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let mut page = start_page.max(1);
        let end_page = start_page.max(1).saturating_add(max_pages);
        while page < end_page {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            let discovered = counters.lock().unwrap().discovered();
            if image_limit > 0 && discovered >= image_limit as usize {
                break 'providers;
            }
            let request = GallerySearchRequest {
                tags: query.clone(),
                page,
                page_size,
            };
            let mut result = None;
            let mut last_error = String::new();
            for attempt in 1..=3 {
                match provider.search(&request) {
                    Ok(value) => {
                        result = Some(value);
                        break;
                    }
                    Err(error) => {
                        last_error = error;
                        if attempt < 3 {
                            std::thread::sleep(Duration::from_millis(750 * attempt as u64));
                        }
                    }
                }
            }
            let Some(result) = result else {
                discovery_failed = true;
                let _ = tx.send(DownloadAllEvent::Error(format!(
                    "{} page {page}: {last_error}",
                    provider.display_name()
                )));
                break;
            };

            if result.posts.is_empty() {
                break;
            }
            for post in result.posts {
                if cancel.load(Ordering::SeqCst) {
                    break 'providers;
                }
                let discovered = counters.lock().unwrap().discovered();
                if image_limit > 0 && discovered >= image_limit as usize {
                    break 'providers;
                }
                if GalleryPostTagFilter::is_excluded_by_tags(&post, &excluded_tags) {
                    continue;
                }
                let extension = normalize_extension(&post.file_extension);
                let ignored = ignored_extensions.iter().any(|value| normalize_extension(value) == extension);
                let allowed = download_extensions.iter().any(|value| normalize_extension(value) == extension);
                if extension.is_empty() || ignored || !allowed {
                    {
                        let mut counters = counters.lock().unwrap();
                        counters.skipped += 1;
                    }
                    send_progress(&tx, &counters, &format!("Ignored extension {}", if extension.is_empty() { "(unknown)" } else { extension.as_str() }));
                    continue;
                }
                let stem = format!("{}_{}", post.source_id, post.id);
                let already_local = existing.contains(&stem)
                    || existing.contains(&format!(
                        "{}{}",
                        stem,
                        GalleryFileNaming::SAMPLE_SUFFIX
                    ));
                if already_local {
                    {
                        let mut counters = counters.lock().unwrap();
                        counters.skipped += 1;
                    }
                    send_progress(&tx, &counters, "");
                    continue;
                }
                let target = format!(
                    "{}{}",
                    stem,
                    if post.is_sample {
                        GalleryFileNaming::SAMPLE_SUFFIX
                    } else {
                        ""
                    }
                );
                if !scheduled.insert(target) {
                    continue;
                }
                {
                    let mut counters = counters.lock().unwrap();
                    counters.total += 1;
                }
                send_progress(&tx, &counters, &post.display_title());
                if work_tx
                    .send(WorkItem {
                        post: post.clone(),
                        page,
                    })
                    .is_err()
                {
                    break 'providers;
                }
            }
            if !result.has_more {
                break;
            }
            page += 1;
        }
        if discovery_failed {
            break;
        }
    }

    drop(work_tx);
    for handle in worker_handles {
        let _ = handle.join();
    }

    let counters = counters.lock().unwrap();
    let cancelled = cancel.load(Ordering::SeqCst);
    if discovery_failed && !cancelled {
        let _ = tx.send(DownloadAllEvent::Status(
            "Discovery stopped after an error. Files downloaded so far are kept.".into(),
        ));
    }
    let _ = tx.send(DownloadAllEvent::Done {
        cancelled,
        total: counters.discovered(),
        downloaded: counters.downloaded,
        skipped: counters.skipped,
        reduced: counters.reduced,
        failed: counters.failed,
    });
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    lane: usize,
    rx: Receiver<WorkItem>,
    gates: Arc<HashMap<String, Arc<SourceGate>>>,
    providers: Arc<HashMap<String, Arc<dyn GallerySourceProvider>>>,
    tx: Sender<DownloadAllEvent>,
    counters: Arc<Mutex<Counters>>,
    cancel: Arc<AtomicBool>,
    destination: PathBuf,
    log_path: PathBuf,
) {
    let downloader =
        SequentialPostDownloader::new(5, Duration::from_secs(1), Duration::from_secs(15 * 60));
    while let Ok(item) = rx.recv() {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let source_key = item.post.source_id.to_ascii_lowercase();
        let Some(provider) = providers.get(&source_key).cloned() else {
            let mut counters = counters.lock().unwrap();
            counters.failed += 1;
            continue;
        };
        let Some(gate) = gates.get(&source_key).cloned() else {
            continue;
        };
        if !gate.acquire(&cancel) {
            break;
        }

        let label = format!(
            "{lane} · {} #{}",
            item.post.source_id, item.post.id
        );
        let _ = tx.send(DownloadAllEvent::Lane {
            lane,
            title: label.clone(),
            progress: 0.0,
            indeterminate: true,
        });
        let mut transfer_progress = |progress: DownloadProgress| {
            let fraction = progress
                .total_bytes
                .filter(|value| *value > 0)
                .map(|total| (progress.bytes_received as f32 / total as f32).clamp(0.0, 1.0))
                .unwrap_or(0.0);
            let _ = tx.send(DownloadAllEvent::Lane {
                lane,
                title: label.clone(),
                progress: fraction,
                indeterminate: fraction <= 0.0,
            });
        };
        let result = downloader.download(
            &provider,
            &item.post,
            &destination,
            None,
            Some(&mut transfer_progress),
        );
        gate.release();

        if result.succeeded {
            if result.is_reduced_quality() {
                let mut counters = counters.lock().unwrap();
                counters.reduced += 1;
            } else {
                let mut counters = counters.lock().unwrap();
                counters.downloaded += 1;
            }
        } else {
            let error = result.error.unwrap_or_else(|| "unknown error".into());
            {
                let mut counters = counters.lock().unwrap();
                counters.failed += 1;
            }
            let line = format!(
                "page {} · {} #{} · {}\n",
                item.page, item.post.source_id, item.post.id, error
            );
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = file.write_all(line.as_bytes());
            }
            if is_throttling(&error) {
                let _ = tx.send(DownloadAllEvent::Status(format!(
                    "Rate limited by {}; slowing down.",
                    item.post.source_id
                )));
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        let _ = tx.send(DownloadAllEvent::Lane {
            lane,
            title: format!("{lane} · idle"),
            progress: 0.0,
            indeterminate: false,
        });
        send_progress(&tx, &counters, "");
    }
    let _ = tx.send(DownloadAllEvent::Lane {
        lane,
        title: format!("{lane} · idle"),
        progress: 0.0,
        indeterminate: false,
    });
}
