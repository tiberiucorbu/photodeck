use std::collections::HashMap;
use std::fs;
use std::path::Path;

use parking_lot::Mutex;
use rusqlite::{params, Connection};

#[derive(Debug, Clone)]
pub struct CachedPhotoMeta {
    pub size_bytes: u64,
    pub mtime: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub date_taken: Option<String>,
    pub content_hash: Option<String>,
}

/// Persistent local SQLite metadata cache so startup scans & duplicate detection
/// avoid re-reading unchanged files across restarts.
pub struct IndexDb {
    conn: Mutex<Connection>,
}

impl IndexDb {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create db dir '{}': {e}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("failed to open sqlite db '{}': {e}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS photos (
                 id TEXT PRIMARY KEY,
                 path TEXT NOT NULL,
                 size_bytes INTEGER NOT NULL,
                 mtime INTEGER NOT NULL,
                 width INTEGER,
                 height INTEGER,
                 date_taken TEXT,
                 content_hash TEXT
             );",
        )
        .map_err(|e| format!("failed to init sqlite schema: {e}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn load_all(&self) -> HashMap<String, CachedPhotoMeta> {
        let conn = self.conn.lock();
        let mut map = HashMap::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, size_bytes, mtime, width, height, date_taken, content_hash FROM photos",
        ) else {
            return map;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let size_bytes: i64 = row.get(1)?;
            let mtime: i64 = row.get(2)?;
            let width: Option<u32> = row.get(3)?;
            let height: Option<u32> = row.get(4)?;
            let date_taken: Option<String> = row.get(5)?;
            let content_hash: Option<String> = row.get(6)?;
            Ok((
                id,
                CachedPhotoMeta {
                    size_bytes: size_bytes.max(0) as u64,
                    mtime,
                    width,
                    height,
                    date_taken,
                    content_hash,
                },
            ))
        }) else {
            return map;
        };
        for (id, meta) in rows.flatten() {
            map.insert(id, meta);
        }
        map
    }

    pub fn upsert_photo(
        &self,
        id: &str,
        path: &str,
        size_bytes: u64,
        mtime: i64,
        width: Option<u32>,
        height: Option<u32>,
        date_taken: Option<&str>,
        content_hash: Option<&str>,
    ) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT INTO photos (id, path, size_bytes, mtime, width, height, date_taken, content_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               path = excluded.path,
               size_bytes = excluded.size_bytes,
               mtime = excluded.mtime,
               width = COALESCE(excluded.width, photos.width),
               height = COALESCE(excluded.height, photos.height),
               date_taken = COALESCE(excluded.date_taken, photos.date_taken),
               content_hash = COALESCE(excluded.content_hash, photos.content_hash)",
            params![
                id,
                path,
                size_bytes as i64,
                mtime,
                width,
                height,
                date_taken,
                content_hash
            ],
        );
    }

    pub fn update_hash(&self, id: &str, content_hash: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE photos SET content_hash = ?2 WHERE id = ?1",
            params![id, content_hash],
        );
    }
}
