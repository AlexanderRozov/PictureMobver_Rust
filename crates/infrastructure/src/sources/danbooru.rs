use crate::downloads::ResumableMediaTransferService;
use crate::sources::http::{
    normalize_extension, split_tags, HttpContext,
};
use picturemobver_core::gallery::{
    DownloadProgress, GallerySourceProvider, MediaResponse,
};
use picturemobver_core::models::{GalleryPost, GallerySearchPage, GallerySearchRequest};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const API_PAGE_SIZE: usize = 200;
/// Unauthenticated and Member Danbooru accounts can request at most 1,000 search
/// pages. At 200 posts per page that is a 200,000-post result window.
const MAXIMUM_SOURCE_PAGES_PER_QUERY: u32 = 1_000;
const MAXIMUM_REACHABLE_POSTS: i64 =
    (MAXIMUM_SOURCE_PAGES_PER_QUERY as i64) * (API_PAGE_SIZE as i64);

struct SearchState {
    posts: Vec<GalleryPost>,
    next_source_page: u32,
    exhausted: bool,
    total_count: Option<i64>,
}

pub struct DanbooruGalleryProvider {
    http: HttpContext,
    search_cache: Mutex<HashMap<String, SearchState>>,
}

impl DanbooruGalleryProvider {
    pub fn new(base_url: &str) -> Result<Self, String> {
        let mut http = HttpContext::new(
            "danbooru",
            "Danbooru",
            base_url,
            "PictureMobver/0.2 (gallery browser)",
            Duration::from_secs(30),
        )?;
        http.referer = None;
        Ok(Self {
            http,
            search_cache: Mutex::new(HashMap::new()),
        })
    }

    fn fetch_count(&self, source_query: &str) -> Option<i64> {
        let url = format!(
            "counts/posts.json?tags={}",
            crate::sources::http::urlencoding(source_query)
        );
        let full = self.http.base_url.join(&url).ok()?;
        let response = self
            .http
            .client
            .get(full)
            .timeout(Duration::from_millis(900))
            .send()
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let json: Value = response.json().ok()?;
        json.get("counts")
            .and_then(|counts| counts.get("posts"))
            .and_then(Value::as_i64)
    }

    fn fetch_source_page(&self, source_query: &str, source_page: u32) -> Result<(Vec<GalleryPost>, usize), String> {
        let url = format!(
            "posts.json?limit={API_PAGE_SIZE}&page={source_page}&tags={}",
            crate::sources::http::urlencoding(source_query)
        );
        let json = self.http.get_json(&url)?;
        let array = json
            .as_array()
            .ok_or_else(|| "Danbooru returned an unexpected posts response.".to_string())?;
        let raw_count = array.len();
        let posts = array.iter().filter_map(|element| self.parse_post(element)).collect();
        Ok((posts, raw_count))
    }

    fn parse_post(&self, element: &Value) -> Option<GalleryPost> {
        let id = element.get("id").and_then(Value::as_i64)?;
        let original = element.get("file_url").and_then(Value::as_str);
        let preview = element
            .get("preview_file_url")
            .and_then(Value::as_str)
            .or_else(|| element.get("large_file_url").and_then(Value::as_str))
            .or(original);
        let original_url = original.and_then(|value| self.http.resolve(value));
        let preview_url = preview.and_then(|value| self.http.resolve(value));
        let media_url = original_url.clone().or_else(|| preview_url.clone())?;
        let tags = split_tags(element.get("tag_string").and_then(Value::as_str));
        let extension = normalize_extension(
            None,
            media_url.path(),
        );
        Some(GalleryPost {
            source_id: self.http.source_id.clone(),
            id,
            preview_url: preview_url
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| media_url.to_string()),
            file_url: media_url.to_string(),
            tags,
            width: element
                .get("image_width")
                .and_then(Value::as_i64)
                .map(|value| value as i32),
            height: element
                .get("image_height")
                .and_then(Value::as_i64)
                .map(|value| value as i32),
            file_size: element.get("file_size").and_then(Value::as_i64),
            rating: element
                .get("rating")
                .and_then(Value::as_str)
                .map(|value| value.to_string()),
            file_extension: extension,
            sample_url: original_url
                .is_none()
                .then(|| preview_url.clone().map(|value| value.to_string()))
                .flatten(),
            is_sample: original_url.is_none() && preview_url.is_some(),
        })
    }

    pub fn parse_query(query: &str) -> ParsedQuery {
        ParsedQuery::parse(query)
    }
}

impl GallerySourceProvider for DanbooruGalleryProvider {
    fn source_id(&self) -> &str {
        "danbooru"
    }

    fn display_name(&self) -> &str {
        "Danbooru"
    }

    fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
        let requested_page = request.page.max(1);
        let page_size = request.page_size.clamp(1, 200) as usize;
        let parsed = ParsedQuery::parse(&request.tags);
        let cache_key = parsed.normalized_query.clone();
        let mut cache = self.search_cache.lock().unwrap();
        if !cache.contains_key(&cache_key) {
            if cache.len() >= 12 {
                if let Some(key) = cache.keys().next().cloned() {
                    cache.remove(&key);
                }
            }
            let total_count = self.fetch_count(&parsed.source_query);
            cache.insert(
                cache_key.clone(),
                SearchState {
                    posts: Vec::new(),
                    next_source_page: 1,
                    exhausted: false,
                    total_count,
                },
            );
        }
        let state = cache.get_mut(&cache_key).unwrap();
        let required_count = requested_page as usize * page_size;
        while !state.exhausted
            && state.posts.len() < required_count
            && state.next_source_page <= MAXIMUM_SOURCE_PAGES_PER_QUERY
        {
            let (posts, raw_count) =
                self.fetch_source_page(&parsed.source_query, state.next_source_page)?;
            state.next_source_page += 1;
            for post in posts {
                if parsed.matches(&post) {
                    state.posts.push(post);
                }
            }
            if raw_count < API_PAGE_SIZE || raw_count == 0 {
                state.exhausted = true;
            }
        }

        let skip = (requested_page as usize - 1) * page_size;
        let posts: Vec<GalleryPost> = state
            .posts
            .iter()
            .skip(skip)
            .take(page_size)
            .cloned()
            .collect();
        let has_more = state.posts.len() > skip + posts.len()
            || (!state.exhausted
                && state.next_source_page <= MAXIMUM_SOURCE_PAGES_PER_QUERY);
        let total_count = state.total_count;
        let total_count_is_exact = parsed
            .source_query
            .eq_ignore_ascii_case(&parsed.normalized_query);
        let total_pages = total_count.map(|count| total_pages_for(count, page_size));

        Ok(GallerySearchPage {
            posts,
            page: requested_page,
            has_more,
            total_count,
            is_total_count_exact: total_count_is_exact,
            total_pages,
        })
    }

    fn suggest_tags(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix.trim().len() < 2 {
            return Ok(Vec::new());
        }
        let url = format!(
            "tags.json?limit=12&search[name_matches]={}&search[order]=count",
            crate::sources::http::urlencoding(&format!("{prefix}*"))
        );
        let json = self.http.get_json(&url)?;
        let mut result = Vec::new();
        if let Some(array) = json.as_array() {
            for item in array {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    if !name.trim().is_empty()
                        && !result.iter().any(|value: &String| value.eq_ignore_ascii_case(name))
                    {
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
        let destination = destination_directory.join(format!("danbooru_{}{}", post.id, extension));
        self.http.download_simple(
            &post.file_url,
            &destination,
            post.file_size,
            progress,
            "danbooru",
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
        format!(
            "danbooru_{}{}",
            post.id,
            normalize_extension(Some(&post.file_extension), &post.file_url)
        )
    }

    fn set_credentials(&self, api_key: Option<String>, user_id: Option<String>) {
        self.http.set_credentials(api_key, user_id);
    }

    fn base_url(&self) -> &str {
        self.http.base_url.as_str()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParsedQuery {
    pub normalized_query: String,
    pub source_query: String,
    required_tags: Vec<String>,
    excluded_tags: Vec<String>,
    or_tags: Vec<String>,
    filters: Vec<(String, String, String)>,
}

impl ParsedQuery {
    pub fn parse(query: &str) -> Self {
        let mut tokens: Vec<String> = Vec::new();
        for token in query.split_whitespace() {
            if !tokens
                .iter()
                .any(|value| value.eq_ignore_ascii_case(token))
            {
                tokens.push(token.to_string());
            }
        }
        let mut required = Vec::new();
        let mut excluded = Vec::new();
        let mut or_tags = Vec::new();
        let mut filters = Vec::new();

        for token in &tokens {
            let mut value = token.as_str();
            let negative = value.starts_with('-');
            if negative {
                value = &value[1..];
            }
            if let Some(colon) = value.find(':') {
                if colon > 0 {
                    let field = value[..colon].to_ascii_lowercase();
                    let expression = &value[colon + 1..];
                    let op = if expression.starts_with(">=") {
                        ">="
                    } else if expression.starts_with("<=") {
                        "<="
                    } else if expression.starts_with('>') {
                        ">"
                    } else if expression.starts_with('<') {
                        "<"
                    } else {
                        "="
                    };
                    let filter_value = if op == "=" {
                        expression
                    } else {
                        &expression[op.len()..]
                    };
                    filters.push((
                        field,
                        if negative {
                            format!("!{op}")
                        } else {
                            op.to_string()
                        },
                        filter_value.to_string(),
                    ));
                    continue;
                }
            }
            if negative {
                excluded.push(value.to_string());
            } else if let Some(stripped) = value.strip_prefix('~') {
                if !stripped.is_empty() {
                    or_tags.push(stripped.to_string());
                }
            } else {
                required.push(value.to_string());
            }
        }

        let mut source_terms: Vec<String> = tokens
            .iter()
            .filter(|token| {
                let value = token.strip_prefix('-').unwrap_or(token);
                !value.contains(':') && !value.starts_with('~')
            })
            .take(2)
            .cloned()
            .collect();
        if source_terms.is_empty() {
            source_terms.extend(
                tokens
                    .iter()
                    .filter(|token| token.starts_with('~'))
                    .take(2)
                    .cloned(),
            );
        }
        source_terms.extend(
            tokens
                .iter()
                .filter(|token| {
                    let Some(colon) = token.find(':') else {
                        return false;
                    };
                    if colon == 0 {
                        return false;
                    }
                    let field = token[..colon].to_ascii_lowercase();
                    field == "order"
                        || !matches!(
                            field.as_str(),
                            "rating" | "id" | "width" | "height" | "filesize" | "file_size"
                        )
                })
                .cloned(),
        );
        let mut unique_source = Vec::new();
        for term in source_terms {
            if !unique_source
                .iter()
                .any(|value: &String| value.eq_ignore_ascii_case(&term))
            {
                unique_source.push(term);
            }
        }

        Self {
            normalized_query: tokens.join(" "),
            source_query: unique_source.join(" "),
            required_tags: required,
            excluded_tags: excluded,
            or_tags,
            filters,
        }
    }

    pub fn matches(&self, post: &GalleryPost) -> bool {
        for tag in &self.required_tags {
            if !post.tags.iter().any(|value| value.eq_ignore_ascii_case(tag)) {
                return false;
            }
        }
        for tag in &self.excluded_tags {
            if post.tags.iter().any(|value| value.eq_ignore_ascii_case(tag)) {
                return false;
            }
        }
        if !self.or_tags.is_empty()
            && !self
                .or_tags
                .iter()
                .any(|tag| post.tags.iter().any(|value| value.eq_ignore_ascii_case(tag)))
        {
            return false;
        }
        for (field, op, value) in &self.filters {
            if field == "order"
                || !matches!(
                    field.as_str(),
                    "rating" | "id" | "width" | "height" | "filesize" | "file_size"
                )
            {
                continue;
            }
            let negate = op.starts_with('!');
            let actual_op = op.trim_start_matches('!');
            let mut matches = match field.as_str() {
                "rating" => match_rating(post.rating.as_deref(), value),
                "id" => match_number(post.id, actual_op, value),
                "width" => post
                    .width
                    .map(|width| match_number(width as i64, actual_op, value))
                    .unwrap_or(false),
                "height" => post
                    .height
                    .map(|height| match_number(height as i64, actual_op, value))
                    .unwrap_or(false),
                "filesize" | "file_size" => post
                    .file_size
                    .map(|size| match_number(size, actual_op, value))
                    .unwrap_or(false),
                _ => true,
            };
            if negate {
                matches = !matches;
            }
            if !matches {
                return false;
            }
        }
        true
    }
}

fn match_rating(rating: Option<&str>, value: &str) -> bool {
    let expected = match value.to_ascii_lowercase().as_str() {
        "safe" | "general" => "g",
        "s" => "s",
        "questionable" | "q" => "q",
        "explicit" | "e" => "e",
        _ => value,
    };
    if value.eq_ignore_ascii_case("safe") {
        return rating
            .map(|rating| rating.eq_ignore_ascii_case("g"))
            .unwrap_or(false);
    }
    rating
        .map(|rating| rating.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

fn total_pages_for(total_count: i64, page_size: usize) -> i32 {
    let reachable = total_count.min(MAXIMUM_REACHABLE_POSTS);
    (((reachable as f64) / page_size.max(1) as f64).ceil() as i32).max(1)
}

fn match_number(actual: i64, op: &str, value: &str) -> bool {
    if let Some((lower, upper)) = value.split_once("..") {
        let lower_ok = lower.parse::<i64>().map(|lower| actual >= lower).unwrap_or(true);
        let upper_ok = upper.parse::<i64>().map(|upper| actual <= upper).unwrap_or(true);
        return lower_ok && upper_ok;
    }
    let Ok(expected) = value.parse::<i64>() else {
        return false;
    };
    match op {
        ">" => actual > expected,
        ">=" => actual >= expected,
        "<" => actual < expected,
        "<=" => actual <= expected,
        "!=" => actual != expected,
        _ => actual == expected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(tags: &[&str]) -> GalleryPost {
        GalleryPost {
            source_id: "danbooru".into(),
            id: 42,
            preview_url: String::new(),
            file_url: String::new(),
            tags: tags.iter().map(|value| value.to_string()).collect(),
            width: Some(1000),
            height: Some(800),
            file_size: Some(12345),
            rating: Some("g".into()),
            file_extension: ".jpg".into(),
            sample_url: None,
            is_sample: false,
        }
    }

    #[test]
    fn required_excluded_and_or_tags() {
        let parsed = ParsedQuery::parse("solo -water ~blue_sky ~red_sky");
        assert!(parsed.matches(&post(&["solo", "blue_sky"])));
        assert!(!parsed.matches(&post(&["solo", "water", "blue_sky"])));
        assert!(!parsed.matches(&post(&["solo", "green_sky"])));
    }

    #[test]
    fn numeric_and_rating_filters() {
        let parsed = ParsedQuery::parse("rating:safe width:>500 id:42");
        assert!(parsed.matches(&post(&[])));
        assert!(!ParsedQuery::parse("width:<500").matches(&post(&[])));
        assert!(!ParsedQuery::parse("rating:explicit").matches(&post(&[])));
    }

    #[test]
    fn source_query_keeps_unknown_filters() {
        // Mirrors the C# parser: the first two plain AND/NOT terms are sent to
        // Danbooru, known numeric/rating filters are post-filtered, and unknown
        // colon filters are forwarded to the API.
        let parsed = ParsedQuery::parse("solo -water width:>100 custom:value");
        assert_eq!(parsed.source_query, "solo -water custom:value");
    }

    #[test]
    fn source_query_falls_back_to_or_tags() {
        let parsed = ParsedQuery::parse("~blue_sky ~red_sky");
        assert_eq!(parsed.source_query, "~blue_sky ~red_sky");
    }

    #[test]
    fn total_pages_are_capped_at_the_200k_post_window() {
        // 1,000 API pages x 200 posts = 200,000 reachable posts.
        assert_eq!(total_pages_for(250_000, 50), 4_000);
        assert_eq!(total_pages_for(250_000, 200), 1_000);
        assert_eq!(total_pages_for(0, 50), 1);
    }
}
