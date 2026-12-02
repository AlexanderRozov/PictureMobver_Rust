use crate::duplicates::hasher::ImageFileHasher;
use crate::duplicates::matcher::DuplicateMatcher;
use crate::sources::local_folder::scan_directory;
use picturemobver_core::duplicates::{
    DuplicateFileRecord, DuplicateIndexRepository, DuplicateScanError, DuplicateScanOptions,
    DuplicateScanProgress, DuplicateScanResult, DuplicateScanner,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Explicit, on-demand directory scanner. It has no watcher, timer, startup hook,
/// or background lifetime of its own.
pub struct DuplicateScannerImpl {
    pub repository: Option<Arc<dyn DuplicateIndexRepository>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl DuplicateScannerImpl {
    pub fn new(repository: Option<Arc<dyn DuplicateIndexRepository>>) -> Self {
        Self {
            repository,
            cancel: None,
        }
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn scan_with_progress(
        &self,
        options: &DuplicateScanOptions,
        progress: Option<&mut dyn FnMut(DuplicateScanProgress)>,
    ) -> Result<DuplicateScanResult, String> {
        if options.directories.is_empty() {
            return Err("At least one directory must be selected.".into());
        }
        if options.max_concurrency < 1 || options.max_concurrency > 32 {
            return Err("MaxConcurrency must be between 1 and 32.".into());
        }

        let started_at = chrono::Utc::now();
        let mut progress = progress;
        let mut errors: Vec<DuplicateScanError> = Vec::new();
        if let Some(callback) = progress.as_deref_mut() {
            callback(DuplicateScanProgress {
                discovered_files: 0,
                processed_files: 0,
                failed_files: 0,
                current_path: None,
            });
        }

        let extensions: HashSet<String> = [".png", ".jpg", ".jpeg", ".gif", ".webp"]
            .iter()
            .map(|value| value.to_string())
            .collect();
        let mut paths = Vec::new();
        for directory in &options.directories {
            if directory.as_os_str().is_empty() {
                continue;
            }
            let root = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.clone());
            if !root.is_dir() {
                errors.push(DuplicateScanError {
                    path: root,
                    message: "Directory does not exist or is unavailable.".into(),
                });
                continue;
            }
            match scan_directory(&root, options.recursive, &extensions) {
                Ok(mut found) => paths.append(&mut found),
                Err(error) => errors.push(DuplicateScanError {
                    path: root,
                    message: error,
                }),
            }
        }
        paths.sort_by_key(|path| path.to_string_lossy().to_ascii_lowercase());
        paths.dedup_by(|a, b| {
            a.to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy())
        });

        if let Some(callback) = progress.as_deref_mut() {
            callback(DuplicateScanProgress {
                discovered_files: paths.len(),
                processed_files: 0,
                failed_files: 0,
                current_path: None,
            });
        }

        let persistent_roots: Vec<PathBuf> = options
            .persistent_directories
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
            .collect();

        let results: Arc<Mutex<Vec<DuplicateFileRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let errors_shared: Arc<Mutex<Vec<DuplicateScanError>>> = Arc::new(Mutex::new(errors));
        let processed = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicUsize::new(0));
        let current_path = Arc::new(Mutex::new(None::<PathBuf>));
        let next_index = Arc::new(AtomicUsize::new(0));
        let total = paths.len();
        let worker_count = options.max_concurrency.min(paths.len().max(1));
        let cancel = self.cancel.clone();

        let mut handles = Vec::new();
        for _ in 0..worker_count {
            let paths = paths.clone();
            let results = results.clone();
            let errors = errors_shared.clone();
            let processed = processed.clone();
            let failed = failed.clone();
            let current_path = current_path.clone();
            let next_index = next_index.clone();
            let repository = self.repository.clone();
            let force = options.force_rescan;
            let persistent_roots = persistent_roots.clone();
            let cancel = cancel.clone();
            handles.push(std::thread::spawn(move || loop {
                if cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst))
                {
                    break;
                }
                let index = next_index.fetch_add(1, Ordering::SeqCst);
                if index >= paths.len() {
                    break;
                }
                let path = &paths[index];
                *current_path.lock().unwrap() = Some(path.clone());
                let result = try_get_cached_or_hash(
                    repository.as_ref(),
                    path,
                    force,
                    &persistent_roots,
                );
                match result {
                    Ok(record) => results.lock().unwrap().push(record),
                    Err(error) => {
                        failed.fetch_add(1, Ordering::SeqCst);
                        errors.lock().unwrap().push(DuplicateScanError {
                            path: path.clone(),
                            message: error,
                        });
                    }
                }
                processed.fetch_add(1, Ordering::SeqCst);
            }));
        }

        for handle in handles {
            handle.join().map_err(|_| "Duplicate scan worker panicked.".to_string())?;
        }

        if cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err("Scan cancelled.".into());
        }

        let mut file_results = results.lock().unwrap().clone();
        file_results.sort_by_key(|file| file.full_path.to_string_lossy().to_ascii_lowercase());

        if let Some(callback) = progress.as_deref_mut() {
            callback(DuplicateScanProgress {
                discovered_files: total,
                processed_files: processed.load(Ordering::SeqCst),
                failed_files: failed.load(Ordering::SeqCst),
                current_path: current_path.lock().unwrap().clone(),
            });
        }

        if let Some(repository) = &self.repository {
            if !persistent_roots.is_empty() {
                let persistent_files: Vec<DuplicateFileRecord> = file_results
                    .iter()
                    .filter(|file| is_within_roots(&file.full_path, &persistent_roots))
                    .cloned()
                    .collect();
                let _ = repository.save_cached_files(&persistent_files);
            }
        }

        let exact_groups = DuplicateMatcher::find_exact_groups(&file_results);
        let visual_groups = if options.include_visual_duplicates {
            DuplicateMatcher::find_visual_groups(
                &file_results,
                options.p_hash_distance_threshold,
                options.d_hash_distance_threshold,
            )?
        } else {
            Vec::new()
        };
        let mut errors = errors_shared.lock().unwrap().clone();
        errors.sort_by_key(|error| error.path.to_string_lossy().to_ascii_lowercase());

        Ok(DuplicateScanResult {
            started_at_utc: started_at,
            completed_at_utc: chrono::Utc::now(),
            files: file_results,
            exact_groups,
            visual_groups,
            errors,
            p_hash_distance_threshold: Some(options.p_hash_distance_threshold),
            d_hash_distance_threshold: Some(options.d_hash_distance_threshold),
        })
    }
}

impl DuplicateScanner for DuplicateScannerImpl {
    fn scan(
        &self,
        options: &DuplicateScanOptions,
        progress: Option<&mut dyn FnMut(DuplicateScanProgress)>,
    ) -> Result<DuplicateScanResult, String> {
        self.scan_with_progress(options, progress)
    }
}

fn try_get_cached_or_hash(
    repository: Option<&Arc<dyn DuplicateIndexRepository>>,
    path: &Path,
    force_rescan: bool,
    persistent_roots: &[PathBuf],
) -> Result<DuplicateFileRecord, String> {
    if !force_rescan && repository.is_some() && is_within_roots(path, persistent_roots) {
        if let Ok(metadata) = std::fs::metadata(path) {
            let modified = metadata
                .modified()
                .map(chrono::DateTime::<chrono::Utc>::from)
                .unwrap_or_else(|_| chrono::Utc::now());
            if let Some(cached) = repository
                .unwrap()
                .get_cached_file(path, metadata.len() as i64, modified)?
            {
                return Ok(cached);
            }
        }
    }
    ImageFileHasher::hash(path)
}

fn is_within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    roots.iter().any(|root| path.starts_with(root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    fn create_png() -> Vec<u8> {
        let mut image = RgbaImage::from_pixel(32, 32, Rgba([255, 255, 255, 255]));
        for y in 6..26u32 {
            for x in 6..26u32 {
                image.put_pixel(x, y, Rgba([139, 0, 0, 255]));
            }
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn overlapping_roots_do_not_count_the_same_path_twice() {
        let root = std::env::temp_dir().join(format!(
            "picturemobver-duplicate-scan-{}",
            std::process::id()
        ));
        let nested = root.join("nested");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&nested).unwrap();
        let bytes = create_png();
        std::fs::write(root.join("first.png"), &bytes).unwrap();
        std::fs::write(nested.join("copy.png"), &bytes).unwrap();

        let scanner = DuplicateScannerImpl::new(None);
        let options = DuplicateScanOptions {
            directories: vec![root.clone(), nested.clone()],
            recursive: true,
            include_visual_duplicates: true,
            force_rescan: true,
            max_concurrency: 2,
            ..DuplicateScanOptions::default()
        };
        let result = scanner.scan_with_progress(&options, None).unwrap();

        assert_eq!(result.files.len(), 2);
        assert_eq!(result.exact_groups.len(), 1);
        assert_eq!(result.exact_groups[0].files.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
