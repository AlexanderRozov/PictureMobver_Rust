use crossbeam_channel::Sender;
use picturemobver_core::gallery::{DownloadProgress, GallerySourceProvider};
use picturemobver_core::models::{GalleryFileNaming, GalleryPost};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum GalleryDownloadStatus {
    Pending,
    Downloading,
    Completed,
    Failed,
    Unavailable,
}

impl GalleryDownloadStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Downloading => "Downloading",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Unavailable => "Unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GalleryDownloadOrder {
    OldestFirst,
    NewestFirst,
    PostIdAscending,
    PostIdDescending,
}

impl GalleryDownloadOrder {
    pub const ALL: [Self; 4] = [
        Self::OldestFirst,
        Self::NewestFirst,
        Self::PostIdAscending,
        Self::PostIdDescending,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OldestFirst => "Oldest first",
            Self::NewestFirst => "Newest first",
            Self::PostIdAscending => "Post ID ascending",
            Self::PostIdDescending => "Post ID descending",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GalleryDownloadQueueItem {
    pub source_id: String,
    pub post_id: i64,
    pub post: GalleryPost,
    pub destination_directory: PathBuf,
    pub status: GalleryDownloadStatus,
    pub downloaded_path: Option<PathBuf>,
    pub error: Option<String>,
    pub added_at_utc: chrono::DateTime<chrono::Utc>,
}

impl GalleryDownloadQueueItem {
    pub fn display_label(&self) -> String {
        let mut value = format!(
            "{} #{} · {}",
            self.source_id,
            self.post_id,
            self.status.label()
        );
        if let Some(error) = &self.error {
            if !error.trim().is_empty() {
                value.push_str(" · ");
                value.push_str(error);
            }
        }
        value
    }
}

#[derive(Debug, Clone)]
pub enum QueueEvent {
    Lane { lane: usize, title: String, progress: f32, indeterminate: bool },
    Progress(DownloadProgress),
    ItemUpdated(GalleryDownloadQueueItem),
    Finished,
}

struct Inner {
    items: HashMap<(String, i64), GalleryDownloadQueueItem>,
    order: GalleryDownloadOrder,
    initialized: bool,
}

struct GlobalSlots {
    active: Mutex<Vec<bool>>,
    changed: Condvar,
    maximum: AtomicUsize,
}

impl GlobalSlots {
    fn new(maximum: usize) -> Self {
        Self {
            active: Mutex::new(vec![false; 4]),
            changed: Condvar::new(),
            maximum: AtomicUsize::new(maximum.clamp(1, 4)),
        }
    }

    fn set_maximum(&self, maximum: usize) {
        self.maximum.store(maximum.clamp(1, 4), Ordering::SeqCst);
        self.changed.notify_all();
    }

    fn acquire(&self, cancelled: &AtomicBool) -> Option<usize> {
        let mut active = self.active.lock().unwrap();
        loop {
            let maximum = self.maximum.load(Ordering::SeqCst).min(active.len());
            if let Some(index) = active[..maximum].iter().position(|used| !*used) {
                active[index] = true;
                return Some(index + 1);
            }
            if cancelled.load(Ordering::SeqCst) {
                return None;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(active, Duration::from_millis(100))
                .unwrap();
            active = guard;
        }
    }

    fn release(&self, lane: usize) {
        let mut active = self.active.lock().unwrap();
        if let Some(slot) = lane.checked_sub(1).and_then(|index| active.get_mut(index)) {
            *slot = false;
        }
        self.changed.notify_all();
    }

    fn status(&self) -> (usize, usize, usize) {
        let active = self.active.lock().unwrap();
        let maximum = self.maximum.load(Ordering::SeqCst);
        (maximum, maximum, active.iter().filter(|used| **used).count())
    }
}

/// SQLite-backed durable download queue. State transitions are committed individually,
/// so a large queue does not require rewriting a JSON document after every file.
pub struct GalleryDownloadQueue {
    database_path: PathBuf,
    legacy_json_path: Option<PathBuf>,
    inner: Arc<Mutex<Inner>>,
    global_slots: Arc<GlobalSlots>,
}

impl GalleryDownloadQueue {
    pub fn new(storage_path: Option<PathBuf>) -> Self {
        let (database_path, legacy_json_path) = match storage_path {
            None => {
                let directory = crate::ensure_app_data_directory();
                (
                    directory.join("gallery-download-queue.db"),
                    Some(directory.join("gallery-download-queue.json")),
                )
            }
            Some(path) => {
                if path
                    .extension()
                    .map(|value| value.eq_ignore_ascii_case("json"))
                    .unwrap_or(false)
                {
                    (PathBuf::from(format!("{}.db", path.display())), Some(path))
                } else {
                    (
                        path.clone(),
                        Some(PathBuf::from(format!("{}.json", path.display()))),
                    )
                }
            }
        };
        if let Some(parent) = database_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            database_path,
            legacy_json_path,
            inner: Arc::new(Mutex::new(Inner {
                items: HashMap::new(),
                order: GalleryDownloadOrder::OldestFirst,
                initialized: false,
            })),
            global_slots: Arc::new(GlobalSlots::new(3)),
        }
    }

    pub fn default_path() -> PathBuf {
        crate::ensure_app_data_directory().join("gallery-download-queue.db")
    }

    pub fn queue_order(&self) -> GalleryDownloadOrder {
        self.inner.lock().unwrap().order
    }

    pub fn items(&self) -> Vec<GalleryDownloadQueueItem> {
        let inner = self.inner.lock().unwrap();
        let mut items: Vec<_> = inner.items.values().cloned().collect();
        items.sort_by_key(|item| std::cmp::Reverse(item.added_at_utc));
        items
    }

    pub fn pending_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .items
            .values()
            .filter(|item| {
                matches!(
                    item.status,
                    GalleryDownloadStatus::Pending | GalleryDownloadStatus::Downloading
                )
            })
            .count()
    }

    /// Returns queue status totals without cloning or sorting queue items.
    pub fn status_counts(&self) -> (usize, usize, usize, usize, usize) {
        let inner = self.inner.lock().unwrap();
        let mut counts = (0, 0, 0, 0, 0);
        for item in inner.items.values() {
            match item.status {
                GalleryDownloadStatus::Pending => counts.0 += 1,
                GalleryDownloadStatus::Downloading => counts.1 += 1,
                GalleryDownloadStatus::Completed => counts.2 += 1,
                GalleryDownloadStatus::Failed => counts.3 += 1,
                GalleryDownloadStatus::Unavailable => counts.4 += 1,
            }
        }
        counts
    }

    pub fn status_counts_for_source(&self, source_id: &str) -> (usize, usize, usize, usize, usize) {
        let inner = self.inner.lock().unwrap();
        let mut counts = (0, 0, 0, 0, 0);
        for item in inner.items.values().filter(|item| item.source_id.eq_ignore_ascii_case(source_id)) {
            match item.status {
                GalleryDownloadStatus::Pending => counts.0 += 1,
                GalleryDownloadStatus::Downloading => counts.1 += 1,
                GalleryDownloadStatus::Completed => counts.2 += 1,
                GalleryDownloadStatus::Failed => counts.3 += 1,
                GalleryDownloadStatus::Unavailable => counts.4 += 1,
            }
        }
        counts
    }

    /// Checks only the requested queue entries without cloning the full queue.
    pub fn are_items_terminal(&self, source_id: &str, post_ids: &[i64]) -> bool {
        let inner = self.inner.lock().unwrap();
        let source_id = source_id.to_string();
        post_ids.iter().all(|post_id| {
            inner
                .items
                .get(&(source_id.clone(), *post_id))
                .is_some_and(|item| {
                    matches!(
                        item.status,
                        GalleryDownloadStatus::Completed
                            | GalleryDownloadStatus::Failed
                            | GalleryDownloadStatus::Unavailable
                    )
                })
        })
    }

    pub fn get_concurrency_status(&self) -> (usize, usize, usize) {
        self.global_slots.status()
    }

    pub fn set_concurrency_limit(&self, maximum: usize) {
        self.global_slots.set_maximum(maximum);
    }

    pub fn load(&self) -> Result<(), String> {
        {
            let inner = self.inner.lock().unwrap();
            if inner.initialized {
                return Ok(());
            }
        }
        let connection = self.open()?;
        connection
            .execute_batch(
                r#"
                PRAGMA journal_mode=WAL;
                CREATE TABLE IF NOT EXISTS gallery_download_queue (
                    source_id TEXT NOT NULL,
                    post_id INTEGER NOT NULL,
                    post_json TEXT NOT NULL,
                    destination_directory TEXT NOT NULL,
                    status INTEGER NOT NULL,
                    downloaded_path TEXT NULL,
                    error TEXT NULL,
                    added_at_utc INTEGER NOT NULL,
                    PRIMARY KEY (source_id, post_id)
                );
                CREATE INDEX IF NOT EXISTS ix_gallery_queue_status_source
                ON gallery_download_queue(status, source_id);
                CREATE TABLE IF NOT EXISTS gallery_content_hashes (
                    content_sha256 TEXT PRIMARY KEY,
                    file_path TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS gallery_queue_settings (
                    setting_key TEXT PRIMARY KEY,
                    setting_value TEXT NOT NULL
                );
                "#,
            )
            .map_err(|error| error.to_string())?;

        self.migrate_legacy_json(&connection)?;

        let mut order = GalleryDownloadOrder::OldestFirst;
        if let Ok(value) = connection.query_row(
            "SELECT setting_value FROM gallery_queue_settings WHERE setting_key='order';",
            [],
            |row| row.get::<_, String>(0),
        ) {
            order = match value.to_ascii_lowercase().as_str() {
                "newestfirst" => GalleryDownloadOrder::NewestFirst,
                "postidascending" => GalleryDownloadOrder::PostIdAscending,
                "postiddescending" => GalleryDownloadOrder::PostIdDescending,
                _ => GalleryDownloadOrder::OldestFirst,
            };
        }

        let mut statement = connection
            .prepare(
                "SELECT source_id, post_id, post_json, destination_directory,
                        status, downloaded_path, error, added_at_utc
                 FROM gallery_download_queue;",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                let source_id: String = row.get(0)?;
                let post_id: i64 = row.get(1)?;
                let post_json: String = row.get(2)?;
                let destination: String = row.get(3)?;
                let status: i32 = row.get(4)?;
                let downloaded_path: Option<String> = row.get(5)?;
                let error: Option<String> = row.get(6)?;
                let added: i64 = row.get(7)?;
                Ok((
                    source_id,
                    post_id,
                    post_json,
                    destination,
                    status,
                    downloaded_path,
                    error,
                    added,
                ))
            })
            .map_err(|error| error.to_string())?;

        let mut loaded = HashMap::new();
        let mut recovered = Vec::new();
        for row in rows {
            let (source_id, post_id, post_json, destination, status, path, error, added) =
                row.map_err(|error| error.to_string())?;
            let Ok(post) = serde_json::from_str::<GalleryPost>(&post_json) else {
                continue;
            };
            let status = match status {
                0 => GalleryDownloadStatus::Pending,
                1 => GalleryDownloadStatus::Downloading,
                2 => GalleryDownloadStatus::Completed,
                3 => GalleryDownloadStatus::Failed,
                _ => GalleryDownloadStatus::Unavailable,
            };
            let mut item = GalleryDownloadQueueItem {
                source_id,
                post_id,
                post,
                destination_directory: PathBuf::from(destination),
                status,
                downloaded_path: path.map(PathBuf::from),
                error,
                added_at_utc: chrono::DateTime::from_timestamp_millis(added)
                    .unwrap_or_else(chrono::Utc::now),
            };
            let missing = item
                .downloaded_path
                .as_ref()
                .is_none_or(|path| !path.exists());
            if item.status == GalleryDownloadStatus::Downloading
                || (item.status == GalleryDownloadStatus::Completed && missing)
            {
                item.status = GalleryDownloadStatus::Pending;
                item.downloaded_path = None;
                item.error = Some("Recovered after interruption; file is missing.".into());
                recovered.push(item.clone());
            }
            loaded.insert((item.source_id.clone(), item.post_id), item);
        }

        for item in &recovered {
            let _ = self.upsert(&connection, item);
        }

        // Remove stale content hashes.
        let mut stale = Vec::new();
        {
            let mut statement = connection
                .prepare("SELECT content_sha256, file_path FROM gallery_content_hashes;")
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| error.to_string())?;
            for row in rows.flatten() {
                if !Path::new(&row.1).exists() {
                    stale.push(row.0);
                }
            }
        }
        for hash in stale {
            let _ = connection.execute(
                "DELETE FROM gallery_content_hashes WHERE content_sha256=?1;",
                params![hash],
            );
        }

        let mut inner = self.inner.lock().unwrap();
        inner.items = loaded;
        inner.order = order;
        inner.initialized = true;
        Ok(())
    }

    pub fn enqueue(
        &self,
        posts: &[GalleryPost],
        destination_directory: &Path,
    ) -> Result<usize, String> {
        self.load()?;
        let mut connection = self.open()?;
        // Bulk enqueue can contain thousands of posts. Commit the batch once
        // instead of forcing one SQLite transaction and journal update per row.
        let transaction = connection.transaction().map_err(|error| error.to_string())?;
        let mut added = 0;
        let mut inner = self.inner.lock().unwrap();
        let mut committed_items = Vec::new();
        for post in posts {
            let key = (post.source_id.clone(), post.id);
            if let Some(existing) = inner.items.get(&key) {
                if matches!(
                    existing.status,
                    GalleryDownloadStatus::Pending | GalleryDownloadStatus::Downloading
                ) {
                    continue;
                }
                if existing.status == GalleryDownloadStatus::Completed
                    && existing
                        .downloaded_path
                        .as_ref()
                        .is_some_and(|path| path.exists())
                {
                    continue;
                }
            }
            let item = GalleryDownloadQueueItem {
                source_id: post.source_id.clone(),
                post_id: post.id,
                post: post.clone(),
                destination_directory: destination_directory.to_path_buf(),
                status: GalleryDownloadStatus::Pending,
                downloaded_path: None,
                error: None,
                added_at_utc: chrono::Utc::now(),
            };
            self.upsert(&transaction, &item)?;
            committed_items.push((key, item));
            added += 1;
        }
        transaction.commit().map_err(|error| error.to_string())?;
        for (key, item) in committed_items {
            inner.items.insert(key, item);
        }
        Ok(added)
    }

    pub fn set_order(&self, order: GalleryDownloadOrder) -> Result<(), String> {
        self.load()?;
        let connection = self.open()?;
        connection
            .execute(
                "INSERT INTO gallery_queue_settings(setting_key, setting_value)
                 VALUES('order', ?1)
                 ON CONFLICT(setting_key) DO UPDATE SET setting_value=excluded.setting_value;",
                params![format!("{order:?}")],
            )
            .map_err(|error| error.to_string())?;
        self.inner.lock().unwrap().order = order;
        Ok(())
    }

    pub fn remove(&self, keys: &[(String, i64)]) -> Result<usize, String> {
        self.load()?;
        let connection = self.open()?;
        let mut removed = 0;
        let mut inner = self.inner.lock().unwrap();
        for key in keys {
            let Some(item) = inner.items.get(key) else {
                continue;
            };
            if item.status == GalleryDownloadStatus::Downloading {
                continue;
            }
            removed += connection
                .execute(
                    "DELETE FROM gallery_download_queue WHERE source_id=?1 AND post_id=?2;",
                    params![key.0, key.1],
                )
                .map_err(|error| error.to_string())?;
            inner.items.remove(key);
        }
        Ok(removed)
    }

    pub fn clear(&self) -> Result<usize, String> {
        self.load()?;
        let connection = self.open()?;
        let removed = connection
            .execute(
                "DELETE FROM gallery_download_queue WHERE status <> ?1;",
                params![GalleryDownloadStatus::Downloading as i32],
            )
            .map_err(|error| error.to_string())?;
        let mut inner = self.inner.lock().unwrap();
        inner
            .items
            .retain(|_, item| item.status == GalleryDownloadStatus::Downloading);
        let _ = connection.execute_batch("PRAGMA optimize;");
        Ok(removed)
    }

    /// Moves every failed/unavailable item back to Pending so the workers retry it.
    pub fn retry_failed(&self) -> Result<usize, String> {
        self.load()?;
        let connection = self.open()?;
        let mut changed = Vec::new();
        {
            let inner = self.inner.lock().unwrap();
            for item in inner.items.values() {
                if matches!(
                    item.status,
                    GalleryDownloadStatus::Failed | GalleryDownloadStatus::Unavailable
                ) {
                    changed.push(item.clone());
                }
            }
        }
        let count = changed.len();
        for mut item in changed {
            item.status = GalleryDownloadStatus::Pending;
            item.downloaded_path = None;
            item.error = None;
            self.upsert(&connection, &item)?;
            let mut inner = self.inner.lock().unwrap();
            inner
                .items
                .insert((item.source_id.clone(), item.post_id), item);
        }
        Ok(count)
    }

    /// Processes pending items for one provider with four workers. The shared
    /// global slot controller applies the user-selected app-wide concurrency limit.
    pub fn process_pending(
        &self,
        provider: Arc<dyn GallerySourceProvider>,
        events: Option<Sender<QueueEvent>>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.load()?;
        let mut handles = Vec::new();
        for _ in 0..4 {
            let provider = provider.clone();
            let events = events.clone();
            let cancelled = cancelled.clone();
            let queue = self.clone_shared();
            handles.push(std::thread::spawn(move || {
                queue.worker_loop(provider, events, cancelled);
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
        if let Some(events) = events {
            let _ = events.send(QueueEvent::Finished);
        }
        Ok(())
    }

    fn clone_shared(&self) -> SharedQueue {
        SharedQueue {
            database_path: self.database_path.clone(),
            inner: self.inner.clone(),
            global_slots: self.global_slots.clone(),
        }
    }

    fn open(&self) -> Result<Connection, String> {
        open_queue_database(&self.database_path)
    }

    fn upsert(&self, connection: &Connection, item: &GalleryDownloadQueueItem) -> Result<(), String> {
        let post_json = serde_json::to_string(&item.post).map_err(|error| error.to_string())?;
        connection
            .execute(
                "INSERT INTO gallery_download_queue
                    (source_id, post_id, post_json, destination_directory, status,
                     downloaded_path, error, added_at_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(source_id, post_id) DO UPDATE SET
                    post_json=excluded.post_json,
                    destination_directory=excluded.destination_directory,
                    status=excluded.status,
                    downloaded_path=excluded.downloaded_path,
                    error=excluded.error,
                    added_at_utc=excluded.added_at_utc;",
                params![
                    item.source_id,
                    item.post_id,
                    post_json,
                    item.destination_directory.to_string_lossy().to_string(),
                    item.status as i32,
                    item.downloaded_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().to_string()),
                    item.error,
                    item.added_at_utc.timestamp_millis()
                ],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn migrate_legacy_json(&self, connection: &Connection) -> Result<(), String> {
        let Some(path) = &self.legacy_json_path else {
            return Ok(());
        };
        if !path.exists() {
            return Ok(());
        }
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM gallery_download_queue;", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if count > 0 {
            return Ok(());
        }
        let Ok(bytes) = fs::read(path) else {
            return Ok(());
        };
        let Ok(items) = serde_json::from_slice::<Vec<GalleryDownloadQueueItem>>(&bytes) else {
            return Ok(());
        };
        for mut item in items {
            if item.status == GalleryDownloadStatus::Downloading {
                item.status = GalleryDownloadStatus::Pending;
                item.error = Some("Recovered from legacy JSON queue.".into());
            }
            self.upsert(connection, &item)?;
        }
        let backup = PathBuf::from(format!("{}.migrated", path.display()));
        if !backup.exists() {
            let _ = fs::rename(path, backup);
        }
        Ok(())
    }
}

struct SharedQueue {
    database_path: PathBuf,
    inner: Arc<Mutex<Inner>>,
    global_slots: Arc<GlobalSlots>,
}

impl SharedQueue {
    fn worker_loop(
        &self,
        provider: Arc<dyn GallerySourceProvider>,
        events: Option<Sender<QueueEvent>>,
        cancelled: Arc<AtomicBool>,
    ) {
        loop {
            if cancelled.load(Ordering::SeqCst) {
                return;
            }
            let item = {
                let mut inner = self.inner.lock().unwrap();
                let order = inner.order;
                let mut pending: Vec<GalleryDownloadQueueItem> = inner
                    .items
                    .values()
                    .filter(|item| {
                        item.status == GalleryDownloadStatus::Pending
                            && item
                                .source_id
                                .eq_ignore_ascii_case(provider.source_id())
                    })
                    .cloned()
                    .collect();
                pending.sort_by(|a, b| match order {
                    GalleryDownloadOrder::NewestFirst => b
                        .added_at_utc
                        .cmp(&a.added_at_utc)
                        .then_with(|| b.post_id.cmp(&a.post_id)),
                    GalleryDownloadOrder::PostIdAscending => a.post_id.cmp(&b.post_id),
                    GalleryDownloadOrder::PostIdDescending => b.post_id.cmp(&a.post_id),
                    GalleryDownloadOrder::OldestFirst => a
                        .added_at_utc
                        .cmp(&b.added_at_utc)
                        .then_with(|| a.post_id.cmp(&b.post_id)),
                });
                let Some(item) = pending.into_iter().next() else {
                    return;
                };
                let key = (item.source_id.clone(), item.post_id);
                if let Some(current) = inner.items.get_mut(&key) {
                    current.status = GalleryDownloadStatus::Downloading;
                    current.error = None;
                }
                // Keep the Downloading transition in memory only. The durable row
                // remains Pending until the final result is known, so a crash safely
                // retries the item without an extra SQLite transaction per download.
                let updated = inner.items.get(&key).cloned().unwrap();
                updated
            };

            if let Some(events) = &events {
                let _ = events.send(QueueEvent::ItemUpdated(item.clone()));
            }

            let Some(lane) = self.global_slots.acquire(&cancelled) else {
                self.update(
                    &item,
                    GalleryDownloadStatus::Pending,
                    None,
                    Some("Paused.".into()),
                    &events,
                );
                return;
            };
            let lane_label = format!("Lane {lane} · {} #{}", item.source_id, item.post_id);
            if let Some(events) = &events {
                let _ = events.send(QueueEvent::Lane {
                    lane,
                    title: lane_label.clone(),
                    progress: 0.0,
                    indeterminate: true,
                });
            }

            let result = self.download_with_retries(&provider, &item, &events, &cancelled, lane, &lane_label);
            self.global_slots.release(lane);
            if let Some(events) = &events {
                let _ = events.send(QueueEvent::Lane {
                    lane,
                    title: format!("Lane {lane} · idle"),
                    progress: 0.0,
                    indeterminate: false,
                });
            }

            match result {
                Ok(path) => {
                    let hash = compute_sha256(&path).ok();
                    let mut final_path = path.clone();
                    let mut note = None;
                    if let Some(hash) = hash {
                        if let Some(existing) = self.lookup_hash(&hash) {
                            if !paths_equal(&existing, &path) && existing.exists() {
                                remove_path(&path);
                                final_path = existing;
                                note = Some(format!(
                                    "Duplicate content; reused {}",
                                    final_path
                                        .file_name()
                                        .map(|value| value.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                ));
                            } else {
                                let _ = self.save_hash(&hash, &final_path);
                            }
                        } else {
                            let _ = self.save_hash(&hash, &final_path);
                        }
                    }
                    self.update(
                        &item,
                        GalleryDownloadStatus::Completed,
                        Some(final_path),
                        note,
                        &events,
                    );
                    if let Some(events) = &events {
                        let _ = events.send(QueueEvent::Progress(DownloadProgress {
                            bytes_received: item.post.file_size.unwrap_or(0),
                            total_bytes: item.post.file_size,
                            bytes_per_second: 0.0,
                            source_id: Some(item.source_id.clone()),
                            post_id: Some(item.post_id),
                            is_completed: true,
                        }));
                    }
                }
                Err(error) if cancelled.load(Ordering::SeqCst) || error == "Paused." => {
                    self.update(
                        &item,
                        GalleryDownloadStatus::Pending,
                        None,
                        Some("Paused; archive checkpoint saved.".into()),
                        &events,
                    );
                    return;
                }
                Err(error) => {
                    if error.starts_with("HTTP 404") {
                        self.update(
                            &item,
                            GalleryDownloadStatus::Unavailable,
                            None,
                            Some(error),
                            &events,
                        );
                    } else {
                        self.update(
                            &item,
                            GalleryDownloadStatus::Failed,
                            None,
                            Some(error),
                            &events,
                        );
                    }
                }
            }
        }
    }

    fn download_with_retries(
        &self,
        provider: &Arc<dyn GallerySourceProvider>,
        item: &GalleryDownloadQueueItem,
        events: &Option<Sender<QueueEvent>>,
        cancelled: &AtomicBool,
        lane: usize,
        lane_label: &str,
    ) -> Result<PathBuf, String> {
        if let Some(existing) = find_existing_downloaded_path(provider.as_ref(), item) {
            return Ok(existing);
        }
        let mut last_error = String::new();
        for attempt in 1..=3 {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Paused.".into());
            }
            let mut progress_callback = |progress: DownloadProgress| {
                if let Some(events) = events {
                    let fraction = progress.total_bytes
                        .filter(|total| *total > 0)
                        .map(|total| (progress.bytes_received as f32 / total as f32).clamp(0.0, 1.0))
                        .unwrap_or(0.0);
                    let _ = events.send(QueueEvent::Lane {
                        lane,
                        title: lane_label.to_string(),
                        progress: fraction,
                        indeterminate: fraction <= 0.0 && !progress.is_completed,
                    });
                    let _ = events.send(QueueEvent::Progress(progress));
                }
            };
            let result = provider.download_with_progress_cancellable(
                &item.post,
                &item.destination_directory,
                Some(&mut progress_callback),
                &|| cancelled.load(Ordering::SeqCst),
            );
            match result {
                Ok(path) => return Ok(path),
                Err(error) => {
                    last_error = error;
                    if cancelled.load(Ordering::SeqCst) || last_error == "Paused." {
                        return Err("Paused.".into());
                    }
                    if last_error.starts_with("HTTP 404") || attempt == 3 {
                        return Err(last_error);
                    }
                    let seconds = if last_error.contains("429") {
                        (2u64 << (attempt - 1).min(3)).min(15)
                    } else {
                        (1u64 << (attempt - 1).min(3)).min(8)
                    };
                    std::thread::sleep(Duration::from_secs(seconds));
                }
            }
        }
        Err(last_error)
    }

    fn update(
        &self,
        original: &GalleryDownloadQueueItem,
        status: GalleryDownloadStatus,
        path: Option<PathBuf>,
        error: Option<String>,
        events: &Option<Sender<QueueEvent>>,
    ) {
        let key = (original.source_id.clone(), original.post_id);
        let updated = {
            let mut inner = self.inner.lock().unwrap();
            let Some(current) = inner.items.get_mut(&key) else {
                return;
            };
            current.status = status;
            current.downloaded_path = path;
            current.error = error;
            current.clone()
        };
        let _ = self.persist(&updated);
        if let Some(events) = events {
            let _ = events.send(QueueEvent::ItemUpdated(updated));
        }
    }

    fn persist(&self, item: &GalleryDownloadQueueItem) -> Result<(), String> {
        let connection = open_queue_database(&self.database_path)?;
        let post_json = serde_json::to_string(&item.post).map_err(|error| error.to_string())?;
        connection
            .execute(
                "INSERT INTO gallery_download_queue
                    (source_id, post_id, post_json, destination_directory, status,
                     downloaded_path, error, added_at_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(source_id, post_id) DO UPDATE SET
                    post_json=excluded.post_json,
                    destination_directory=excluded.destination_directory,
                    status=excluded.status,
                    downloaded_path=excluded.downloaded_path,
                    error=excluded.error,
                    added_at_utc=excluded.added_at_utc;",
                params![
                    item.source_id,
                    item.post_id,
                    post_json,
                    item.destination_directory.to_string_lossy().to_string(),
                    item.status as i32,
                    item.downloaded_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().to_string()),
                    item.error,
                    item.added_at_utc.timestamp_millis()
                ],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn lookup_hash(&self, hash: &str) -> Option<PathBuf> {
        let connection = open_queue_database(&self.database_path).ok()?;
        connection
            .query_row(
                "SELECT file_path FROM gallery_content_hashes WHERE content_sha256=?1;",
                params![hash],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(PathBuf::from)
            .filter(|path| path.exists())
    }

    fn save_hash(&self, hash: &str, path: &Path) -> Result<(), String> {
        let connection = open_queue_database(&self.database_path)?;
        connection
            .execute(
                "INSERT INTO gallery_content_hashes(content_sha256, file_path)
                 VALUES(?1, ?2)
                 ON CONFLICT(content_sha256) DO UPDATE SET file_path=excluded.file_path;",
                params![hash, path.to_string_lossy().to_string()],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

fn open_queue_database(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open(path).map_err(|error| error.to_string())?;
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(|error| error.to_string())?;
    connection
        .pragma_update(None, "busy_timeout", 5000)
        .map_err(|error| error.to_string())?;
    Ok(connection)
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

fn remove_path(path: &Path) {
    if path.is_dir() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn find_existing_downloaded_path(
    provider: &dyn GallerySourceProvider,
    item: &GalleryDownloadQueueItem,
) -> Option<PathBuf> {
    if !item.destination_directory.is_dir() {
        return None;
    }
    let file_name = provider.get_download_file_name(&item.post);
    let mut stem = Path::new(&file_name)
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{}_{}", item.source_id, item.post_id));
    if stem
        .to_ascii_lowercase()
        .ends_with(GalleryFileNaming::SAMPLE_SUFFIX)
    {
        stem.truncate(stem.len() - GalleryFileNaming::SAMPLE_SUFFIX.len());
    }
    let extension = Path::new(&file_name)
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_else(|| ".jpg".into());
    let candidates = [
        item.destination_directory.join(format!("{stem}{extension}")),
        item.destination_directory
            .join(format!("{stem}{}{}", GalleryFileNaming::SAMPLE_SUFFIX, extension)),
    ];
    for candidate in candidates {
        if candidate.is_file()
            && fs::metadata(&candidate).map(|meta| meta.len() > 0).unwrap_or(false)
            && has_valid_image_header(&candidate)
        {
            return Some(candidate);
        }
    }
    let gallery = item.destination_directory.join(&stem);
    if gallery.is_dir() && provider.is_download_directory_complete(&item.post, &gallery) {
        return Some(gallery);
    }
    None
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

fn compute_sha256(path: &Path) -> Result<String, String> {
    let mut hasher = Sha256::new();
    if path.is_dir() {
        let mut files = Vec::new();
        collect_files(path, &mut files);
        files.sort_by_key(|file| {
            file.strip_prefix(path)
                .unwrap_or(file)
                .to_string_lossy()
                .to_string()
        });
        for file in files {
            let relative = file
                .strip_prefix(path)
                .unwrap_or(&file)
                .to_string_lossy()
                .as_bytes()
                .to_vec();
            hasher.update(&relative);
            hasher.update([0u8]);
            let mut stream = fs::File::open(&file).map_err(|error| error.to_string())?;
            let mut buffer = [0u8; 128 * 1024];
            loop {
                let read = stream.read(&mut buffer).map_err(|error| error.to_string())?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
            }
        }
    } else {
        let mut stream = fs::File::open(path).map_err(|error| error.to_string())?;
        let mut buffer = [0u8; 128 * 1024];
        loop {
            let read = stream.read(&mut buffer).map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
    }
    Ok(format!("{:X}", hasher.finalize()))
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, files);
        } else if path.is_file() {
            files.push(path);
        }
    }
}
