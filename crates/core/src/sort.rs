use crate::models::{SortMode, SortOperation};
use chrono::Utc;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Moves or copies one file and records enough information to undo the operation.
#[derive(Default)]
pub struct FileSortService;

impl FileSortService {
    pub fn sort(
        &self,
        source_path: &Path,
        destination_directory: &Path,
        mode: SortMode,
    ) -> io::Result<SortOperation> {
        if source_path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Source path is required.",
            ));
        }
        if destination_directory.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Destination directory is required.",
            ));
        }
        if !source_path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Source image not found.",
            ));
        }
        fs::create_dir_all(destination_directory)?;
        let file_name = source_path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid source path."))?;
        let destination = unique_path(destination_directory, Path::new(file_name));

        match mode {
            SortMode::Move => {
                if fs::rename(source_path, &destination).is_err() {
                    // A cross-device move needs copy + remove.
                    fs::copy(source_path, &destination)?;
                    fs::remove_file(source_path)?;
                }
            }
            SortMode::Copy => {
                fs::copy(source_path, &destination)?;
            }
        }

        Ok(SortOperation {
            source_path: source_path.to_path_buf(),
            destination_path: destination,
            mode,
            completed_at_utc: Utc::now(),
        })
    }

    pub fn undo(&self, operation: &SortOperation) -> io::Result<()> {
        if !operation.destination_path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Sorted file not found.",
            ));
        }
        if operation.mode == SortMode::Copy {
            fs::remove_file(&operation.destination_path)?;
            return Ok(());
        }

        if operation.source_path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Undo would overwrite an existing source file.",
            ));
        }
        if let Some(directory) = operation.source_path.parent() {
            fs::create_dir_all(directory)?;
        }
        if fs::rename(&operation.destination_path, &operation.source_path).is_err() {
            fs::copy(&operation.destination_path, &operation.source_path)?;
            fs::remove_file(&operation.destination_path)?;
        }
        Ok(())
    }
}

fn unique_path(directory: &Path, file_name: &Path) -> PathBuf {
    let path = directory.join(file_name);
    if !path.exists() {
        return path;
    }
    let stem = file_name
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = file_name
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    for index in 1.. {
        let candidate = directory.join(format!("{stem} ({index}){extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn copy_creates_unique_name_and_undo_deletes_copy() {
        let root = std::env::temp_dir().join(format!(
            "picturemobver-sort-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let source_dir = root.join("source");
        let dest_dir = root.join("dest");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let source = source_dir.join("image.jpg");
        fs::File::create(&source).unwrap().write_all(b"x").unwrap();
        fs::File::create(dest_dir.join("image.jpg"))
            .unwrap()
            .write_all(b"old")
            .unwrap();

        let service = FileSortService;
        let operation = service.sort(&source, &dest_dir, SortMode::Copy).unwrap();
        assert_eq!(
            operation.destination_path.file_name().unwrap(),
            "image (1).jpg"
        );
        assert!(source.exists());
        service.undo(&operation).unwrap();
        assert!(!operation.destination_path.exists());
        let _ = fs::remove_dir_all(root);
    }
}
