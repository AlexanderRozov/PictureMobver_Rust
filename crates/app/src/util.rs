use picturemobver_core::models::ImagePreview;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub const APP_NAME: &str = "PictureMobver";

#[derive(Debug, Clone)]
pub struct LocalGalleryFile {
    pub path: PathBuf,
    pub is_sample: bool,
    pub length: i64,
}

pub fn format_byte_count(bytes: i64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

pub fn format_rate(bytes_per_second: f64) -> String {
    format!("{}/s", format_byte_count(bytes_per_second.max(0.0) as i64))
}

pub fn texture_from_preview(
    ctx: &egui::Context,
    name: impl Into<String>,
    preview: &ImagePreview,
) -> egui::TextureHandle {
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [preview.width as usize, preview.height as usize],
        &preview.pixels,
    );
    ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
}

#[allow(dead_code)]
pub fn texture_from_rgba(
    ctx: &egui::Context,
    name: impl Into<String>,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> egui::TextureHandle {
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        rgba,
    );
    ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
}

fn has_valid_image_header(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    let read = file.read(&mut header).unwrap_or(0);
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "jpg" | "jpeg" => read >= 3 && header[..3] == [0xFF, 0xD8, 0xFF],
        "png" => {
            read >= 8
                && header[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        }
        "gif" => read >= 6 && (&header[..6] == b"GIF87a" || &header[..6] == b"GIF89a"),
        "webp" => read >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP",
        "bmp" => read >= 2 && &header[..2] == b"BM",
        "tif" | "tiff" => {
            read >= 4
                && (&header[..4] == [0x49, 0x49, 0x2A, 0x00]
                    || &header[..4] == [0x4D, 0x4D, 0x00, 0x2A])
        }
        "avif" => {
            read >= 12
                && &header[4..8] == b"ftyp"
                && (&header[8..12] == b"avif"
                    || &header[8..12] == b"avis"
                    || &header[8..12] == b"mif1")
        }
        _ => false,
    }
}

fn prefer(candidate: LocalGalleryFile, existing: &LocalGalleryFile) -> LocalGalleryFile {
    if candidate.is_sample != existing.is_sample {
        if candidate.is_sample {
            existing.clone()
        } else {
            candidate
        }
    } else if candidate.length > existing.length {
        candidate
    } else {
        existing.clone()
    }
}

/// Builds a lightweight index of image files already present in the selected gallery destination.
pub fn build_local_gallery_index(directory: &Path) -> HashMap<String, LocalGalleryFile> {
    let mut files = HashMap::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.len() == 0 {
            continue;
        }
        let extension = path
            .extension()
            .map(|value| value.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(
            extension.as_str(),
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "bmp" | "tif" | "tiff"
        ) {
            continue;
        }
        if !has_valid_image_header(&path) {
            continue;
        }
        let stem = path
            .file_stem()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_sample = stem
            .to_ascii_lowercase()
            .ends_with(picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX);
        let key = if is_sample {
            stem[..stem.len()
                - picturemobver_core::models::GalleryFileNaming::SAMPLE_SUFFIX.len()]
                .to_string()
        } else {
            stem
        };
        if key.is_empty() {
            continue;
        }
        let candidate = LocalGalleryFile {
            path,
            is_sample,
            length: metadata.len() as i64,
        };
        files
            .entry(key)
            .and_modify(|existing| {
                *existing = prefer(candidate.clone(), existing);
            })
            .or_insert(candidate);
    }
    files
}

#[allow(dead_code)]
pub fn post_key(source_id: &str, post_id: i64) -> String {
    format!("{source_id}_{post_id}")
}

pub fn open_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(path)
            })
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(path)
            })
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(path)
            })
            .spawn();
    }
}

pub fn pick_folder(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

#[allow(dead_code)]
pub fn pick_save_path(title: &str, file_name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .set_file_name(file_name)
        .save_file()
}
