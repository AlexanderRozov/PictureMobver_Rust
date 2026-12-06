use crate::sources::http::{html_decode, normalize_extension, urlencoding, HttpContext};
use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider, MediaResponse,
};
use picturemobver_core::models::{GalleryPost, GallerySearchPage, GallerySearchRequest};
use regex::Regex;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

/// E-Hentai HTML gallery provider. Search results represent galleries; downloading a
/// queued gallery enumerates its image pages and stores every image in a dedicated
/// subdirectory. Login-only ExHentai galleries are not supported.
pub struct EHentaiGalleryProvider {
    http: HttpContext,
}

impl EHentaiGalleryProvider {
    pub fn new() -> Result<Self, String> {
        let mut http = HttpContext::new(
            "e-hentai",
            "E-Hentai",
            "https://e-hentai.org",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/124.0.0.0 Safari/537.36",
            Duration::from_secs(45),
        )?;
        http.referer = Some("https://e-hentai.org/".into());
        http.min_interval = Duration::from_millis(500);
        Ok(Self { http })
    }

    fn resolve_site_page(&self, value: &str) -> Result<Url, String> {
        let url = self
            .http
            .base_url
            .join(value)
            .map_err(|error| error.to_string())?;
        if url.scheme() != "https"
            || url.host_str() != self.http.base_url.host_str()
        {
            return Err("E-Hentai returned an unexpected gallery page URL.".into());
        }
        Ok(url)
    }

    fn resolve_image_uri(&self, image_page_url: &str) -> Result<Url, String> {
        let html = self.http.get_text(image_page_url)?;
        let patterns = [
            r#"(?is)<img[^>]+id=["']img["'][^>]+src=["']([^"']+)["']"#,
            r#"(?is)<img[^>]+src=["']([^"']+)["'][^>]+id=["']img["']"#,
        ];
        for pattern in patterns {
            if let Some(captures) = Regex::new(pattern).unwrap().captures(&html) {
                let value = html_decode(captures.get(1).unwrap().as_str());
                return Url::parse(&value)
                    .map_err(|error| format!("Invalid E-Hentai image URL: {error}"));
            }
        }
        Err(format!(
            "E-Hentai image URL was not found for {image_page_url}"
        ))
    }

    fn first_image_page(&self, gallery_html: &str) -> Result<String, String> {
        let pattern = r#"(?is)href=["'](?<url>(?:(?:https?:)?//[^"']+)?/s/[^"']+)"#;
        let captures = Regex::new(pattern)
            .unwrap()
            .captures(gallery_html)
            .ok_or_else(|| "E-Hentai gallery contains no accessible image pages.".to_string())?;
        let value = html_decode(captures.name("url").unwrap().as_str());
        Ok(self.resolve_site_page(&value)?.to_string())
    }
}

impl GallerySourceProvider for EHentaiGalleryProvider {
    fn source_id(&self) -> &str {
        "e-hentai"
    }

    fn display_name(&self) -> &str {
        "E-Hentai"
    }

    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        let page = request.page.max(1);
        let search_parts: Vec<&str> = request.tags.split_whitespace().collect();
        let category = search_parts
            .iter()
            .find(|value| value.to_ascii_lowercase().starts_with("cats:"))
            .map(|value| &value[5..])
            .unwrap_or("0");
        let search = search_parts
            .iter()
            .filter(|value| !value.to_ascii_lowercase().starts_with("cats:"))
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        let mut current_url = format!(
            "/?f_cats={}&f_search={}",
            urlencoding(category),
            urlencoding(&search)
        );
        let mut html = String::new();
        for current_page in 1..=page {
            html = self.http.get_text(&current_url)?;
            if current_page == page {
                break;
            }
            let next_re = Regex::new(r#"(?is)<a\b[^>]*\bid=["']unext["'][^>]*\bhref=["'](?<url>[^"']+)["']"#).unwrap();
            let Some(captures) = next_re.captures(&html) else {
                return Ok(GallerySearchPage::new(Vec::new(), page, false));
            };
            let value = html_decode(captures.name("url").unwrap().as_str());
            current_url = self.resolve_site_page(&value)?.to_string();
        }

        let link_re = Regex::new(
            r#"(?is)href=["'](?<url>(?:(?:https?:)?//[^"']+)?/g/(?<id>\d+)/(?<token>[^/"']+)/?)[^"']*["']"#,
        )
        .unwrap();
        let row_end = "</tr>";
        let title_re = Regex::new(
            r#"(?is)<[^>]*class=["'][^"']*\bglink\b[^"']*["'][^>]*>(?<title>.*?)</[^>]+>"#,
        )
        .unwrap();
        let image_re = Regex::new(r"(?is)<img\b[^>]*>").unwrap();
        let tag_re = Regex::new(r"(?is)<.*?>").unwrap();

        let mut results = Vec::new();
        for captures in link_re.captures_iter(&html) {
            let Some(id) = captures
                .name("id")
                .and_then(|value| value.as_str().parse::<i64>().ok())
            else {
                continue;
            };
            let Some(match_start) = captures.get(0).map(|value| value.start()) else {
                continue;
            };
            let row_start = html[..match_start]
                .rfind("<tr")
                .map(|index| index)
                .unwrap_or(match_start);
            let row_end_index = html[match_start..]
                .find(row_end)
                .map(|index| match_start + index + row_end.len())
                .unwrap_or(match_start + captures.get(0).unwrap().as_str().len());
            let row = &html[row_start..row_end_index];
            let gallery_url = self.resolve_site_page(&html_decode(
                captures.name("url").unwrap().as_str(),
            ))?;

            let title = title_re
                .captures(row)
                .and_then(|captures| captures.name("title"))
                .map(|value| {
                    html_decode(tag_re.replace_all(value.as_str(), "").as_ref())
                        .trim()
                        .to_string()
                })
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| format!("Gallery {id}"));

            let mut preview = None;
            if let Some(image) = image_re.find(row) {
                for attribute in ["data-src", "src"] {
                    let pattern = format!(
                        r#"(?is)(?:^|\s){attribute}\s*=\s*["'](?<url>[^"']+)["']"#
                    );
                    if let Some(captures) = Regex::new(&pattern).unwrap().captures(image.as_str()) {
                        let candidate = html_decode(captures.name("url").unwrap().as_str())
                            .trim()
                            .to_string();
                        if candidate.to_ascii_lowercase().starts_with("data:")
                            || candidate.to_ascii_lowercase().contains("blank.gif")
                        {
                            continue;
                        }
                        preview = self.http.resolve(&candidate).map(|value| value.to_string());
                        if preview.is_some() {
                            break;
                        }
                    }
                }
            }

            results.push(GalleryPost {
                source_id: "e-hentai".into(),
                id,
                preview_url: preview.clone().unwrap_or_else(|| gallery_url.to_string()),
                file_url: gallery_url.to_string(),
                tags: vec![title],
                width: None,
                height: None,
                file_size: None,
                rating: Some("gallery".into()),
                file_extension: ".html".into(),
                sample_url: None,
                is_sample: false,
            });
        }

        let has_next_page = Regex::new(
            r#"(?is)<a\b[^>]*\bid=["']unext["'][^>]*\bhref=["']"#,
        )
        .unwrap()
        .is_match(&html);
        results.truncate(request.page_size.clamp(1, 100) as usize);
        Ok(GallerySearchPage {
            posts: results,
            page,
            has_more: has_next_page,
            total_count: None,
            is_total_count_exact: false,
            total_pages: None,
        })
    }

    fn suggest_tags(&self, _prefix: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn open_read(&self, media_url: &str) -> Result<Vec<u8>, String> {
        self.http
            .read_media(media_url, Some("https://e-hentai.org/"), 512 * 1024 * 1024)
    }

    fn open_viewer_read(&self, post: &GalleryPost, max_bytes: usize) -> Result<Vec<u8>, String> {
        let gallery_url = self.resolve_site_page(&post.file_url)?.to_string();
        let gallery_html = self.http.get_text(&gallery_url)?;
        let image_page = self.first_image_page(&gallery_html)?;
        let image_uri = self.resolve_image_uri(&image_page)?;
        self.http.read_media(image_uri.as_str(), Some(&image_page), max_bytes)
    }

    fn open_read_limited(&self, media_url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.http
            .read_media(media_url, Some("https://e-hentai.org/"), max_bytes)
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
        mut progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        let gallery_directory = destination_directory.join(format!("e-hentai_{}", post.id));
        std::fs::create_dir_all(&gallery_directory).map_err(|error| error.to_string())?;
        let gallery_url = self.resolve_site_page(&post.file_url)?.to_string();
        let first_page = self.http.get_text(&gallery_url)?;
        let count_re = Regex::new(r"(?i)>(?<count>[0-9,]+) pages?<").unwrap();
        let expected_count = count_re
            .captures(&first_page)
            .and_then(|captures| captures.name("count"))
            .and_then(|value| value.as_str().replace(',', "").parse::<usize>().ok())
            .unwrap_or(usize::MAX);

        let link_re = Regex::new(
            r#"(?is)href=["'](?<url>(?:(?:https?:)?//[^"']+)?/s/[^"']+)"#,
        )
        .unwrap();
        let mut image_page_urls: Vec<String> = Vec::new();
        for gallery_page in 0..1000usize {
            if image_page_urls.len() >= expected_count {
                break;
            }
            let page_html = if gallery_page == 0 {
                first_page.clone()
            } else {
                self.http.get_text(&format!(
                    "{}/?p={gallery_page}",
                    gallery_url.trim_end_matches('/')
                ))?
            };
            let previous_count = image_page_urls.len();
            for captures in link_re.captures_iter(&page_html) {
                let url = self
                    .resolve_site_page(&html_decode(captures.name("url").unwrap().as_str()))?
                    .to_string();
                if !image_page_urls.iter().any(|value| value.eq_ignore_ascii_case(&url)) {
                    image_page_urls.push(url);
                }
            }
            if image_page_urls.len() >= expected_count
                || image_page_urls.len() == previous_count
            {
                break;
            }
        }

        if image_page_urls.is_empty() {
            return Err("E-Hentai gallery contains no accessible image pages.".into());
        }

        let started = std::time::Instant::now();
        let mut total_bytes = 0i64;
        let mut downloaded = 0usize;
        for image_page_url in image_page_urls {
            let uri = self.resolve_image_uri(&image_page_url)?;
            let extension = normalize_extension(
                Path::new(uri.path())
                    .extension()
                    .map(|value| value.to_string_lossy().into_owned())
                    .as_deref(),
                uri.as_str(),
            );
            let destination = gallery_directory.join(format!(
                "{:04}{}",
                downloaded + 1,
                extension
            ));
            if !destination.exists() {
                let temporary = PathBuf::from(format!("{}.part", destination.display()));
                let result = (|| {
                    let mut response = self.http.open_media(uri.as_str(), 0, None, None)?;
                    if response.status_code >= 400 {
                        return Err(format!("HTTP {}: image request failed.", response.status_code));
                    }
                    let mut file = std::fs::File::create(&temporary)
                        .map_err(|error| error.to_string())?;
                    let mut buffer = vec![0u8; 128 * 1024];
                    loop {
                        use std::io::{Read, Write};
                        let read = response
                            .content
                            .read(&mut buffer)
                            .map_err(|error| error.to_string())?;
                        if read == 0 {
                            break;
                        }
                        file.write_all(&buffer[..read])
                            .map_err(|error| error.to_string())?;
                        total_bytes += read as i64;
                        if let Some(callback) = progress.as_deref_mut() {
                            callback(DownloadProgress {
                                bytes_received: total_bytes,
                                total_bytes: None,
                                bytes_per_second: total_bytes as f64
                                    / started.elapsed().as_secs_f64().max(0.001),
                                source_id: Some("e-hentai".into()),
                                post_id: Some(post.id),
                                is_completed: false,
                            });
                        }
                    }
                    file.flush().map_err(|error| error.to_string())?;
                    drop(file);
                    std::fs::rename(&temporary, &destination)
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })();
                if result.is_err() {
                    let _ = std::fs::remove_file(&temporary);
                }
                result?;
            }
            downloaded += 1;
        }

        if let Some(callback) = progress.as_deref_mut() {
            callback(DownloadProgress {
                bytes_received: total_bytes,
                total_bytes: Some(total_bytes),
                bytes_per_second: total_bytes as f64
                    / started.elapsed().as_secs_f64().max(0.001),
                source_id: Some("e-hentai".into()),
                post_id: Some(post.id),
                is_completed: true,
            });
        }
        Ok(gallery_directory)
    }

    fn download_single_image(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(destination_directory).map_err(|error| error.to_string())?;
        if let Ok(entries) = std::fs::read_dir(destination_directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .map(|value| value.to_string_lossy().starts_with(&format!("e-hentai_{}.", post.id)))
                    .unwrap_or(false)
                    && !path
                        .extension()
                        .map(|value| value.eq_ignore_ascii_case("part"))
                        .unwrap_or(false)
                {
                    return Ok(path);
                }
            }
        }

        let gallery_url = self.resolve_site_page(&post.file_url)?.to_string();
        let gallery_html = self.http.get_text(&gallery_url)?;
        let first_image_page = self.first_image_page(&gallery_html)?;
        let image_uri = self.resolve_image_uri(&first_image_page)?;
        let extension = normalize_extension(
            Path::new(image_uri.path())
                .extension()
                .map(|value| value.to_string_lossy().into_owned())
                .as_deref(),
            image_uri.as_str(),
        );
        let destination = destination_directory.join(format!("e-hentai_{}{}", post.id, extension));
        let temporary = PathBuf::from(format!(
            "{}.{}.part",
            destination.display(),
            std::process::id()
        ));
        let result = (|| {
            let mut response = self.http.open_media(image_uri.as_str(), 0, None, None)?;
            if response.status_code >= 400 {
                return Err(format!("HTTP {}: image request failed.", response.status_code));
            }
            let mut file = std::fs::File::create(&temporary).map_err(|error| error.to_string())?;
            std::io::copy(&mut response.content, &mut file).map_err(|error| error.to_string())?;
            std::fs::rename(&temporary, &destination).map_err(|error| error.to_string())?;
            Ok(destination.clone())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }

    fn supports_single_image(&self) -> bool {
        true
    }

    fn supports_resumable_transfer(&self) -> bool {
        false
    }

    fn get_download_file_name(&self, post: &GalleryPost) -> String {
        format!("e-hentai_{}", post.id)
    }

    fn base_url(&self) -> &str {
        self.http.base_url.as_str()
    }
}
