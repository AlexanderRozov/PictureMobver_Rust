use crate::download_all::DownloadAllState;
use crate::loaders::{ImageLoader, LoadRequest, LoadSource, LoadedKind};
use crate::settings::AppSettings;
use crate::util::{self, LocalGalleryFile};
use crate::PictureMobverApp;
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use egui::{Color32, RichText};
use picturemobver_core::gallery::{
    GallerySourceProvider, GallerySourceProviderRegistry,
};
use picturemobver_core::models::{
    GalleryPost, GalleryPostTagFilter, GallerySearchPage, GallerySearchRequest,
};
use picturemobver_infrastructure::downloads::{
    GalleryDownloadOrder, GalleryDownloadQueue, GalleryDownloadStatus,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const GALLERY_SEARCH_SAFETY_PAGE_LIMIT: u32 = 2_500;
const GALLERY_SEARCH_PAGE_CONCURRENCY: u32 = 4;
/// Gelbooru truncates a single search window at roughly 42 HTML posts x 200 pages.
const GELBOORU_SEARCH_WINDOW_LIMIT: usize = 8_400;
const MAX_GELBOORU_CURSOR_WINDOWS: u32 = 100;
const GALLERY_THUMBNAIL_CACHE_LIMIT: usize = 600;
/// Decoded thumbnail pixels kept in memory (C# uses a 128 MiB bitmap cache).
const GALLERY_THUMBNAIL_CACHE_BYTES: usize = 128 * 1024 * 1024;
const GALLERY_LARGE_RESULT_THUMBNAIL_LIMIT: usize = 10_000;
const GALLERY_PREVIEW_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Default)]
pub struct SourceStat {
    pub pages: u32,
    pub posts: usize,
    pub total_count: Option<i64>,
    pub is_total_count_exact: bool,
    pub total_pages: Option<i32>,
    pub has_more: bool,
    pub finished: bool,
    pub error: Option<String>,
}

pub enum SearchEvent {
    Page {
        source: String,
        page: GallerySearchPage,
    },
    Error {
        source: String,
        message: String,
    },
    Finished {
        source: String,
    },
}

pub struct TagSuggestionEvent {
    pub negative: bool,
    pub generation: u64,
    pub tags: Vec<String>,
}

pub struct GalleryState {
    pub providers: GallerySourceProviderRegistry,
    pub queue: Arc<GalleryDownloadQueue>,
    pub selected_sources: HashSet<String>,
    pub destination: Option<PathBuf>,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub include_input: String,
    pub exclude_input: String,
    pub include_suggestions: Vec<String>,
    pub exclude_suggestions: Vec<String>,
    pub advanced_query: String,
    pub page: u32,
    pub page_size: u32,
    pub posts: Vec<GalleryPost>,
    pub post_keys: HashSet<(String, i64)>,
    pub selected: Option<usize>,
    pub selected_posts: HashSet<(String, i64)>,
    pub searching: bool,
    pub search_rx: Option<Receiver<SearchEvent>>,
    pub search_cancel: Arc<AtomicBool>,
    pub search_status: String,
    pub source_stats: BTreeMap<String, SourceStat>,
    pub pending_sources: usize,
    pub thumb_loader: ImageLoader,
    pub thumb_textures: HashMap<String, egui::TextureHandle>,
    pub thumb_order: VecDeque<String>,
    /// Approximate decoded pixel bytes held by `thumb_textures`, used to bound
    /// GPU/CPU memory the same way C# bounds its bitmap cache.
    pub thumb_bytes: usize,
    pub thumb_pending: HashSet<String>,
    pub thumb_errors: HashMap<String, String>,
    /// Thumbnail keys that have already fallen back from preview_url to file_url.
    /// Keys that produced a final thumbnail result (success or failure).
    pub thumb_settled: HashSet<String>,
    /// Avoid bulk thumbnail traffic for very large result sets.
    pub thumbnails_suppressed_for_large_result: bool,
    pub preview_loader: ImageLoader,
    pub preview_texture: Option<egui::TextureHandle>,
    pub preview_key: Option<String>,
    pub preview_error: Option<String>,
    pub preview_attempts: u32,
    pub preview_using_file_url: bool,
    pub queue_running: bool,
    pub queue_status: String,
    pub queue_order: GalleryDownloadOrder,
    pub queue_status_counts: (usize, usize, usize, usize, usize),
    last_queue_status_refresh: Instant,
    pub download_all: DownloadAllState,
    pub download_running: bool,
    /// True while a Download all session can be resumed (paused, not stopped).
    pub download_session_active: bool,
    pub download_lanes: usize,
    pub download_extensions: Vec<String>,
    pub ignored_extensions: Vec<String>,
    pub extension_input: String,
    pub download_start_page: u32,
    pub download_image_limit: u32,
    pub download_page_limit: u32,
    pub rule34_api_key: String,
    pub rule34_user_id: String,
    pub local_files: HashMap<String, LocalGalleryFile>,
    pub local_index_directory: Option<PathBuf>,
    /// Background local-folder indexing (C# builds this on `Task.Run`, never blocking the UI).
    pub local_index_rx: Option<Receiver<(PathBuf, HashMap<String, LocalGalleryFile>)>>,
    pub status: String,
    pub show_download_all: bool,
    pub suggestion_rx: Option<Receiver<TagSuggestionEvent>>,
    pub suggestion_generation: u64,
    pub last_include_prefix: String,
    pub last_exclude_prefix: String,
}

impl GalleryState {
    pub fn new(
        providers: Vec<Arc<dyn GallerySourceProvider>>,
        selected_sources: HashSet<String>,
        settings: &AppSettings,
    ) -> Self {
        picturemobver_infrastructure::sources::apply_rule34_credentials(
            &providers,
            (!settings.rule34_api_key.trim().is_empty())
                .then(|| settings.rule34_api_key.trim().to_string()),
            (!settings.rule34_user_id.trim().is_empty())
                .then(|| settings.rule34_user_id.trim().to_string()),
        );
        let providers = GallerySourceProviderRegistry::new(providers).unwrap_or_default();
        let queue = Arc::new(GalleryDownloadQueue::new(None));
        let _ = queue.load();
        let queue_order = queue.queue_order();
        let queue_status_counts = queue.status_counts();
        let page_size = if settings.download_session_page_size > 0 {
            settings.download_session_page_size
        } else {
            settings.gallery_page_size
        };
        let mut state = Self {
            providers,
            queue,
            selected_sources: if settings.download_session_active
                && !settings.download_session_sources.is_empty()
            {
                settings.download_session_sources.iter().cloned().collect()
            } else {
                selected_sources
            },
            destination: settings.gallery_destination.clone(),            include_tags: settings.download_session_tags.clone(),
            exclude_tags: Vec::new(),
            include_input: String::new(),
            exclude_input: String::new(),
            include_suggestions: Vec::new(),
            exclude_suggestions: Vec::new(),
            advanced_query: settings.download_session_advanced.clone(),
            page: settings.download_session_page.max(1),
            page_size: page_size.clamp(12, 200),
            posts: Vec::new(),
            post_keys: HashSet::new(),
            selected: None,
            selected_posts: HashSet::new(),
            searching: false,
            search_rx: None,
            search_cancel: Arc::new(AtomicBool::new(false)),
            search_status: "Enter a query and press Search.".into(),
            source_stats: BTreeMap::new(),
            pending_sources: 0,
            thumb_loader: ImageLoader::new(4),
            thumb_textures: HashMap::new(),
            thumb_order: VecDeque::new(),
            thumb_bytes: 0,
            thumb_pending: HashSet::new(),
            thumb_errors: HashMap::new(),
            thumb_settled: HashSet::new(),
            thumbnails_suppressed_for_large_result: false,
            preview_loader: ImageLoader::new(2),
            preview_texture: None,
            preview_key: None,
            preview_error: None,
            preview_attempts: 0,
            preview_using_file_url: false,
            queue_running: false,
            queue_status: "Queue is saved automatically.".into(),
            queue_order,
            queue_status_counts,
            last_queue_status_refresh: Instant::now(),
            download_all: DownloadAllState::default(),
            download_running: false,
            download_session_active: settings.download_session_active,
            download_lanes: settings.download_lanes.clamp(1, 4),
            download_extensions: settings.download_extensions.clone(),
            ignored_extensions: settings.ignored_extensions.clone(),
            extension_input: String::new(),
            download_start_page: settings.download_start_page.max(1),
            download_image_limit: settings.download_image_limit,
            download_page_limit: settings.download_page_limit,
            rule34_api_key: settings.rule34_api_key.clone(),
            rule34_user_id: settings.rule34_user_id.clone(),
            local_files: HashMap::new(),
            local_index_directory: None,
            local_index_rx: None,
            status: "Ready.".into(),
            show_download_all: false,
            suggestion_rx: None,
            suggestion_generation: 0,
            last_include_prefix: String::new(),
            last_exclude_prefix: String::new(),
        };
        // C# indexes the destination on a background thread so the first frame
        // is never blocked; do the same here. `drain()` applies the result.
        state.request_local_index_rebuild();
        if state.download_session_active {
            state.download_all.status = format!(
                "An unfinished Download all was found (page {}). Press Resume to continue.",
                state.download_start_page
            );
        }
        state
    }

    pub fn provider_for(&self, source_id: &str) -> Option<Arc<dyn GallerySourceProvider>> {
        self.providers.get_required(source_id).ok()
    }

    pub fn selected_providers(&self) -> Vec<Arc<dyn GallerySourceProvider>> {
        let mut providers: Vec<_> = self
            .providers
            .providers()
            .iter()
            .filter(|provider| {
                self.selected_sources
                    .contains(&provider.source_id().to_string())
            })
            .cloned()
            .collect();
        providers.sort_by_key(|provider| provider.display_name().to_ascii_lowercase());
        providers
    }

    pub fn set_destination(&mut self, path: PathBuf) {
        self.destination = Some(path);
        self.rebuild_local_index();
    }

    /// Spawns a background thread to (re)build the local-folder index, mirroring
    /// C# `EnsureLocalGalleryFileIndexAsync` which runs `LocalGalleryFileIndex.Build`
    /// on `Task.Run`. The result is applied in `drain()`.
    pub fn request_local_index_rebuild(&mut self) {
        let Some(directory) = self.destination.clone() else {
            self.local_files.clear();
            self.local_index_directory = None;
            self.local_index_rx = None;
            return;
        };
        let (tx, rx) = unbounded();
        self.local_index_rx = Some(rx);
        let directory_for_thread = directory.clone();
        std::thread::spawn(move || {
            let files = util::build_local_gallery_index(&directory_for_thread);
            let _ = tx.send((directory_for_thread, files));
        });
    }

    pub fn rebuild_local_index(&mut self) {
        // A synchronous rebuild supersedes any in-flight background rebuild.
        self.local_index_rx = None;
        let Some(directory) = self.destination.clone() else {
            self.local_files.clear();
            self.local_index_directory = None;
            return;
        };
        if self.local_index_directory.as_deref() == Some(directory.as_path()) {
            return;
        }
        self.local_files = util::build_local_gallery_index(&directory);
        self.local_index_directory = Some(directory);
    }

    pub fn refresh_local_index(&mut self) {
        self.local_index_rx = None;
        let Some(directory) = self.destination.clone() else {
            self.local_files.clear();
            self.local_index_directory = None;
            return;
        };
        self.local_files = util::build_local_gallery_index(&directory);
        self.local_index_directory = Some(directory);
    }

    pub fn local_file_for(&self, post: &GalleryPost) -> Option<&LocalGalleryFile> {
        // C# `LocalGalleryFileIndex.TryGet` re-checks `File.Exists` and drops
        // stale entries; mirror that so a deleted local copy isn't reused.
        self.local_files
            .get(&format!("{}_{}", post.source_id, post.id))
            .filter(|file| file.path.exists())
    }

    pub fn build_query(&self) -> String {
        let mut parts: Vec<String> = self.include_tags.clone();
        parts.extend(self.exclude_tags.iter().map(|tag| format!("-{tag}")));
        parts.extend(
            self.advanced_query
                .split_whitespace()
                .map(|value| value.to_string()),
        );
        let mut seen = HashSet::new();
        parts.retain(|value| seen.insert(value.to_ascii_lowercase()));
        parts.join(" ")
    }

    pub fn add_tag(&mut self, raw: &str, negative: bool) {
        let tag = raw.trim().trim_start_matches('-').replace(' ', "_");
        if tag.is_empty() {
            return;
        }
        if negative {
            self.include_tags
                .retain(|value| !value.eq_ignore_ascii_case(&tag));
            if !self
                .exclude_tags
                .iter()
                .any(|value| value.eq_ignore_ascii_case(&tag))
            {
                self.exclude_tags.push(tag);
            }
        } else {
            self.exclude_tags
                .retain(|value| !value.eq_ignore_ascii_case(&tag));
            if !self
                .include_tags
                .iter()
                .any(|value| value.eq_ignore_ascii_case(&tag))
            {
                self.include_tags.push(tag);
            }
        }
        if negative {
            self.exclude_input.clear();
            self.exclude_suggestions.clear();
            self.last_exclude_prefix.clear();
        } else {
            self.include_input.clear();
            self.include_suggestions.clear();
            self.last_include_prefix.clear();
        }
    }

    pub fn remove_tag(&mut self, tag: &str, negative: bool) {
        let target = if negative {
            &mut self.exclude_tags
        } else {
            &mut self.include_tags
        };
        target.retain(|value| !value.eq_ignore_ascii_case(tag));
    }

    pub fn start_search(&mut self) {
        if self.searching {
            return;
        }
        if self.download_all.running {
            self.search_status = "Stop Download all before changing the search.".into();
            return;
        }
        let providers = self.selected_providers();
        if providers.is_empty() {
            self.search_status = "Select at least one gallery source.".into();
            return;
        }
        self.rebuild_local_index();
        self.search_cancel.store(true, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = cancel.clone();
        self.posts.clear();
        self.post_keys.clear();
        self.selected = None;
        self.selected_posts.clear();
        self.thumb_textures.clear();
        self.thumb_order.clear();
        self.thumb_bytes = 0;
        self.thumb_pending.clear();
        self.thumb_errors.clear();
        self.thumb_settled.clear();
        self.thumbnails_suppressed_for_large_result = false;
        self.preview_texture = None;
        self.preview_key = None;
        self.preview_error = None;
        self.source_stats.clear();
        for provider in &providers {
            self.source_stats
                .insert(provider.source_id().to_string(), SourceStat::default());
        }
        self.pending_sources = providers.len();
        self.searching = true;
        self.search_status = format!(
            "Loading all results from {} source(s)…",
            providers.len()
        );

        let query = self.build_query();
        let page_size = self.page_size.clamp(12, 200);
        let excluded = self.exclude_tags.clone();
        // Apply backpressure when the UI is busy; never buffer an entire large search in RAM.
        let (tx, rx) = bounded(GALLERY_SEARCH_PAGE_CONCURRENCY as usize * 4);
        self.search_rx = Some(rx);

        std::thread::spawn(move || {
            search_worker(providers, query, page_size, excluded, tx, cancel);
        });
    }

    pub fn stop_search(&mut self) {
        self.search_cancel.store(true, Ordering::SeqCst);
        self.searching = false;
        self.search_rx = None;
        self.search_status = "Search stopped.".into();
    }

    pub fn drain(&mut self, ctx: &egui::Context) -> bool {
        self.drain_local_index();
        self.drain_search();
        self.drain_thumbnails(ctx);
        self.drain_preview(ctx);
        self.drain_suggestions();
        let mut finished_cleanly = false;
        if let Some(cancelled) = self.download_all.drain() {
            if !cancelled {
                self.download_session_active = false;
                finished_cleanly = true;
            }
        }
        self.download_running = self.download_all.running;
        if self.last_queue_status_refresh.elapsed() >= Duration::from_millis(500) {
            self.refresh_queue_status_counts();
        }
        finished_cleanly
    }

    /// Applies a background local-folder index when it finishes.
    fn drain_local_index(&mut self) {
        if self.local_index_rx.is_none() {
            return;
        }
        let mut received = None;
        if let Some(rx) = &self.local_index_rx {
            while let Ok(value) = rx.try_recv() {
                received = Some(value);
            }
        }
        if let Some((directory, files)) = received {
            self.local_index_rx = None;
            // Only apply if the destination hasn't changed in the meantime.
            if self.destination.as_deref() == Some(directory.as_path()) {
                self.local_files = files;
                self.local_index_directory = Some(directory);
            }
        }
    }

    fn drain_search(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.search_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        let mut finished = false;
        for event in events {
            match event {
                SearchEvent::Page { source, page } => {
                    let stat = self.source_stats.entry(source.clone()).or_default();
                    stat.pages += 1;
                    stat.posts += page.posts.len();
                    let estimated_source_total = page.total_count
                        .map(|total| stat.posts.saturating_add(total.max(0) as usize))
                        .or_else(|| page.total_pages.map(|pages| pages.max(0) as usize * self.page_size as usize));
                    if !self.thumbnails_suppressed_for_large_result
                        && (estimated_source_total.unwrap_or(0) > GALLERY_LARGE_RESULT_THUMBNAIL_LIMIT
                            || self.posts.len().saturating_add(page.posts.len()) > GALLERY_LARGE_RESULT_THUMBNAIL_LIMIT)
                    {
                        self.thumbnails_suppressed_for_large_result = true;
                        self.thumb_pending.clear();
                        self.search_status = format!(
                            "Large result set (> {GALLERY_LARGE_RESULT_THUMBNAIL_LIMIT}) · thumbnail downloads disabled to reduce I/O"
                        );
                    }
                    if let Some(total) = page.total_count {
                        stat.total_count = Some(total);
                        stat.is_total_count_exact = page.is_total_count_exact;
                    }
                    if let Some(total_pages) = page.total_pages {
                        stat.total_pages = Some(total_pages);
                    }
                    stat.has_more = page.has_more;
                    for post in page.posts {
                        if GalleryPostTagFilter::is_excluded_by_tags(
                            &post,
                            &self.exclude_tags,
                        ) {
                            continue;
                        }
                        let key = (post.source_id.clone(), post.id);
                        if !self.post_keys.insert(key) {
                            continue;
                        }
                        self.posts.push(post);
                    }
                    if self.selected.is_none() && !self.posts.is_empty() {
                        self.selected = Some(0);
                    }
                }
                SearchEvent::Error { source, message } => {
                    let stat = self.source_stats.entry(source.clone()).or_default();
                    stat.error = Some(message.clone());
                    self.search_status = format!("{source}: {message}");
                }
                SearchEvent::Finished { source } => {
                    if let Some(stat) = self.source_stats.get_mut(&source) {
                        stat.finished = true;
                    }
                    self.pending_sources = self.pending_sources.saturating_sub(1);
                    if self.pending_sources == 0 {
                        finished = true;
                    }
                }
            }
        }
        if finished {
            self.searching = false;
            self.search_rx = None;
            self.search_status = if self.thumbnails_suppressed_for_large_result {
                format!(
                    "Loaded {} result(s) from {} source(s) · thumbnails disabled for large gallery",
                    self.posts.len(),
                    self.source_stats.len()
                )
            } else {
                format!(
                    "Loaded {} result(s) from {} source(s)",
                    self.posts.len(),
                    self.source_stats.len()
                )
            };
        }
    }

    fn drain_thumbnails(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.thumb_loader.try_recv() {
            // A new search clears `thumb_pending`; any result that is no longer
            // pending belongs to the previous gallery and must be ignored.
            if !self.thumb_pending.remove(&loaded.key) {
                continue;
            }
            match loaded.kind {
                LoadedKind::Preview(preview) => {
                    let texture = util::texture_from_preview(
                        ctx,
                        format!("gallery-thumb-{}", loaded.key),
                        &preview,
                    );
                    let [width, height] = texture.size();
                    self.thumb_bytes = self
                        .thumb_bytes
                        .saturating_add(width.saturating_mul(height).saturating_mul(4));
                    self.thumb_textures.insert(loaded.key.clone(), texture);
                    self.thumb_order.push_back(loaded.key.clone());
                    self.thumb_settled.insert(loaded.key.clone());
                    while self.thumb_order.len() > GALLERY_THUMBNAIL_CACHE_LIMIT
                        || (self.thumb_bytes > GALLERY_THUMBNAIL_CACHE_BYTES
                            && self.thumb_order.len() > 1)
                    {
                        if let Some(oldest) = self.thumb_order.pop_front() {
                            if let Some(texture) = self.thumb_textures.remove(&oldest) {
                                let [width, height] = texture.size();
                                self.thumb_bytes = self.thumb_bytes.saturating_sub(
                                    width.saturating_mul(height).saturating_mul(4),
                                );
                            }
                        }
                    }
                }
                LoadedKind::Error(error) => {
                    let key = loaded.key;
                    self.thumb_errors.insert(key.clone(), error);
                    self.thumb_settled.insert(key);
                }
                _ => {}
            }
        }
    }

    /// Refreshes compact queue totals without cloning and sorting every queue item.
    pub fn refresh_queue_status_counts(&mut self) {
        self.queue_status_counts = self.queue.status_counts();
        self.last_queue_status_refresh = Instant::now();
    }

    fn drain_preview(&mut self, ctx: &egui::Context) {
        while let Some(loaded) = self.preview_loader.try_recv() {
            if self.preview_key.as_deref() != Some(loaded.key.as_str()) {
                continue;
            }
            match loaded.kind {
                LoadedKind::Preview(preview) => {
                    self.preview_texture = Some(util::texture_from_preview(
                        ctx,
                        format!("gallery-preview-{}", loaded.key),
                        &preview,
                    ));
                    self.preview_error = None;
                }
                LoadedKind::Error(error) => {
                    if !self.preview_using_file_url {
                        if let Some(index) = self.selected {
                            if let Some(post) = self.posts.get(index).cloned() {
                                if !post.file_url.trim().is_empty()
                                    && post.file_url != post.preview_url
                                {
                                    self.preview_using_file_url = true;
                                    self.preview_attempts = 0;
                                    self.preview_key = None;
                                    self.preview_error = None;
                                    self.request_preview(ctx, &post);
                                    continue;
                                }
                            }
                        }
                    }
                    self.preview_texture = None;
                    self.preview_error = Some(error);
                }
                _ => {}
            }
        }
    }

    fn drain_suggestions(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.suggestion_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            if event.generation != self.suggestion_generation {
                continue;
            }
            if event.negative {
                self.exclude_suggestions = event.tags;
            } else {
                self.include_suggestions = event.tags;
            }
        }
    }

    pub fn request_suggestions(&mut self, negative: bool) {
        let input = if negative {
            self.exclude_input.trim()
        } else {
            self.include_input.trim()
        };
        let prefix = input.to_string();
        let last = if negative {
            &mut self.last_exclude_prefix
        } else {
            &mut self.last_include_prefix
        };
        if prefix.len() < 2 {
            if negative {
                self.exclude_suggestions.clear();
            } else {
                self.include_suggestions.clear();
            }
            *last = String::new();
            return;
        }
        if *last == prefix {
            return;
        }
        *last = prefix.clone();
        let Some(provider) = self.selected_providers().into_iter().next() else {
            return;
        };
        self.suggestion_generation += 1;
        let generation = self.suggestion_generation;
        let (tx, rx): (Sender<TagSuggestionEvent>, Receiver<TagSuggestionEvent>) = unbounded();
        self.suggestion_rx = Some(rx);
        std::thread::spawn(move || {
            if let Ok(tags) = provider.suggest_tags(&prefix) {
                let _ = tx.send(TagSuggestionEvent {
                    negative,
                    generation,
                    tags,
                });
            }
        });
    }

    pub fn ensure_preview(&mut self, ctx: &egui::Context) {
        let Some(post) = self.selected.and_then(|index| self.posts.get(index)).cloned() else {
            self.preview_texture = None;
            self.preview_key = None;
            self.preview_error = None;
            return;
        };
        let key = format!("{}:{}", post.source_id, post.id);
        if self.preview_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.preview_key = Some(key);
        self.preview_texture = None;
        self.preview_error = None;
        self.preview_attempts = 0;
        self.preview_using_file_url = false;
        self.request_preview(ctx, &post);
    }

    fn request_preview(&mut self, ctx: &egui::Context, post: &GalleryPost) {
        let _ = ctx;
        if self.preview_attempts >= GALLERY_PREVIEW_MAX_ATTEMPTS {
            return;
        }
        self.preview_attempts += 1;
        let key = format!("{}:{}", post.source_id, post.id);
        let source = if let Some(local) = self.local_file_for(post) {
            LoadSource::File(local.path.clone())
        } else {
            let Some(provider) = self.provider_for(&post.source_id) else {
                self.preview_error = Some(format!("Source '{}' is not registered.", post.source_id));
                return;
            };
            let url = if self.preview_using_file_url {
                post.file_url.clone()
            } else if !post.preview_url.trim().is_empty() {
                post.preview_url.clone()
            } else {
                post.file_url.clone()
            };
            if url.trim().is_empty() {
                self.preview_error = Some("No usable image URL".into());
                return;
            }
            LoadSource::Remote(provider, url)
        };
        if !self.preview_loader.request(LoadRequest::Viewer {
            key,
            source,
            max_width: 1400,
            max_height: 1400,
            max_bytes: 32 * 1024 * 1024,
        }) {
            self.preview_error = Some("Image loader is busy. Try selecting the image again.".into());
        }
    }

    pub fn ensure_thumbnail(&mut self, post: &GalleryPost) {
        self.request_thumbnail(post);
    }

    /// Requests one thumbnail if it is not already cached, pending, or failed.
    /// Returns true when a new request was queued.
    fn request_thumbnail(&mut self, post: &GalleryPost) -> bool {
        let key = format!("{}:{}", post.source_id, post.id);
        if self.thumb_textures.contains_key(&key)
            || self.thumb_pending.contains(&key)
            || self.thumb_errors.contains_key(&key)
        {
            return false;
        }
        let Some(provider) = self.provider_for(&post.source_id) else {
            self.thumb_errors
                .insert(key.clone(), format!("Source '{}' is not registered.", post.source_id));
            self.thumb_settled.insert(key);
            return false;
        };
        if self.thumbnails_suppressed_for_large_result {
            return false;
        }
        let url = post.preview_url.clone();
        if url.trim().is_empty() {
            self.thumb_errors.insert(key.clone(), "No preview URL".into());
            self.thumb_settled.insert(key);
            return false;
        }
        self.thumb_pending.insert(key.clone());
        let queued = self.thumb_loader.request(LoadRequest::Preview {
            key: key.clone(),
            source: LoadSource::Remote(provider, url),
            max_width: 320,
            max_height: 320,
            max_bytes: 4 * 1024 * 1024,
        });
        if !queued {
            self.thumb_pending.remove(&key);
            return false;
        }
        true
    }

    fn extension_allowed(&self, post: &GalleryPost) -> bool {
        let extension = normalize_extension(&post.file_extension);
        if extension.is_empty() || self.ignored_extensions.iter().any(|value| normalize_extension(value) == extension) {
            return false;
        }
        self.download_extensions.iter().any(|value| normalize_extension(value) == extension)
    }

    pub fn enqueue(&mut self, posts: &[GalleryPost]) -> usize {
        let Some(destination) = self.destination.clone() else {
            self.queue_status = "Choose a gallery destination folder first.".into();
            return 0;
        };
        let ignored = posts.iter().filter(|post| !self.extension_allowed(post)).count();
        let eligible: Vec<&GalleryPost> = posts.iter().filter(|post| self.extension_allowed(post)).collect();
        let already_local = eligible
            .iter()
            .filter(|post| self.local_file_for(post).is_some())
            .count();
        let pending: Vec<GalleryPost> = eligible
            .iter()
            .filter(|post| self.local_file_for(post).is_none())
            .map(|post| (**post).clone())
            .collect();
        match self.queue.enqueue(&pending, &destination) {
            Ok(count) => {
                self.queue_status = format!(
                    "Queued {count} post(s) · {already_local} already local · {ignored} ignored by extension filter."
                );
                self.refresh_queue_status_counts();
                count
            }
            Err(error) => {
                self.queue_status = format!("Could not queue downloads: {error}");
                0
            }
        }
    }

    pub fn enqueue_selected(&mut self) {
        let posts: Vec<GalleryPost> = self
            .posts
            .iter()
            .filter(|post| {
                self.selected_posts
                    .contains(&(post.source_id.clone(), post.id))
            })
            .cloned()
            .collect();
        let posts = if posts.is_empty() {
            self.selected
                .and_then(|index| self.posts.get(index))
                .cloned()
                .into_iter()
                .collect()
        } else {
            posts
        };
        if posts.is_empty() {
            self.queue_status = "Select one or more gallery posts.".into();
            return;
        }
        self.enqueue(&posts);
    }

    pub fn enqueue_all(&mut self) {
        if self.posts.is_empty() {
            self.queue_status = "There are no results to queue.".into();
            return;
        }
        let posts = self.posts.clone();
        self.enqueue(&posts);
    }

    pub fn start_download_all(&mut self) {
        if self.searching {
            self.queue_status = "Wait until the gallery finishes loading.".into();
            return;
        }
        if self.download_all.running {
            return;
        }
        let Some(destination) = self.destination.clone() else {
            self.queue_status = "Choose a gallery destination folder first.".into();
            return;
        };
        let providers = self.selected_providers();
        if providers.is_empty() {
            self.queue_status = "Select at least one gallery source.".into();
            return;
        }
        // Freshly scan the destination so nothing already on disk is re-downloaded
        // (C# `EnsureLocalGalleryFileIndexAsync(forceRefresh: true)`).
        self.refresh_local_index();
        let existing: HashSet<String> = self.local_files.keys().cloned().collect();
        self.download_all.start(
            providers,
            self.build_query(),
            self.exclude_tags.clone(),
            self.page_size,
            self.download_start_page,
            self.download_page_limit,
            self.download_image_limit,
            self.download_lanes,
            destination,
            existing,
            self.download_extensions.clone(),
            self.ignored_extensions.clone(),
        );
        self.download_session_active = true;
    }

    pub fn stop_download_all(&mut self) {
        self.download_all.pause();
        self.download_session_active = false;
        self.download_all.status = "Download all session stopped".into();
    }

    pub fn set_queue_order(&mut self, order: GalleryDownloadOrder) {
        match self.queue.set_order(order) {
            Ok(()) => self.queue_order = order,
            Err(error) => self.queue_status = format!("Could not save queue order: {error}"),
        }
        self.refresh_queue_status_counts();
    }
}

mod search;
mod ui;
use search::*;
