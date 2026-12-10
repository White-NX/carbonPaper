//! Search history stored as one encrypted value in the active dataset.

use super::StorageState;
use crate::credential_manager::{
    decrypt_with_master_key, encrypt_with_master_key, get_cached_master_key,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::time::Instant;
use zeroize::Zeroizing;

const KEY: &str = "recent_searches_v1";
const MAX_ENTRIES: usize = 8;
const MAX_QUERY_BYTES: usize = 64 * 1024;

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub struct RecentSearchEntry {
    query: String,
    mode: String,
    at: i64,
}

impl RecentSearchEntry {
    fn normalize(mut self) -> Option<Self> {
        let trimmed = self.query.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_QUERY_BYTES {
            return None;
        }
        if trimmed.len() != self.query.len() {
            self.query = trimmed.to_string();
        }
        if self.mode != "nl" {
            self.mode = "ocr".into();
        }
        Some(self)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecentSearchAction {
    Load,
    Record { entry: RecentSearchEntry },
    Clear,
}

impl StorageState {
    pub(crate) fn recent_searches(
        &self,
        admitted: Instant,
        action: RecentSearchAction,
        legacy: Vec<RecentSearchEntry>,
    ) -> Result<Vec<RecentSearchEntry>, String> {
        let _activity = self.foreground_db_read()?;
        let guard = self.get_connection_named("recent_searches")?;
        if self.credential_state.valid_session_marker() != Some(admitted) {
            return Err("AUTH_REQUIRED".into());
        }
        let master =
            Zeroizing::new(get_cached_master_key(&self.credential_state).ok_or("AUTH_REQUIRED")?);
        // The SQLCipher key can be derived during locked background processing.
        // Seal history independently with a key derived from the master key.
        let mut hash = Sha256::new();
        hash.update(&*master);
        hash.update(b"CarbonPaper-RecentSearches-v1");
        let key = Zeroizing::new(<[u8; 32]>::from(hash.finalize()));
        apply(
            guard.as_ref().ok_or("Database not initialized")?,
            &key,
            action,
            legacy,
        )
    }
}

fn apply(
    conn: &Connection,
    key: &[u8; 32],
    action: RecentSearchAction,
    legacy: Vec<RecentSearchEntry>,
) -> Result<Vec<RecentSearchEntry>, String> {
    if matches!(action, RecentSearchAction::Clear) {
        conn.execute("DELETE FROM app_metadata WHERE key = ?1", [KEY])
            .map_err(|e| e.to_string())?;
        return Ok(Vec::new());
    }
    let stored: Option<Vec<u8>> = conn
        .query_row(
            "SELECT value FROM app_metadata WHERE key = ?1",
            [KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let mut entries: Vec<RecentSearchEntry> = match stored {
        Some(ciphertext) => {
            let data = Zeroizing::new(
                decrypt_with_master_key(key, &ciphertext).map_err(|e| e.to_string())?,
            );
            serde_json::from_slice(&data).map_err(|_| "Invalid encrypted search history")?
        }
        None => Vec::new(),
    };
    let mut changed = !legacy.is_empty();
    if changed {
        entries.extend(
            legacy
                .into_iter()
                .take(MAX_ENTRIES)
                .filter_map(RecentSearchEntry::normalize),
        );
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.at));
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.query.clone()));
    }
    if let RecentSearchAction::Record { entry } = action {
        if let Some(entry) = entry.normalize() {
            entries.retain(|old| old.query != entry.query);
            entries.insert(0, entry);
            changed = true;
        }
    }
    entries.truncate(MAX_ENTRIES);
    if changed {
        let data = Zeroizing::new(
            serde_json::to_vec(&entries).map_err(|_| "Could not encode search history")?,
        );
        let ciphertext = encrypt_with_master_key(key, &data).map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO app_metadata (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![KEY, ciphertext],
        ).map_err(|e| e.to_string())?;
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_new_searches_merge_into_one_sealed_value() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE app_metadata (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        let key = [1; 32];
        let entry = |query: &str, at| RecentSearchEntry {
            query: query.into(),
            mode: "ocr".into(),
            at,
        };
        apply(
            &conn,
            &key,
            RecentSearchAction::Load,
            vec![entry("old query", 1), entry("second", 0)],
        )
        .unwrap();
        let entries = apply(
            &conn,
            &key,
            RecentSearchAction::Record {
                entry: entry(" old query ", 2),
            },
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.query.as_str(), entry.at))
                .collect::<Vec<_>>(),
            [("old query", 2), ("second", 0)]
        );
        assert!(apply(&conn, &[2; 32], RecentSearchAction::Load, Vec::new()).is_err());
        assert!(apply(&conn, &key, RecentSearchAction::Load, Vec::new()).unwrap() == entries);
        apply(&conn, &key, RecentSearchAction::Clear, Vec::new()).unwrap();
        assert!(apply(&conn, &key, RecentSearchAction::Load, Vec::new())
            .unwrap()
            .is_empty());
    }
}
