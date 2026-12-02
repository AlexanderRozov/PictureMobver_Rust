use chrono::{DateTime, Utc};
use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider,
};
use picturemobver_core::models::GalleryPost;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const BUFFER_SIZE: usize = 256 * 1024;
const CHECKPOINT_INTERVAL_BYTES: i64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferCheckpoint {
    pub source_id: String,
    pub post_id: i64,
    pub url: String,
    pub entity_tag: Option<String>,
    pub last_modified: Option<DateTime<Utc>>,
    pub total_length: Option<i64>,
}

/// Shared, provider-agnostic resumable file transfer. A stable .part file and an
/// atomically replaced sidecar checkpoint survive process termination.
pub struct ResumableMediaTransferService;

impl ResumableMediaTransferService {
    pub fn download(
        provider: &dyn GallerySourceProvider,
        post: &GalleryPost,
        destination_directory: &Path,
        mut progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        fs::create_dir_all(destination_directory).map_err(|error| error.to_string())?;
        let file_name = Path::new(&provider.get_download_file_name(post))
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .ok_or_else(|| "The provider returned an invalid media file name.".to_string())?;
        let destination = destination_directory.join(file_name);
        if destination.exists() {
            return Ok(destination);
        }

        let part_path = PathBuf::from(format!("{}.part", destination.display()));
        let checkpoint_path = PathBuf::from(format!("{}.json", part_path.display()));
        let media_uri = post.file_url.clone();
        if !media_uri.starts_with("https://") {
            return Err(format!(
                "Danbooru post #{} has no downloadable HTTPS media URL.",
                post.id
            ));
        }

        let mut checkpoint = read_checkpoint(&checkpoint_path);
        let mut offset = 0i64;
        if part_path.exists() {
            let actual_length = fs::metadata(&part_path).map(|meta| meta.len() as i64).unwrap_or(0);
            let can_resume = actual_length > 0
                && checkpoint.as_ref().is_some_and(|checkpoint| {
                    checkpoint.source_id == post.source_id
                        && checkpoint.post_id == post.id
                        && checkpoint.url == media_uri
                        && (checkpoint.entity_tag.is_some() || checkpoint.last_modified.is_some())
                });
            if can_resume {
                offset = actual_length;
            } else {
                delete_partial(&part_path, &checkpoint_path);
            }
        } else {
            let _ = fs::remove_file(&checkpoint_path);
        }

        let mut restarted = false;
        loop {
            let response = provider.open_download(
                &media_uri,
                offset,
                if offset > 0 {
                    checkpoint.as_ref().and_then(|value| value.entity_tag.as_deref())
                } else {
                    None
                },
                if offset > 0 {
                    checkpoint.as_ref().and_then(|value| value.last_modified)
                } else {
                    None
                },
            )?;

            if response.status_code == 404 {
                return Err(format!("Media not found: {media_uri}"));
            }

            if offset > 0 && response.status_code == 416 {
                if checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| {
                        checkpoint.total_length == Some(offset)
                            && validators_match(checkpoint, &response)
                    })
                {
                    return finalize(&part_path, &checkpoint_path, &destination, offset);
                }
                if restarted {
                    return Err("The media server rejected the byte range twice.".into());
                }
                delete_partial(&part_path, &checkpoint_path);
                checkpoint = None;
                offset = 0;
                restarted = true;
                continue;
            }

            let mut append = offset > 0
                && response.status_code == 206
                && response.range_start == Some(offset)
                && checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| validators_match(checkpoint, &response));

            if offset > 0 && !append {
                if response.status_code == 206 {
                    if restarted {
                        return Err("The media server returned an invalid byte range twice.".into());
                    }
                    delete_partial(&part_path, &checkpoint_path);
                    checkpoint = None;
                    offset = 0;
                    restarted = true;
                    continue;
                }
                if response.status_code >= 400 {
                    return Err(format!(
                        "Media range request failed with HTTP {}.",
                        response.status_code
                    ));
                }
                if response.status_code != 200 {
                    return Err(format!(
                        "Unexpected HTTP status {} for media range.",
                        response.status_code
                    ));
                }
                if restarted {
                    return Err("The media server did not honor the requested byte range.".into());
                }
                delete_partial(&part_path, &checkpoint_path);
                offset = 0;
                append = false;
            } else if offset == 0 && response.status_code != 200 {
                if response.status_code >= 400 {
                    return Err(format!("Media request failed with HTTP {}.", response.status_code));
                }
                return Err(format!(
                    "Unexpected HTTP status {} for a full media request.",
                    response.status_code
                ));
            }

            let start_offset = if append { offset } else { 0 };
            let total_length = response.total_length.or_else(|| {
                response
                    .content_length
                    .map(|length| start_offset + length)
                    .or(if post.is_sample { None } else { post.file_size })
            });
            let current_checkpoint = TransferCheckpoint {
                source_id: post.source_id.clone(),
                post_id: post.id,
                url: media_uri.clone(),
                entity_tag: response.entity_tag.clone(),
                last_modified: response.last_modified,
                total_length,
            };
            write_checkpoint(&checkpoint_path, &current_checkpoint)?;

            let mut file = if append {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&part_path)
                    .map_err(|error| error.to_string())?
            } else {
                fs::File::create(&part_path).map_err(|error| error.to_string())?
            };
            let mut reader = response.content;
            let mut buffer = vec![0u8; BUFFER_SIZE];
            let mut received = start_offset;
            let mut last_checkpoint = received;
            let started = Instant::now();
            if let Some(callback) = progress.as_deref_mut() {
                callback(DownloadProgress {
                    bytes_received: start_offset,
                    total_bytes: total_length,
                    bytes_per_second: 0.0,
                    source_id: Some(post.source_id.clone()),
                    post_id: Some(post.id),
                    is_completed: false,
                });
            }

            loop {
                let read = reader.read(&mut buffer).map_err(|error| error.to_string())?;
                if read == 0 {
                    break;
                }
                file.write_all(&buffer[..read])
                    .map_err(|error| error.to_string())?;
                received += read as i64;
                if received - last_checkpoint >= CHECKPOINT_INTERVAL_BYTES {
                    file.flush().map_err(|error| error.to_string())?;
                    write_checkpoint(&checkpoint_path, &current_checkpoint)?;
                    last_checkpoint = received;
                }
                if let Some(callback) = progress.as_deref_mut() {
                    callback(DownloadProgress {
                        bytes_received: received,
                        total_bytes: total_length,
                        bytes_per_second: received as f64
                            / started.elapsed().as_secs_f64().max(0.001),
                        source_id: Some(post.source_id.clone()),
                        post_id: Some(post.id),
                        is_completed: false,
                    });
                }
            }
            file.flush().map_err(|error| error.to_string())?;
            drop(file);
            write_checkpoint(&checkpoint_path, &current_checkpoint)?;

            let actual_length = fs::metadata(&part_path)
                .map(|meta| meta.len() as i64)
                .unwrap_or(0);
            if actual_length == 0 {
                return Err("The media server returned an empty file.".into());
            }
            if let Some(total) = total_length {
                if total > 0 && actual_length != total {
                    return Err(format!(
                        "Incomplete media transfer: received {actual_length} of {total} bytes."
                    ));
                }
            }
            let final_path = finalize(&part_path, &checkpoint_path, &destination, actual_length)?;
            if let Some(callback) = progress.as_deref_mut() {
                callback(DownloadProgress {
                    bytes_received: actual_length,
                    total_bytes: Some(total_length.unwrap_or(actual_length)),
                    bytes_per_second: actual_length as f64
                        / started.elapsed().as_secs_f64().max(0.001),
                    source_id: Some(post.source_id.clone()),
                    post_id: Some(post.id),
                    is_completed: true,
                });
            }
            return Ok(final_path);
        }
    }
}

fn validators_match(
    checkpoint: &TransferCheckpoint,
    response: &picturemobver_core::gallery::MediaResponse,
) -> bool {
    if is_strong_entity_tag(checkpoint.entity_tag.as_deref()) {
        return checkpoint.entity_tag == response.entity_tag;
    }
    checkpoint.last_modified.is_some() && checkpoint.last_modified == response.last_modified
}

fn is_strong_entity_tag(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty() && !value.starts_with("W/"))
}

fn finalize(
    part_path: &Path,
    checkpoint_path: &Path,
    destination: &Path,
    length: i64,
) -> Result<PathBuf, String> {
    let actual = fs::metadata(part_path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    if !part_path.exists() || actual != length {
        return Err("The partial file changed before finalization.".into());
    }
    if destination.exists() {
        let _ = fs::remove_file(part_path);
    } else {
        fs::rename(part_path, destination).map_err(|error| error.to_string())?;
    }
    let _ = fs::remove_file(checkpoint_path);
    Ok(destination.to_path_buf())
}

fn read_checkpoint(path: &Path) -> Option<TransferCheckpoint> {
    let bytes = fs::read(path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(checkpoint) => Some(checkpoint),
        Err(_) => {
            let _ = fs::remove_file(path);
            None
        }
    }
}

fn write_checkpoint(path: &Path, checkpoint: &TransferCheckpoint) -> Result<(), String> {
    let temporary = PathBuf::from(format!(
        "{}.{}.tmp",
        path.display(),
        std::process::id()
    ));
    let json = serde_json::to_vec(checkpoint).map_err(|error| error.to_string())?;
    {
        let mut file = fs::File::create(&temporary).map_err(|error| error.to_string())?;
        file.write_all(&json).map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())?;
    }
    fs::rename(&temporary, path).map_err(|error| error.to_string())?;
    Ok(())
}

fn delete_partial(part_path: &Path, checkpoint_path: &Path) {
    let _ = fs::remove_file(part_path);
    let _ = fs::remove_file(checkpoint_path);
}

/// A tiny helper used by tests and for manual partial-file repair.
pub fn truncate_partial(path: &Path, length: u64) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(length)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use picturemobver_core::gallery::MediaResponse;
    use picturemobver_core::models::{GallerySearchPage, GallerySearchRequest};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    const PAYLOAD: &[u8] = b"0123456789abcdef";

    struct InterruptingReader {
        chunk: Vec<u8>,
        sent: bool,
    }

    impl Read for InterruptingReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.sent {
                self.sent = true;
                let count = buffer.len().min(self.chunk.len());
                buffer[..count].copy_from_slice(&self.chunk[..count]);
                return Ok(count);
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "simulated connection drop",
            ))
        }
    }

    struct FakeResumableProvider {
        payload: Vec<u8>,
        ignore_range: bool,
        requests: AtomicUsize,
        offsets: Mutex<Vec<i64>>,
    }

    impl FakeResumableProvider {
        fn new(ignore_range: bool) -> Self {
            Self {
                payload: PAYLOAD.to_vec(),
                ignore_range,
                requests: AtomicUsize::new(0),
                offsets: Mutex::new(Vec::new()),
            }
        }

        fn offsets(&self) -> Vec<i64> {
            self.offsets.lock().unwrap().clone()
        }
    }

    impl GallerySourceProvider for FakeResumableProvider {
        fn source_id(&self) -> &str {
            "fake"
        }

        fn display_name(&self) -> &str {
            "Fake"
        }

        fn search(&self, _request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
            Ok(GallerySearchPage::new(Vec::new(), 1, false))
        }

        fn suggest_tags(&self, _prefix: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }

        fn open_read(&self, _media_url: &str) -> Result<Vec<u8>, String> {
            Err("not used".into())
        }

        fn download(&self, _post: &GalleryPost, _destination: &Path) -> Result<PathBuf, String> {
            Err("not used".into())
        }

        fn supports_resumable_transfer(&self) -> bool {
            true
        }

        fn open_download(
            &self,
            _media_url: &str,
            offset: i64,
            entity_tag: Option<&str>,
            _last_modified: Option<DateTime<Utc>>,
        ) -> Result<MediaResponse, String> {
            self.offsets.lock().unwrap().push(offset);
            let request = self.requests.fetch_add(1, Ordering::SeqCst);
            if request == 0 {
                let content = Box::new(InterruptingReader {
                    chunk: self.payload[..4].to_vec(),
                    sent: false,
                });
                return Ok(MediaResponse {
                    content,
                    status_code: 200,
                    content_length: Some(self.payload.len() as i64),
                    range_start: None,
                    total_length: None,
                    entity_tag: Some("\"test-etag\"".into()),
                    last_modified: None,
                });
            }

            assert_eq!(offset, 4);
            assert_eq!(entity_tag, Some("\"test-etag\""));
            if self.ignore_range {
                return Ok(MediaResponse {
                    content: Box::new(Cursor::new(self.payload.clone())),
                    status_code: 200,
                    content_length: Some(self.payload.len() as i64),
                    range_start: None,
                    total_length: None,
                    entity_tag: Some("\"test-etag\"".into()),
                    last_modified: None,
                });
            }
            Ok(MediaResponse {
                content: Box::new(Cursor::new(self.payload[4..].to_vec())),
                status_code: 206,
                content_length: Some((self.payload.len() - 4) as i64),
                range_start: Some(4),
                total_length: Some(self.payload.len() as i64),
                entity_tag: Some("\"test-etag\"".into()),
                last_modified: None,
            })
        }
    }

    fn post(id: i64) -> GalleryPost {
        GalleryPost {
            source_id: "fake".into(),
            id,
            preview_url: "https://example.test/preview.jpg".into(),
            file_url: "https://example.test/file.bin".into(),
            tags: Vec::new(),
            width: Some(16),
            height: Some(1),
            file_size: Some(PAYLOAD.len() as i64),
            rating: Some("s".into()),
            file_extension: ".bin".into(),
            sample_url: None,
            is_sample: false,
        }
    }

    fn temp_directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "picturemobver-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn resumes_from_last_persisted_byte_when_range_and_validator_match() {
        let directory = temp_directory("resume");
        let provider = FakeResumableProvider::new(false);
        let post = post(42);

        let first = ResumableMediaTransferService::download(&provider, &post, &directory, None);
        assert!(first.is_err());

        let final_path =
            ResumableMediaTransferService::download(&provider, &post, &directory, None).unwrap();

        assert_eq!(fs::read(&final_path).unwrap(), PAYLOAD);
        assert_eq!(provider.offsets(), vec![0, 4]);
        assert!(!PathBuf::from(format!("{}.part", final_path.display())).exists());
        assert!(!PathBuf::from(format!("{}.part.json", final_path.display())).exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn restarts_from_zero_when_server_ignores_range() {
        let directory = temp_directory("range-fallback");
        let provider = FakeResumableProvider::new(true);
        let post = post(43);

        let first = ResumableMediaTransferService::download(&provider, &post, &directory, None);
        assert!(first.is_err());

        let final_path =
            ResumableMediaTransferService::download(&provider, &post, &directory, None).unwrap();

        assert_eq!(fs::read(&final_path).unwrap(), PAYLOAD);
        assert_eq!(provider.offsets(), vec![0, 4]);
        let _ = fs::remove_dir_all(&directory);
    }
}
