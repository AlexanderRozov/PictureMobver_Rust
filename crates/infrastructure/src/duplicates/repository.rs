use picturemobver_core::duplicates::{
    DuplicateFileRecord, DuplicateIndexRepository, DuplicateRoot, DuplicateScanResult,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const HASH_VERSION: i32 = 2;

/// Stores permanent roots, reusable file hashes, and the last completed result snapshot.
pub struct SqliteDuplicateIndexRepository {
    path: PathBuf,
    lock: Mutex<()>,
    initialized: Mutex<bool>,
}

impl SqliteDuplicateIndexRepository {
    pub fn new(path: Option<PathBuf>) -> Self {
        let path = path.unwrap_or_else(|| {
            crate::ensure_app_data_directory().join("duplicate-finder.db")
        });
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Self {
            path,
            lock: Mutex::new(()),
            initialized: Mutex::new(false),
        }
    }

    pub fn default_path() -> PathBuf {
        crate::ensure_app_data_directory().join("duplicate-finder.db")
    }

    fn open(&self) -> Result<Connection, String> {
        let connection = Connection::open(&self.path).map_err(|error| error.to_string())?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| error.to_string())?;
        connection
            .pragma_update(None, "busy_timeout", 5000)
            .map_err(|error| error.to_string())?;
        Ok(connection)
    }

    fn ensure_initialized(&self) -> Result<(), String> {
        {
            let initialized = self.initialized.lock().unwrap();
            if *initialized {
                return Ok(());
            }
        }
        let _guard = self.lock.lock().unwrap();
        {
            let initialized = self.initialized.lock().unwrap();
            if *initialized {
                return Ok(());
            }
        }
        let connection = self.open()?;
        connection
            .execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS duplicate_roots (
                    path TEXT PRIMARY KEY COLLATE NOCASE,
                    added_at_utc INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS duplicate_file_hashes (
                    path TEXT PRIMARY KEY COLLATE NOCASE,
                    size_bytes INTEGER NOT NULL,
                    last_write_ticks INTEGER NOT NULL,
                    sha256 TEXT NOT NULL,
                    phash TEXT NULL,
                    dhash TEXT NULL,
                    is_animated INTEGER NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    format TEXT NOT NULL,
                    hash_version INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS ix_duplicate_hashes_sha256 ON duplicate_file_hashes(sha256);
                CREATE TABLE IF NOT EXISTS duplicate_last_scan (
                    id INTEGER PRIMARY KEY CHECK(id=1),
                    result_json TEXT NOT NULL
                );
                "#,
            )
            .map_err(|error| error.to_string())?;
        *self.initialized.lock().unwrap() = true;
        Ok(())
    }
}

impl DuplicateIndexRepository for SqliteDuplicateIndexRepository {
    fn get_persistent_roots(&self) -> Result<Vec<DuplicateRoot>, String> {
        self.ensure_initialized()?;
        let connection = self.open()?;
        let mut statement = connection
            .prepare("SELECT path, added_at_utc FROM duplicate_roots ORDER BY path COLLATE NOCASE;")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                let path: String = row.get(0)?;
                let added: i64 = row.get(1)?;
                Ok(DuplicateRoot {
                    path: PathBuf::from(path),
                    added_at_utc: chrono::DateTime::from_timestamp_millis(added)
                        .unwrap_or_else(chrono::Utc::now),
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    fn add_persistent_root(&self, path: &Path) -> Result<(), String> {
        self.ensure_initialized()?;
        let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let connection = self.open()?;
        connection
            .execute(
                "INSERT INTO duplicate_roots(path, added_at_utc) VALUES(?1, ?2)
                 ON CONFLICT(path) DO NOTHING;",
                params![
                    full.to_string_lossy().to_string(),
                    chrono::Utc::now().timestamp_millis()
                ],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn remove_persistent_root(&self, path: &Path) -> Result<(), String> {
        self.ensure_initialized()?;
        let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let connection = self.open()?;
        connection
            .execute(
                "DELETE FROM duplicate_roots WHERE path=?1;",
                params![full.to_string_lossy().to_string()],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn get_cached_file(
        &self,
        path: &Path,
        size_bytes: i64,
        last_write_time_utc: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<DuplicateFileRecord>, String> {
        self.ensure_initialized()?;
        let connection = self.open()?;
        let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut statement = connection
            .prepare(
                "SELECT sha256, phash, dhash, is_animated, width, height, format
                 FROM duplicate_file_hashes
                 WHERE path=?1 AND size_bytes=?2 AND last_write_ticks=?3 AND hash_version=?4;",
            )
            .map_err(|error| error.to_string())?;
        let result = statement
            .query_row(
                params![
                    full.to_string_lossy().to_string(),
                    size_bytes,
                    last_write_time_utc.timestamp_millis(),
                    HASH_VERSION
                ],
                |row| {
                    let sha256: String = row.get(0)?;
                    let phash: Option<String> = row.get(1)?;
                    let dhash: Option<String> = row.get(2)?;
                    let is_animated: i32 = row.get(3)?;
                    let width: i32 = row.get(4)?;
                    let height: i32 = row.get(5)?;
                    let format: String = row.get(6)?;
                    Ok(DuplicateFileRecord {
                        full_path: full.clone(),
                        size_bytes,
                        last_write_time_utc,
                        sha256,
                        p_hash: phash.and_then(|value| u64::from_str_radix(&value, 16).ok()),
                        d_hash: dhash.and_then(|value| u64::from_str_radix(&value, 16).ok()),
                        is_animated: is_animated != 0,
                        width,
                        height,
                        format,
                    })
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        Ok(result)
    }

    fn save_cached_files(&self, files: &[DuplicateFileRecord]) -> Result<(), String> {
        if files.is_empty() {
            return Ok(());
        }
        self.ensure_initialized()?;
        let _guard = self.lock.lock().unwrap();
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        {
            let mut statement = transaction
                .prepare(
                    "INSERT INTO duplicate_file_hashes(
                        path, size_bytes, last_write_ticks, sha256, phash, dhash,
                        is_animated, width, height, format, hash_version)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(path) DO UPDATE SET
                        size_bytes=excluded.size_bytes, last_write_ticks=excluded.last_write_ticks,
                        sha256=excluded.sha256, phash=excluded.phash, dhash=excluded.dhash,
                        is_animated=excluded.is_animated, width=excluded.width,
                        height=excluded.height, format=excluded.format, hash_version=excluded.hash_version;",
                )
                .map_err(|error| error.to_string())?;
            for file in files {
                statement
                    .execute(params![
                        file.full_path.to_string_lossy().to_string(),
                        file.size_bytes,
                        file.last_write_time_utc.timestamp_millis(),
                        file.sha256,
                        file.p_hash.map(|value| format!("{value:016X}")),
                        file.d_hash.map(|value| format!("{value:016X}")),
                        if file.is_animated { 1 } else { 0 },
                        file.width,
                        file.height,
                        file.format,
                        HASH_VERSION
                    ])
                    .map_err(|error| error.to_string())?;
            }
        }
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(())
    }

    fn load_last_completed_scan(&self) -> Result<Option<DuplicateScanResult>, String> {
        self.ensure_initialized()?;
        let connection = self.open()?;
        let mut statement = connection
            .prepare("SELECT result_json FROM duplicate_last_scan WHERE id=1;")
            .map_err(|error| error.to_string())?;
        let json: Option<String> = statement
            .query_row([], |row| row.get(0))
            .optional()
            .map_err(|error| error.to_string())?;
        match json {
            Some(json) if !json.trim().is_empty() => serde_json::from_str(&json)
                .map(Some)
                .map_err(|error| error.to_string()),
            _ => Ok(None),
        }
    }

    fn save_last_completed_scan(&self, result: &DuplicateScanResult) -> Result<(), String> {
        self.ensure_initialized()?;
        let _guard = self.lock.lock().unwrap();
        let connection = self.open()?;
        let json = serde_json::to_string(result).map_err(|error| error.to_string())?;
        connection
            .execute(
                "INSERT INTO duplicate_last_scan(id, result_json) VALUES(1, ?1)
                 ON CONFLICT(id) DO UPDATE SET result_json=excluded.result_json;",
                params![json],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn clear_last_completed_scan(&self) -> Result<(), String> {
        self.ensure_initialized()?;
        let _guard = self.lock.lock().unwrap();
        let connection = self.open()?;
        connection
            .execute("DELETE FROM duplicate_last_scan WHERE id=1;", [])
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn repository_persists_roots_hashes_and_last_completed_result() {
        let directory = std::env::temp_dir().join(format!(
            "picturemobver-duplicate-index-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&directory);
        let database_path = directory.join("index.db");
        let _ = std::fs::remove_file(&database_path);

        let repository = SqliteDuplicateIndexRepository::new(Some(database_path));
        let root = directory.join("images");
        std::fs::create_dir_all(&root).unwrap();
        repository.add_persistent_root(&root).unwrap();

        let roots = repository.get_persistent_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, std::fs::canonicalize(&root).unwrap());

        let file = DuplicateFileRecord {
            full_path: root.join("image.png"),
            size_bytes: 123,
            last_write_time_utc: chrono::Utc.timestamp_opt(0, 0).unwrap(),
            sha256: "A".repeat(64),
            p_hash: Some(u64::MAX),
            d_hash: Some(0x1234),
            is_animated: false,
            width: 640,
            height: 480,
            format: "PNG".into(),
        };
        repository.save_cached_files(&[file.clone()]).unwrap();

        let cached = repository
            .get_cached_file(
                &file.full_path,
                file.size_bytes,
                file.last_write_time_utc,
            )
            .unwrap()
            .expect("cached file");
        assert_eq!(cached.sha256, file.sha256);
        assert_eq!(cached.p_hash, file.p_hash);
        assert_eq!(cached.d_hash, file.d_hash);

        let scan = DuplicateScanResult {
            started_at_utc: chrono::Utc::now(),
            completed_at_utc: chrono::Utc::now(),
            files: vec![file.clone()],
            exact_groups: Vec::new(),
            visual_groups: Vec::new(),
            errors: Vec::new(),
            p_hash_distance_threshold: Some(12),
            d_hash_distance_threshold: Some(6),
        };
        repository.save_last_completed_scan(&scan).unwrap();

        let restored = repository
            .load_last_completed_scan()
            .unwrap()
            .expect("restored scan");
        assert_eq!(restored.files.len(), 1);
        assert_eq!(restored.files[0].full_path, file.full_path);
        assert_eq!(restored.p_hash_distance_threshold, Some(12));
        assert_eq!(restored.d_hash_distance_threshold, Some(6));

        repository.clear_last_completed_scan().unwrap();
        assert!(repository.load_last_completed_scan().unwrap().is_none());

        drop(repository);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
