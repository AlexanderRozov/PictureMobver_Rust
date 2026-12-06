use crate::downloads::ResumableMediaTransferService;
use crate::sources::http::{
    create_post, html_decode, normalize_extension, split_tags, urlencoding, HttpContext,
};
use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider, MediaResponse,
};
use picturemobver_core::models::{GalleryPost, GallerySearchPage, GallerySearchRequest};
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid provider regex")
}

/// Gelbooru 0.2 DAPI provider with JSON/XML response compatibility and an
/// HTML fallback for public deployments. Rule34 uses the same contract.
pub struct GelbooruGalleryProvider {
    http: HttpContext,
    html_base: String,
    allow_html_fallback_for_authentication: bool,
    requires_credentials: bool,
}

impl GelbooruGalleryProvider {
    pub fn gelbooru() -> Result<Self, String> {
        let mut http = HttpContext::new(
            "gelbooru",
            "Gelbooru",
            "https://gelbooru.com",
            "PictureMobver/0.2 (https://github.com/AlexanderRozov/PictureMobver)",
            Duration::from_secs(45),
        )?;
        http.referer = Some("https://gelbooru.com/".into());
        http.cookie = Some("fringeBenefits=yup".into());
        Ok(Self {
            http,
            html_base: "https://gelbooru.com/".into(),
            allow_html_fallback_for_authentication: true,
            requires_credentials: false,
        })
    }

    pub fn rule34() -> Result<Self, String> {
        let mut http = HttpContext::new(
            "rule34",
            "Rule34.xxx",
            "https://api.rule34.xxx",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/124.0.0.0 Safari/537.36",
            Duration::from_secs(45),
        )?;
        http.referer = Some("https://rule34.xxx/".into());
        Ok(Self {
            http,
            html_base: "https://rule34.xxx/".into(),
            allow_html_fallback_for_authentication: false,
            requires_credentials: true,
        })
    }

    fn add_credentials(&self, url: &str) -> Result<String, String> {
        if !self.requires_credentials {
            return Ok(url.to_string());
        }
        let credentials = self
            .http
            .credentials_query()
            .ok_or_else(|| {
                "Rule34 requires an API key and user ID. Configure them in Gallery settings."
                    .to_string()
            })?;
        let separator = if url.contains('?') { '&' } else { '?' };
        Ok(format!("{url}{separator}{credentials}"))
    }

    fn build_post_search_url(&self, request: &GallerySearchRequest, json: bool) -> Result<String, String> {
        let page = request.page.max(1);
        let limit = request.page_size.clamp(1, 100);
        let tags = request.tags.replace("order:", "sort:");
        if tags
            .split_whitespace()
            .any(|value| value.to_ascii_lowercase().starts_with("fav:"))
        {
            return Err("Gelbooru DAPI cannot search favorites; use a normal tag query.".into());
        }
        let url = format!(
            "index.php?page=dapi&s=post&q=index&limit={limit}&pid={}&tags={}{}",
            page - 1,
            urlencoding(&tags),
            if json { "&json=1" } else { "" }
        );
        self.add_credentials(&url)
    }

    fn search_impl(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        let page = request.page.max(1);
        let json_url = self.build_post_search_url(request, true)?;
        match self.http.get_json(&json_url) {
            Ok(json) => return self.parse_json_posts(&json, page, request.page_size),
            Err(error) => {
                if error.starts_with("HTTP 429") || error.starts_with("HTTP 5") {
                    return Err(error);
                }
                if self.allow_html_fallback_for_authentication
                    && (error.starts_with("HTTP 401") || error.starts_with("HTTP 403"))
                {
                    return self.search_html(request, page);
                }
                if !error.starts_with("HTTP 401") && !error.starts_with("HTTP 403") {
                    // JSON parse/format failure: try XML.
                    let xml_url = self.build_post_search_url(request, false)?;
                    if let Ok(xml) = self.http.get_text(&xml_url) {
                        if let Ok(result) = self.parse_xml_posts(&xml, page, request.page_size) {
                            return Ok(result);
                        }
                    }
                }
                if self.allow_html_fallback_for_authentication {
                    return self.search_html(request, page);
                }
                Err(error)
            }
        }
    }

    fn parse_json_posts(
        &self,
        root: &Value,
        page: u32,
        requested_limit: u32,
    ) -> Result<GallerySearchPage, String> {
        if let Some(error) = root.as_str() {
            return Err(format!("Gelbooru API error: {error}"));
        }
        let posts = if root.is_array() {
            root
        } else if let Some(posts) = root.get("post") {
            posts
        } else if let Some(error) = root.get("error") {
            return Err(format!("Gelbooru API error: {error}"));
        } else {
            return Err("Gelbooru returned an unsupported DAPI post shape.".into());
        };

        let mut results = Vec::new();
        match posts {
            Value::Array(items) => {
                for item in items {
                    if let Some(post) = self.map_json_post(item) {
                        results.push(post);
                    }
                }
            }
            Value::Object(_) => {
                if let Some(post) = self.map_json_post(posts) {
                    results.push(post);
                }
            }
            Value::Null => {}
            _ => return Err("Gelbooru returned an unsupported DAPI post shape.".into()),
        }

        let total_count = root
            .get("@attributes")
            .or_else(|| root.get("attributes"))
            .and_then(|attributes| attributes.get("count"))
            .and_then(Value::as_i64);
        let limit = requested_limit.clamp(1, 100);
        let total_pages = total_count.map(|count| ((count as f64 / limit as f64).ceil() as i32).max(1));
        Ok(GallerySearchPage {
            posts: results,
            page,
            has_more: results_len(&root) >= limit as usize,
            total_count,
            is_total_count_exact: total_count.is_some(),
            total_pages,
        })
    }

    fn map_json_post(&self, item: &Value) -> Option<GalleryPost> {
        let preview = item
            .get("preview_url")
            .and_then(Value::as_str)
            .or_else(|| item.get("sample_url").and_then(Value::as_str));
        let sample_url = item
            .get("sample_url")
            .and_then(Value::as_str)
            .and_then(|value| self.http.resolve(value))
            .map(|value| value.to_string());
        let mut file_url = item
            .get("file_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if file_url.is_empty() {
            if let Some(preview) = preview {
                file_url = preview
                    .replace("/thumbnails/", "/images/")
                    .replace("thumbnail_", "");
            }
        }
        let image_name = item.get("image").and_then(Value::as_str);
        let extension = image_name
            .and_then(|value| Path::new(value).extension())
            .map(|value| value.to_string_lossy().into_owned())
            .or_else(|| {
                Path::new(&file_url)
                    .extension()
                    .map(|value| value.to_string_lossy().into_owned())
            });
        let mut post = create_post(
            &self.http,
            item.get("id").and_then(Value::as_i64),
            Some(&file_url),
            preview,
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
            extension.as_deref(),
        )?;
        post.sample_url = sample_url;
        Some(post)
    }

    fn parse_xml_posts(
        &self,
        xml: &str,
        page: u32,
        requested_limit: u32,
    ) -> Result<GallerySearchPage, String> {
        if let Some(captures) = re(r"(?is)<error[^>]*>(.*?)</error>").captures(xml) {
            return Err(format!(
                "Gelbooru API error: {}",
                html_decode(captures.get(1).unwrap().as_str())
            ));
        }
        let post_re = re(r"(?is)<post\b([^>]*)>");
        let mut results = Vec::new();
        for captures in post_re.captures_iter(xml) {
            let attributes = parse_attributes(captures.get(1).unwrap().as_str());
            let id = attributes
                .get("id")
                .and_then(|value| value.parse::<i64>().ok());
            let preview = attributes
                .get("preview_url")
                .or_else(|| attributes.get("sample_url"))
                .map(String::as_str);
            let sample_url = attributes
                .get("sample_url")
                .and_then(|value| self.http.resolve(value))
                .map(|value| value.to_string());
            let mut file_url = attributes.get("file_url").cloned().unwrap_or_default();
            if file_url.is_empty() {
                if let Some(preview) = preview {
                    file_url = preview
                        .replace("/thumbnails/", "/images/")
                        .replace("thumbnail_", "");
                }
            }
            let image_name = attributes.get("image");
            let extension = image_name
                .and_then(|value| Path::new(value).extension())
                .map(|value| value.to_string_lossy().into_owned())
                .or_else(|| {
                    Path::new(&file_url)
                        .extension()
                        .map(|value| value.to_string_lossy().into_owned())
                });
            if let Some(mut post) = create_post(
                &self.http,
                id,
                Some(&file_url),
                preview,
                split_tags(attributes.get("tags").map(String::as_str)),
                attributes
                    .get("width")
                    .and_then(|value| value.parse::<i32>().ok()),
                attributes
                    .get("height")
                    .and_then(|value| value.parse::<i32>().ok()),
                attributes
                    .get("file_size")
                    .and_then(|value| value.parse::<i64>().ok()),
                attributes.get("rating").cloned(),
                extension.as_deref(),
            ) {
                post.sample_url = sample_url;
                results.push(post);
            }
        }
        let total_count = re(r#"<posts\b[^>]*\bcount=["'](\d+)["']"#)
            .captures(xml)
            .and_then(|captures| captures.get(1))
            .and_then(|value| value.as_str().parse::<i64>().ok());
        let limit = requested_limit.clamp(1, 100);
        let total_pages = total_count.map(|count| ((count as f64 / limit as f64).ceil() as i32).max(1));
        Ok(GallerySearchPage {
            has_more: results.len() >= limit as usize,
            posts: results,
            page,
            total_count,
            is_total_count_exact: total_count.is_some(),
            total_pages,
        })
    }

    fn search_html(&self, request: &GallerySearchRequest, page: u32) -> Result<GallerySearchPage, String> {
        const HTML_PAGE_SIZE: i64 = 42;
        let tags = request.tags.replace("order:", "sort:");
        let offset = (page as i64 - 1) * HTML_PAGE_SIZE;
        let url = format!(
            "{}index.php?page=post&s=list&tags={}&pid={offset}",
            self.html_base,
            urlencoding(&tags)
        );
        let html = html_decode(&self.http.get_text(&url)?);
        let anchor_re = re(r#"(?is)<a[^>]*id\s*=\s*["']?p(?<id>\d+)["']?[^>]*>(?<inner>.*?)</a>"#);
        let image_re = re(r"(?is)<img\b(?<attributes>[^>]*)>");
        let url_re = re(r#"(?is)(?:src|data-src|data-original|data-lazy-src|srcset)\s*=\s*["'](?<url>[^"']+)["']"#);
        let title_re = re(r#"(?is)title\s*=\s*["'](?<tags>[^"']*)["']"#);
        let mut results = Vec::new();
        for captures in anchor_re.captures_iter(&html) {
            let Some(id) = captures
                .name("id")
                .and_then(|value| value.as_str().parse::<i64>().ok())
            else {
                continue;
            };
            let inner = captures.name("inner").map(|value| value.as_str()).unwrap_or("");
            let Some(image) = image_re.captures(inner) else {
                continue;
            };
            let attributes = image.name("attributes").map(|value| value.as_str()).unwrap_or("");
            let Some(url_capture) = url_re.captures(attributes) else {
                continue;
            };
            let mut preview_value = html_decode(
                url_capture.name("url").map(|value| value.as_str()).unwrap_or(""),
            )
            .trim()
            .to_string();
            if preview_value.contains(',') {
                preview_value = preview_value
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
            }
            let Some(preview) = self.http.resolve(&preview_value) else {
                continue;
            };
            let tags_for_post = split_tags(
                title_re
                    .captures(inner)
                    .and_then(|captures| captures.name("tags"))
                    .map(|value| html_decode(value.as_str()))
                    .as_deref(),
            );
            let file_url = preview
                .as_str()
                .replace("/thumbnails/", "/images/")
                .replace("/thumbnail_", "/");
            let extension = Path::new(&file_url)
                .extension()
                .map(|value| value.to_string_lossy().into_owned());
            if let Some(post) = create_post(
                &self.http,
                Some(id),
                Some(&file_url),
                Some(preview.as_str()),
                tags_for_post,
                None,
                None,
                None,
                None,
                extension.as_deref(),
            ) {
                results.push(post);
            }
        }

        let offsets: Vec<i64> = re(r"(?i)[?&]pid=(?<offset>\d+)")
            .captures_iter(&html)
            .filter_map(|captures| {
                captures
                    .name("offset")
                    .and_then(|value| value.as_str().parse::<i64>().ok())
            })
            .collect();
        let estimated_count = offsets
            .iter()
            .max()
            .map(|maximum| maximum + HTML_PAGE_SIZE);
        let estimated_pages = estimated_count
            .map(|count| ((count as f64 / HTML_PAGE_SIZE as f64).ceil() as i32).max(1));
        let has_next_page = results.len() >= HTML_PAGE_SIZE as usize
            || offsets.iter().any(|value| *value > offset)
            || estimated_pages.is_some_and(|pages| page < pages as u32);
        if html.contains("Just a moment")
            || html.contains("cf-chl-")
            || html.contains("Access denied")
        {
            return Err("Gelbooru returned an access challenge instead of search results. Try again later or use an authenticated API key.".into());
        }
        Ok(GallerySearchPage {
            posts: results,
            page,
            has_more: has_next_page,
            total_count: estimated_count,
            is_total_count_exact: false,
            total_pages: estimated_pages,
        })
    }

    fn download_with_fallback(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
        resumable: bool,
    ) -> Result<PathBuf, String> {
        let mut progress = progress;
        let result = if resumable {
            ResumableMediaTransferService::download(
                self,
                post,
                destination_directory,
                progress
                    .as_deref_mut()
                    .map(|callback| callback as &mut dyn FnMut(DownloadProgress)),
            )
        } else {
            self.download_with_progress(post, destination_directory, progress)
        };
        let error = match result {
            Ok(path) => return Ok(path),
            Err(error) => error,
        };
        if !error.starts_with("HTTP 404") && !error.contains("404") {
            return Err(error);
        }

        for candidate in self.resolve_original_media_urls(post)? {
            let mut corrected = post.clone();
            corrected.file_url = candidate.clone();
            if let Some(extension) = Path::new(&candidate).extension() {
                corrected.file_extension = normalize_extension(
                    Some(&extension.to_string_lossy()),
                    &candidate,
                );
            }
            let result = if resumable {
                ResumableMediaTransferService::download(
                    self,
                    &corrected,
                    destination_directory,
                    None,
                )
            } else {
                self.download_with_progress(&corrected, destination_directory, None)
            };
            if result.is_ok() {
                return result;
            }
        }

        if let Some(sample_url) = &post.sample_url {
            if sample_url != &post.file_url {
                let mut sample = post.clone();
                sample.file_url = sample_url.clone();
                sample.is_sample = true;
                if let Some(extension) = Path::new(sample_url).extension() {
                    sample.file_extension = normalize_extension(
                        Some(&extension.to_string_lossy()),
                        sample_url,
                    );
                }
                let result = if resumable {
                    ResumableMediaTransferService::download(
                        self,
                        &sample,
                        destination_directory,
                        None,
                    )
                } else {
                    self.download_with_progress(&sample, destination_directory, None)
                };
                if result.is_ok() {
                    return result;
                }
            }
        }

        Err(format!(
            "Gelbooru post #{}: indexed original, alternate URLs and sample returned 404. URL: {}",
            post.id, post.file_url
        ))
    }
}

fn results_len(root: &Value) -> usize {
    root.get("post")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| root.as_array().map(Vec::len))
        .unwrap_or(0)
}

fn parse_attributes(value: &str) -> std::collections::HashMap<String, String> {
    let mut result = std::collections::HashMap::new();
    let attribute_re = re(r#"(?is)([A-Za-z_:][-A-Za-z0-9_:.]*)\s*=\s*["']([^"']*)["']"#);
    for captures in attribute_re.captures_iter(value) {
        result.insert(
            captures.get(1).unwrap().as_str().to_ascii_lowercase(),
            html_decode(captures.get(2).unwrap().as_str()),
        );
    }
    result
}

impl GallerySourceProvider for GelbooruGalleryProvider {
    fn source_id(&self) -> &str {
        &self.http.source_id
    }

    fn display_name(&self) -> &str {
        &self.http.display_name
    }

    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        if self.requires_credentials && !self.http.has_credentials() {
            return Err("Rule34 API credentials are missing. Open Gallery settings and enter your API key and user ID.".into());
        }
        let result = self.search_impl(request);
        if self.requires_credentials {
            if let Err(error) = &result {
                if error.starts_with("HTTP 401") || error.starts_with("HTTP 403") {
                    return Err(format!(
                        "Rule34 rejected the API credentials ({}). Verify the API key and user ID in Gallery → Source settings.",
                        error
                    ));
                }
            }
        }
        result
    }

    fn suggest_tags(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix.trim().len() < 2 || (self.requires_credentials && !self.http.has_credentials()) {
            return Ok(Vec::new());
        }
        let url = self.add_credentials(&format!(
            "index.php?page=dapi&s=tag&q=index&json=1&limit=12&name_pattern={}%&orderby=count&order=DESC",
            urlencoding(prefix)
        ))?;
        let json = match self.http.get_json(&url) {
            Ok(json) => json,
            Err(error) if error.starts_with("HTTP 401") || error.starts_with("HTTP 403") => {
                return Ok(Vec::new())
            }
            Err(error) => return Err(error),
        };
        let root = if json.is_array() {
            &json
        } else {
            json.get("tag").unwrap_or(&Value::Null)
        };
        let mut result = Vec::new();
        if let Some(array) = root.as_array() {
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

    fn open_viewer_read(
        &self,
        post: &GalleryPost,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        match self.open_read_limited(&post.file_url, max_bytes) {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.contains("404") => {
                let mut failures = vec![format!("indexed URL: {error}")];
                for candidate in self.resolve_original_media_urls(post)? {
                    match self.open_read_limited(&candidate, max_bytes) {
                        Ok(bytes) => return Ok(bytes),
                        Err(candidate_error) => failures.push(format!("{candidate}: {candidate_error}")),
                    }
                }
                Err(format!(
                    "Gelbooru post #{}: original image could not be resolved. {}",
                    post.id,
                    failures.join("; ")
                ))
            }
            Err(error) => Err(error),
        }
    }

    fn open_read(&self, media_url: &str) -> Result<Vec<u8>, String> {
        self.http
            .read_media(media_url, Some(self.html_base.as_str()), 512 * 1024 * 1024)
    }

    fn open_read_limited(&self, media_url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.http
            .read_media(media_url, Some(self.html_base.as_str()), max_bytes)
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
        self.download_with_fallback(post, destination_directory, None, false)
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
            "{}_{}{}{}",
            post.source_id, post.id, suffix, extension
        ));
        self.http.download_simple(
            &post.file_url,
            &destination,
            if post.is_sample { None } else { post.file_size },
            progress,
            &post.source_id,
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
        self.download_with_fallback(post, destination_directory, progress, true)
    }

    fn get_download_file_name(&self, post: &GalleryPost) -> String {
        let extension = normalize_extension(Some(&post.file_extension), &post.file_url);
        let suffix = if post.is_sample {
            picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX
        } else {
            ""
        };
        format!("{}_{}{}{}", post.source_id, post.id, suffix, extension)
    }

    fn resolve_original_media_urls(&self, post: &GalleryPost) -> Result<Vec<String>, String> {
        let mut candidates = Vec::new();
        let detail_url = format!("index.php?page=post&s=view&id={}", post.id);
        let html = match self.http.get_text(&detail_url) {
            Ok(html) => html,
            Err(error) if error.starts_with("HTTP 404") => return Ok(candidates),
            Err(error) => return Err(error),
        };
        let element_re = re(r#"(?is)<(?:a|img)\b[^>]*\bid=["']image["'][^>]*>"#);
        let mut elements: Vec<String> = element_re
            .find_iter(&html)
            .map(|value| value.as_str().to_string())
            .collect();
        if elements
            .first()
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("<a"))
        {
            if let Some(container) = re(r#"(?is)<a\b[^>]*\bid=["']image["'][^>]*>.*?</a>"#)
                .find(&html)
            {
                if let Some(image) = re(r#"(?is)<img\b[^>]*>"#).find(container.as_str()) {
                    elements.push(image.as_str().to_string());
                }
            }
        }
        let attribute_re = re(r#"(?is)(href|src|data-src|data-original)\s*=\s*["']([^"']+)["']"#);
        for element in elements {
            for captures in attribute_re.captures_iter(&element) {
                let value = html_decode(captures.get(2).unwrap().as_str());
                let Some(url) = self.http.resolve(&value) else {
                    continue;
                };
                if url.as_str() == post.file_url
                    || candidates.iter().any(|candidate| candidate == url.as_str())
                {
                    continue;
                }
                candidates.push(url.to_string());
            }
        }
        Ok(candidates)
    }

    fn set_credentials(&self, api_key: Option<String>, user_id: Option<String>) {
        self.http.set_credentials(api_key, user_id);
    }

    fn base_url(&self) -> &str {
        self.http.base_url.as_str()
    }
}

// Keep OnceLock imported for future regex caches without warnings.
#[allow(dead_code)]
fn _regex_cache_marker() -> &'static OnceLock<Regex> {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    &VALUE
}
