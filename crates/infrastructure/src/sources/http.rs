use chrono::{DateTime, Utc};
use picturemobver_core::gallery::{DownloadProgress, MediaResponse};
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    ACCEPT, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, REFERER,
};
use reqwest::StatusCode;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use url::Url;

pub struct HttpContext {
    pub client: Client,
    pub base_url: Url,
    pub source_id: String,
    pub display_name: String,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: String,
    pub min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
    pub credentials: Mutex<Option<(String, String)>>,
}

impl HttpContext {
    pub fn new(
        source_id: &str,
        display_name: &str,
        base_url: &str,
        user_agent: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let base_url = Url::parse(&format!("{}/", base_url.trim_end_matches('/')))
            .map_err(|error| error.to_string())?;
        if base_url.scheme() != "https" {
            return Err("Gallery source must use HTTPS.".into());
        }
        let client = Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(15))
            .user_agent(user_agent)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            base_url,
            source_id: source_id.into(),
            display_name: display_name.into(),
            referer: None,
            cookie: None,
            user_agent: user_agent.into(),
            min_interval: Duration::ZERO,
            last_request: Mutex::new(None),
            credentials: Mutex::new(None),
        })
    }

    pub fn set_credentials(&self, api_key: Option<String>, user_id: Option<String>) {
        *self.credentials.lock().unwrap() = match (api_key, user_id) {
            (Some(key), Some(id)) if !key.trim().is_empty() && !id.trim().is_empty() => {
                Some((key.trim().to_string(), id.trim().to_string()))
            }
            _ => None,
        };
    }

    pub fn has_credentials(&self) -> bool {
        self.credentials.lock().unwrap().is_some()
    }

    pub fn credentials_query(&self) -> Option<String> {
        self.credentials
            .lock()
            .unwrap()
            .as_ref()
            .map(|(key, id)| {
                format!(
                    "api_key={}&user_id={}",
                    urlencoding(key),
                    urlencoding(id)
                )
            })
    }

    pub fn wait_for_slot(&self) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut last = self.last_request.lock().unwrap();
        if let Some(last_time) = *last {
            let elapsed = last_time.elapsed();
            if elapsed < self.min_interval {
                std::thread::sleep(self.min_interval - elapsed);
            }
        }
        *last = Some(Instant::now());
    }

    pub fn resolve(&self, value: &str) -> Option<Url> {
        if value.trim().is_empty() {
            return None;
        }
        let url = self.base_url.join(value).ok()?;
        (url.scheme() == "https").then_some(url)
    }

    pub fn get(&self, relative_url: &str) -> Result<Response, String> {
        self.wait_for_slot();
        let url = self
            .base_url
            .join(relative_url)
            .map_err(|error| error.to_string())?;
        let mut request = self.client.get(url);
        if let Some(referer) = &self.referer {
            request = request.header(REFERER, referer);
        }
        if let Some(cookie) = &self.cookie {
            request = request.header(COOKIE, cookie);
        }
        let response = request.send().map_err(|error| error.to_string())?;
        ensure_success(&response)?;
        Ok(response)
    }

    pub fn get_json(&self, relative_url: &str) -> Result<Value, String> {
        let response = self.get(relative_url)?;
        response
            .json::<Value>()
            .map_err(|error| format!("Gallery returned invalid JSON: {error}"))
    }

    pub fn get_text(&self, relative_url: &str) -> Result<String, String> {
        let response = self.get(relative_url)?;
        response.text().map_err(|error| error.to_string())
    }

    pub fn open_media(
        &self,
        media_url: &str,
        offset: i64,
        entity_tag: Option<&str>,
        last_modified: Option<DateTime<Utc>>,
    ) -> Result<MediaResponse, String> {
        let url = Url::parse(media_url).map_err(|error| error.to_string())?;
        if url.scheme() != "https" {
            return Err("Only HTTPS media URLs are allowed.".into());
        }
        let mut request = self.client.get(url.clone()).header(
            ACCEPT,
            "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
        );
        if let Some(referer) = &self.referer {
            request = request.header(REFERER, referer);
        }
        if let Some(cookie) = &self.cookie {
            request = request.header(COOKIE, cookie);
        }
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
            if let Some(tag) = entity_tag.filter(|tag| !tag.starts_with("W/")) {
                request = request.header(IF_RANGE, tag);
            } else if let Some(modified) = last_modified {
                request = request.header(IF_RANGE, modified.to_rfc2822());
            }
        }
        let response = request.send().map_err(|error| error.to_string())?;
        let status = response.status();
        if status.is_success() {
            if let Some(content_type) = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
            {
                let content_type = content_type.to_ascii_lowercase();
                if content_type.contains("text/html")
                    || content_type.contains("application/json")
                    || content_type.contains("application/xml")
                    || content_type.contains("application/xhtml")
                {
                    return Err(format!(
                        "Media host '{}' returned {content_type} instead of an image.",
                        url.host_str().unwrap_or("unknown")
                    ));
                }
            }
        }

        let content_length = response.content_length().map(|value| value as i64);
        let content_range = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .map(parse_content_range);
        let (range_start, total_length) = content_range.unwrap_or((None, None));
        let entity_tag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_string());
        let last_modified = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| DateTime::parse_from_rfc2822(value).ok())
            .map(|value| value.with_timezone(&Utc));

        Ok(MediaResponse {
            content: Box::new(response),
            status_code: status.as_u16(),
            content_length,
            range_start,
            total_length,
            entity_tag,
            last_modified,
        })
    }

    pub fn get_bytes(&self, relative_url: &str) -> Result<Vec<u8>, String> {
        let response = self.get(relative_url)?;
        let bytes = response.bytes().map_err(|error| error.to_string())?;
        Ok(bytes.to_vec())
    }

    /// Reads a remote image with the same safeguards as the C# gallery layer:
    /// adaptive request slot, HTTPS-only URLs, provider referer/cookie headers,
    /// HTML/JSON rejection, a byte ceiling, and an empty-response check.
    pub fn read_media(
        &self,
        media_url: &str,
        referer_override: Option<&str>,
        maximum_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let url = Url::parse(media_url).map_err(|error| error.to_string())?;
        if url.scheme() != "https" {
            return Err("Only HTTPS media URLs are allowed.".into());
        }
        self.wait_for_slot();
        let mut request = self.client.get(url.clone()).header(
            ACCEPT,
            "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
        );
        if let Some(referer) = referer_override.or(self.referer.as_deref()) {
            request = request.header(REFERER, referer);
        }
        if let Some(cookie) = &self.cookie {
            request = request.header(COOKIE, cookie);
        }
        let response = request.send().map_err(|error| error.to_string())?;
        ensure_success(&response)?;
        if let Some(content_type) = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        {
            let content_type = content_type.to_ascii_lowercase();
            if content_type.contains("text/html")
                || content_type.contains("application/json")
                || content_type.contains("application/xml")
                || content_type.contains("application/xhtml")
            {
                return Err(format!(
                    "Media host '{}' returned {content_type} instead of an image.",
                    url.host_str().unwrap_or("unknown")
                ));
            }
        }

        let mut reader = response.take(maximum_bytes as u64 + 1);
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > maximum_bytes {
            return Err(format!(
                "Image response exceeds {} MB.",
                maximum_bytes / 1024 / 1024
            ));
        }
        if bytes.is_empty() {
            return Err("The image server returned an empty response.".into());
        }
        if looks_like_html(&bytes) {
            return Err(
                "The server returned HTML instead of an image (possible hotlink protection or access challenge)."
                    .into(),
            );
        }
        Ok(bytes)
    }

    pub fn download_simple(
        &self,
        media_url: &str,
        destination: &Path,
        expected_size: Option<i64>,
        mut progress: Option<&mut dyn FnMut(DownloadProgress)>,
        source_id: &str,
        post_id: i64,
    ) -> Result<PathBuf, String> {
        if destination.exists() {
            return Ok(destination.to_path_buf());
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let temporary = PathBuf::from(format!(
            "{}.{}.part",
            destination.display(),
            std::process::id()
        ));
        let result = (|| {
            let mut response = self.open_media(media_url, 0, None, None)?;
            if response.status_code >= 400 {
                return Err(format!("HTTP {}: media request failed.", response.status_code));
            }
            let mut file = fs::File::create(&temporary).map_err(|error| error.to_string())?;
            let started = Instant::now();
            let mut received = 0i64;
            let mut buffer = vec![0u8; 128 * 1024];
            let mut last_report = 0u64;
            loop {
                let read = response
                    .content
                    .read(&mut buffer)
                    .map_err(|error| error.to_string())?;
                if read == 0 {
                    break;
                }
                file.write_all(&buffer[..read])
                    .map_err(|error| error.to_string())?;
                received += read as i64;
                let elapsed_ms = started.elapsed().as_millis() as u64;
                if let Some(callback) = progress.as_deref_mut() {
                    if elapsed_ms.saturating_sub(last_report) >= 100 {
                        last_report = elapsed_ms;
                        callback(DownloadProgress {
                            bytes_received: received,
                            total_bytes: expected_size,
                            bytes_per_second: received as f64
                                / started.elapsed().as_secs_f64().max(0.001),
                            source_id: Some(source_id.to_string()),
                            post_id: Some(post_id),
                            is_completed: false,
                        });
                    }
                }
            }
            file.flush().map_err(|error| error.to_string())?;
            drop(file);
            if received == 0 {
                return Err("Media server returned an empty image response.".into());
            }
            if let Some(expected) = expected_size {
                if expected > 0 && received < expected {
                    return Err(format!(
                        "Incomplete download: received {received} of {expected} bytes."
                    ));
                }
            }
            if destination.exists() {
                let _ = fs::remove_file(&temporary);
            } else {
                fs::rename(&temporary, destination).map_err(|error| error.to_string())?;
            }
            if let Some(callback) = progress.as_deref_mut() {
                callback(DownloadProgress {
                    bytes_received: received,
                    total_bytes: Some(expected_size.unwrap_or(received)),
                    bytes_per_second: received as f64
                        / started.elapsed().as_secs_f64().max(0.001),
                    source_id: Some(source_id.to_string()),
                    post_id: Some(post_id),
                    is_completed: true,
                });
            }
            Ok(destination.to_path_buf())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

pub fn ensure_success(response: &Response) -> Result<(), String> {
    if response.status().is_success() {
        return Ok(());
    }
    let status = response.status();
    let detail = match status {
        StatusCode::TOO_MANY_REQUESTS => {
            "The gallery rate limit was reached. Wait and retry.".to_string()
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            "The gallery requires authentication or denied this request.".to_string()
        }
        StatusCode::NOT_FOUND => "The requested gallery resource was not found.".to_string(),
        _ => format!(
            "Gallery request failed with HTTP {} ({}).",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        ),
    };
    Err(format!("HTTP {}: {detail}", status.as_u16()))
}

pub fn parse_content_range(value: &str) -> (Option<i64>, Option<i64>) {
    // bytes 100-199/200
    let mut parts = value.split_whitespace();
    let _unit = parts.next();
    let range = parts.next().unwrap_or_default();
    let total = parts.next().unwrap_or_default();
    let start = range
        .split_once('-')
        .and_then(|(start, _)| start.parse::<i64>().ok());
    let total = total
        .trim_start_matches('/')
        .parse::<i64>()
        .ok()
        .filter(|value| *value >= 0);
    (start, total)
}

pub fn urlencoding(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

pub fn html_decode(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

/// Mirrors the C# `LooksLikeHtmlResponse` heuristic: after trimming a BOM and
/// whitespace, HTML/JSON/XML payloads start with a marker that no image format uses.
pub fn looks_like_html(bytes: &[u8]) -> bool {
    let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    let prefix = prefix
        .trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n'])
        .to_ascii_lowercase();
    prefix.starts_with("<!doctype")
        || prefix.starts_with("<html")
        || prefix.starts_with('<')
        || prefix.starts_with('{')
        || prefix.starts_with('[')
}

pub fn normalize_extension(value: Option<&str>, fallback_url: &str) -> String {
    let mut extension = value
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if extension.is_empty() {
        extension = Path::new(fallback_url)
            .extension()
            .map(|value| value.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
    }
    if !extension.starts_with('.') {
        extension.insert(0, '.');
    }
    if extension.len() < 2
        || extension.len() > 12
        || !extension[1..].chars().all(|character| character.is_ascii_alphanumeric())
    {
        extension = ".jpg".into();
    }
    extension
}

pub fn split_tags(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split_whitespace()
        .map(|value| value.to_string())
        .collect()
}

pub fn create_post(
    http: &HttpContext,
    id: Option<i64>,
    file_url: Option<&str>,
    preview_url: Option<&str>,
    tags: Vec<String>,
    width: Option<i32>,
    height: Option<i32>,
    file_size: Option<i64>,
    rating: Option<String>,
    extension: Option<&str>,
) -> Option<picturemobver_core::models::GalleryPost> {
    let id = id?;
    let file = http.resolve(file_url?)?;
    let preview = http.resolve(preview_url.unwrap_or_default()).unwrap_or_else(|| file.clone());
    let extension = normalize_extension(extension, file.as_str());
    Some(picturemobver_core::models::GalleryPost {
        source_id: http.source_id.clone(),
        id,
        preview_url: preview.to_string(),
        file_url: file.to_string(),
        tags,
        width,
        height,
        file_size,
        rating,
        file_extension: extension,
        sample_url: None,
        is_sample: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_like_html_rejects_markup_and_json_but_accepts_image_bytes() {
        assert!(looks_like_html(b"<!DOCTYPE html><html></html>"));
        assert!(looks_like_html(b"  \r\n<html><body></body></html>"));
        assert!(looks_like_html(b"{\"error\":\"hotlink\"}"));
        assert!(looks_like_html(b"[1,2,3]"));
        assert!(looks_like_html(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"));
        // PNG and JPEG signatures must not be mistaken for markup.
        assert!(!looks_like_html(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A]));
        assert!(!looks_like_html(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(!looks_like_html(b"GIF89a"));
    }

    #[test]
    fn normalize_extension_falls_back_to_jpg_for_invalid_values() {
        assert_eq!(normalize_extension(Some("PNG"), "https://x/y.png"), ".png");
        assert_eq!(normalize_extension(Some("bad/ext"), "https://x/y"), ".jpg");
        assert_eq!(normalize_extension(None, "https://x/y.webp"), ".webp");
    }
}
