//! Journal policy shared by the service ledger and encrypted processing inbox.
//! Both stores commit small, independent transactions for each consumer.
use rusqlite::Connection;
use std::path::Path;

#[cfg(windows)]
pub fn is_local_filesystem(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};

    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let wide = resolved
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut volume_path = [0u16; 512];
    // SAFETY: `wide` is terminated and remains live; the API fills a bounded
    // UTF-16 output slice whose terminated volume path is queried immediately.
    unsafe {
        if GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut volume_path).is_err() {
            return false;
        }
        // DRIVE_REMOVABLE, DRIVE_FIXED, and DRIVE_RAMDISK are local. In
        // particular, DRIVE_REMOTE rejects mapped network drives that do not
        // have a UNC spelling.
        matches!(GetDriveTypeW(PCWSTR(volume_path.as_ptr())), 2 | 3 | 6)
    }
}

#[cfg(not(windows))]
pub fn is_local_filesystem(path: &Path) -> bool {
    !path.to_string_lossy().starts_with("//")
}

/// Never use a shared-memory WAL for remote or unidentifiable storage. Keep
/// SQLite in charge of transitions, including recovery of existing sidecars.
pub fn configure(conn: &Connection, prefer_wal: bool) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;
         PRAGMA auto_vacuum=INCREMENTAL;",
    )?;
    let local = prefer_wal
        && conn
            .path()
            .is_some_and(|path| !path.is_empty() && is_local_filesystem(Path::new(path)));
    let mode = if local { "WAL" } else { "DELETE" };
    let actual =
        conn.pragma_update_and_check(None, "journal_mode", mode, |r| r.get::<_, String>(0))?;
    match actual.as_str() {
        "wal" if local => {
            // Bound normal checkpoint work to ~2 MiB at 4 KiB/page. After a
            // reset, retain no extra capacity from a previous bulk operation.
            conn.execute_batch("PRAGMA wal_autocheckpoint=512; PRAGMA journal_size_limit=0;")
        }
        "delete" => Ok(()),
        "memory" if conn.path().is_none_or(str::is_empty) => Ok(()),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

/// A checkpoint is housekeeping, never the authority for a completed write.
/// Do not wait behind a reader while holding the service or inbox mutex.
/// The next maintenance pass can finish a pinned checkpoint.
pub fn checkpoint(conn: &Connection) -> rusqlite::Result<()> {
    conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
}

/// The two maintenance loops run about every 30 seconds. Let a few passes
/// share the latest version of frequently overwritten queue pages. FULL
/// commits, the 512-frame auto-checkpoint and explicit revocations are
/// independent of this passive checkpoint. Publish file shrinkage promptly.
#[derive(Default)]
pub struct MaintenanceCheckpoint {
    skipped: std::cell::Cell<u8>,
}

impl MaintenanceCheckpoint {
    pub fn run(&self, conn: &Connection, reclaimed: bool) -> rusqlite::Result<()> {
        if !reclaimed && self.skipped.get() < 3 {
            self.skipped.set(self.skipped.get() + 1);
            return Ok(());
        }
        checkpoint(conn)?;
        self.skipped.set(0);
        Ok(())
    }
}

/// Explicit revocations are already durable. Reclaim stale frames promptly
/// when possible, without turning a busy reader into a failed revocation.
pub fn trim_after_revocation(conn: &Connection) {
    // Both store connections use a fixed busy timeout. The caller holds
    // their exclusive mutex, so no other statement observes the change.
    let Ok(timeout) = conn.pragma_query_value(None, "busy_timeout", |r| r.get::<_, u32>(0)) else {
        return;
    };
    if conn.busy_timeout(std::time::Duration::ZERO).is_ok() {
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let _ = conn.busy_timeout(std::time::Duration::from_millis(u64::from(timeout)));
    }
}
