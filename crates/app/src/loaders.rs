use crossbeam_channel::{bounded, Receiver, Sender};
use image::{GenericImageView, RgbaImage};
use picturemobver_core::gallery::{GallerySourceProvider, ImageSourceProvider};
use picturemobver_core::models::ImagePreview;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub enum LoadSource {
    File(PathBuf),
    Remote(Arc<dyn GallerySourceProvider>, String),
    GalleryPost(Arc<dyn GallerySourceProvider>, picturemobver_core::models::GalleryPost, usize),
}

#[derive(Clone)]
pub enum LoadRequest {
    Preview {
        key: String,
        source: LoadSource,
        max_width: u32,
        max_height: u32,
        max_bytes: usize,
    },
    Viewer {
        key: String,
        source: LoadSource,
        max_width: u32,
        max_height: u32,
        max_bytes: usize,
    },
    Raw {
        key: String,
        source: LoadSource,
    },
}

pub struct RawImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct LoadedImage {
    pub key: String,
    pub kind: LoadedKind,
    pub media_count: Option<usize>,
}

pub enum LoadedKind {
    Preview(ImagePreview),
    ViewerStatic { preview: ImagePreview, original_bytes: Vec<u8> },
    Animated {
        width: u32,
        height: u32,
        frames: Vec<(ImagePreview, u32)>,
        original_bytes: Vec<u8>,
    },
    Raw(RawImage),
    Error(String),
}

pub struct ImageLoader {
    request_tx: Sender<LoadRequest>,
    result_rx: Receiver<LoadedImage>,
}

impl ImageLoader {
    pub fn new(workers: usize) -> Self {
        // Keep queued work bounded. A full queue rejects new prefetch requests
        // instead of allowing thousands of stale thumbnails to accumulate.
        let (request_tx, request_rx) = bounded::<LoadRequest>((workers.max(1) * 16).max(32));
        let (result_tx, result_rx) = bounded::<LoadedImage>(256);
        for _ in 0..workers.max(1) {
            let request_rx = request_rx.clone();
            let result_tx = result_tx.clone();
            std::thread::spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    let loaded = process(request);
                    if result_tx.send(loaded).is_err() {
                        break;
                    }
                }
            });
        }
        Self {
            request_tx,
            result_rx,
        }
    }

    /// Queues work without blocking the UI thread. Returns false when backpressure
    /// is active so the caller can release its pending marker and retry later.
    pub fn request(&self, request: LoadRequest) -> bool {
        self.request_tx.try_send(request).is_ok()
    }

    pub fn try_recv(&self) -> Option<LoadedImage> {
        self.result_rx.try_recv().ok()
    }
}

fn process(request: LoadRequest) -> LoadedImage {
    match request {
        LoadRequest::Preview {
            key,
            source,
            max_width,
            max_height,
            max_bytes,
        } => {
            // Remote thumbnails mirror the C# pipeline: up to three attempts with
            // linear back-off. Local files decode once.
            let is_remote = matches!(&source, LoadSource::Remote(..));
            let attempts = if is_remote { 3 } else { 1 };
            let mut last_error = String::new();
            let mut loaded = None;
            for attempt in 1..=attempts {
                match read_source(&source, max_bytes) {
                    Ok(bytes) => match decode_preview(&bytes, max_width, max_height) {
                        Ok(preview) => {
                            loaded = Some(LoadedKind::Preview(preview));
                            break;
                        }
                        Err(error) => last_error = error,
                    },
                    Err(error) => last_error = error,
                }
                if attempt < attempts {
                    std::thread::sleep(std::time::Duration::from_millis(500 * attempt as u64));
                }
            }
            LoadedImage {
                key,
                kind: loaded.unwrap_or(LoadedKind::Error(last_error)),
                media_count: None,
            }
        }
        LoadRequest::Viewer {
            key,
            source,
            max_width,
            max_height,
            max_bytes,
        } => {
            let media_count = match &source {
                LoadSource::GalleryPost(provider, post, _) =>
                    provider.viewer_media_count(post).ok().flatten(),
                _ => None,
            };
            let mut last_error = String::new();
            let mut loaded_kind = None;
            for attempt in 1..=3 {
                match read_source(&source, max_bytes) {
                    Ok(bytes) => match crate::loaders::decode_viewer(&bytes, max_width, max_height) {
                        Ok(kind) => {
                            loaded_kind = Some(kind);
                            break;
                        }
                        Err(error) => last_error = error,
                    },
                    Err(error) => {
                        last_error = error;
                        if is_permanent_viewer_error(&last_error) {
                            break;
                        }
                    }
                }
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(400 * attempt as u64));
                }
            }
            LoadedImage {
                key,
                kind: loaded_kind.unwrap_or(LoadedKind::Error(last_error)),
                media_count,
            }
        },
        LoadRequest::Raw { key, source } => match read_source(&source, 512 * 1024 * 1024) {
            Ok(bytes) => match decode_raw(&bytes) {
                Ok(raw) => LoadedImage {
                    key,
                    kind: LoadedKind::Raw(raw),
                    media_count: None,
                },
                Err(error) => LoadedImage {
                    key,
                    kind: LoadedKind::Error(error),
                    media_count: None,
                },
            },
            Err(error) => LoadedImage {
                key,
                kind: LoadedKind::Error(error),
                media_count: None,
            },
        },
    }
}

fn is_permanent_viewer_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("404")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("exceeds")
        || lower.contains("512 mb")
}

fn read_source(source: &LoadSource, max_bytes: usize) -> Result<Vec<u8>, String> {
    let bytes = match source {
        LoadSource::File(path) => fs::read(path).map_err(|error| error.to_string())?,
        LoadSource::Remote(provider, url) => provider.open_read_limited(url, max_bytes)?,
        LoadSource::GalleryPost(provider, post, media_index) => provider.open_viewer_read_at(post, *media_index, max_bytes)?,
    };
    if bytes.len() > max_bytes {
        return Err(format!(
            "Image response exceeds {} MB.",
            max_bytes / 1024 / 1024
        ));
    }
    if bytes.is_empty() {
        return Err("The image server returned an empty response.".into());
    }
    Ok(bytes)
}

fn decode_preview(bytes: &[u8], max_width: u32, max_height: u32) -> Result<ImagePreview, String> {
    picturemobver_infrastructure::imaging::ImagePreviewProviderImpl::load_from_bytes(
        bytes,
        max_width,
        max_height,
        "image",
    )
}

fn decode_viewer(bytes: &[u8], max_width: u32, max_height: u32) -> Result<LoadedKind, String> {
    if let Some(animated) =
        picturemobver_infrastructure::imaging::AnimatedImageDecoder::decode(bytes)?
    {
        let (width, height) = (animated.width, animated.height);
        let scale = (max_width as f64 / width as f64)
            .min(max_height as f64 / height as f64)
            .min(1.0);
        let target_width = ((width as f64 * scale).round() as u32).max(1);
        let target_height = ((height as f64 * scale).round() as u32).max(1);
        let mut frames = Vec::new();
        for frame in animated.frames {
            let rgba: RgbaImage = if target_width == width && target_height == height {
                frame.rgba
            } else {
                image::imageops::resize(
                    &frame.rgba,
                    target_width,
                    target_height,
                    image::imageops::FilterType::Triangle,
                )
            };
            let row_bytes = target_width as usize * 4;
            frames.push((
                ImagePreview {
                    width: target_width,
                    height: target_height,
                    row_bytes,
                    pixels: rgba.into_raw(),
                },
                frame.duration_ms,
            ));
        }
        return Ok(LoadedKind::Animated {
            width: target_width,
            height: target_height,
            frames,
            original_bytes: bytes.to_vec(),
        });
    }
    let preview = decode_preview(bytes, max_width, max_height)?;
    Ok(LoadedKind::ViewerStatic { preview, original_bytes: bytes.to_vec() })
}

fn decode_raw(bytes: &[u8]) -> Result<RawImage, String> {
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let (width, height) = image.dimensions();
    Ok(RawImage {
        width,
        height,
        rgba: image.to_rgba8().into_raw(),
    })
}

#[allow(dead_code)]
pub fn color_image(preview: &ImagePreview) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied(
        [preview.width as usize, preview.height as usize],
        &preview.pixels,
    )
}

#[allow(dead_code)]
pub fn asset_source(asset: &picturemobver_core::models::ImageAsset) -> Option<LoadSource> {
    asset.local_path.clone().map(LoadSource::File)
}

#[allow(dead_code)]
pub fn provider_source(
    provider: Arc<dyn ImageSourceProvider>,
    asset: picturemobver_core::models::ImageAsset,
) -> LoadSource {
    // The local provider is the only image-source provider in the desktop app; keep
    // this helper for future remote catalog implementations.
    let _ = provider;
    asset
        .local_path
        .clone()
        .map(LoadSource::File)
        .unwrap_or_else(|| LoadSource::File(PathBuf::new()))
}
