use picturemobver_core::gallery::GallerySourceProvider;
use picturemobver_core::models::{GalleryPost, GallerySearchPage, GallerySearchRequest};
use reqwest::blocking::Client;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use url::Url;

/// Gallery provider populated from the user's authenticated X WebView session.
/// Browser authentication stays inside WebView2; this provider only receives public media URLs.
#[derive(Clone)]
pub struct XWebViewGalleryProvider {
    posts: Arc<Mutex<Vec<GalleryPost>>>,
    pending_downloads: Arc<Mutex<Vec<GalleryPost>>>,
    seen_tweet_ids: Arc<Mutex<HashSet<String>>>,
    tweet_ids_with_images: Arc<Mutex<HashSet<String>>>,
    client: Client,
}

impl XWebViewGalleryProvider {
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .user_agent("PictureMobver/0.2 (X gallery media)")
            .pool_max_idle_per_host(8)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            posts: Arc::new(Mutex::new(Vec::new())),
            pending_downloads: Arc::new(Mutex::new(Vec::new())),
            seen_tweet_ids: Arc::new(Mutex::new(HashSet::new())),
            tweet_ids_with_images: Arc::new(Mutex::new(HashSet::new())),
            client,
        })
    }

    /// Merges a JSON array captured from currently loaded X timeline articles.
    /// Returns the number of newly discovered media items.
    pub fn publish_capture(&self, json: &str, include_quoted: bool) -> Result<usize, String> {
        let value: Value = serde_json::from_str(json).map_err(|error| error.to_string())?;
        let rows = value
            .as_array()
            .ok_or_else(|| "X capture payload must be a JSON array.".to_string())?;

        let mut posts = self.posts.lock().map_err(|error| error.to_string())?;
        let mut seen_tweet_ids = self.seen_tweet_ids.lock().map_err(|error| error.to_string())?;
        let mut pending_downloads = self.pending_downloads.lock().map_err(|error| error.to_string())?;
        let mut tweet_ids_with_images = self.tweet_ids_with_images.lock().map_err(|error| error.to_string())?;
        let mut known: HashSet<(String, i64)> = posts
            .iter()
            .map(|post| (post.source_id.clone(), post.id))
            .collect();
        let mut added = 0usize;

        for row in rows {
            let tweet_id = row.get("tweetId").and_then(Value::as_str).unwrap_or_default();
            if tweet_id.is_empty() {
                continue;
            }
            if !seen_tweet_ids.insert(tweet_id.to_string()) { continue; }
            let is_quoted = row.get("isQuoted").and_then(Value::as_bool).unwrap_or(false);
            if is_quoted && !include_quoted { continue; }
            let author = row.get("author").and_then(Value::as_str).unwrap_or_default();
            let text = row.get("text").and_then(Value::as_str).unwrap_or_default();
            let media = match row.get("mediaUrls").and_then(Value::as_array) {
                Some(media) => media,
                None => continue,
            };

            for media_url in media.iter().filter_map(Value::as_str) {
                let Some((preview_url, file_url, extension, media_key)) =
                    normalize_media_url(media_url)
                else {
                    continue;
                };

                let id = stable_media_id(tweet_id, &media_key);
                if !known.insert(("x".to_string(), id)) {
                    continue;
                }

                let mut tags = vec!["x".to_string()];
                if !author.is_empty() {
                    tags.push(author.to_string());
                }
                if !text.is_empty() {
                    tags.push(text.to_string());
                }

                let post = GalleryPost {
                    source_id: "x".to_string(),
                    id,
                    preview_url,
                    file_url,
                    tags,
                    width: None,
                    height: None,
                    file_size: None,
                    rating: Some("unknown".to_string()),
                    file_extension: extension,
                    sample_url: None,
                    is_sample: false,
                };
                posts.push(post.clone());
                pending_downloads.push(post);
                tweet_ids_with_images.insert(tweet_id.to_string());
                added += 1;
            }
        }

        Ok(added)
    }

    pub fn drain_pending_downloads(&self) -> Result<Vec<GalleryPost>, String> {
        let mut pending = self.pending_downloads.lock().map_err(|error| error.to_string())?;
        Ok(std::mem::take(&mut *pending))
    }

    pub fn captured_post_count(&self) -> usize {
        self.seen_tweet_ids.lock().map(|value| value.len()).unwrap_or(0)
    }

    pub fn posts_with_images_count(&self) -> usize {
        self.tweet_ids_with_images.lock().map(|value| value.len()).unwrap_or(0)
    }

    pub fn captured_image_count(&self) -> usize {
        self.posts.lock().map(|value| value.len()).unwrap_or(0)
    }

    fn validate_media_url(value: &str) -> Result<Url, String> {
        let url = Url::parse(value).map_err(|error| error.to_string())?;
        if url.scheme() != "https" || url.host_str() != Some("pbs.twimg.com") {
            return Err("Only HTTPS pbs.twimg.com media URLs are allowed.".into());
        }
        Ok(url)
    }

    fn download_to(&self, post: &GalleryPost, destination: &Path) -> Result<PathBuf, String> {
        fs::create_dir_all(destination).map_err(|error| error.to_string())?;
        let extension = normalize_extension(&post.file_extension);
        let final_path = destination.join(format!("x_{}{}", post.id, extension));
        if final_path.exists() {
            log_x_download(&format!("FILE_ALREADY_EXISTS post_id={} path={}", post.id, final_path.display()));
            return Ok(final_path);
        }

        log_x_download(&format!("DOWNLOAD_STARTED post_id={} destination={}", post.id, final_path.display()));
        let bytes = match self.open_read(&post.file_url) {
            Ok(bytes) => bytes,
            Err(error) => {
                log_x_download(&format!("DOWNLOAD_FAILED post_id={} error={}", post.id, error));
                return Err(error);
            }
        };
        if bytes.is_empty() {
            let error = "X CDN returned an empty media response.".to_string();
            log_x_download(&format!("DOWNLOAD_FAILED post_id={} error={}", post.id, error));
            return Err(error);
        }

        let byte_count = bytes.len();
        let temporary = final_path.with_extension(format!(
            "{}.{}.part",
            extension.trim_start_matches('.'),
            std::process::id()
        ));
        if let Err(error) = fs::write(&temporary, bytes) {
            let message = error.to_string();
            log_x_download(&format!("DOWNLOAD_FAILED post_id={} error={}", post.id, message));
            return Err(message);
        }
        if final_path.exists() {
            let _ = fs::remove_file(&temporary);
            log_x_download(&format!("FILE_ALREADY_EXISTS post_id={} path={}", post.id, final_path.display()));
            return Ok(final_path);
        }
        fs::rename(&temporary, &final_path).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            let message = error.to_string();
            log_x_download(&format!("DOWNLOAD_FAILED post_id={} error={}", post.id, message));
            message
        })?;
        log_x_download(&format!("FILE_SAVED post_id={} bytes={} path={}", post.id, byte_count, final_path.display()));
        Ok(final_path)
    }
}

impl GallerySourceProvider for XWebViewGalleryProvider {
    fn source_id(&self) -> &str {
        "x"
    }

    fn display_name(&self) -> &str {
        "X / Twitter"
    }

    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        let posts = self.posts.lock().map_err(|error| error.to_string())?;
        let terms: Vec<&str> = request.tags.split_whitespace()
            .filter(|term| !term.contains(':') && !term.starts_with('~'))
            .collect();
        let matching: Vec<GalleryPost> = posts.iter()
            .filter(|post| matches_query(post, &terms))
            .cloned()
            .collect();

        let page = request.page.max(1);
        let page_size = request.page_size.clamp(1, 200);
        let start = ((page - 1) * page_size) as usize;
        let page_posts: Vec<GalleryPost> = matching.iter()
            .skip(start)
            .take(page_size as usize)
            .cloned()
            .collect();
        let has_more = start + page_posts.len() < matching.len();
        let total_pages = ((matching.len() as f64) / page_size as f64).ceil().max(1.0) as i32;

        Ok(GallerySearchPage {
            posts: page_posts,
            page,
            has_more,
            total_count: Some(matching.len() as i64),
            is_total_count_exact: true,
            total_pages: Some(total_pages),
        })
    }

    fn suggest_tags(&self, prefix: &str) -> Result<Vec<String>, String> {
        let prefix = prefix.trim().trim_start_matches('@');
        if prefix.len() < 2 {
            return Ok(Vec::new());
        }
        let posts = self.posts.lock().map_err(|error| error.to_string())?;
        let mut result = Vec::new();
        for post in posts.iter() {
            for tag in &post.tags {
                if tag.starts_with('@') && tag[1..].contains(prefix) &&
                    !result.iter().any(|item: &String| item.eq_ignore_ascii_case(tag)) {
                    result.push(tag.clone());
                }
            }
        }
        result.truncate(12);
        Ok(result)
    }

    fn open_read(&self, media_url: &str) -> Result<Vec<u8>, String> {
        Self::validate_media_url(media_url)?;
        self.client.get(media_url)
            .header(reqwest::header::ACCEPT, "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
            .send()
            .and_then(|response| response.error_for_status())
            .and_then(|response| response.bytes())
            .map(|bytes| bytes.to_vec())
            .map_err(|error| error.to_string())
    }

    fn download(&self, post: &GalleryPost, destination_directory: &Path) -> Result<PathBuf, String> {
        self.download_to(post, destination_directory)
    }
}

fn matches_query(post: &GalleryPost, terms: &[&str]) -> bool {
    let searchable = post.tag_text();
    terms.iter().all(|term| {
        if let Some(negative) = term.strip_prefix('-') {
            !searchable.to_lowercase().contains(&negative.to_lowercase())
        } else {
            searchable.to_lowercase().contains(&term.to_lowercase())
        }
    })
}

fn normalize_media_url(raw: &str) -> Option<(String, String, String, String)> {
    let mut url = Url::parse(raw).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("pbs.twimg.com") ||
        !url.path().contains("/media/") {
        return None;
    }

    let media_key = url.path_segments()?.last()?.to_string();
    if media_key.is_empty() {
        return None;
    }

    let format = url.query_pairs()
        .find(|(key, _)| key == "format")
        .map(|(_, value)| value.to_string())
        .unwrap_or_else(|| Path::new(url.path()).extension()
            .and_then(|value| value.to_str())
            .unwrap_or("jpg")
            .to_string());
    let extension = normalize_extension(&format);
    let retained_query: Vec<(String, String)> = url.query_pairs()
        .filter(|(key, _)| key != "name")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained_query.iter().map(|(key, value)| (key.as_str(), value.as_str())));
    url.query_pairs_mut().append_pair("name", "large");
    let file_url = url.to_string();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained_query.iter().map(|(key, value)| (key.as_str(), value.as_str())));
    url.query_pairs_mut().append_pair("name", "small");
    let preview_url = url.to_string();

    Some((preview_url, file_url, extension, media_key))
}

fn stable_media_id(tweet_id: &str, media_key: &str) -> i64 {
    let digest = Sha256::digest(format!("{tweet_id}\n{media_key}").as_bytes());
    let value = i64::from_le_bytes(digest[..8].try_into().unwrap()) & i64::MAX;
    value.max(1)
}

fn normalize_extension(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        ".jpg".into()
    } else if value.starts_with('.') {
        value
    } else {
        format!(".{value}")
    }
}

fn log_x_download(message: &str) {
    let path = crate::ensure_app_data_directory().join("x-collection.log");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_millis())
            .unwrap_or_default();
        let _ = writeln!(file, "{} [thread={:?}] {}", timestamp, std::thread::current().id(), message);
    }
}
