use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

use crate::paths::{data_dir, history_file};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: i64,
    pub timestamp: f64,
    pub text: String,
    pub state: String, // "inserted" | "not_inserted"
    pub reason: Option<String>,
    pub destination: Option<String>,
    pub duration: Option<f64>,
    pub raw: Option<String>,
}

/// Normaliza a minúsculas sin marcas diacríticas (compatible con Python `_normalize`).
pub fn normalize_search(text: &str) -> String {
    text.to_lowercase()
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect()
}

fn is_combining_mark(c: char) -> bool {
    let u = c as u32;
    (0x0300..=0x036F).contains(&u)
        || (0x1AB0..=0x1AFF).contains(&u)
        || (0x1DC0..=0x1DFF).contains(&u)
        || (0x20D0..=0x20FF).contains(&u)
        || (0xFE20..=0xFE2F).contains(&u)
}

pub struct HistoryStore {
    conn: Connection,
}

impl HistoryStore {
    pub fn open_default() -> rusqlite::Result<Self> {
        let dir = data_dir();
        let _ = fs::create_dir_all(&dir);
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        Self::open(&history_file())
    }

    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=3000;
             CREATE TABLE IF NOT EXISTS entries (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp REAL NOT NULL,
                 text TEXT NOT NULL,
                 normalized TEXT NOT NULL,
                 state TEXT NOT NULL,
                 reason TEXT,
                 destination TEXT,
                 duration REAL
             );
             CREATE INDEX IF NOT EXISTS by_time ON entries(timestamp DESC);",
        )?;
        // Migración compatible con history.py: asegurar columna `raw`
        let has_raw = {
            let mut stmt = conn.prepare("PRAGMA table_info(entries)")?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            cols.iter().any(|c| c == "raw")
        };
        if !has_raw {
            let _ = conn.execute("ALTER TABLE entries ADD COLUMN raw TEXT", []);
        }
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Ok(Self { conn })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &self,
        text: &str,
        state: &str,
        reason: Option<&str>,
        destination: Option<&str>,
        duration: Option<f64>,
        timestamp: Option<f64>,
        raw: Option<&str>,
    ) -> rusqlite::Result<i64> {
        let ts = timestamp.unwrap_or_else(now_unix_f64);
        let norm = normalize_search(text);
        self.conn.execute(
            "INSERT INTO entries(timestamp,text,normalized,state,reason,destination,duration,raw)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![ts, text, norm, state, reason, destination, duration, raw],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Devuelve `(filas, hay_más)` ordenadas por fecha descendente; búsqueda sin tildes ni mayúsculas.
    pub fn query(&self, search: &str, limit: usize) -> rusqlite::Result<(Vec<HistoryEntry>, bool)> {
        let trimmed = search.trim();
        let fetch_limit = (limit + 1) as i64;
        let mut rows = Vec::new();
        if trimmed.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT id, timestamp, text, state, reason, destination, duration, raw
                 FROM entries ORDER BY timestamp DESC LIMIT ?1",
            )?;
            let mapped = stmt.query_map([fetch_limit], map_row)?;
            for r in mapped {
                rows.push(r?);
            }
        } else {
            let escaped = normalize_search(trimmed)
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let pattern = format!("%{escaped}%");
            let mut stmt = self.conn.prepare(
                "SELECT id, timestamp, text, state, reason, destination, duration, raw
                 FROM entries WHERE normalized LIKE ?1 ESCAPE '\\'
                 ORDER BY timestamp DESC LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![pattern, fetch_limit], map_row)?;
            for r in mapped {
                rows.push(r?);
            }
        }
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, has_more))
    }

    pub fn delete(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM entries WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn clear(&self) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM entries", [])?;
        let _ = self.conn.execute("VACUUM", []);
        Ok(())
    }

    pub fn prune(&self, days: u32) -> rusqlite::Result<usize> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = now_unix_f64() - (days as f64) * 86400.0;
        self.conn.execute("DELETE FROM entries WHERE timestamp < ?1", [cutoff])
    }

    pub fn total_word_count(&self) -> rusqlite::Result<(u64, u64)> {
        let mut stmt = self.conn.prepare("SELECT text FROM entries")?;
        let mut total_words = 0u64;
        let mut total_entries = 0u64;
        let iter = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for item in iter.flatten() {
            total_entries += 1;
            total_words += item.split_whitespace().count() as u64;
        }
        Ok((total_words, total_entries))
    }
}

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    Ok(HistoryEntry {
        id: row.get(0)?,
        timestamp: row.get(1)?,
        text: row.get(2)?,
        state: row.get(3)?,
        reason: row.get(4)?,
        destination: row.get(5)?,
        duration: row.get(6)?,
        raw: row.get(7)?,
    })
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
