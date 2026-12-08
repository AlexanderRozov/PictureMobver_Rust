use crate::sources::http::{html_decode, normalize_extension, urlencoding, HttpContext};
use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider, MediaResponse,
};
use picturemobver_core::models::{GalleryPost, GallerySearchPage, GallerySearchRequest};
use regex::Regex;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

/// E-Hentai HTML gallery provider. Search results represent galleries; downloading a
/// queued gallery enumerates its image pages and stores every image in a dedicated
/// subdirectory. Login-only ExHentai galleries are not supported.
pub struct EHentaiGalleryProvider {
    http: HttpContext,
    viewer_cache: Mutex<HashMap<String, ViewerGalleryCache>>,
}

#[derive(Default)]
struct ViewerGalleryCache {
    image_page_urls: Vec<String>,
    next_gallery_page_url: Option<String>,
    expected_count: Option<usize>,
    complete: bool,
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
        Ok(Self { http, viewer_cache: Mutex::new(HashMap::new()) })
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

    fn ensure_viewer_gallery_cache(&self, post: &GalleryPost, target_index: usize) -> Result<(), String> {
        let key = post.file_url.clone();
        let mut caches = self.viewer_cache.lock()
            .map_err(|_| "E-Hentai viewer cache lock is poisoned.".to_string())?;
        if !caches.contains_key(&key) {
            let gallery_url = self.resolve_site_page(&post.file_url)?.to_string();
            let html = self.http.get_text(&gallery_url)?;
            let expected_count = Self::parse_expected_count(&html);
            let mut cache = ViewerGalleryCache {
                next_gallery_page_url: Some(gallery_url),
                expected_count,
                ..ViewerGalleryCache::default()
            };
            self.append_viewer_image_pages(&mut cache, &html)?;
            cache.next_gallery_page_url = Self::next_gallery_page_url(&html, &self.http.base_url)?;
            cache.complete = cache.next_gallery_page_url.is_none();
            caches.insert(key.clone(), cache);
        }

        let cache = caches.get_mut(&key).expect("cache was inserted");
        while cache.image_page_urls.len() <= target_index && !cache.complete {
            let Some(next_url) = cache.next_gallery_page_url.clone() else {
                cache.complete = true;
                break;
            };
            let html = self.http.get_text(&next_url)?;
            self.append_viewer_image_pages(cache, &html)?;
            cache.next_gallery_page_url = Self::next_gallery_page_url(&html, &self.http.base_url)?;
            if cache.next_gallery_page_url.is_none() {
                cache.complete = true;
            }
            if cache.expected_count.map(|count| cache.image_page_urls.len() >= count).unwrap_or(false) {
                cache.complete = true;
                cache.next_gallery_page_url = None;
            }
        }
        Ok(())
    }

    fn append_viewer_image_pages(&self, cache: &mut ViewerGalleryCache, html: &str) -> Result<(), String> {
        let link_re = Regex::new(
            r#"(?is)href=["'](?<url>(?:(?:https?:)?//[^"']+)?/s/[^"']+)["']"#,
        ).map_err(|error| error.to_string())?;
        for captures in link_re.captures_iter(html) {
            let value = html_decode(captures.name("url").unwrap().as_str());
            let value = self.resolve_site_page(&value)?.to_string();
            if !cache.image_page_urls.iter().any(|url| url.eq_ignore_ascii_case(&value)) {
                cache.image_page_urls.push(value);
            }
        }
        Ok(())
    }

    /// "N pages" metadata cell first, then the "Showing a - b of N images" summary.
    fn parse_expected_count(html: &str) -> Option<usize> {
        let patterns = [
            r"(?i)>\s*(?<count>[0-9][0-9,]*)\s+pages?\s*<",
            r"(?i)\bof\s+(?<count>[0-9][0-9,]*)\s+(?:images?|pages?)\b",
        ];
        for pattern in patterns {
            let Ok(re) = Regex::new(pattern) else { continue };
            if let Some(count) = re.captures(html)
                .and_then(|captures| captures.name("count"))
                .and_then(|value| value.as_str().replace(',', "").parse::<usize>().ok())
                .filter(|count| *count > 0)
            {
                return Some(count);
            }
        }
        None
    }

    fn next_gallery_page_url(html: &str, base_url: &Url) -> Result<Option<String>, String> {
        let next_re = Regex::new(
            r#"(?is)<a\b[^>]*\bid=["']unext["'][^>]*\bhref=["'](?<url>[^"']+)["']"#,
        ).map_err(|error| error.to_string())?;
        // Real gallery listings use the numeric pager (table.ptt) whose ">" anchor has no id.
        let pager_re = Regex::new(
            r#"(?is)<a\b[^>]*\bhref=["'](?<url>[^"']+[?&]p=[0-9]+[^"']*)["'][^>]*>\s*(?:&gt;|>)\s*</a>"#,
        ).map_err(|error| error.to_string())?;
        let Some(captures) = next_re.captures(html).or_else(|| pager_re.captures(html)) else {
            return Ok(None);
        };
        let value = html_decode(captures.name("url").unwrap().as_str());
        let url = base_url.join(&value).map_err(|error| error.to_string())?;
        if url.scheme() != "https" || url.host_str() != base_url.host_str() {
            return Err("E-Hentai returned an unexpected gallery page URL.".into());
        }
        Ok(Some(url.to_string()))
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

fn write_ehentai_checkpoint(
    temporary: &Path,
    destination: &Path,
    gallery_id: i64,
    last_gallery_page: &str,
    expected_count: Option<usize>,
    processed_count: usize,
    completed: bool,
) -> Result<(), String> {
    let contents = format!(
        "source=e-hentai\ngallery_id={gallery_id}\nexpected_images={}\nprocessed_images={processed_count}\nlast_gallery_page={last_gallery_page}\ncompleted={completed}\n",
        expected_count.map(|value| value.to_string()).unwrap_or_else(|| "unknown".into())
    );
    std::fs::write(temporary, contents).map_err(|error| error.to_string())?;
    if destination.exists() {
        std::fs::remove_file(destination).map_err(|error| error.to_string())?;
    }
    std::fs::rename(temporary, destination).map_err(|error| error.to_string())
}

impl EHentaiGalleryProvider {
    fn download_archive_with_progress(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        mut progress: Option<&mut dyn FnMut(DownloadProgress)>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PathBuf, String> {
        use std::io::Read;

        let gallery_directory = destination_directory.join(format!("e-hentai_{}", post.id));
        std::fs::create_dir_all(&gallery_directory).map_err(|error| error.to_string())?;
        let mut gallery_url = self.resolve_site_page(&post.file_url)?.to_string();
        let mut page_html = self.http.get_text(&gallery_url)?;
        let expected_count = Self::parse_expected_count(&page_html);

        let image_link_re = Regex::new(
            r#"(?is)href=["'](?<url>(?:(?:https?:)?//[^"']+)?/s/[^"']+)["']"#,
        ).map_err(|error| error.to_string())?;
        let next_page_re = Regex::new(
            r#"(?is)<a\b[^>]*\bid=["']unext["'][^>]*\bhref=["'](?<url>[^"']+)["']"#,
        ).map_err(|error| error.to_string())?;
        let mut seen_gallery_pages = HashSet::new();
        let manifest_path = destination_directory.join(format!("e-hentai_{}.manifest.txt", post.id));
        let manifest_temp = destination_directory.join(format!("e-hentai_{}.manifest.txt.tmp", post.id));
        let started = std::time::Instant::now();
        let mut total_bytes = 0i64;
        let mut image_index = 0usize;

        loop {
            if cancelled() { return Err("Paused.".into()); }
            if !seen_gallery_pages.insert(gallery_url.to_ascii_lowercase()) {
                return Err("E-Hentai gallery pagination returned a repeated page URL.".into());
            }

            let mut seen_image_pages_on_page = HashSet::new();
            for captures in image_link_re.captures_iter(&page_html) {
                if cancelled() { return Err("Paused.".into()); }
                let raw_url = html_decode(captures.name("url").unwrap().as_str());
                let image_page_url = self.resolve_site_page(&raw_url)?.to_string();
                if !seen_image_pages_on_page.insert(image_page_url.to_ascii_lowercase()) {
                    continue;
                }

                image_index += 1;
                let prefix = format!("{:04}.", image_index);
                let existing = std::fs::read_dir(&gallery_directory)
                    .map_err(|error| error.to_string())?
                    .flatten()
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().starts_with(&prefix))
                            .unwrap_or(false)
                            && path.extension()
                                .map(|extension| !extension.eq_ignore_ascii_case("part")
                                    && !extension.eq_ignore_ascii_case("tmp"))
                                .unwrap_or(false)
                            && path.metadata().map(|metadata| metadata.len() > 0).unwrap_or(false)
                    });

                if existing.is_some() {
                    write_ehentai_checkpoint(
                        &manifest_temp, &manifest_path, post.id, &gallery_url,
                        expected_count, image_index, false,
                    )?;
                    continue;
                }

                let image_uri = self.resolve_image_uri(&image_page_url)?;
                let extension = normalize_extension(
                    Path::new(image_uri.path())
                        .extension()
                        .map(|value| value.to_string_lossy().into_owned())
                        .as_deref(),
                    image_uri.as_str(),
                );
                let destination = gallery_directory.join(format!("{image_index:04}{extension}"));
                let temporary = PathBuf::from(format!("{}.part", destination.display()));
                let result = (|| {
                    let mut response = self.http.open_media(image_uri.as_str(), 0, None, None)?;
                    if response.status_code >= 400 {
                        return Err(format!("HTTP {}: image request failed.", response.status_code));
                    }
                    let mut file = std::fs::File::create(&temporary)
                        .map_err(|error| error.to_string())?;
                    let mut buffer = vec![0u8; 128 * 1024];
                    loop {
                        if cancelled() { return Err("Paused.".into()); }
                        let read = response.content.read(&mut buffer)
                            .map_err(|error| error.to_string())?;
                        if read == 0 { break; }
                        file.write_all(&buffer[..read]).map_err(|error| error.to_string())?;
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
                    if std::fs::metadata(&temporary).map_err(|error| error.to_string())?.len() == 0 {
                        return Err(format!("E-Hentai returned an empty image at page {image_index}."));
                    }
                    std::fs::rename(&temporary, &destination).map_err(|error| error.to_string())?;
                    Ok(())
                })();
                if result.is_err() {
                    // Keep the .part file as a diagnostic/checkpoint artifact. The next
                    // attempt truncates it and starts this one image again; completed
                    // numbered files are never downloaded again.
                }
                result?;
                write_ehentai_checkpoint(
                    &manifest_temp, &manifest_path, post.id, &gallery_url,
                    expected_count, image_index, false,
                )?;
            }

            if expected_count.map(|count| image_index >= count).unwrap_or(false) {
                break;
            }
            let Some(next) = next_page_re.captures(&page_html) else {
                break;
            };
            let raw_next = html_decode(next.name("url").unwrap().as_str());
            let next_url = self.resolve_site_page(&raw_next)?.to_string();
            if seen_gallery_pages.contains(&next_url.to_ascii_lowercase()) {
                return Err("E-Hentai gallery pagination loop detected.".into());
            }
            page_html = self.http.get_text(&next_url)?;
            gallery_url = next_url;
        }

        if image_index == 0 {
            return Err("E-Hentai gallery contains no accessible image pages.".into());
        }
        if let Some(expected) = expected_count {
            if image_index < expected {
                return Err(format!(
                    "E-Hentai gallery ended after {image_index} of {expected} image pages."
                ));
            }
        }

        write_ehentai_checkpoint(
            &manifest_temp, &manifest_path, post.id, &gallery_url,
            expected_count, image_index, true,
        )?;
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

    fn viewer_media_count(&self, post: &GalleryPost) -> Result<Option<usize>, String> {
        self.ensure_viewer_gallery_cache(post, 0)?;
        let caches = self.viewer_cache.lock()
            .map_err(|_| "E-Hentai viewer cache lock is poisoned.".to_string())?;
        let cache = caches.get(&post.file_url)
            .ok_or_else(|| "E-Hentai viewer cache was not initialized.".to_string())?;
        Ok(cache.expected_count.or_else(|| cache.complete.then_some(cache.image_page_urls.len())))
    }

    fn open_viewer_read(&self, post: &GalleryPost, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.open_viewer_read_at(post, 0, max_bytes)
    }

    fn open_viewer_read_at(
        &self, post: &GalleryPost, media_index: usize, max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        self.ensure_viewer_gallery_cache(post, media_index)?;
        let image_page = {
            let caches = self.viewer_cache.lock()
                .map_err(|_| "E-Hentai viewer cache lock is poisoned.".to_string())?;
            caches.get(&post.file_url)
                .and_then(|cache| cache.image_page_urls.get(media_index))
                .cloned()
                .ok_or_else(|| format!("E-Hentai gallery has no image at index {}.", media_index + 1))?
        };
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
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
    ) -> Result<PathBuf, String> {
        self.download_archive_with_progress(post, destination_directory, progress, &|| false)
    }

    fn download_with_progress_cancellable(
        &self,
        post: &GalleryPost,
        destination_directory: &Path,
        progress: Option<&mut dyn FnMut(DownloadProgress)>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PathBuf, String> {
        self.download_archive_with_progress(post, destination_directory, progress, cancelled)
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
                        .map(|value| value.eq_ignore_ascii_case("part")
                            || value.eq_ignore_ascii_case("tmp")
                            || value.eq_ignore_ascii_case("txt"))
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
    fn is_download_directory_complete(&self, post: &GalleryPost, directory: &Path) -> bool {
        let Some(parent) = directory.parent() else { return false; };
        let manifest = parent.join(format!("e-hentai_{}.manifest.txt", post.id));
        let Ok(contents) = std::fs::read_to_string(manifest) else { return false; };
        let values: HashMap<&str, &str> = contents.lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        if values.get("completed").copied() != Some("true") {
            return false;
        }
        let expected = values.get("expected_images")
            .and_then(|value| value.parse::<usize>().ok());
        let processed = values.get("processed_images")
            .and_then(|value| value.parse::<usize>().ok());
        let Ok(entries) = std::fs::read_dir(directory) else { return false; };
        let image_count = entries.flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let stem = path.file_stem()?.to_string_lossy();
                let extension = path.extension()?.to_string_lossy();
                let numbered = stem.chars().all(|ch| ch.is_ascii_digit());
                let image_extension = matches!(extension.to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "avif");
                let non_empty = path.metadata().map(|meta| meta.len() > 0).unwrap_or(false);
                (numbered && image_extension && non_empty).then_some(path)
            })
            .count();
        image_count > 0 &&
            processed.map(|count| count == image_count).unwrap_or(false) &&
            expected.map(|count| count == image_count).unwrap_or(true)
    }

    fn base_url(&self) -> &str {
        self.http.base_url.as_str()
    }
}
