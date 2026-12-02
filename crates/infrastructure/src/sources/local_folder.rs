use picturemobver_core::gallery::ImageSourceProvider;
use picturemobver_core::models::{
    is_supported_image, ImageAsset, ImageSourceRequest, DEFAULT_IMAGE_EXTENSIONS,
};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Streaming local-folder provider. It does not sort or materialize the whole folder.
pub struct LocalFolderImageSourceProvider;

impl LocalFolderImageSourceProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LocalFolderImageSourceProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageSourceProvider for LocalFolderImageSourceProvider {
    fn provider_id(&self) -> &str {
        "local-folder"
    }

    fn enumerate(
        &self,
        request: &ImageSourceRequest,
        callback: &mut dyn FnMut(ImageAsset),
    ) -> Result<(), String> {
        if !request.location.is_dir() {
            return Err(format!(
                "Source directory not found: {}",
                request.location.display()
            ));
        }

        let extensions: HashSet<String> = request
            .extensions
            .clone()
            .filter(|values| !values.is_empty())
            .unwrap_or_else(|| {
                DEFAULT_IMAGE_EXTENSIONS
                    .iter()
                    .map(|value| value.to_string())
                    .collect()
            });
        let extensions: HashSet<String> = extensions
            .into_iter()
            .map(|value| {
                let lower = value.to_ascii_lowercase();
                if lower.starts_with('.') {
                    lower
                } else {
                    format!(".{lower}")
                }
            })
            .collect();

        walk(
            &request.location,
            request.recursive,
            &extensions,
            callback,
            &mut |_| {},
        )
    }

    fn open_read(&self, asset: &ImageAsset) -> Result<Vec<u8>, String> {
        let path = asset
            .local_path
            .as_ref()
            .ok_or_else(|| "Local image asset has no path.".to_string())?;
        fs::read(path).map_err(|error| error.to_string())
    }
}

fn walk(
    directory: &Path,
    recursive: bool,
    extensions: &HashSet<String>,
    callback: &mut dyn FnMut(ImageAsset),
    on_error: &mut dyn FnMut(String),
) -> Result<(), String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            on_error(format!("{}: {error}", directory.display()));
            return Ok(());
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        // Ignore reparse points, matching the C# provider.
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if recursive {
                let _ = walk(&path, recursive, extensions, callback, on_error);
            }
            continue;
        }
        if !metadata.is_file() || !is_supported_image(&path) {
            continue;
        }
        let extension = path
            .extension()
            .map(|value| format!(".{}", value.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        if !extensions.contains(&extension) {
            continue;
        }
        let modified = metadata.modified().ok().and_then(|time| {
            time.duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| {
                    chrono::DateTime::from_timestamp(
                        duration.as_secs() as i64,
                        duration.subsec_nanos(),
                    )
                })
        });
        let full_path = fs::canonicalize(&path).unwrap_or(path.clone());
        callback(ImageAsset {
            id: full_path.to_string_lossy().into_owned(),
            source_id: "local-folder".into(),
            display_name: path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default(),
            content_type: content_type_for(&path).into(),
            size_bytes: Some(metadata.len() as i64),
            last_modified: modified,
            local_path: Some(full_path),
        });
    }
    Ok(())
}

pub fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "application/octet-stream",
    }
}

/// Recursively scans a directory and returns a sorted snapshot. Used by the duplicate
/// finder and by callers that explicitly need the complete list.
pub fn scan_directory(
    directory: &Path,
    recursive: bool,
    extensions: &HashSet<String>,
) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    collect_files(directory, recursive, extensions, &mut files);
    files.sort_by_key(|path| path.to_string_lossy().to_ascii_lowercase());
    Ok(files)
}

fn collect_files(
    directory: &Path,
    recursive: bool,
    extensions: &HashSet<String>,
    files: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if recursive {
                collect_files(&path, recursive, extensions, files);
            }
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let extension = path
            .extension()
            .map(|value| format!(".{}", value.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        if extensions.contains(&extension) {
            files.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_supported_images_and_skips_other_files() {
        let root = std::env::temp_dir().join(format!(
            "picturemobver-source-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        std::fs::write(root.join("one.png"), b"png").unwrap();
        std::fs::write(root.join("two.webp"), b"webp").unwrap();
        std::fs::write(root.join("notes.txt"), b"text").unwrap();

        let provider = LocalFolderImageSourceProvider::new();
        let request = ImageSourceRequest::new("local:test", root.clone());
        let mut found = Vec::new();
        provider
            .enumerate(&request, &mut |asset| found.push(asset.display_name))
            .unwrap();

        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|name| name == "one.png"));
        assert!(found.iter().any(|name| name == "two.webp"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
