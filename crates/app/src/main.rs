#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod compressor;
mod download_all;
mod downloads;
mod duplicates;
mod gallery;
mod loaders;
mod local;
mod retouch;
mod settings;
mod util;
mod viewer;

use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use picturemobver_core::gallery::GallerySourceProvider;
use picturemobver_infrastructure::sources::XWebViewGalleryProvider;
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Local,
    Gallery,
    Downloads,
    Compressor,
    XBrowser,
}

pub struct PictureMobverApp {
    pub tab: Tab,
    pub local: local::LocalState,
    pub gallery: gallery::GalleryState,
    pub downloads: downloads::DownloadsState,
    pub compressor: compressor::CompressorState,
    pub settings: settings::AppSettings,
    pub settings_open: bool,
    pub ui_scale: f32,
    pub status: String,
    pub viewer: viewer::ViewerState,
    pub duplicates: duplicates::DuplicatesState,
    pub retouch: retouch::RetouchState,
    x_provider: Arc<XWebViewGalleryProvider>,
    x_capture_tx: Sender<String>,
    x_capture_rx: Receiver<String>,
    x_browser_status: String,
    x_include_quoted: bool,
    x_scroll_interval: f32,
    x_scanning: bool,
    x_batch_waiting: bool,
    x_batch_post_ids: HashSet<i64>,
    #[cfg(windows)]
    x_web_context: Option<wry::WebContext>,
    #[cfg(windows)]
    x_webview: Option<wry::WebView>,
    pub quit_requested: bool,
    tray: Option<tray_icon::TrayIcon>,
    tray_show_id: Option<tray_icon::menu::MenuId>,
    tray_quit_id: Option<tray_icon::menu::MenuId>,
}

impl PictureMobverApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        log_startup("app: loading settings");
        let settings = settings::AppSettings::load();
        log_startup("app: settings loaded");
        let ui_scale = settings.ui_scale.clamp(0.8, 1.2);
        cc.egui_ctx.set_zoom_factor(ui_scale);
        apply_theme(&cc.egui_ctx);

        let mut providers =
            picturemobver_infrastructure::sources::default_gallery_providers().unwrap_or_default();
        let x_provider =
            Arc::new(XWebViewGalleryProvider::new().expect("X provider initialization failed"));
        providers.push(x_provider.clone());
        let (x_capture_tx, x_capture_rx) = crossbeam_channel::unbounded();
        log_startup("app: providers ready");
        let selected_sources: HashSet<String> = if settings.selected_sources.is_empty() {
            ["danbooru".to_string()].into_iter().collect()
        } else {
            settings.selected_sources.iter().cloned().collect()
        };
        log_startup("app: building gallery state");
        let gallery = gallery::GalleryState::new(providers, selected_sources, &settings);
        log_startup("app: gallery state ready");
        let local = local::LocalState::new(&settings);
        log_startup("app: local state ready");
        let downloads = downloads::DownloadsState::new(gallery.queue.clone());
        log_startup("app: downloads ready");
        let duplicates = duplicates::DuplicatesState::new(&settings);
        log_startup("app: duplicates ready");
        let (tray, tray_show_id, tray_quit_id) = create_tray_icon();
        log_startup("app: tray ready");

        Self {
            tab: Tab::Local,
            local,
            gallery,
            downloads,
            compressor: compressor::CompressorState::default(),
            settings,
            settings_open: false,
            ui_scale,
            status: "Ready".into(),
            viewer: viewer::ViewerState::new(),
            duplicates,
            retouch: retouch::RetouchState::default(),
            x_provider,
            x_capture_tx,
            x_capture_rx,
            x_browser_status: "X WebView2 is ready. Open this tab to sign in.".into(),
            x_include_quoted: false,
            x_scroll_interval: 1.5,
            x_scanning: false,
            x_batch_waiting: false,
            x_batch_post_ids: HashSet::new(),
            #[cfg(windows)]
            x_web_context: None,
            #[cfg(windows)]
            x_webview: None,
            quit_requested: false,
            tray,
            tray_show_id,
            tray_quit_id,
        }
    }

    fn drain_x_capture(&mut self) {
        self.downloads.drain_events();

        while let Ok(payload) = self.x_capture_rx.try_recv() {
            log_x_diagnostic(&format!("IPC_RECEIVED chars={}", payload.len()));
            let envelope = serde_json::from_str::<Value>(&payload).ok();
            if envelope
                .as_ref()
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
                == Some("collector-finished")
            {
                log_x_diagnostic("COLLECTOR_FINISHED");
                self.x_scanning = false;
                self.x_browser_status =
                    "Reached the end of the currently available X timeline.".into();
                continue;
            }

            match self
                .x_provider
                .publish_capture(&payload, self.x_include_quoted)
            {
                Ok(added) => {
                    log_x_diagnostic(&format!(
                        "POSTS_PUBLISHED new_images={} posts={} images={} include_quoted={}",
                        added,
                        self.x_provider.captured_post_count(),
                        self.x_provider.captured_image_count(),
                        self.x_include_quoted
                    ));
                    if let Some(destination) = self.gallery.destination.clone() {
                        match self.x_provider.drain_pending_downloads() {
                            Ok(posts) if !posts.is_empty() => {
                                log_x_diagnostic(&format!(
                                    "PENDING_DRAINED images={} destination={}",
                                    posts.len(),
                                    destination.display()
                                ));
                                self.x_batch_post_ids = posts.iter().map(|post| post.id).collect();
                                self.x_batch_waiting = true;
                                match self.gallery.queue.enqueue(&posts, &destination) {
                                    Ok(queued) => {
                                        log_x_diagnostic(&format!(
                                            "QUEUE_ENQUEUE_DONE queued={} batch_items={}",
                                            queued,
                                            posts.len()
                                        ));
                                        self.start_x_download_workers();
                                        self.x_browser_status = format!(
                                            "Batch captured · {} new images · {} added to queue · downloading before next batch.",
                                            added, queued
                                        );
                                    }
                                    Err(error) => {
                                        self.x_batch_waiting = false;
                                        self.x_batch_post_ids.clear();
                                        self.x_scanning = false;
                                        self.x_browser_status = format!("X queue error: {error}");
                                        #[cfg(windows)]
                                        if let Some(webview) = &self.x_webview {
                                            let _ = webview
                                                .evaluate_script("window.__pictureMobverStop?.();");
                                        }
                                    }
                                }
                            }
                            Ok(_) => {
                                log_x_diagnostic(
                                    "PENDING_DRAINED images=0; no download batch required",
                                );
                                self.x_browser_status = format!(
                                    "Batch processed · {added} new images · no downloads required."
                                );
                                self.continue_x_batch();
                            }
                            Err(error) => {
                                self.x_scanning = false;
                                self.x_browser_status = format!("X capture queue error: {error}");
                            }
                        }
                    } else {
                        log_x_diagnostic(
                            "DESTINATION_MISSING; capture received but download cannot start",
                        );
                        self.x_browser_status =
                            "Choose a download folder before starting X collection.".into();
                        self.x_scanning = false;
                    }
                }
                Err(error) => {
                    log_x_diagnostic(&format!("CAPTURE_FAILED error={error}"));
                    self.x_scanning = false;
                    self.x_browser_status = format!("X capture failed: {error}");
                }
            }
        }

        if self.x_batch_waiting {
            let batch_ids: Vec<i64> = self.x_batch_post_ids.iter().copied().collect();
            let finished = self.gallery.queue.are_items_terminal("x", &batch_ids);
            if finished {
                let (pending, downloading, completed, failed, unavailable) =
                    self.gallery.queue.status_counts_for_source("x");
                log_x_diagnostic(&format!(
                    "BATCH_TERMINAL pending={} downloading={} completed={} failed={} unavailable={}",
                    pending, downloading, completed, failed, unavailable
                ));
                self.x_batch_waiting = false;
                self.x_batch_post_ids.clear();
                self.continue_x_batch();
            }
        }
    }

    fn continue_x_batch(&mut self) {
        if !self.x_scanning {
            return;
        }
        #[cfg(windows)]
        if let Some(webview) = &self.x_webview {
            let _ = webview.evaluate_script("window.__pictureMobverContinue?.();");
        }
    }

    fn start_x_download_workers(&mut self) {
        if self.downloads.running {
            // The active Downloads session may have started before X items were enqueued.
            // Add X workers independently; queue item state transitions prevent duplicate downloads.
            let queue = self.gallery.queue.clone();
            let provider: Arc<dyn GallerySourceProvider> = self.x_provider.clone();
            let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            log_x_diagnostic("WORKER_STARTED mode=additional_x_worker");
            std::thread::spawn(
                move || match queue.process_pending(provider, None, cancelled) {
                    Ok(_) => log_x_diagnostic("WORKER_FINISHED mode=additional_x_worker"),
                    Err(error) => log_x_diagnostic(&format!(
                        "WORKER_FAILED mode=additional_x_worker error={error}"
                    )),
                },
            );
        } else {
            log_x_diagnostic("WORKER_START_REQUEST mode=downloads_state");
            self.downloads.start(&self.gallery.providers);
        }
    }
    fn x_browser_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, frame: &eframe::Frame) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Choose download folder").clicked() {
                if let Some(path) = util::pick_folder("Choose X download folder") {
                    self.gallery.set_destination(path);
                    self.save_settings();
                    match self.x_provider.drain_pending_downloads() {
                        Ok(posts) if !posts.is_empty() => {
                            self.x_batch_post_ids = posts.iter().map(|post| post.id).collect();
                            self.x_batch_waiting = true;
                            if let Some(destination) = self.gallery.destination.clone() {
                                match self.gallery.queue.enqueue(&posts, &destination) {
                                    Ok(queued) => {
                                        log_x_diagnostic(&format!("DESTINATION_QUEUE_ENQUEUE_DONE queued={} batch_items={}", queued, posts.len()));
                                        self.start_x_download_workers();
                                    },
                                    Err(error) => {
                                        self.x_batch_waiting = false;
                                        self.x_batch_post_ids.clear();
                                        self.x_browser_status = format!("X queue error: {error}");
                                    }
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => self.x_browser_status = format!("X capture queue error: {error}"),
                    }
                }
            }
            if ui.button("Open destination").clicked() {
                if let Some(path) = &self.gallery.destination {
                    util::open_in_file_manager(path);
                }
            }
            if ui.button("Capture visible posts").clicked() {
                #[cfg(windows)]
                if let Some(webview) = &self.x_webview {
                    let _ = webview.evaluate_script("window.__pictureMobverScan?.();");
                    self.x_browser_status = "Scanning currently loaded posts…".into();
                }
            }
            if ui.button(if self.x_scanning { "Stop collection" } else { "Start automatic collection" }).clicked() {
                #[cfg(windows)]
                if let Some(webview) = &self.x_webview {
                    if self.x_scanning {
                        let _ = webview.evaluate_script("window.__pictureMobverStop?.();");
                        self.x_scanning = false;
                    } else if self.x_batch_waiting {
                        self.x_browser_status = "The current download batch must finish before collection can restart.".into();
                    } else if self.gallery.destination.as_ref().is_none_or(|path| !path.is_dir()) {
                        self.x_browser_status = "Choose a valid download folder before starting collection.".into();
                    } else {
                        let interval = (self.x_scroll_interval * 1000.0).round().clamp(500.0, 5000.0) as u64;
                        self.x_batch_waiting = false;
                        self.x_batch_post_ids.clear();
                        self.x_scanning = true;
                        let _ = webview.evaluate_script(&format!("window.__pictureMobverStart?.({interval}, 10);"));
                    }
                }
            }
            ui.checkbox(&mut self.x_include_quoted, "Include quoted posts");
            ui.label("Scroll interval");
            ui.add(egui::Slider::new(&mut self.x_scroll_interval, 0.05..=5.0).suffix(" s"));
            ui.label("Batch: 10 posts");
        });
        ui.label(format!(
            "Destination: {}",
            self.gallery
                .destination
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "not selected".into())
        ));
        ui.label(&self.x_browser_status);
        let (pending, downloading, completed, failed, unavailable) =
            self.gallery.queue.status_counts_for_source("x");
        ui.label(format!(
            "Posts discovered: {} · Posts with images: {} · Images found: {} · Queue: {} total · {} pending · {} downloading · {} downloaded · {} failed · {} unavailable",
            self.x_provider.captured_post_count(),
            self.x_provider.posts_with_images_count(),
            self.x_provider.captured_image_count(),
            pending + downloading + completed + failed + unavailable,
            pending, downloading, completed, failed, unavailable
        ));
        ui.separator();
        let bounds = ui.available_rect_before_wrap();
        ui.allocate_rect(bounds, egui::Sense::hover());
        #[cfg(windows)]
        self.ensure_x_webview(ctx, frame, bounds);
        #[cfg(not(windows))]
        {
            let _ = frame;
            ui.label("X WebView2 integration is available in the Windows build.");
        }
    }

    #[cfg(windows)]
    fn ensure_x_webview(&mut self, ctx: &egui::Context, frame: &eframe::Frame, bounds: egui::Rect) {
        use wry::WebViewBuilderExtWindows;
        use wry::dpi::{LogicalPosition, LogicalSize};

        let webview_bounds = wry::Rect {
            position: LogicalPosition::new(bounds.min.x as f64, bounds.min.y as f64).into(),
            size: LogicalSize::new(
                bounds.width().max(1.0) as f64,
                bounds.height().max(1.0) as f64,
            )
            .into(),
        };

        if self.x_webview.is_none() {
            let profile_path =
                picturemobver_infrastructure::ensure_app_data_directory().join("XWebView2");
            self.x_web_context = Some(wry::WebContext::new(Some(profile_path)));
            let sender = self.x_capture_tx.clone();
            let repaint_context = ctx.clone();
            let builder = wry::WebViewBuilder::new_with_web_context(
                self.x_web_context
                    .as_mut()
                    .expect("X WebView context must exist"),
            )
            .with_url("https://x.com/home")
            .with_initialization_script(X_CAPTURE_SCRIPT)
            .with_bounds(webview_bounds)
            .with_devtools(true)
            .with_browser_accelerator_keys(true)
            .with_ipc_handler(move |request| {
                if sender.send(request.body().clone()).is_ok() {
                    repaint_context.request_repaint();
                }
            });

            match builder.build_as_child(frame) {
                Ok(webview) => {
                    self.x_webview = Some(webview);
                    self.x_browser_status =
                        "X loaded. Sign in, scroll the feed, then capture visible posts.".into();
                }
                Err(error) => {
                    self.x_browser_status = format!("Could not initialize WebView2: {error}");
                    self.x_web_context = None;
                }
            }
        }

        if let Some(webview) = &self.x_webview {
            let _ = webview.set_bounds(webview_bounds);
            let _ = webview.set_visible(true);
        }
    }

    pub fn start_local_scan(&mut self, ctx: &egui::Context) {
        self.local.start_scan(ctx);
    }

    pub fn open_retouch(&mut self, path: std::path::PathBuf, ctx: &egui::Context) {
        if let Err(error) = self.retouch.open(path, ctx) {
            self.status = format!("Could not open Retouch: {error}");
        }
    }

    fn handle_tray_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            if Some(&event.id) == self.tray_quit_id.as_ref() {
                self.quit_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if Some(&event.id) == self.tray_show_id.as_ref() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        if self.quit_requested || self.tray.is_none() {
            self.save_settings();
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }
}

const X_CAPTURE_SCRIPT: &str = r#"
(() => {
  const seen = window.__pictureMobverSeenPosts || (window.__pictureMobverSeenPosts = new Set());
  let pending = [];
  let timer = null;
  let intervalMs = 1500;
  let batchSize = 10;
  let waiting = false;
  let stopped = true;
  let finished = false;
  let finishSent = false;
  let idleAtBottom = 0;

  const extractVisible = () => {
    const captured = [];
    for (const article of document.querySelectorAll('article')) {
      const anchors = Array.from(article.querySelectorAll('a[href*="/status/"]'))
        .filter(anchor => anchor.closest('article') === article);
      const statusHref = anchors[0]?.getAttribute('href') || '';
      const match = statusHref.match(/\/status\/(\d+)/);
      if (!match || seen.has(match[1])) continue;
      const isQuoted = !!article.parentElement?.closest('article');
      const userText = article.querySelector('[data-testid="User-Name"]')?.innerText || '';
      const author = userText.match(/@[A-Za-z0-9_]+/)?.[0] || '';
      const text = article.querySelector('[data-testid="tweetText"]')?.innerText || '';
      // X changes its internal test IDs frequently. Scan all images owned by this
      // article instead of relying exclusively on [data-testid="tweetPhoto"].
      const mediaUrls = Array.from(article.querySelectorAll('img'))
        .filter(image => image.closest('article') === article)
        .flatMap(image => [image.currentSrc, image.src, image.getAttribute('srcset') || ''])
        .flatMap(value => value.split(',').map(part => part.trim().split(/\\s+/)[0]))
        .filter(url => url && /^https:\/\/pbs\.twimg\.com\/media\//i.test(url));
      const uniqueMediaUrls = Array.from(new Set(mediaUrls));
      seen.add(match[1]);
      captured.push({
        tweetId: match[1],
        postUrl: statusHref.startsWith('http') ? statusHref : 'https://x.com' + statusHref,
        author,
        text,
        isQuoted,
        mediaUrls: uniqueMediaUrls
      });
    }
    return captured;
  };

  const send = value => window.ipc.postMessage(JSON.stringify(value));
  const notifyFinished = () => {
    if (finishSent) return;
    finishSent = true;
    send({ type: 'collector-finished' });
  };
  const flush = () => {
    if (waiting || pending.length === 0) return false;
    const batch = pending.splice(0, batchSize);
    waiting = true;
    send(batch);
    return true;
  };
  const scan = () => {
    const captured = extractVisible();
    pending.push(...captured);
    return captured.length;
  };
  const step = () => {
    if (stopped || waiting || finished) return;
    const added = scan();
    if (pending.length >= batchSize) {
      flush();
      return;
    }
    const atBottom = window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - 8;
    idleAtBottom = atBottom && added === 0 ? idleAtBottom + 1 : 0;
    if (idleAtBottom >= 8) {
      finished = true;
      if (!flush()) notifyFinished();
      return;
    }
    window.scrollBy(0, Math.round(window.innerHeight * 0.65));
    timer = setTimeout(step, intervalMs);
  };

  window.__pictureMobverScan = () => {
    const captured = extractVisible();
    if (captured.length) send(captured);
  };
  window.__pictureMobverContinue = () => {
    if (stopped || !waiting) return;
    waiting = false;
    if (pending.length >= batchSize || (finished && pending.length > 0)) {
      flush();
      return;
    }
    if (finished) {
      notifyFinished();
      return;
    }
    step();
  };
  window.__pictureMobverStart = (interval, size) => {
    window.__pictureMobverStop?.();
    pending = [];
    intervalMs = Math.max(500, Math.min(5000, Number(interval) || 1500));
    batchSize = Math.max(1, Math.min(100, Number(size) || 10));
    waiting = false;
    stopped = false;
    finished = false;
    finishSent = false;
    idleAtBottom = 0;
    step();
  };
  window.__pictureMobverStop = () => {
    stopped = true;
    if (timer) clearTimeout(timer);
    timer = null;
  };
})();
"#;

impl eframe::App for PictureMobverApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        static FIRST_FRAME_LOGGED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !FIRST_FRAME_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            log_startup("first frame rendered; UI is running");
        }
        self.handle_tray_events(ctx);
        self.handle_close(ctx);
        self.drain_x_capture();
        #[cfg(windows)]
        if self.tab != Tab::XBrowser {
            if let Some(webview) = &self.x_webview {
                let _ = webview.set_visible(false);
            }
        }

        egui::TopBottomPanel::top("main_tabs")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::WHITE)
                    .inner_margin(8.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(
                        egui::RichText::new("PICTUREMOBVER")
                            .size(18.0)
                            .color(egui::Color32::from_rgb(20, 20, 20)),
                    );
                    ui.separator();
                    ui.selectable_value(&mut self.tab, Tab::Local, "Local Browser");
                    ui.selectable_value(&mut self.tab, Tab::Gallery, "Gallery Browser");
                    ui.selectable_value(&mut self.tab, Tab::Downloads, "Downloads");
                    ui.selectable_value(&mut self.tab, Tab::Compressor, "Compressor");
                    ui.selectable_value(&mut self.tab, Tab::XBrowser, "X Browser");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Settings").clicked() {
                            self.settings_open = true;
                        }
                        ui.label(
                            egui::RichText::new("UI")
                                .size(10.0)
                                .color(egui::Color32::from_rgb(82, 82, 82)),
                        );
                        let mut scale = self.ui_scale;
                        if ui
                            .add_sized(
                                [90.0, 18.0],
                                egui::Slider::new(&mut scale, 0.8..=1.2).show_value(false),
                            )
                            .changed()
                        {
                            self.ui_scale = scale;
                            ctx.set_zoom_factor(scale);
                            self.save_settings();
                        }
                    });
                });
            });

        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(255, 255, 255))
                    .inner_margin(8.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&self.status)
                            .size(11.0)
                            .color(egui::Color32::from_rgb(65, 65, 65)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(&self.local.file_info)
                                .size(11.0)
                                .color(egui::Color32::from_rgb(82, 82, 82)),
                        );
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(255, 255, 255))
                    .inner_margin(8.0),
            )
            .show(ctx, |ui| match self.tab {
                Tab::Local => self.local_ui(ctx, ui),
                Tab::Gallery => self.gallery_ui(ctx, ui),
                Tab::Downloads => self.downloads_ui(ctx, ui),
                Tab::Compressor => self.compressor.ui(ui, ctx),
                Tab::XBrowser => self.x_browser_ui(ctx, ui, frame),
            });

        self.settings_ui(ctx);
        self.viewer_ui(ctx);
        self.duplicates_ui(ctx);
        self.retouch_ui(ctx);

        if self.local.scanning
            || self.gallery.searching
            || self.gallery.queue_running
            || self.gallery.download_running
            || self.downloads.running
            || self.x_scanning
            || self.x_batch_waiting
            || self.duplicates.scanning
            || self.retouch.saving
            || self.compressor.running
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_settings();
    }
}

/// Where startup diagnostics are written. Release builds use the Windows
/// subsystem, so without this file a launch failure would be completely silent.
fn x_diagnostic_log_path() -> std::path::PathBuf {
    picturemobver_infrastructure::ensure_app_data_directory().join("x-collection.log")
}

fn log_x_diagnostic(message: &str) {
    let path = x_diagnostic_log_path();
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "{} [thread={:?}] {}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_millis())
                .unwrap_or_default(),
            std::thread::current().id(),
            message
        );
    }
}

fn startup_log_path() -> std::path::PathBuf {
    picturemobver_infrastructure::ensure_app_data_directory().join("startup.log")
}

fn log_startup(message: &str) {
    use std::io::Write;
    let path = startup_log_path();
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(
            file,
            "[{}] {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            message
        );
    }
}

fn install_panic_logger() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_startup(&format!("PANIC: {info}"));
        default_hook(info);
    }));
}

fn show_startup_error(message: &str) {
    log_startup(&format!("STARTUP ERROR: {message}"));
    let details = startup_log_path();
    let _ = rfd::MessageDialog::new()
        .set_title("PictureMobver could not start")
        .set_description(format!(
            "{message}\n\nDetails were written to:\n{}",
            details.display()
        ))
        .set_level(rfd::MessageLevel::Error)
        .show();
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = egui::Color32::WHITE;
    visuals.window_fill = egui::Color32::WHITE;
    visuals.extreme_bg_color = egui::Color32::from_rgb(250, 250, 250);
    visuals.faint_bg_color = egui::Color32::from_rgb(248, 248, 248);
    visuals.override_text_color = Some(egui::Color32::BLACK);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(235, 235, 235);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(225, 225, 225);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(210, 210, 210);
    visuals.selection.bg_fill = egui::Color32::from_rgb(190, 215, 245);
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
    });
}

fn create_tray_icon() -> (
    Option<tray_icon::TrayIcon>,
    Option<tray_icon::menu::MenuId>,
    Option<tray_icon::menu::MenuId>,
) {
    use tray_icon::menu::{Menu, MenuItem};
    use tray_icon::{Icon, TrayIconBuilder};

    let menu = Menu::new();
    let show = MenuItem::new("Show PictureMobver", true, None);
    let quit = MenuItem::new("Quit", true, None);
    if menu.append(&show).is_err() || menu.append(&quit).is_err() {
        return (None, None, None);
    }
    let show_id = show.id().clone();
    let quit_id = quit.id().clone();

    let size = 32u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - size as f32 / 2.0;
            let dy = y as f32 - size as f32 / 2.0;
            let inside = dx * dx + dy * dy < (size as f32 * 0.45).powi(2);
            if inside {
                rgba.extend_from_slice(&[76, 154, 255, 255]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    let Ok(icon) = Icon::from_rgba(rgba, size, size) else {
        return (None, None, None);
    };
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("PictureMobver")
        .with_icon(icon)
        .build()
        .ok();
    if tray.is_some() {
        (tray, Some(show_id), Some(quit_id))
    } else {
        (None, None, None)
    }
}

pub fn sources_apply_credentials(
    providers: &[Arc<dyn GallerySourceProvider>],
    api_key: &str,
    user_id: &str,
) {
    picturemobver_infrastructure::sources::apply_rule34_credentials(
        providers,
        (!api_key.trim().is_empty()).then(|| api_key.trim().to_string()),
        (!user_id.trim().is_empty()).then(|| user_id.trim().to_string()),
    );
}

fn main() -> eframe::Result {
    install_panic_logger();
    log_startup("--- PictureMobver starting ---");
    log_startup(&format!("exe: {:?}", std::env::current_exe()));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PictureMobver")
            .with_inner_size([1500.0, 900.0])
            .with_min_inner_size([1050.0, 650.0]),
        ..Default::default()
    };
    log_startup("creating native window (glow renderer)");
    let result = eframe::run_native(
        "PictureMobver",
        options,
        Box::new(|cc| {
            log_startup("window created; building application state");
            Ok(Box::new(PictureMobverApp::new(cc)))
        }),
    );
    match &result {
        Ok(()) => log_startup("event loop exited normally"),
        Err(error) => {
            show_startup_error(&format!(
                "PictureMobver could not open its window.\n\n{error}"
            ));
        }
    }
    result
}
