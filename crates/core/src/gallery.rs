use crate::models::{
    GalleryPost, GallerySearchPage, GallerySearchRequest, ImageAsset, ImagePreview,
    ImageSourceRequest,
};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct DownloadProgress {
    pub bytes_received: i64,
    pub total_bytes: Option<i64>,
    pub bytes_per_second: f64,
    pub source_id: Option<String>,
    pub post_id: Option<i64>,
    pub is_completed: bool,
}

/// A provider-owned media response. The body is a blocking reader.
pub struct MediaResponse {
    pub content: Box<dyn Read + Send>,
    pub status_code: u16,
    pub content_length: Option<i64>,
    pub range_start: Option<i64>,
    pub total_length: Option<i64>,
    pub entity_tag: Option<String>,
    pub last_modified: Option<chrono::DateTime<chrono::Utc>>,
}

/// Searches a remote gallery and resolves preview/original media streams.
///
/// The Rust port uses blocking I/O, so the same trait can be called from a
/// dedicated worker thread. Implementations must be `Send + Sync`.
pub trait GallerySourceProvider: Send + Sync {
    fn source_id(&self) -> &str;
    fn display_name(&self) -> &str;
    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String>;
    fn suggest_tags(&self, prefix: &str) -> Result<Vec<String>, String>;
    fn open_read(&self, media_url: &str) -> Result<Vec<u8>, String>;

    /// Reads an image while enforcing a caller-specific byte ceiling. The default
    /// keeps custom providers working; the built-in HTTP providers override it so
    /// thumbnails, previews, and the full viewer can use different limits.
    fn open_read_limited(&self, media_url: &str, _max_bytes: usize) -> Result<Vec<u8>, String> {
        self.open_read(media_url)
    }

    /// Resolves a gallery post/container into the actual image bytes shown in the viewer.
    /// Providers backed by HTML pages (for example E-Hentai) override this method.
    fn open_viewer_read(&self, post: &GalleryPost, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.open_read_limited(&post.file_url, max_bytes)
    }
    /// Returns the number of individual images in a gallery/container when known.
    fn viewer_media_count(&self, _post: &GalleryPost) -> Result<Option<usize>, String> {
        Ok(Some(1))
    }

    /// Opens one indexed image from a gallery/container. Single-image providers use index zero.
    fn open_viewer_read_at(
        &self, post: &GalleryPost, media_index: usize, max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        if media_index == 0 {
            self.open_viewer_read(post, max_bytes)
        } else {
            Err("This gallery source exposes one viewer image per post.".into())
        }
    }

    /// Returns alternate original URLs to try after the indexed URL fails with 404.
    fn resolve_original_media_urls(&self, _post: &GalleryPost) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn download(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
    ) -> Result<PathBuf, String>;

    /// Opens a media URL, optionally requesting a byte range. Providers that
    /// support resumable transfers override this to preserve response metadata.
    fn open_download(
        &self,
        media_url: &str,
        _offset: i64,
        _entity_tag: Option<&str>,
        _last_modified: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<MediaResponse, String> {
        let bytes = self.open_read(media_url)?;
        let length = bytes.len() as i64;
        Ok(MediaResponse {
            content: Box::new(std::io::Cursor::new(bytes)),
            status_code: 200,
            content_length: Some(length),
            range_start: None,
            total_length: Some(length),
            entity_tag: None,
            last_modified: None,
        })
    }

    fn get_download_file_name(&self, post: &GalleryPost) -> String {
        crate::models::GalleryFileNaming::media_file_name(
            &post.source_id,
            post.id,
            &post.file_extension,
            post.is_sample,
        )
    }
    /// Directory-based providers override this to distinguish complete archives from partial folders.
    fn is_download_directory_complete(&self, _post: &GalleryPost, directory: &Path) -> bool {
        directory.is_dir()
    }

    /// Optional capability for sources whose "post" is a container (E-Hentai).
    fn download_single_image(
        &self,
        _post: &GalleryPost,
        _destination_directory: &Path,
    ) -> Result<PathBuf, String> {
        Err("Source does not support single-image downloads.".into())
    }

    fn supports_single_image(&self) -> bool {
        false
    }

    fn supports_resumable_transfer(&self) -> bool {
        false
    }

    fn download_resumable(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        self.download_with_progress(post, destination_directory, progress)
    }

    fn download_with_progress(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        _progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        self.download(post, destination_directory)
    }
    /// Allows long-running container downloads to stop safely at provider-defined checkpoints.
    fn download_with_progress_cancellable(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PathBuf, String> {
        if cancelled() {
            return Err("Paused.".into());
        }
        if self.supports_resumable_transfer() {
            self.download_resumable(post, destination_directory, progress)
        } else {
            self.download_with_progress(post, destination_directory, progress)
        }
    }

    /// Applies provider-specific credentials (Rule34 API key/user id).
    fn set_credentials(&self, _api_key: Option<String>, _user_id: Option<String>) {}

    /// Human-readable endpoint used by the UI.
    fn base_url(&self) -> &str {
        ""
    }
}

/// Provides images from a local folder or another source.
pub trait ImageSourceProvider: Send + Sync {
    fn provider_id(&self) -> &str;

    /// Enumerates sources as a stream. The callback is invoked for each asset so the
    /// UI can render the first results without a complete recursive scan.
    fn enumerate(
        &self,
        request: &ImageSourceRequest,
        callback: &mut dyn FnMut(ImageAsset),
    ) -> Result<(), String>;

    fn open_read(&self, asset: &ImageAsset) -> Result<Vec<u8>, String>;
}

/// Decodes a bounded preview without exposing a GUI-framework bitmap to the domain.
pub trait ImagePreviewProvider: Send + Sync {
    fn load(
        &self,
        asset: &ImageAsset,
        max_width: u32,
        max_height: u32,
    ) -> Result<ImagePreview, String>;
}

pub type ProviderMap = Vec<Arc<dyn GallerySourceProvider>>;

#[derive(Default, Clone)]
pub struct GallerySourceProviderRegistry {
    providers: Vec<Arc<dyn GallerySourceProvider>>,
}

impl GallerySourceProviderRegistry {
    pub fn new(providers: Vec<Arc<dyn GallerySourceProvider>>) -> Result<Self, String> {
        let mut seen = std::collections::HashSet::new();
        for provider in &providers {
            if !seen.insert(provider.source_id().to_ascii_lowercase()) {
                return Err(format!(
                    "Gallery source '{}' is registered more than once.",
                    provider.source_id()
                ));
            }
        }
        Ok(Self { providers })
    }

    pub fn get_required(&self, source_id: &str) -> Result<Arc<dyn GallerySourceProvider>, String> {
        self.providers
            .iter()
            .find(|provider| provider.source_id().eq_ignore_ascii_case(source_id))
            .cloned()
            .ok_or_else(|| format!("Gallery source '{source_id}' is not registered."))
    }

    pub fn providers(&self) -> &[Arc<dyn GallerySourceProvider>] {
        &self.providers
    }

    pub fn source_ids(&self) -> Vec<String> {
        self.providers
            .iter()
            .map(|provider| provider.source_id().to_string())
            .collect()
    }
}

#[derive(Default, Clone)]
pub struct ImageSourceProviderRegistry {
    providers: Vec<Arc<dyn ImageSourceProvider>>,
}

impl ImageSourceProviderRegistry {
    pub fn new(providers: Vec<Arc<dyn ImageSourceProvider>>) -> Result<Self, String> {
        let mut seen = std::collections::HashSet::new();
        for provider in &providers {
            if !seen.insert(provider.provider_id().to_ascii_lowercase()) {
                return Err(format!(
                    "Image source '{}' is registered more than once.",
                    provider.provider_id()
                ));
            }
        }
        Ok(Self { providers })
    }

    pub fn get_required(&self, provider_id: &str) -> Result<Arc<dyn ImageSourceProvider>, String> {
        self.providers
            .iter()
            .find(|provider| provider.provider_id().eq_ignore_ascii_case(provider_id))
            .cloned()
            .ok_or_else(|| format!("Image source '{provider_id}' is not registered."))
    }

    pub fn providers(&self) -> &[Arc<dyn ImageSourceProvider>] {
        &self.providers
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostDownloadAttempt {
    pub attempt: u32,
    pub max_attempts: u32,
    pub previous_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostDownloadResult {
    pub succeeded: bool,
    pub file_path: Option<PathBuf>,
    pub attempts: u32,
    pub error: Option<String>,
}

impl PostDownloadResult {
    pub fn is_reduced_quality(&self) -> bool {
        self.succeeded
            && crate::models::GalleryFileNaming::is_sample_file(self.file_path.as_deref())
    }
}
