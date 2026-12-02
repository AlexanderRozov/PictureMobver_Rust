use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DuplicateGroupKind {
    Exact,
    Visual,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateRoot {
    pub path: PathBuf,
    pub added_at_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateScanOptions {
    pub directories: Vec<PathBuf>,
    pub recursive: bool,
    pub include_visual_duplicates: bool,
    pub force_rescan: bool,
    pub max_concurrency: usize,
    pub p_hash_distance_threshold: u32,
    pub d_hash_distance_threshold: u32,
    pub persistent_directories: Option<Vec<PathBuf>>,
}

impl Default for DuplicateScanOptions {
    fn default() -> Self {
        Self {
            directories: Vec::new(),
            recursive: true,
            include_visual_duplicates: true,
            force_rescan: false,
            max_concurrency: 4,
            p_hash_distance_threshold: 8,
            d_hash_distance_threshold: 10,
            persistent_directories: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateFileRecord {
    pub full_path: PathBuf,
    pub size_bytes: i64,
    pub last_write_time_utc: DateTime<Utc>,
    pub sha256: String,
    pub p_hash: Option<u64>,
    pub d_hash: Option<u64>,
    pub is_animated: bool,
    pub width: i32,
    pub height: i32,
    pub format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateScanError {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub kind: DuplicateGroupKind,
    pub files: Vec<DuplicateFileRecord>,
    pub maximum_p_hash_distance: Option<u32>,
    pub maximum_d_hash_distance: Option<u32>,
}

impl DuplicateGroup {
    pub fn wasted_bytes(&self) -> i64 {
        if self.files.len() <= 1 {
            return 0;
        }
        let mut sizes: Vec<i64> = self.files.iter().map(|file| file.size_bytes).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes.iter().skip(1).sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateScanProgress {
    pub discovered_files: usize,
    pub processed_files: usize,
    pub failed_files: usize,
    pub current_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateScanResult {
    pub started_at_utc: DateTime<Utc>,
    pub completed_at_utc: DateTime<Utc>,
    pub files: Vec<DuplicateFileRecord>,
    pub exact_groups: Vec<DuplicateGroup>,
    pub visual_groups: Vec<DuplicateGroup>,
    pub errors: Vec<DuplicateScanError>,
    pub p_hash_distance_threshold: Option<u32>,
    pub d_hash_distance_threshold: Option<u32>,
}

impl DuplicateScanResult {
    pub fn duplicate_group_count(&self) -> usize {
        self.exact_groups.len() + self.visual_groups.len()
    }

    pub fn duplicate_file_count(&self) -> usize {
        self.exact_groups
            .iter()
            .chain(self.visual_groups.iter())
            .map(|group| group.files.len())
            .sum()
    }
}

pub trait DuplicateIndexRepository: Send + Sync {
    fn get_persistent_roots(&self) -> Result<Vec<DuplicateRoot>, String>;
    fn add_persistent_root(&self, path: &std::path::Path) -> Result<(), String>;
    fn remove_persistent_root(&self, path: &std::path::Path) -> Result<(), String>;
    fn get_cached_file(
        &self,
        path: &std::path::Path,
        size_bytes: i64,
        last_write_time_utc: DateTime<Utc>,
    ) -> Result<Option<DuplicateFileRecord>, String>;
    fn save_cached_files(&self, files: &[DuplicateFileRecord]) -> Result<(), String>;
    fn load_last_completed_scan(&self) -> Result<Option<DuplicateScanResult>, String>;
    fn save_last_completed_scan(&self, result: &DuplicateScanResult) -> Result<(), String>;
    fn clear_last_completed_scan(&self) -> Result<(), String>;
}

pub trait DuplicateScanner {
    fn scan(
        &self,
        options: &DuplicateScanOptions,
        progress: Option<&mut dyn FnMut(DuplicateScanProgress)>,
    ) -> Result<DuplicateScanResult, String>;
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}
