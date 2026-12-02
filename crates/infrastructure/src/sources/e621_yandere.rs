use crate::downloads::ResumableMediaTransferService;
use crate::sources::http::{
    create_post, normalize_extension, split_tags, urlencoding, HttpContext,
};
use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider, MediaResponse,
};
use picturemobver_core::models::{GalleryPost, GallerySearchPage, GallerySearchRequest};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct E621GalleryProvider {
    http: HttpContext,
    count_cache: Mutex<HashMap<String, (Instant, i64)>>,
}

impl E621GalleryProvider {
    pub fn new() -> Result<Self, String> {
        let http = HttpContext::new(
            "e621",
            "e621",
            "https://e621.net",
            "PictureMobver/0.2 (https://github.com/AlexanderRozov/PictureMobver)",
            Duration::from_secs(45),
        )?;
        Ok(Self {
            http,
            count_cache: Mutex::new(HashMap::new()),
        })
    }

    fn wait_for_request_slot(&self) {
        self.http.wait_for_slot();
    }

    fn read_post_count(root: &Value) -> Option<i64> {
        if let Some(value) = root.as_i64() {
            return (value >= 0).then_some(value);
        }
        for path in [
            &["counts", "posts"][..],
            &["count"][..],
            &["posts"][..],
        ] {
            let mut current = root;
            for segment in path {
                current = current.get(*segment)?;
            }
            if let Some(value) = current.as_i64() {
                if value >= 0 {
                    return Some(value);
                }
            }
        }
        None
    }
}

impl GallerySourceProvider for E621GalleryProvider {
    fn source_id(&self) -> &str {
        "e621"
    }

    fn display_name(&self) -> &str {
        "e621"
    }

    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        let page = request.page.max(1);
        let limit = request.page_size.clamp(1, 320);
        let url = format!(
            "posts.json?limit={limit}&page={page}&tags={}",
            urlencoding(&request.tags)
        );
        self.wait_for_request_slot();
        let json = self.http.get_json(&url)?;
        let Some(posts) = json.get("posts").and_then(Value::as_array) else {
            return Ok(GallerySearchPage::new(Vec::new(), page, false));
        };
        let mut results = Vec::new();
        for item in posts {
            let Some(file) = item.get("file") else {
                continue;
            };
            let mut tags = Vec::new();
            if let Some(groups) = item.get("tags").and_then(Value::as_object) {
                for group in groups.values() {
                    if let Some(values) = group.as_array() {
                        tags.extend(
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .map(|value| value.to_string()),
                        );
                    }
                }
            }
            let preview_url = item
                .get("preview")
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str);
            let sample_url = item
                .get("sample")
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str);
            if let Some(post) = create_post(
                &self.http,
                item.get("id").and_then(Value::as_i64),
                file.get("url").and_then(Value::as_str),
                preview_url.or(sample_url),
                tags,
                file.get("width")
                    .and_then(Value::as_i64)
                    .map(|value| value as i32),
                file.get("height")
                    .and_then(Value::as_i64)
                    .map(|value| value as i32),
                file.get("size").and_then(Value::as_i64),
                item.get("rating")
                    .and_then(Value::as_str)
                    .map(|value| value.to_string()),
                file.get("ext").and_then(Value::as_str),
            ) {
                results.push(post);
            }
        }

        let count_key = request.tags.clone();
        let mut total_count = None;
        if let Some((expires, count)) = self.count_cache.lock().unwrap().get(&count_key).copied() {
            if expires > Instant::now() {
                total_count = Some(count);
            }
        }
        if total_count.is_none() {
            self.wait_for_request_slot();
            let count_url = format!("posts/count.json?tags={}", urlencoding(&count_key));
            if let Ok(json) = self.http.get_json(&count_url) {
                if let Some(count) = Self::read_post_count(&json) {
                    total_count = Some(count);
                    self.count_cache
                        .lock()
                        .unwrap()
                        .insert(count_key, (Instant::now() + Duration::from_secs(120), count));
                }
            }
        }
        let total_pages = total_count.map(|count| {
            ((count as f64 / limit as f64).ceil() as i32).max(1)
        });
        Ok(GallerySearchPage {
            has_more: results.len() == limit as usize,
            posts: results,
            page,
            total_count,
            is_total_count_exact: total_count.is_some(),
            total_pages,
        })
    }

    fn suggest_tags(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix.trim().len() < 2 {
            return Ok(Vec::new());
        }
        let url = format!(
            "tags.json?limit=12&search[name_matches]={}&search[order]=count",
            urlencoding(&format!("{prefix}*"))
        );
        self.wait_for_request_slot();
        let json = self.http.get_json(&url)?;
        let mut result = Vec::new();
        if let Some(array) = json.as_array() {
            for item in array {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    if !result.iter().any(|value: &String| value.eq_ignore_ascii_case(name)) {
                        result.push(name.to_string());
                    }
                }
            }
        }
        result.truncate(12);
        Ok(result)
    }

    fn open_read(&self, media_url: &str) -> Result<Vec<u8>, String> {
        self.http
            .read_media(media_url, None, 512 * 1024 * 1024)
    }

    fn open_read_limited(&self, media_url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.http.read_media(media_url, None, max_bytes)
    }

    fn open_download(
        &self,
        media_url: &str,
        offset: i64,
        entity_tag: Option<&str>,
        last_modified: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<MediaResponse, String> {
        self.http.open_media(media_url, offset, entity_tag, last_modified)
    }

    fn download(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
    ) -> Result<PathBuf, String> {
        self.download_with_progress(post, destination_directory, None)
    }

    fn download_with_progress(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(destination_directory).map_err(|error| error.to_string())?;
        let extension = normalize_extension(Some(&post.file_extension), &post.file_url);
        let suffix = if post.is_sample {
            picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX
        } else {
            ""
        };
        let destination = destination_directory.join(format!(
            "e621_{}{}{}",
            post.id, suffix, extension
        ));
        self.http.download_simple(
            &post.file_url,
            &destination,
            if post.is_sample { None } else { post.file_size },
            progress,
            "e621",
            post.id,
        )
    }

    fn supports_resumable_transfer(&self) -> bool {
        true
    }

    fn download_resumable(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        ResumableMediaTransferService::download(self, post, destination_directory, progress)
    }

    fn get_download_file_name(&self, post: &GalleryPost) -> String {
        let extension = normalize_extension(Some(&post.file_extension), &post.file_url);
        let suffix = if post.is_sample {
            picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX
        } else {
            ""
        };
        format!("e621_{}{}{}", post.id, suffix, extension)
    }

    fn base_url(&self) -> &str {
        self.http.base_url.as_str()
    }
}

pub struct YandereGalleryProvider {
    http: HttpContext,
}

impl YandereGalleryProvider {
    pub fn new() -> Result<Self, String> {
        let http = HttpContext::new(
            "yandere",
            "yande.re",
            "https://yande.re",
            "PictureMobver/0.2 (https://github.com/AlexanderRozov/PictureMobver)",
            Duration::from_secs(45),
        )?;
        Ok(Self { http })
    }
}

impl GallerySourceProvider for YandereGalleryProvider {
    fn source_id(&self) -> &str {
        "yandere"
    }

    fn display_name(&self) -> &str {
        "yande.re"
    }

    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        let page = request.page.max(1);
        let limit = request.page_size.clamp(1, 100);
        let url = format!(
            "post.json?limit={limit}&page={page}&tags={}",
            urlencoding(&request.tags)
        );
        let json = self.http.get_json(&url)?;
        let Some(array) = json.as_array() else {
            return Ok(GallerySearchPage::new(Vec::new(), page, false));
        };
        let mut results = Vec::new();
        for item in array {
            if let Some(post) = create_post(
                &self.http,
                item.get("id").and_then(Value::as_i64),
                item.get("file_url").and_then(Value::as_str),
                item.get("preview_url")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("sample_url").and_then(Value::as_str)),
                split_tags(item.get("tags").and_then(Value::as_str)),
                item.get("width")
                    .and_then(Value::as_i64)
                    .map(|value| value as i32),
                item.get("height")
                    .and_then(Value::as_i64)
                    .map(|value| value as i32),
                item.get("file_size").and_then(Value::as_i64),
                item.get("rating")
                    .and_then(Value::as_str)
                    .map(|value| value.to_string()),
                item.get("file_ext").and_then(Value::as_str),
            ) {
                results.push(post);
            }
        }
        Ok(GallerySearchPage {
            has_more: results.len() == limit as usize,
            posts: results,
            page,
            total_count: None,
            is_total_count_exact: false,
            total_pages: None,
        })
    }

    fn suggest_tags(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix.trim().len() < 2 {
            return Ok(Vec::new());
        }
        let url = format!(
            "tag.json?limit=12&name={}",
            urlencoding(&format!("{prefix}*"))
        );
        let json = self.http.get_json(&url)?;
        let mut result = Vec::new();
        if let Some(array) = json.as_array() {
            for item in array {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    if !result.iter().any(|value: &String| value.eq_ignore_ascii_case(name)) {
                        result.push(name.to_string());
                    }
                }
            }
        }
        result.truncate(12);
        Ok(result)
    }

    fn open_read(&self, media_url: &str) -> Result<Vec<u8>, String> {
        self.http
            .read_media(media_url, None, 512 * 1024 * 1024)
    }

    fn open_read_limited(&self, media_url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.http.read_media(media_url, None, max_bytes)
    }

    fn open_download(
        &self,
        media_url: &str,
        offset: i64,
        entity_tag: Option<&str>,
        last_modified: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<MediaResponse, String> {
        self.http.open_media(media_url, offset, entity_tag, last_modified)
    }

    fn download(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
    ) -> Result<PathBuf, String> {
        self.download_with_progress(post, destination_directory, None)
    }

    fn download_with_progress(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(destination_directory).map_err(|error| error.to_string())?;
        let extension = normalize_extension(Some(&post.file_extension), &post.file_url);
        let suffix = if post.is_sample {
            picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX
        } else {
            ""
        };
        let destination = destination_directory.join(format!(
            "yandere_{}{}{}",
            post.id, suffix, extension
        ));
        self.http.download_simple(
            &post.file_url,
            &destination,
            if post.is_sample { None } else { post.file_size },
            progress,
            "yandere",
            post.id,
        )
    }

    fn supports_resumable_transfer(&self) -> bool {
        true
    }

    fn download_resumable(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        ResumableMediaTransferService::download(self, post, destination_directory, progress)
    }

    fn get_download_file_name(&self, post: &GalleryPost) -> String {
        let extension = normalize_extension(Some(&post.file_extension), &post.file_url);
        let suffix = if post.is_sample {
            picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX
        } else {
            ""
        };
        format!("yandere_{}{}{}", post.id, suffix, extension)
    }

    fn base_url(&self) -> &str {
        self.http.base_url.as_str()
    }
}
