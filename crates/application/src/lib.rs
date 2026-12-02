use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider, PostDownloadAttempt, PostDownloadResult,
    PostDownloadResult as _PostDownloadResult, GallerySourceProviderRegistry,
    ImageSourceProviderRegistry,
};
use picturemobver_core::models::{
    GalleryFileNaming, GalleryPost, GallerySearchRequest, ImageAsset, ImageSourceRequest,
};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub mod gallery {
    pub use picturemobver_core::gallery::{
        DownloadProgress, GallerySourceProvider, PostDownloadAttempt, PostDownloadResult,
    };
}

pub mod sources {
    pub use picturemobver_core::gallery::{
        GallerySourceProviderRegistry, ImageSourceProviderRegistry,
    };
}

/// Downloads exactly one post. No queue, no concurrency slots, no background workers:
/// the caller takes a post, waits for this to finish, then moves to the next one.
pub struct SequentialPostDownloader {
    pub max_attempts: u32,
    pub retry_delay: Duration,
    pub attempt_timeout: Duration,
}

impl Default for SequentialPostDownloader {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            retry_delay: Duration::from_secs(1),
            attempt_timeout: Duration::from_secs(15 * 60),
        }
    }
}

impl SequentialPostDownloader {
    pub fn new(
        max_attempts: u32,
        retry_delay: Duration,
        attempt_timeout: Duration,
    ) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            retry_delay,
            attempt_timeout,
        }
    }

    pub fn download(
        &self,
        provider: &Arc<dyn GallerySourceProvider>,
        post: &GalleryPost,
        destination_directory: &Path,
        mut progress: Option<&mut dyn FnMut(PostDownloadAttempt)>,
        transfer_progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> PostDownloadResult {
        let mut last_error: Option<String> = None;
        let mut transfer_progress = transfer_progress;

        for attempt in 1..=self.max_attempts {
            if let Some(callback) = progress.as_deref_mut() {
                callback(PostDownloadAttempt {
                    attempt,
                    max_attempts: self.max_attempts,
                    previous_error: last_error.clone(),
                });
            }

            let result = if provider.supports_single_image() {
                provider.download_single_image(post, destination_directory)
            } else if provider.supports_resumable_transfer() {
                provider.download_resumable(
                    post,
                    destination_directory,
                    transfer_progress
                        .as_deref_mut()
                        .map(|callback| callback as &mut dyn FnMut(DownloadProgress)),
                )
            } else {
                provider.download_with_progress(
                    post,
                    destination_directory,
                    transfer_progress
                        .as_deref_mut()
                        .map(|callback| callback as &mut dyn FnMut(DownloadProgress)),
                )
            };

            match result {
                Ok(path) => {
                    return PostDownloadResult {
                        succeeded: true,
                        file_path: Some(path),
                        attempts: attempt,
                        error: None,
                    };
                }
                Err(error) => last_error = Some(error),
            }

            if attempt < self.max_attempts {
                std::thread::sleep(self.retry_delay);
            }
        }

        PostDownloadResult {
            succeeded: false,
            file_path: None,
            attempts: self.max_attempts,
            error: last_error,
        }
    }
}

/// Application use case for enumerating an image source without materializing it.
pub struct StreamImageCatalog {
    providers: ImageSourceProviderRegistry,
}

impl StreamImageCatalog {
    pub fn new(providers: ImageSourceProviderRegistry) -> Self {
        Self { providers }
    }

    pub fn execute(
        &self,
        request: &ImageSourceRequest,
        callback: &mut dyn FnMut(ImageAsset),
    ) -> Result<(), String> {
        let provider_id = request
            .source_id
            .split_once(':')
            .map(|(prefix, _)| prefix)
            .unwrap_or(&request.source_id);
        self.providers
            .get_required(provider_id)?
            .enumerate(request, callback)
    }
}

pub fn gallery_file_name(post: &GalleryPost, sample: bool) -> String {
    GalleryFileNaming::media_file_name(
        &post.source_id,
        post.id,
        &post.file_extension,
        sample,
    )
}

/// A convenience wrapper used by the UI when it wants the provider registry and
/// the sequential downloader together.
pub struct GalleryDownloadService {
    pub providers: GallerySourceProviderRegistry,
    pub downloader: SequentialPostDownloader,
}

impl GalleryDownloadService {
    pub fn new(providers: GallerySourceProviderRegistry) -> Self {
        Self {
            providers,
            downloader: SequentialPostDownloader::default(),
        }
    }

    pub fn search(
        &self,
        source_id: &str,
        request: &GallerySearchRequest,
    ) -> Result<picturemobver_core::models::GallerySearchPage, String> {
        self.providers.get_required(source_id)?.search(request)
    }

    pub fn download_post(
        &self,
        source_id: &str,
        post: &GalleryPost,
        destination: &Path,
    ) -> PostDownloadResult {
        match self.providers.get_required(source_id) {
            Ok(provider) => self
                .downloader
                .download(&provider, post, destination, None, None),
            Err(error) => PostDownloadResult {
                succeeded: false,
                file_path: None,
                attempts: 0,
                error: Some(error),
            },
        }
    }
}

// Keep the imported alias used by downstream code without warnings.
const _: fn() = || {
    let _ = std::mem::size_of::<_PostDownloadResult>;
};

#[cfg(test)]
mod tests {
    use super::*;
    use picturemobver_core::models::{GallerySearchPage, GallerySearchRequest};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn post() -> GalleryPost {
        GalleryPost {
            source_id: "fake".into(),
            id: 1,
            preview_url: "https://example.test/p.jpg".into(),
            file_url: "https://example.test/f.jpg".into(),
            tags: Vec::new(),
            width: None,
            height: None,
            file_size: None,
            rating: None,
            file_extension: ".jpg".into(),
            sample_url: None,
            is_sample: false,
        }
    }

    struct FakeProvider {
        calls: AtomicUsize,
        fail_until: usize,
        result: &'static str,
        error: &'static str,
    }

    impl FakeProvider {
        fn new(fail_until: usize, result: &'static str, error: &'static str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail_until,
                result,
                error,
            }
        }
    }

    impl GallerySourceProvider for FakeProvider {
        fn source_id(&self) -> &str {
            "fake"
        }

        fn display_name(&self) -> &str {
            "Fake"
        }

        fn search(&self, _request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
            Err("not supported".into())
        }

        fn suggest_tags(&self, _prefix: &str) -> Result<Vec<String>, String> {
            Err("not supported".into())
        }

        fn open_read(&self, _media_url: &str) -> Result<Vec<u8>, String> {
            Err("not supported".into())
        }

        fn download(&self, _post: &GalleryPost, _destination: &Path) -> Result<PathBuf, String> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call < self.fail_until {
                Err(self.error.into())
            } else {
                Ok(PathBuf::from(self.result))
            }
        }
    }

    struct SingleImageProvider {
        calls: AtomicUsize,
    }

    impl GallerySourceProvider for SingleImageProvider {
        fn source_id(&self) -> &str {
            "fake"
        }

        fn display_name(&self) -> &str {
            "Fake"
        }

        fn search(&self, _request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
            Err("not supported".into())
        }

        fn suggest_tags(&self, _prefix: &str) -> Result<Vec<String>, String> {
            Err("not supported".into())
        }

        fn open_read(&self, _media_url: &str) -> Result<Vec<u8>, String> {
            Err("not supported".into())
        }

        fn download(&self, _post: &GalleryPost, _destination: &Path) -> Result<PathBuf, String> {
            Ok(PathBuf::from("whole-gallery"))
        }

        fn supports_single_image(&self) -> bool {
            true
        }

        fn download_single_image(
            &self,
            _post: &GalleryPost,
            _destination: &Path,
        ) -> Result<PathBuf, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(PathBuf::from("single-image"))
        }
    }

    fn downloader() -> SequentialPostDownloader {
        SequentialPostDownloader::new(5, Duration::ZERO, Duration::from_secs(5))
    }

    #[test]
    fn retries_until_the_download_succeeds() {
        let provider: Arc<dyn GallerySourceProvider> =
            Arc::new(FakeProvider::new(3, "file.jpg", "temporary failure"));

        let result = downloader().download(&provider, &post(), Path::new("dest"), None, None);

        assert!(result.succeeded);
        assert_eq!(result.file_path, Some(PathBuf::from("file.jpg")));
        assert_eq!(result.attempts, 3);
    }

    #[test]
    fn gives_up_after_five_attempts_and_reports_the_error() {
        let concrete = Arc::new(FakeProvider::new(usize::MAX, "file.jpg", "HTTP 404"));
        let provider: Arc<dyn GallerySourceProvider> = concrete.clone();

        let result = downloader().download(&provider, &post(), Path::new("dest"), None, None);

        assert!(!result.succeeded);
        assert_eq!(concrete.calls.load(Ordering::SeqCst), 5);
        assert_eq!(result.attempts, 5);
        assert_eq!(result.error.as_deref(), Some("HTTP 404"));
    }

    #[test]
    fn single_image_providers_download_one_image_instead_of_the_whole_post() {
        let concrete = Arc::new(SingleImageProvider {
            calls: AtomicUsize::new(0),
        });
        let provider: Arc<dyn GallerySourceProvider> = concrete.clone();

        let result = downloader().download(&provider, &post(), Path::new("dest"), None, None);

        assert_eq!(result.file_path, Some(PathBuf::from("single-image")));
        assert_eq!(concrete.calls.load(Ordering::SeqCst), 1);
    }
}
