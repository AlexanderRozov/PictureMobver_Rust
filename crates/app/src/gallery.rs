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
    GalleryDownloadOrder, GalleryDownloadQueue, GalleryDownloadQueueItem, GalleryDownloadStatus,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const GALLERY_SEARCH_SAFETY_PAGE_LIMIT: u32 = 2_500;
const GALLERY_SEARCH_PAGE_CONCURRENCY: u32 = 4;
/// Gelbooru truncates a single search window at roughly 42 HTML posts x 200 pages.
const GELBOORU_SEARCH_WINDOW_LIMIT: usize = 8_400;
const MAX_GELBOORU_CURSOR_WINDOWS: u32 = 100;
const GALLERY_THUMBNAIL_CACHE_LIMIT: usize = 600;
/// Decoded thumbnail pixels kept in memory (C# uses a 128 MiB bitmap cache).
const GALLERY_THUMBNAIL_CACHE_BYTES: usize = 128 * 1024 * 1024;
const GALLERY_THUMBNAIL_BATCH_SIZE: usize = 24;
const GALLERY_LARGE_RESULT_THUMBNAIL_LIMIT: usize = 10_000;
const GALLERY_THUMBNAIL_IN_FLIGHT_LIMIT: usize = 16;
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
    /// Sequential cursor for the gallery-wide background thumbnail pipeline.
    pub thumb_cursor: usize,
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
    pub queue_items: Vec<GalleryDownloadQueueItem>,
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
        let queue_items = queue.items();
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
            thumb_cursor: 0,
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
            queue_items,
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
        self.thumb_cursor = 0;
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
        self.queue_items = self.queue.items();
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
                        self.thumb_cursor = self.posts.len();
                        self.search_status = format!(
                            "Large result set (> {GALLERY_LARGE_RESULT_THUMBNAIL_LIMIT:N0}) · thumbnail downloads disabled to reduce I/O"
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
        self.schedule_thumbnail_prefetch();
    }

    /// Continues the gallery-wide thumbnail pipeline in bounded batches. Visible
    /// items are requested immediately by `ensure_thumbnail`, so they jump ahead
    /// of this sequential background cursor.
    fn schedule_thumbnail_prefetch(&mut self) {
        if self.thumbnails_suppressed_for_large_result
            || self.posts.is_empty()
            || self.thumb_pending.len() >= GALLERY_THUMBNAIL_IN_FLIGHT_LIMIT
        {
            return;
        }
        let mut scheduled = 0usize;
        while self.thumb_cursor < self.posts.len()
            && scheduled < GALLERY_THUMBNAIL_BATCH_SIZE
        {
            let post = self.posts[self.thumb_cursor].clone();
            self.thumb_cursor += 1;
            let key = format!("{}:{}", post.source_id, post.id);
            if self.thumb_textures.contains_key(&key)
                || self.thumb_pending.contains(&key)
                || self.thumb_errors.contains_key(&key)
                || self.thumb_settled.contains(&key)
            {
                continue;
            }
            if self.request_thumbnail(&post) {
                scheduled += 1;
            }
        }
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
                self.queue_items = self.queue.items();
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
        self.queue_items = self.queue.items();
    }
}

fn normalize_extension(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() { String::new() }
    else if value.starts_with('.') { value }
    else { format!(".{value}") }
}

fn search_worker(
    providers: Vec<Arc<dyn GallerySourceProvider>>,
    query: String,
    page_size: u32,
    excluded_tags: Vec<String>,
    tx: Sender<SearchEvent>,
    cancel: Arc<AtomicBool>,
) {
    let mut handles = Vec::new();
    for provider in providers {
        let query = query.clone();
        let excluded_tags = excluded_tags.clone();
        let tx = tx.clone();
        let cancel = cancel.clone();
        handles.push(std::thread::spawn(move || {
            let source = provider.source_id().to_string();
            run_provider_search(
                provider.as_ref(),
                &query,
                page_size,
                &excluded_tags,
                &tx,
                &cancel,
                &source,
            );
            let _ = tx.send(SearchEvent::Finished { source });
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
}

/// Mirrors the C# gallery scan: pages are fetched four at a time, and Gelbooru
/// searches that hit the server's fixed search window continue from the lowest
/// post ID with `id:<min sort:id:desc`.
fn run_provider_search(
    provider: &dyn GallerySourceProvider,
    query: &str,
    page_size: u32,
    excluded_tags: &[String],
    tx: &Sender<SearchEvent>,
    cancel: &AtomicBool,
    source: &str,
) {
    // The C# gallery always starts a full scan at page 1; the "start page"
    // setting belongs to Download all, which has its own engine.
    let can_cursor = source.eq_ignore_ascii_case("gelbooru")
        && !query
            .split_whitespace()
            .any(|term| term.to_ascii_lowercase().starts_with("id:"));
    let stable_terms = query
        .split_whitespace()
        .filter(|term| {
            let lower = term.to_ascii_lowercase();
            !lower.starts_with("sort:") && !lower.starts_with("order:")
        })
        .collect::<Vec<_>>();
    let stable_query = stable_terms.join(" ");
    let mut active_query = if can_cursor {
        format!("{stable_query} sort:id:desc").trim().to_string()
    } else {
        query.to_string()
    };
    let mut cursor_windows = 0u32;
    // C# deduplicates posts by ID across the whole provider result set, including
    // ID-continuation windows.
    let mut seen_post_ids: HashSet<i64> = HashSet::new();

    loop {
        let mut chunk_posts: Vec<GalleryPost> = Vec::new();
        let mut last_page_number = 1u32;
        let mut stop = false;
        let mut first_page_number = 1u32;

        while first_page_number <= GALLERY_SEARCH_SAFETY_PAGE_LIMIT && !stop {
            if cancel.load(Ordering::SeqCst) {
                return;
            }

            let page_numbers: Vec<u32> = (0..GALLERY_SEARCH_PAGE_CONCURRENCY)
                .map(|offset| first_page_number.saturating_add(offset))
                .filter(|page| *page <= GALLERY_SEARCH_SAFETY_PAGE_LIMIT)
                .collect();
            let results = fetch_gallery_pages(
                provider,
                &active_query,
                page_size,
                &page_numbers,
                cancel,
            );

            for (number, result) in results {
                let result = match result {
                    Ok(result) => result,
                    Err(error) => {
                        if !cancel.load(Ordering::SeqCst) {
                            let _ = tx.send(SearchEvent::Error {
                                source: source.to_string(),
                                message: format!("page {number}: {error}"),
                            });
                        }
                        return;
                    }
                };

                let has_more = result.has_more;
                let total_pages = result.total_pages;
                let provider_still_has_pages =
                    total_pages.is_some_and(|total| (number as i32) < total);
                let page_is_empty = result.posts.is_empty();

                // Keep a provider-wide deduplicated list for the Gelbooru window
                // boundary, exactly like C# `seenPostIds` / `chunkPosts`.
                let mut unique_posts = Vec::with_capacity(result.posts.len());
                for post in result.posts {
                    if seen_post_ids.insert(post.id) {
                        unique_posts.push(post);
                    }
                }
                chunk_posts.extend(unique_posts.iter().cloned());

                let filtered = unique_posts
                    .into_iter()
                    .filter(|post| {
                        !GalleryPostTagFilter::is_excluded_by_tags(post, excluded_tags)
                    })
                    .collect::<Vec<_>>();

                last_page_number = number;
                let page = GallerySearchPage {
                    posts: filtered,
                    page: number,
                    has_more,
                    total_count: result.total_count,
                    is_total_count_exact: result.is_total_count_exact,
                    total_pages,
                };
                let _ = tx.send(SearchEvent::Page {
                    source: source.to_string(),
                    page,
                });

                if page_is_empty {
                    stop = true;
                    break;
                }
                if !has_more && !provider_still_has_pages {
                    stop = true;
                    break;
                }
                if total_pages.is_some_and(|total| (number as i32) >= total) {
                    stop = true;
                    break;
                }
            }

            if stop {
                break;
            }
            first_page_number =
                first_page_number.saturating_add(GALLERY_SEARCH_PAGE_CONCURRENCY);
        }

        // If the loop exhausted the safety page budget without reaching a natural
        // end, report it the same way C# does.
        if !stop {
            let _ = tx.send(SearchEvent::Error {
                source: source.to_string(),
                message: format!(
                    "Safety limit reached ({GALLERY_SEARCH_SAFETY_PAGE_LIMIT} pages)."
                ),
            });
            return;
        }

        if !can_cursor {
            return;
        }
        let min_post_id = chunk_posts.iter().map(|post| post.id).min().unwrap_or(0);
        let reached_boundary = chunk_posts.len() >= GELBOORU_SEARCH_WINDOW_LIMIT
            || (last_page_number >= 200 && !chunk_posts.is_empty());
        let should_continue = reached_boundary
            && min_post_id > 0
            && cursor_windows < MAX_GELBOORU_CURSOR_WINDOWS;
        if !should_continue {
            return;
        }
        cursor_windows += 1;
        active_query = format!("{stable_query} id:<{min_post_id} sort:id:desc")
            .trim()
            .to_string();
    }
}

fn fetch_gallery_pages(
    provider: &dyn GallerySourceProvider,
    query: &str,
    page_size: u32,
    page_numbers: &[u32],
    cancel: &AtomicBool,
) -> Vec<(u32, Result<GallerySearchPage, String>)> {
    let mut results = Vec::with_capacity(page_numbers.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(page_numbers.len());
        for &page_number in page_numbers {
            handles.push(scope.spawn(move || {
                (
                    page_number,
                    fetch_gallery_page(provider, query, page_size, page_number, cancel),
                )
            }));
        }
        for handle in handles {
            if let Ok(result) = handle.join() {
                results.push(result);
            }
        }
    });
    results.sort_by_key(|(page_number, _)| *page_number);
    results
}

fn fetch_gallery_page(
    provider: &dyn GallerySourceProvider,
    query: &str,
    page_size: u32,
    page_number: u32,
    cancel: &AtomicBool,
) -> Result<GallerySearchPage, String> {
    let request = GallerySearchRequest {
        tags: query.to_string(),
        page: page_number,
        page_size,
    };
    let mut last_error = String::new();
    for attempt in 1..=3 {
        if cancel.load(Ordering::SeqCst) {
            return Err("Search stopped.".into());
        }
        match provider.search(&request) {
            Ok(value) => return Ok(value),
            Err(error) => {
                last_error = error;
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        750 * attempt as u64,
                    ));
                }
            }
        }
    }
    Err(last_error)
}

impl PictureMobverApp {
    pub fn gallery_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if self.gallery.drain(ctx) {
            self.save_settings();
        }
        self.gallery.queue_running = self.downloads.running;
        if self.gallery.selected.is_some() {
            self.gallery.ensure_preview(ctx);
        }
        if self.downloads.running {
            let completed_before = self.downloads.items.iter()
                .filter(|item| item.status == GalleryDownloadStatus::Completed)
                .count();
            self.downloads.drain_events();
            let completed_after = self.downloads.items.iter()
                .filter(|item| item.status == GalleryDownloadStatus::Completed)
                .count();
            if completed_after > completed_before {
                self.gallery.refresh_local_index();
            }
        }

        egui::TopBottomPanel::top("gallery_toolbar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(255, 255, 255))
                    .inner_margin(10.0),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("PICTUREMOBVER · GALLERY BROWSER")
                                .size(17.0)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(
                                self.gallery
                                    .destination
                                    .as_ref()
                                    .map(|path| path.display().to_string())
                                    .unwrap_or_else(|| "No download destination".into()),
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Settings").clicked() {
                            self.settings_open = true;
                        }
                        if ui.button("Choose destination").clicked() {
                            if let Some(path) =
                                util::pick_folder("Choose gallery download folder")
                            {
                                self.gallery.set_destination(path);
                                self.save_settings();
                            }
                        }
                        if ui.button("Open destination").clicked() {
                            if let Some(path) = &self.gallery.destination {
                                util::open_in_file_manager(path);
                            }
                        }
                    });
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("SOURCES")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let providers: Vec<(String, String)> = self
                        .gallery
                        .providers
                        .providers()
                        .iter()
                        .map(|provider| {
                            (
                                provider.source_id().to_string(),
                                provider.display_name().to_string(),
                            )
                        })
                        .collect();
                    let mut changed = false;
                    for (source_id, name) in providers {
                        let mut selected = self.gallery.selected_sources.contains(&source_id);
                        if ui.checkbox(&mut selected, name).changed() {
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
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Query");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.gallery.advanced_query)
                            .hint_text("optional extra search terms")
                            .desired_width(260.0),
                    );
                    ui.label("Page size");
                    ui.add(
                        egui::DragValue::new(&mut self.gallery.page_size).range(12..=200),
                    );
                    let can_search = !self.gallery.searching && !self.gallery.download_all.running;
                    if ui
                        .add_enabled(can_search, egui::Button::new("Search"))
                        .clicked()
                    {
                        self.gallery.start_search();
                    }
                    if ui
                        .add_enabled(
                            self.gallery.searching,
                            egui::Button::new("Stop search"),
                        )
                        .clicked()
                    {
                        self.gallery.stop_search();
                    }
                    if self.gallery.searching {
                        ui.spinner();
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("INCLUDE TAGS")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.gallery.include_input)
                            .hint_text("add tag")
                            .desired_width(160.0),
                    );
                    if response.changed() {
                        self.gallery.request_suggestions(false);
                    }
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        let tag = self.gallery.include_input.clone();
                        self.gallery.add_tag(&tag, false);
                    }
                    if ui.button("Add").clicked() {
                        let tag = self.gallery.include_input.clone();
                        self.gallery.add_tag(&tag, false);
                    }
                    ui.separator();
                    ui.label(
                        RichText::new("EXCLUDE TAGS")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.gallery.exclude_input)
                            .hint_text("add excluded tag")
                            .desired_width(160.0),
                    );
                    if response.changed() {
                        self.gallery.request_suggestions(true);
                    }
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        let tag = self.gallery.exclude_input.clone();
                        self.gallery.add_tag(&tag, true);
                    }
                    if ui.button("Add").clicked() {
                        let tag = self.gallery.exclude_input.clone();
                        self.gallery.add_tag(&tag, true);
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    let include_tags = self.gallery.include_tags.clone();
                    for tag in include_tags {
                        if ui
                            .small_button(format!("{tag} ×"))
                            .on_hover_text("Remove included tag")
                            .clicked()
                        {
                            self.gallery.remove_tag(&tag, false);
                        }
                    }
                    if !self.gallery.exclude_tags.is_empty() {
                        ui.separator();
                    }
                    let exclude_tags = self.gallery.exclude_tags.clone();
                    for tag in exclude_tags {
                        if ui
                            .small_button(
                                RichText::new(format!("-{tag} ×"))
                                    .color(Color32::from_rgb(170, 40, 40)),
                            )
                            .on_hover_text("Remove excluded tag")
                            .clicked()
                        {
                            self.gallery.remove_tag(&tag, true);
                        }
                    }
                });

                if !self.gallery.include_suggestions.is_empty()
                    || !self.gallery.exclude_suggestions.is_empty()
                {
                    ui.horizontal_wrapped(|ui| {
                        let include = self.gallery.include_suggestions.clone();
                        let exclude = self.gallery.exclude_suggestions.clone();
                        for tag in include {
                            if ui.small_button(&tag).clicked() {
                                self.gallery.add_tag(&tag, false);
                            }
                        }
                        for tag in exclude {
                            if ui
                                .small_button(RichText::new(&tag).weak())
                                .clicked()
                            {
                                self.gallery.add_tag(&tag, true);
                            }
                        }
                    });
                }

                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(&self.gallery.search_status)
                            .size(11.0)
                            .color(Color32::from_rgb(65, 65, 65)),
                    );
                    ui.separator();
                    let stats: Vec<(String, SourceStat)> = self
                        .gallery
                        .source_stats
                        .iter()
                        .map(|(source, stat)| (source.clone(), stat.clone()))
                        .collect();
                    for (source, stat) in stats {
                        let mut text = format!(
                            "{source}: {} posts · {} pages",
                            stat.posts, stat.pages
                        );
                        if let Some(total) = stat.total_count {
                            text.push_str(&format!(" · total {total}"));
                        }
                        if let Some(total_pages) = stat.total_pages {
                            text.push_str(&format!(" · {total_pages} pages"));
                        }
                        if stat.finished {
                            text.push_str(" · done");
                        }
                        if let Some(error) = &stat.error {
                            text.push_str(&format!(" · {error}"));
                        }
                        ui.label(
                            RichText::new(text)
                                .size(10.0)
                                .color(if stat.error.is_some() {
                                    Color32::from_rgb(170, 40, 40)
                                } else {
                                    Color32::from_rgb(82, 82, 82)
                                }),
                        );
                    }
                    // C# distinguishes exact source totals from estimates when it
                    // combines them; mirror that summary here.
                    let stat_values: Vec<(Option<i64>, bool)> = self
                        .gallery
                        .source_stats
                        .values()
                        .map(|stat| (stat.total_count, stat.is_total_count_exact))
                        .collect();
                    let stat_count = stat_values.len();
                    let known: Vec<(i64, bool)> = stat_values
                        .iter()
                        .filter_map(|(total, exact)| total.map(|total| (total, *exact)))
                        .collect();
                    let all_exact = stat_count > 0
                        && known.len() == stat_count
                        && known.iter().all(|(_, exact)| *exact);
                    let combined_total: i64 = known.iter().map(|(total, _)| *total).sum();
                    let count_summary = if all_exact {
                        format!("{combined_total} exact images across selected sources")
                    } else if !known.is_empty() {
                        "Some source totals are estimates or unavailable".to_string()
                    } else {
                        "Source totals unavailable".to_string()
                    };
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "{} posts shown · {}",
                            self.gallery.posts.len(),
                            count_summary
                        ))
                        .size(10.0)
                        .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let total_posts = self.gallery.posts.len();
                    if total_posts > 0 {
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "thumbnails {}/{}",
                                self.gallery.thumb_settled.len().min(total_posts),
                                total_posts
                            ))
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    }
                });
            });

        egui::TopBottomPanel::bottom("gallery_actions")
            .resizable(true)
            .default_height(150.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(248, 248, 248))
                    .inner_margin(10.0),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("DOWNLOAD QUEUE")
                            .strong()
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let pending = self
                        .gallery
                        .queue_items
                        .iter()
                        .filter(|item| item.status == GalleryDownloadStatus::Pending)
                        .count();
                    let downloading = self
                        .gallery
                        .queue_items
                        .iter()
                        .filter(|item| item.status == GalleryDownloadStatus::Downloading)
                        .count();
                    let completed = self
                        .gallery
                        .queue_items
                        .iter()
                        .filter(|item| item.status == GalleryDownloadStatus::Completed)
                        .count();
                    let failed = self
                        .gallery
                        .queue_items
                        .iter()
                        .filter(|item| item.status == GalleryDownloadStatus::Failed)
                        .count();
                    let unavailable = self
                        .gallery
                        .queue_items
                        .iter()
                        .filter(|item| item.status == GalleryDownloadStatus::Unavailable)
                        .count();
                    ui.label(format!(
                        "{pending} pending · {downloading} downloading · {completed} completed · {failed} failed · {unavailable} unavailable"
                    ));
                });
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            !self.gallery.searching && !self.gallery.download_all.running,
                            egui::Button::new("Download selected"),
                        )
                        .clicked()
                    {
                        self.gallery.enqueue_selected();
                    }
                    if ui
                        .add_enabled(
                            !self.gallery.searching && !self.gallery.download_all.running,
                            egui::Button::new("Download all results"),
                        )
                        .clicked()
                    {
                        self.gallery.enqueue_all();
                        // Match the C# gallery workflow: enqueue the visible results and start the queue.
                        self.start_gallery_downloads();
                    }
                    if ui
                        .add_enabled(self.downloads.running, egui::Button::new("Pause queue"))
                        .clicked()
                    {
                        self.downloads.pause();
                    }
                    if ui
                        .add_enabled(
                            !self.downloads.running
                                && !self.gallery.searching
                                && !self.gallery.download_all.running,
                            egui::Button::new("Resume queue"),
                        )
                        .clicked()
                    {
                        self.start_gallery_downloads();
                    }
                    if ui.button("Retry failed").clicked() {
                        self.downloads.retry_failed();
                        self.gallery.queue_items = self.gallery.queue.items();
                    }
                    if ui.button("Clear completed").clicked() {
                        self.downloads.clear_completed();
                        self.gallery.queue_items = self.gallery.queue.items();
                    }
                    if ui.button("Clear all").clicked() {
                        self.downloads.clear_all();
                        self.gallery.queue_items = self.gallery.queue.items();
                    }
                    ui.separator();
                    ui.label("Order");
                    let current = self.gallery.queue_order;
                    egui::ComboBox::from_id_salt("gallery_queue_order")
                        .selected_text(current.label())
                        .show_ui(ui, |ui| {
                            for order in GalleryDownloadOrder::ALL {
                                if ui
                                    .selectable_label(current == order, order.label())
                                    .clicked()
                                {
                                    self.gallery.set_queue_order(order);
                                }
                            }
                        });
                    ui.label(
                        RichText::new(&self.gallery.queue_status)
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Parallel queue slots");
                    if ui.add(
                        egui::Slider::new(&mut self.gallery.download_lanes, 1..=4)
                            .show_value(true),
                    ).changed() {
                        self.downloads.set_concurrency_limit(self.gallery.download_lanes);
                        self.save_settings();
                    }
                });
                for lane in self.downloads.lanes.clone() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&lane.title).size(9.0));
                        if lane.indeterminate {
                            ui.add(egui::ProgressBar::new(0.0).desired_height(6.0).animate(true));
                        } else {
                            ui.add(egui::ProgressBar::new(lane.progress).desired_height(6.0));
                        }
                    });
                }

                ui.collapsing("Download all pages / sources", |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Lanes");
                        ui.add(
                            egui::Slider::new(&mut self.gallery.download_lanes, 1..=4)
                                .show_value(true),
                        );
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
                        ui.label("Max pages/source (0 = auto)");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_page_limit)
                                .range(0..=10_000),
                        );
                    });
                    ui.horizontal_wrapped(|ui| {
                        if self.gallery.download_all.running {
                            if ui.button("Pause Download all").clicked() {
                                self.gallery.download_all.pause();
                                self.save_settings();
                            }
                        } else {
                            let label = if self.gallery.download_session_active {
                                format!(
                                    "Resume download all · page {}",
                                    self.gallery.download_start_page
                                )
                            } else {
                                "Start Download all".to_string()
                            };
                            if ui
                                .add_enabled(
                                    !self.gallery.searching,
                                    egui::Button::new(label),
                                )
                                .clicked()
                            {
                                self.gallery.start_download_all();
                                self.save_settings();
                            }
                        }
                        if ui
                            .add_enabled(
                                self.gallery.download_all.running
                                    || self.gallery.download_session_active,
                                egui::Button::new("Stop Download all"),
                            )
                            .clicked()
                        {
                            self.gallery.stop_download_all();
                            self.save_settings();
                        }
                        ui.label(
                            RichText::new(&self.gallery.download_all.status)
                                .size(10.0)
                                .color(Color32::from_rgb(65, 65, 65)),
                        );
                    });
                    ui.add(
                        egui::ProgressBar::new(self.gallery.download_all.progress)
                            .desired_height(8.0)
                            .show_percentage(),
                    );
                    for lane in &self.gallery.download_all.lanes {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Lane {}", lane.number))
                                    .size(10.0)
                                    .color(lane.accent()),
                            );
                            if lane.indeterminate {
                                ui.add(
                                    egui::ProgressBar::new(0.0)
                                        .desired_height(6.0)
                                        .animate(true),
                                );
                            } else {
                                ui.add(
                                    egui::ProgressBar::new(lane.progress)
                                        .desired_height(6.0),
                                );
                            }
                            ui.label(
                                RichText::new(&lane.title)
                                    .size(9.0)
                                    .color(Color32::from_rgb(82, 82, 82)),
                            );
                        });
                    }
                    if !self.gallery.download_all.failures.is_empty() {
                        egui::ScrollArea::vertical()
                            .max_height(60.0)
                            .show(ui, |ui| {
                                for failure in &self.gallery.download_all.failures {
                                    ui.label(
                                        RichText::new(failure)
                                            .size(9.0)
                                            .color(Color32::from_rgb(170, 40, 40)),
                                    );
                                }
                            });
                    }
                });
            });

        egui::SidePanel::right("gallery_preview")
            .resizable(true)
            .default_width(380.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(248, 248, 248))
                    .inner_margin(12.0),
            )
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let Some(post) = self
                            .gallery
                            .selected
                            .and_then(|index| self.gallery.posts.get(index))
                            .cloned()
                        else {
                            ui.label(
                                RichText::new("Select a result to preview it")
                                    .color(Color32::from_rgb(82, 82, 82)),
                            );
                            return;
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} · Post #{}",
                                post.source_id, post.id
                            ))
                            .strong(),
                        );
                        let local = self.gallery.local_file_for(&post).cloned();
                        let mut details = format!(
                            "{} · {} · {}",
                            post.dimensions_text(),
                            post.file_extension.to_ascii_uppercase(),
                            post.file_size_text()
                        );
                        if let Some(local) = &local {
                            details.push_str(&format!(
                                " · local {}",
                                if local.is_sample { "sample" } else { "original" }
                            ));
                        }
                        ui.label(
                            RichText::new(details)
                                .size(10.0)
                                .color(Color32::from_rgb(65, 65, 65)),
                        );
                        if let Some(rating) = &post.rating {
                            ui.label(
                                RichText::new(format!("Rating: {rating}"))
                                    .size(10.0)
                                    .color(Color32::from_rgb(82, 82, 82)),
                            );
                        }
                        ui.add_space(6.0);

                        egui::Frame::new()
                            .fill(Color32::from_rgb(242, 242, 242))
                            .corner_radius(6.0)
                            .inner_margin(6.0)
                            .show(ui, |ui| {
                                ui.set_min_height(260.0);
                                ui.centered_and_justified(|ui| {
                                    if let Some(texture) = self.gallery.preview_texture.clone() {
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
                                    } else if let Some(error) = &self.gallery.preview_error {
                                        ui.label(
                                            RichText::new(error).color(Color32::from_rgb(
                                                240, 160, 160,
                                            )),
                                        );
                                    } else {
                                        ui.spinner();
                                    }
                                });
                            });

                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Open full size").clicked() {
                                if let Some(index) = self.gallery.selected {
                                    self.viewer.open_gallery(&self.gallery, index, ctx);
                                }
                            }
                            if ui.button("Download").clicked() {
                                let posts = vec![post.clone()];
                                self.gallery.enqueue(&posts);
                            }
                            if ui.button("Retouch local copy").clicked() {
                                if let Some(local) = &local {
                                    self.open_retouch(local.path.clone(), ctx);
                                } else {
                                    self.gallery.status =
                                        "Download the post before retouching.".into();
                                }
                            }
                            if let Some(local) = &local {
                                if ui.button("Show in folder").clicked() {
                                    util::open_in_file_manager(&local.path);
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("TAGS")
                                .size(10.0)
                                .color(Color32::from_rgb(82, 82, 82)),
                        );
                        let mut clicked_include = None;
                        let mut clicked_exclude = None;
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let mut seen = HashSet::new();
                                    for tag in &post.tags {
                                        if tag.trim().is_empty()
                                            || !seen.insert(tag.to_ascii_lowercase())
                                        {
                                            continue;
                                        }
                                        let included = self
                                            .gallery
                                            .include_tags
                                            .iter()
                                            .any(|value| value.eq_ignore_ascii_case(tag));
                                        let excluded = self
                                            .gallery
                                            .exclude_tags
                                            .iter()
                                            .any(|value| value.eq_ignore_ascii_case(tag));
                                        let label = if excluded {
                                            RichText::new(tag).color(Color32::from_rgb(
                                                240, 160, 160,
                                            ))
                                        } else if included {
                                            RichText::new(tag).color(Color32::from_rgb(
                                                120, 190, 255,
                                            ))
                                        } else {
                                            RichText::new(tag)
                                        };
                                        let response = ui.small_button(label);
                                        if response.clicked() {
                                            clicked_include = Some(tag.clone());
                                        }
                                        response.context_menu(|ui| {
                                            if ui.button("Include tag").clicked() {
                                                clicked_include = Some(tag.clone());
                                                ui.close();
                                            }
                                            if ui.button("Exclude tag").clicked() {
                                                clicked_exclude = Some(tag.clone());
                                                ui.close();
                                            }
                                        });
                                    }
                                });
                            });
                        if let Some(tag) = clicked_include {
                            self.gallery.add_tag(&tag, false);
                        }
                        if let Some(tag) = clicked_exclude {
                            self.gallery.add_tag(&tag, true);
                        }

                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(&self.gallery.status)
                                .size(10.0)
                                .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(8.0))
            .show_inside(ui, |ui| {
                if self.gallery.posts.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new(if self.gallery.searching {
                                "Searching…"
                            } else {
                                "No results yet. Choose sources and press Search."
                            })
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                    return;
                }

                let available_width = ui.available_width().max(180.0);
                let cell_width = 170.0;
                let cell_height = 190.0;
                let columns = ((available_width + 8.0) / (cell_width + 8.0))
                    .floor()
                    .max(1.0) as usize;
                let total = self.gallery.posts.len();
                let rows = total.div_ceil(columns);
                let mut clicked: Option<(usize, bool)> = None;
                let mut opened: Option<usize> = None;

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show_rows(ui, cell_height + 8.0, rows, |ui, row_range| {
                        for row in row_range {
                            ui.horizontal(|ui| {
                                for column in 0..columns {
                                    let index = row * columns + column;
                                    let Some(post) = self.gallery.posts.get(index).cloned() else {
                                        continue;
                                    };
                                    let key = format!("{}:{}", post.source_id, post.id);
                                    let selected = self.gallery.selected == Some(index);
                                    let multi = self.gallery.selected_posts.contains(&(
                                        post.source_id.clone(),
                                        post.id,
                                    ));
                                    let local = self.gallery.local_file_for(&post).cloned();
                                    self.gallery.ensure_thumbnail(&post);
                                    let texture =
                                        self.gallery.thumb_textures.get(&key).cloned();

                                    let response = ui
                                        .allocate_ui_with_layout(
                                            egui::vec2(cell_width, cell_height),
                                            egui::Layout::top_down(egui::Align::Center),
                                            |ui| {
                                                ui.set_width(cell_width);
                                                let image_response = if let Some(texture) =
                                                    texture
                                                {
                                                    ui.add(
                                                        egui::ImageButton::new(
                                                            egui::Image::new(&texture)
                                                                .fit_to_exact_size(egui::vec2(
                                                                    158.0, 140.0,
                                                                )),
                                                        )
                                                        .selected(selected || multi)
                                                        .frame(true),
                                                    )
                                                } else if let Some(error) =
                                                    self.gallery.thumb_errors.get(&key)
                                                {
                                                    ui.add_sized(
                                                        [158.0, 140.0],
                                                        egui::Label::new(
                                                            RichText::new("preview failed")
                                                                .size(10.0)
                                                                .color(Color32::from_rgb(
                                                                    240, 160, 160,
                                                                )),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(error)
                                                } else {
                                                    ui.add_sized(
                                                        [158.0, 140.0],
                                                        egui::Label::new(
                                                            RichText::new("loading…")
                                                                .size(10.0)
                                                                .color(Color32::from_rgb(
                                                                    114, 123, 138,
                                                                )),
                                                        ),
                                                    )
                                                };
                                                if local.is_some() {
                                                    let badge = egui::Rect::from_min_size(
                                                        image_response.rect.min + egui::vec2(6.0, 6.0),
                                                        egui::vec2(62.0, 18.0),
                                                    );
                                                    ui.painter().rect_filled(
                                                        badge,
                                                        4.0,
                                                        Color32::from_rgb(36, 74, 56),
                                                    );
                                                    ui.painter().text(
                                                        badge.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        "DOWNLOADED",
                                                        egui::FontId::proportional(8.0),
                                                        Color32::from_rgb(210, 245, 220),
                                                    );
                                                }
                                                let caption = if local.is_some() {
                                                    RichText::new(format!(
                                                        "{} #{} · local",
                                                        post.source_id, post.id
                                                    ))
                                                    .size(9.0)
                                                    .color(Color32::from_rgb(30, 125, 55))
                                                } else {
                                                    RichText::new(format!(
                                                        "{} #{}",
                                                        post.source_id, post.id
                                                    ))
                                                    .size(9.0)
                                                    .color(Color32::from_rgb(65, 65, 65))
                                                };
                                                ui.label(caption);
                                                image_response
                                            },
                                        )
                                        .inner;
                                    let ctrl = ui.input(|input| input.modifiers.command);
                                    if response.clicked() {
                                        clicked = Some((index, ctrl));
                                    }
                                    if response.double_clicked() {
                                        opened = Some(index);
                                    }
                                    response.on_hover_text(post.display_title());
                                }
                            });
                        }
                    });

                if let Some((index, ctrl)) = clicked {
                    if let Some(post) = self.gallery.posts.get(index) {
                        let key = (post.source_id.clone(), post.id);
                        if ctrl {
                            if !self.gallery.selected_posts.remove(&key) {
                                self.gallery.selected_posts.insert(key);
                            }
                        } else {
                            self.gallery.selected = Some(index);
                        }
                    }
                }
                if let Some(index) = opened {
                    self.gallery.selected = Some(index);
                    self.viewer.open_gallery(&self.gallery, index, ctx);
                }
            });
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Copy)]
    enum MockKind {
        EmptyAfterFirstPage,
        GelbooruWindow,
        DuplicateAcrossPages,
    }

    struct MockProvider {
        kind: MockKind,
        source: &'static str,
        queries: Mutex<Vec<String>>,
    }

    fn post(id: i64) -> GalleryPost {
        GalleryPost {
            source_id: "mock".into(),
            id,
            preview_url: format!("https://example.test/{id}.jpg"),
            file_url: format!("https://example.test/{id}.jpg"),
            tags: vec!["test".into()],
            width: Some(100),
            height: Some(100),
            file_size: Some(1024),
            rating: Some("s".into()),
            file_extension: ".jpg".into(),
            sample_url: None,
            is_sample: false,
        }
    }

    fn empty_page(page: u32) -> GallerySearchPage {
        GallerySearchPage {
            posts: Vec::new(),
            page,
            has_more: false,
            total_count: None,
            is_total_count_exact: false,
            total_pages: None,
        }
    }

    impl MockProvider {
        fn new(kind: MockKind) -> Self {
            let source = match kind {
                MockKind::GelbooruWindow => "gelbooru",
                _ => "mock",
            };
            Self {
                kind,
                source,
                queries: Mutex::new(Vec::new()),
            }
        }

        fn queries(&self) -> Vec<String> {
            self.queries.lock().unwrap().clone()
        }

        fn page(&self, request: &GallerySearchRequest) -> GallerySearchPage {
            self.queries.lock().unwrap().push(request.tags.clone());
            match self.kind {
                MockKind::EmptyAfterFirstPage => {
                    if request.page == 1 {
                        GallerySearchPage {
                            posts: vec![post(1)],
                            page: 1,
                            has_more: true,
                            total_count: None,
                            is_total_count_exact: false,
                            total_pages: None,
                        }
                    } else {
                        empty_page(request.page)
                    }
                }
                MockKind::GelbooruWindow => {
                    let has_id_term = request
                        .tags
                        .split_whitespace()
                        .any(|term| term.to_ascii_lowercase().starts_with("id:"));
                    if has_id_term || request.page > 42 {
                        empty_page(request.page)
                    } else {
                        let start = 100_000 - ((request.page as i64 - 1) * 200);
                        let posts = (0..200).map(|i| post(start - i)).collect();
                        GallerySearchPage {
                            posts,
                            page: request.page,
                            has_more: true,
                            total_count: None,
                            is_total_count_exact: false,
                            total_pages: None,
                        }
                    }
                }
                MockKind::DuplicateAcrossPages => match request.page {
                    1 => GallerySearchPage {
                        posts: vec![post(10), post(9)],
                        page: 1,
                        has_more: true,
                        total_count: None,
                        is_total_count_exact: false,
                        total_pages: None,
                    },
                    2 => GallerySearchPage {
                        posts: vec![post(9), post(8)],
                        page: 2,
                        has_more: true,
                        total_count: None,
                        is_total_count_exact: false,
                        total_pages: None,
                    },
                    _ => empty_page(request.page),
                },
            }
        }
    }

    impl GallerySourceProvider for MockProvider {
        fn source_id(&self) -> &str {
            self.source
        }

        fn display_name(&self) -> &str {
            "Mock"
        }

        fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
            Ok(self.page(request))
        }

        fn suggest_tags(&self, _prefix: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }

        fn open_read(&self, _media_url: &str) -> Result<Vec<u8>, String> {
            Err("not supported".into())
        }

        fn download(
            &self,
            _post: &GalleryPost,
            _destination_directory: &std::path::Path,
        ) -> Result<PathBuf, String> {
            Err("not supported".into())
        }
    }

    fn run(mock: &MockProvider, query: &str) -> Vec<SearchEvent> {
        let (tx, rx) = unbounded();
        let cancel = AtomicBool::new(false);
        run_provider_search(mock, query, 200, &[], &tx, &cancel, mock.source_id());
        drop(tx);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn posts_in(events: &[SearchEvent]) -> Vec<GalleryPost> {
        events
            .iter()
            .filter_map(|event| match event {
                SearchEvent::Page { page, .. } => Some(page.posts.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn stops_at_the_first_empty_page() {
        let mock = MockProvider::new(MockKind::EmptyAfterFirstPage);
        let events = run(&mock, "test");
        let page_events = events
            .iter()
            .filter(|event| matches!(event, SearchEvent::Page { .. }))
            .count();
        assert_eq!(page_events, 2, "the empty page must stop the scan");
    }

    #[test]
    fn gelbooru_continues_by_id_after_the_search_window() {
        let mock = MockProvider::new(MockKind::GelbooruWindow);
        let events = run(&mock, "blue_sky");
        let queries = mock.queries();
        assert!(
            queries.iter().any(|query| query.contains("id:<")),
            "expected an ID continuation query, got {queries:?}"
        );
        assert!(
            queries[0].contains("sort:id:desc"),
            "the first window must be sorted by descending ID"
        );
        let posts = posts_in(&events);
        let unique: HashSet<i64> = posts.iter().map(|post| post.id).collect();
        assert_eq!(posts.len(), unique.len(), "posts must not be duplicated");
        assert_eq!(unique.len(), 42 * 200);
    }

    #[test]
    fn drops_repeated_post_ids() {
        let mock = MockProvider::new(MockKind::DuplicateAcrossPages);
        let events = run(&mock, "test");
        let posts = posts_in(&events);
        let unique: HashSet<i64> = posts.iter().map(|post| post.id).collect();
        assert_eq!(posts.len(), 3, "duplicate IDs should be dropped");
        assert_eq!(unique.len(), 3);
    }
}
