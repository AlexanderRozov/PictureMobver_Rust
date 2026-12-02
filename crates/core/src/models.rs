use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Provider-neutral metadata for one remotely hosted gallery post.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GalleryPost {
    pub source_id: String,
    pub id: i64,
    pub preview_url: String,
    pub file_url: String,
    pub tags: Vec<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub file_size: Option<i64>,
    pub rating: Option<String>,
    pub file_extension: String,
    /// Gelbooru sample URL used when the original file URL is unavailable.
    pub sample_url: Option<String>,
    /// True when `file_url` points at a reduced-size sample, not the original.
    pub is_sample: bool,
}

impl GalleryPost {
    pub fn tag_text(&self) -> String {
        self.tags.join(" ")
    }

    pub fn dimensions_text(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w} × {h}"),
            _ => "Unknown dimensions".into(),
        }
    }

    pub fn file_size_text(&self) -> String {
        match self.file_size {
            Some(size) if size > 0 => format!("{} KB", size / 1024),
            _ => "Unknown size".into(),
        }
    }

    pub fn display_title(&self) -> String {
        format!(
            "{} #{} · {} · {}",
            self.source_id,
            self.id,
            self.dimensions_text(),
            self.file_size_text()
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GallerySearchRequest {
    pub tags: String,
    pub page: u32,
    pub page_size: u32,
}

impl Default for GallerySearchRequest {
    fn default() -> Self {
        Self {
            tags: String::new(),
            page: 1,
            page_size: 100,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GallerySearchPage {
    pub posts: Vec<GalleryPost>,
    pub page: u32,
    pub has_more: bool,
    pub total_count: Option<i64>,
    pub is_total_count_exact: bool,
    pub total_pages: Option<i32>,
}

impl GallerySearchPage {
    pub fn new(posts: Vec<GalleryPost>, page: u32, has_more: bool) -> Self {
        Self {
            posts,
            page,
            has_more,
            total_count: None,
            is_total_count_exact: true,
            total_pages: None,
        }
    }
}

/// Stable identity and source metadata for an image, independent of its storage provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageAsset {
    pub id: String,
    pub source_id: String,
    pub display_name: String,
    pub content_type: String,
    pub size_bytes: Option<i64>,
    pub last_modified: Option<DateTime<Utc>>,
    pub local_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImagePreview {
    pub width: u32,
    pub height: u32,
    pub row_bytes: usize,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageSourceRequest {
    pub source_id: String,
    pub location: PathBuf,
    pub recursive: bool,
    pub extensions: Option<HashSet<String>>,
}

impl ImageSourceRequest {
    pub fn new(source_id: impl Into<String>, location: impl Into<PathBuf>) -> Self {
        Self {
            source_id: source_id.into(),
            location: location.into(),
            recursive: true,
            extensions: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageFile {
    pub full_path: PathBuf,
    pub size_bytes: i64,
    pub last_modified_utc: DateTime<Utc>,
}

impl ImageFile {
    pub fn file_name(&self) -> String {
        self.full_path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SortDestination {
    pub name: String,
    pub directory_path: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SortMode {
    Move,
    Copy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SortOperation {
    pub source_path: PathBuf,
    pub destination_path: PathBuf,
    pub mode: SortMode,
    pub completed_at_utc: DateTime<Utc>,
}

/// File naming conventions shared by providers (writers) and the UI (readers).
pub struct GalleryFileNaming;

impl GalleryFileNaming {
    /// Appended to the file name when only a reduced-size sample could be saved instead of the original.
    pub const SAMPLE_SUFFIX: &'static str = "_sample";

    pub fn is_sample_file(path: Option<&Path>) -> bool {
        path.and_then(|value| value.file_stem())
            .map(|stem| {
                stem.to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(Self::SAMPLE_SUFFIX)
            })
            .unwrap_or(false)
    }

    pub fn media_file_name(source_id: &str, post_id: i64, extension: &str, sample: bool) -> String {
        let extension = extension.trim_start_matches('.').to_ascii_lowercase();
        let extension = if extension.is_empty() { "jpg" } else { &extension };
        let suffix = if sample { Self::SAMPLE_SUFFIX } else { "" };
        format!("{source_id}_{post_id}{suffix}.{extension}")
    }
}

/// Applies source-independent exclusion rules to gallery post metadata.
pub struct GalleryPostTagFilter;

impl GalleryPostTagFilter {
    /// Returns true when a post contains any excluded tag. E-Hentai currently exposes
    /// gallery titles instead of structured tags, so title words are used as a fallback.
    pub fn is_excluded_by_tags(post: &GalleryPost, excluded_tags: &[String]) -> bool {
        if excluded_tags.is_empty() {
            return false;
        }

        for excluded_tag in excluded_tags {
            if excluded_tag.trim().is_empty() {
                continue;
            }
            let normalized = normalize_tag(excluded_tag);
            if post
                .tags
                .iter()
                .any(|tag| normalize_tag(tag).eq_ignore_ascii_case(&normalized))
            {
                return true;
            }

            if post.source_id.eq_ignore_ascii_case("e-hentai")
                && title_contains_term(&post.tags, excluded_tag)
            {
                return true;
            }
        }
        false
    }
}

fn normalize_tag(value: &str) -> String {
    value.trim().replace(' ', "_")
}

fn normalize_title(value: &str) -> String {
    let replaced: String = value
        .chars()
        .map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { ' ' })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title_contains_term(title_parts: &[String], excluded_tag: &str) -> bool {
    let title = title_parts.join(" ").replace('_', " ");
    let term = excluded_tag.replace('_', " ");
    let term = term.trim();
    if term.is_empty() {
        return false;
    }
    format!(" {} ", normalize_title(&title)).contains(&format!(" {} ", normalize_title(term)))
}

/// Default image extensions supported by the local browser.
pub const DEFAULT_IMAGE_EXTENSIONS: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".webp"];

pub fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .map(|value| {
            let ext = format!(".{}", value.to_string_lossy().to_ascii_lowercase());
            DEFAULT_IMAGE_EXTENSIONS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

pub fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(source: &str, tags: &[&str]) -> GalleryPost {
        GalleryPost {
            source_id: source.into(),
            id: 1,
            preview_url: String::new(),
            file_url: String::new(),
            tags: tags.iter().map(|value| value.to_string()).collect(),
            width: None,
            height: None,
            file_size: None,
            rating: None,
            file_extension: "jpg".into(),
            sample_url: None,
            is_sample: false,
        }
    }

    #[test]
    fn excluded_tag_matches_normalized_spaces() {
        let p = post("danbooru", &["blue_sky", "solo"]);
        assert!(GalleryPostTagFilter::is_excluded_by_tags(&p, &["blue sky".into()]));
        assert!(!GalleryPostTagFilter::is_excluded_by_tags(&p, &["water".into()]));
    }

    #[test]
    fn e_hentai_title_fallback_uses_words() {
        let p = post("e-hentai", &["A_Blue-Sky Gallery"]);
        assert!(GalleryPostTagFilter::is_excluded_by_tags(&p, &["blue sky".into()]));
        assert!(!GalleryPostTagFilter::is_excluded_by_tags(&p, &["blues".into()]));
    }

    #[test]
    fn sample_names_are_detected_case_insensitively() {
        assert!(GalleryFileNaming::is_sample_file(Some(Path::new(
            "danbooru_12_SAMPLE.jpg"
        ))));
        assert!(!GalleryFileNaming::is_sample_file(Some(Path::new(
            "danbooru_12.jpg"
        ))));
    }
}
