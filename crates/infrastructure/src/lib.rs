//! Filesystem, HTTP, SQLite, image codecs, caches and provider implementations.

pub mod caching;
pub mod downloads;
pub mod duplicates;
pub mod imaging;
pub mod retouch;
pub mod sources;

use std::path::PathBuf;

/// `%APPDATA%\PictureMobver` (or the platform equivalent).
pub fn app_data_directory() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| std::env::temp_dir())
        .join("PictureMobver")
}

pub fn ensure_app_data_directory() -> PathBuf {
    let path = app_data_directory();
    let _ = std::fs::create_dir_all(&path);
    path
}

pub fn temp_directory() -> PathBuf {
    std::env::temp_dir().join("PictureMobver")
}
