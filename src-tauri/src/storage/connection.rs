//! Shared SQLCipher connection setup and journal-mode diagnostics.

use rusqlite::{Connection, OptionalExtension, Result};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Keep lock waits bounded and explicit on every connection.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Interrupt synchronous SQLite work at a query's deadline, including scans
/// that have not yielded their first row. Never leave a handler on a reused
/// connection after returning to its owner.
pub(super) struct QueryDeadline<'a> {
    conn: &'a mut Connection,
    interruptible: bool,
}

impl<'a> QueryDeadline<'a> {
    pub(super) fn install(conn: &'a mut Connection, deadline: Option<Instant>) -> Result<Self> {
        Self::install_with_cancellation(conn, deadline, None)
    }

    pub(super) fn install_with_cancellation(
        conn: &'a mut Connection,
        deadline: Option<Instant>,
        cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Self> {
        let interruptible = deadline.is_some() || cancelled.is_some();
        if interruptible {
            conn.progress_handler(
                1000,
                Some(move || {
                    deadline.is_some_and(|deadline| Instant::now() >= deadline)
                        || cancelled
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Acquire))
                }),
            )?;
        }
        Ok(Self {
            conn,
            interruptible,
        })
    }
}

impl Deref for QueryDeadline<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
    }
}

impl Drop for QueryDeadline<'_> {
    fn drop(&mut self) {
        if self.interruptible {
            let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        }
    }
}

/// Let adjacent captures share a checkpoint for hot index and queue pages.
/// At 4 KiB per page this targets 8 MiB. Larger checkpoints increase the
/// time a committing writer can hold the shared database lock.
pub(crate) const WAL_AUTOCHECKPOINT_PAGES: i64 = 2_048;

/// Bound the amount of reusable WAL capacity retained after a checkpoint.
/// This limits the physical sidecar without forcing a truncate on every small
/// transaction.
pub(crate) const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;

/// Full compaction runs under exclusive database maintenance, with no decrypted
/// projections or active TEMP tables. SQLCipher's anonymous ATTACH inherits the
/// main key, so its working database can spill encrypted pages to disk instead
/// of retaining the entire archive in RAM. Ordinary queries keep MEMORY.
pub(super) fn full_vacuum(conn: &Connection) -> std::result::Result<(), String> {
    struct TempStoreGuard<'a> {
        conn: &'a Connection,
        original: i64,
        restored: bool,
    }
    impl Drop for TempStoreGuard<'_> {
        fn drop(&mut self) {
            if !self.restored {
                if let Err(error) = self.conn.pragma_update(None, "temp_store", self.original) {
                    tracing::error!("Failed to restore temporary storage after VACUUM: {error}");
                }
            }
        }
    }

    let original = conn
        .pragma_query_value(None, "temp_store", |row| row.get(0))
        .map_err(|error| format!("Failed to inspect VACUUM temporary storage: {error}"))?;
    conn.pragma_update(None, "temp_store", 1i64)
        .map_err(|error| format!("Failed to configure disk-backed VACUUM: {error}"))?;
    let mut policy = TempStoreGuard {
        conn,
        original,
        restored: false,
    };
    let started = Instant::now();
    tracing::info!("[DB] Full VACUUM started with encrypted disk-backed working storage");
    let result = conn.execute_batch("VACUUM;");
    conn.pragma_update(None, "temp_store", original)
        .map_err(|error| format!("Failed to restore temporary storage after VACUUM: {error}"))?;
    policy.restored = true;
    result.map_err(|error| format!("Full VACUUM failed after {:?}: {error}", started.elapsed()))?;
    tracing::info!("[DB] Full VACUUM completed in {:?}", started.elapsed());
    Ok(())
}

/// Preserve FULL durability in both WAL and DELETE mode, including syncing
/// the WAL at each commit.
const SYNCHRONOUS_FULL: &str = "FULL";

/// Minimum SQLite version carried by the SQLCipher bundle for this release.
/// SQLite encodes versions as major * 1_000_000 + minor * 1_000 + patch.
pub(crate) const MIN_SQLITE_VERSION: &str = "3.54.1";
pub(crate) const MIN_SQLITE_VERSION_NUMBER: i64 = 3_054_001;
#[cfg(test)]
pub(crate) const BUNDLED_SQLCIPHER_VERSION: &str = "4.20.0";
#[cfg(test)]
pub(crate) const BUNDLED_SQLITE_SOURCE_ID: &str =
    "2026-10-16 14:45:20 555e07ef33f69a0957d24d8e555b702464a131d6f1607f4c3c1e4551e8e6alt1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SqliteEngineIdentity {
    pub(crate) sqlite_version: String,
    pub(crate) sqlite_source_id: String,
    pub(crate) cipher_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnectionStatus {
    pub(crate) journal_mode: String,
    pub(crate) synchronous: String,
    pub(crate) engine: SqliteEngineIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalCheckpointResult {
    pub(crate) busy: i64,
    pub(crate) log_frames: i64,
    pub(crate) checkpointed_frames: i64,
}

#[derive(Default)]
struct ActivityState {
    active_readers: usize,
    foreground_readers: usize,
    active_writer: bool,
    waiting_writers: usize,
    last_foreground_read_at: Option<Instant>,
}

#[derive(Default)]
struct ActivityGateInner {
    state: Mutex<ActivityState>,
    changed: Condvar,
}

/// A blocking, writer-preferred activity gate.
///
/// The gate deliberately owns its state through an `Arc` rather than exposing
/// a standard-library lock guard. Maintenance commands can therefore hold the
/// exclusive permit while awaiting monitor shutdown or performing filesystem
/// work without borrowing a `StorageState` or keeping a `MutexGuard` alive.
#[derive(Clone, Default)]
pub(crate) struct ActivityGate {
    inner: Arc<ActivityGateInner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForegroundReads {
    Idle,
    Recent,
    Active,
}

impl ActivityGate {
    /// Reject new independent queries at the same admission lock used by
    /// maintenance. Existing readers retain their permits and drain normally.
    pub(crate) fn try_read(&self, caller: &'static str) -> Option<ActivityReadGuard> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.active_writer || state.waiting_writers > 0 {
            return None;
        }
        state.active_readers += 1;
        state.foreground_readers += 1;
        state.last_foreground_read_at = Some(Instant::now());
        drop(state);
        Some(ActivityReadGuard {
            inner: Arc::clone(&self.inner),
            caller,
            foreground: true,
            acquired_at: Instant::now(),
        })
    }

    #[cfg(test)]
    pub(crate) fn read(&self, caller: &'static str) -> ActivityReadGuard {
        self.acquire_read(caller, true)
    }

    pub(crate) fn background_read(&self, caller: &'static str) -> ActivityReadGuard {
        self.acquire_read(caller, false)
    }

    fn acquire_read(&self, caller: &'static str, foreground: bool) -> ActivityReadGuard {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while state.active_writer || state.waiting_writers > 0 {
            state = self
                .inner
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        state.active_readers += 1;
        if foreground {
            state.foreground_readers += 1;
            state.last_foreground_read_at = Some(Instant::now());
        }
        drop(state);

        ActivityReadGuard {
            inner: Arc::clone(&self.inner),
            caller,
            foreground,
            acquired_at: Instant::now(),
        }
    }

    pub(crate) fn write(&self, caller: &'static str) -> ActivityWriteGuard {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.waiting_writers += 1;
        while state.active_writer || state.active_readers > 0 {
            state = self
                .inner
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        state.waiting_writers -= 1;
        state.active_writer = true;
        drop(state);

        ActivityWriteGuard {
            inner: Arc::clone(&self.inner),
            caller,
            acquired_at: Instant::now(),
        }
    }

    pub(crate) fn try_write(&self, caller: &'static str) -> Option<ActivityWriteGuard> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.active_writer || state.active_readers > 0 || state.waiting_writers > 0 {
            return None;
        }
        state.active_writer = true;
        drop(state);

        Some(ActivityWriteGuard {
            inner: Arc::clone(&self.inner),
            caller,
            acquired_at: Instant::now(),
        })
    }

    pub(super) fn foreground_reads(&self, within: Duration) -> ForegroundReads {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.foreground_readers > 0 {
            ForegroundReads::Active
        } else if state
            .last_foreground_read_at
            .is_some_and(|at| at.elapsed() < within)
        {
            ForegroundReads::Recent
        } else {
            ForegroundReads::Idle
        }
    }
}

pub(crate) struct ActivityReadGuard {
    inner: Arc<ActivityGateInner>,
    caller: &'static str,
    foreground: bool,
    acquired_at: Instant,
}

impl Drop for ActivityReadGuard {
    fn drop(&mut self) {
        let held_for = self.acquired_at.elapsed();
        if held_for.as_secs() >= 1 {
            tracing::debug!(
                "[DIAG:DB] activity read held for {:?} by '{}'",
                held_for,
                self.caller
            );
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active_readers = state.active_readers.saturating_sub(1);
        if self.foreground {
            state.foreground_readers = state.foreground_readers.saturating_sub(1);
            state.last_foreground_read_at = Some(Instant::now());
        }
        self.inner.changed.notify_all();
    }
}

pub(crate) struct ActivityWriteGuard {
    inner: Arc<ActivityGateInner>,
    caller: &'static str,
    acquired_at: Instant,
}

pub(crate) struct MaintenanceRequestGuard {
    pending: Arc<AtomicUsize>,
}

impl MaintenanceRequestGuard {
    pub(crate) fn new(pending: Arc<AtomicUsize>) -> Self {
        pending.fetch_add(1, Ordering::AcqRel);
        Self { pending }
    }
}

impl Drop for MaintenanceRequestGuard {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for ActivityWriteGuard {
    fn drop(&mut self) {
        let held_for = self.acquired_at.elapsed();
        if held_for.as_secs() >= 1 {
            tracing::debug!(
                "[DIAG:DB] activity maintenance held for {:?} by '{}'",
                held_for,
                self.caller
            );
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active_writer = false;
        self.inner.changed.notify_all();
    }
}

struct MaintenanceReleaseHook(Option<Box<dyn FnOnce() + Send>>);

impl Drop for MaintenanceReleaseHook {
    fn drop(&mut self) {
        if let Some(hook) = self.0.take() {
            hook();
        }
    }
}

/// Exclusive permit for operations that may close, replace, or compact the
/// database. The long-query gate is acquired first, then the independent-read
/// gate; all callers must preserve this order.
pub(crate) struct DatabaseMaintenanceGuard {
    _independent_reads: ActivityWriteGuard,
    _foreground: ActivityWriteGuard,
    _pending: MaintenanceRequestGuard,
    // Dropped last so activity gates and the pending counter are already
    // released before waking background exporters.
    on_release: Option<MaintenanceReleaseHook>,
}

impl DatabaseMaintenanceGuard {
    pub(crate) fn from_parts(
        pending: MaintenanceRequestGuard,
        foreground: ActivityWriteGuard,
        independent_reads: ActivityWriteGuard,
    ) -> Self {
        Self {
            _independent_reads: independent_reads,
            _foreground: foreground,
            _pending: pending,
            on_release: None,
        }
    }

    pub(crate) fn with_on_release(mut self, hook: impl FnOnce() + Send + 'static) -> Self {
        self.on_release = Some(MaintenanceReleaseHook(Some(Box::new(hook))));
        self
    }
}

/// Independent SQLCipher read connection with an activity permit tied to its
/// lifetime. The connection is dropped before the permit, so maintenance can
/// only proceed after SQLite has released the read handle.
pub(crate) struct IndependentReadConnection {
    conn: Option<Connection>,
    _activity: ActivityReadGuard,
}

impl IndependentReadConnection {
    pub(crate) fn new(conn: Connection, activity: ActivityReadGuard) -> Self {
        Self {
            conn: Some(conn),
            _activity: activity,
        }
    }
}

impl Deref for IndependentReadConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("independent connection is present until drop")
    }
}

impl DerefMut for IndependentReadConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn
            .as_mut()
            .expect("independent connection is present until drop")
    }
}

impl Drop for IndependentReadConnection {
    fn drop(&mut self) {
        // Close SQLite before `_activity` is released. Maintenance that wakes
        // on the permit must never race a still-open Windows file handle.
        drop(self.conn.take());
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalMode {
    Delete,
    Wal,
}

impl JournalMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Wal => "wal",
        }
    }
}

/// Configure an encrypted connection in the required SQLCipher order.
///
/// The key pragma is deliberately the first SQLite statement. The busy timeout
/// follows immediately so key verification also waits for transient locks;
/// settings that inspect or change database state are applied only after key
/// verification succeeds.
pub(crate) fn configure_sqlcipher_connection(
    conn: &Connection,
    db_key: &[u8],
) -> Result<ConnectionStatus> {
    let key_hex = hex::encode(db_key);
    conn.execute_batch(&format!("PRAGMA key = \"x'{}'\";", key_hex))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;

    // Verify the key before reading or changing any other database state.
    conn.execute_batch("SELECT count(*) FROM sqlite_master;")?;
    let status = configure_connection_pragmas(conn)?;
    ensure_supported_sqlite_engine(&status.engine, true)?;
    Ok(status)
}

/// Apply the connection-local policy shared by primary and independent reads.
pub(crate) fn configure_connection_pragmas(conn: &Connection) -> Result<ConnectionStatus> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    super::layout::register_and_check(conn)?;
    super::ocr_keys::register(conn)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    // Decrypted projections must never spill into SQLite temporary files or
    // be usable by a schema supplied from the public bootstrap database.
    conn.pragma_update(None, "trusted_schema", false)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "synchronous", SYNCHRONOUS_FULL)?;
    conn.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES)?;
    conn.pragma_update(None, "journal_size_limit", WAL_JOURNAL_SIZE_LIMIT_BYTES)?;
    inspect_connection(conn)
}

/// Read the effective connection state without changing the journal mode.
pub(crate) fn inspect_connection(conn: &Connection) -> Result<ConnectionStatus> {
    let engine = inspect_sqlite_engine(conn)?;
    ensure_supported_sqlite_engine(&engine, false)?;

    let journal_mode =
        conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?;
    let synchronous = conn.pragma_query_value(None, "synchronous", |row| {
        let value: i64 = row.get(0)?;
        let label = match value {
            0 => "OFF",
            1 => "NORMAL",
            2 => "FULL",
            3 => "EXTRA",
            _ => "UNKNOWN",
        };
        Ok(label.to_string())
    })?;

    Ok(ConnectionStatus {
        journal_mode: journal_mode.trim().to_ascii_lowercase(),
        synchronous,
        engine,
    })
}

/// Query the SQLite and SQLCipher identities from the linked runtime.
///
/// These values are collected at runtime instead of inferred from the Rust
/// dependency graph so a release log can prove which native library was
/// actually linked and opened the database.
pub(crate) fn inspect_sqlite_engine(conn: &Connection) -> Result<SqliteEngineIdentity> {
    let (sqlite_version, sqlite_source_id): (String, String) =
        conn.query_row("SELECT sqlite_version(), sqlite_source_id()", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let cipher_version = conn
        .query_row("PRAGMA cipher_version", [], |row| row.get::<_, String>(0))
        .optional()?
        .unwrap_or_default();

    Ok(SqliteEngineIdentity {
        sqlite_version,
        sqlite_source_id,
        cipher_version,
    })
}

/// Checkpoint and physically truncate a WAL file after all readers have been
/// drained by the caller's maintenance gate.
pub(crate) fn checkpoint_wal_truncate(
    conn: &Connection,
) -> std::result::Result<WalCheckpointResult, String> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok(WalCheckpointResult {
            busy: row.get(0)?,
            log_frames: row.get(1)?,
            checkpointed_frames: row.get(2)?,
        })
    })
    .map_err(|error| format!("Failed to run WAL TRUNCATE checkpoint: {error}"))
}

fn ensure_supported_sqlite_engine(
    engine: &SqliteEngineIdentity,
    require_sqlcipher: bool,
) -> Result<()> {
    let version_number = parse_sqlite_version_number(&engine.sqlite_version).ok_or_else(|| {
        engine_compatibility_error(format!(
            "SQLCipher reported an invalid SQLite version '{}'; minimum supported version is {}",
            engine.sqlite_version, MIN_SQLITE_VERSION
        ))
    })?;

    if version_number < MIN_SQLITE_VERSION_NUMBER {
        return Err(engine_compatibility_error(format!(
            "SQLCipher SQLite version {} is below the required baseline {}; source_id='{}', cipher_version='{}'",
            engine.sqlite_version,
            MIN_SQLITE_VERSION,
            engine.sqlite_source_id,
            engine.cipher_version
        )));
    }
    if engine.sqlite_source_id.trim().is_empty() {
        return Err(engine_compatibility_error(
            "SQLCipher returned an empty SQLite source id".to_string(),
        ));
    }
    if require_sqlcipher && engine.cipher_version.trim().is_empty() {
        return Err(engine_compatibility_error(
            "The linked SQLite runtime does not expose SQLCipher cipher_version".to_string(),
        ));
    }

    Ok(())
}

fn parse_sqlite_version_number(version: &str) -> Option<i64> {
    let mut components = version.split('.');
    let major = components.next()?.parse::<i64>().ok()?;
    let minor = components.next()?.parse::<i64>().ok()?;
    let patch = components.next()?.parse::<i64>().ok()?;
    if components.next().is_some() || major < 0 || minor < 0 || patch < 0 {
        return None;
    }
    Some(major * 1_000_000 + minor * 1_000 + patch)
}

fn engine_compatibility_error(message: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some(message),
    )
}

/// Keep WAL and shared-memory sidecars after the final connection closes.
///
/// SQLite normally checkpoints and removes both files when the last WAL
/// connection exits. Backup and data-directory migration need the closed,
/// static file group to retain those members long enough to copy and hash
/// them, so they enable this per-file-handle control immediately before
/// shutting down the primary connection.
pub(crate) fn preserve_wal_sidecars_on_close(conn: &Connection) -> Result<(), String> {
    let mut enabled = 1i32;
    // SAFETY: `conn` keeps its SQLite handle live on this thread. This documented
    // file control synchronously reads/writes the correctly typed i32 argument.
    let result = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&mut enabled as *mut i32).cast(),
        )
    };
    if result == rusqlite::ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(format!(
            "Failed to preserve WAL sidecars for snapshot: SQLite error {result} ({})",
            rusqlite::ffi::code_to_str(result)
        ))
    }
}

/// Request a journal mode and verify SQLite's effective result.
///
/// Startup and controlled mode transitions use this helper and receive a clear
/// diagnostic when a read-only connection, filesystem, or SQLite build cannot
/// establish the requested mode.
pub(crate) fn set_journal_mode(
    conn: &Connection,
    requested: JournalMode,
) -> Result<ConnectionStatus, String> {
    let requested = requested.as_str();

    let actual = conn
        .pragma_update_and_check(None, "journal_mode", requested, |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| {
            format!(
                "Failed to set SQLite journal mode to '{}': {}",
                requested, error
            )
        })?
        .trim()
        .to_ascii_lowercase();

    if actual != requested {
        return Err(format!(
            "SQLite did not establish requested journal mode '{}'; effective mode is '{}'",
            requested, actual
        ));
    }

    inspect_connection(conn).map_err(|error| {
        format!(
            "Failed to inspect SQLite connection after setting journal mode: {}",
            error
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, OpenFlags};
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn anonymous_disk_working_database_inherits_sqlcipher_encryption() {
        let directory = tempfile::tempdir().unwrap();
        let conn = Connection::open(directory.path().join("encrypted.db")).unwrap();
        configure_sqlcipher_connection(&conn, &[0x7b; 32]).unwrap();
        conn.execute_batch(
            "CREATE TABLE sample(value); PRAGMA temp_store=FILE;
            ATTACH '' AS vacuum_probe; PRAGMA vacuum_probe.cache_size=1;
            CREATE TABLE vacuum_probe.sample(value TEXT);",
        )
        .unwrap();
        let text = "protected-working-page".repeat(4096);
        conn.execute("INSERT INTO vacuum_probe.sample VALUES(?1)", [&text])
            .unwrap();

        let mut file: *mut rusqlite::ffi::sqlite3_file = std::ptr::null_mut();
        // SAFETY: the live connection owns this attached pager. SQLite writes
        // its borrowed file pointer into the correctly sized out-parameter.
        let result = unsafe {
            rusqlite::ffi::sqlite3_file_control(
                conn.handle(),
                c"vacuum_probe".as_ptr(),
                rusqlite::ffi::SQLITE_FCNTL_FILE_POINTER,
                (&mut file as *mut *mut rusqlite::ffi::sqlite3_file).cast(),
            )
        };
        assert_eq!(result, rusqlite::ffi::SQLITE_OK);
        assert!(!file.is_null());
        // SAFETY: the pager remains attached to the live connection.
        let methods = unsafe { (*file).pMethods };
        assert!(
            !methods.is_null(),
            "working database must use a disk VFS file"
        );
        let mut header = [0u8; 16];
        // SAFETY: no SQL or detach occurs while the borrowed VFS file is read.
        // xRead bypasses the pager codec and reads the actual disk bytes.
        let read = unsafe {
            ((*methods).xRead.unwrap())(file, header.as_mut_ptr().cast(), header.len() as i32, 0)
        };
        assert_eq!(
            read,
            rusqlite::ffi::SQLITE_OK,
            "working pages must reach disk"
        );
        assert_ne!(
            &header, b"SQLite format 3\0",
            "disk working pages must be encrypted"
        );
        assert_eq!(
            conn.query_row("SELECT value FROM vacuum_probe.sample", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            text
        );
    }

    #[test]
    fn full_vacuum_restores_memory_policy_on_success_and_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("encrypted.db");
        {
            let conn = Connection::open(&path).unwrap();
            configure_sqlcipher_connection(&conn, &[0x7b; 32]).unwrap();
            conn.execute_batch("CREATE TABLE sample(value); INSERT INTO sample VALUES(7)")
                .unwrap();
            full_vacuum(&conn).unwrap();
            assert_eq!(
                conn.pragma_query_value(None, "temp_store", |row| row.get::<_, i64>(0))
                    .unwrap(),
                2
            );
            assert_eq!(
                conn.query_row("SELECT value FROM sample", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                7
            );
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        configure_sqlcipher_connection(&conn, &[0x7b; 32]).unwrap();
        assert!(full_vacuum(&conn).is_err());
        assert_eq!(
            conn.pragma_query_value(None, "temp_store", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn shared_pragmas_are_explicit_and_reported() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        let status = configure_connection_pragmas(&conn).expect("configure connection");

        assert_eq!(status.journal_mode, "memory");
        assert_eq!(status.synchronous, "FULL");
        let foreign_keys: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .expect("read foreign_keys");
        assert_eq!(foreign_keys, 1);
        let busy_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .expect("read busy_timeout");
        assert_eq!(busy_timeout, BUSY_TIMEOUT.as_millis() as i64);
        let wal_autocheckpoint: i64 = conn
            .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
            .expect("read wal_autocheckpoint");
        assert_eq!(wal_autocheckpoint, WAL_AUTOCHECKPOINT_PAGES);
        let journal_size_limit: i64 = conn
            .pragma_query_value(None, "journal_size_limit", |row| row.get(0))
            .expect("read journal_size_limit");
        assert_eq!(journal_size_limit, WAL_JOURNAL_SIZE_LIMIT_BYTES);
    }

    #[test]
    fn bundled_sqlcipher_reports_supported_runtime_identity() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        let engine = inspect_sqlite_engine(&conn).expect("inspect SQLite engine");

        assert_eq!(engine.sqlite_version, MIN_SQLITE_VERSION);
        assert_eq!(engine.sqlite_source_id, BUNDLED_SQLITE_SOURCE_ID);
        assert!(
            engine
                .cipher_version
                .split_whitespace()
                .next()
                .is_some_and(|version| version == BUNDLED_SQLCIPHER_VERSION),
            "unexpected SQLCipher runtime version: {}",
            engine.cipher_version
        );

        let status = configure_connection_pragmas(&conn).expect("configure connection");
        assert_eq!(status.engine, engine);
    }

    #[test]
    fn sqlite_baseline_guard_rejects_older_runtime() {
        let engine = SqliteEngineIdentity {
            sqlite_version: "3.45.3".into(),
            sqlite_source_id: "fixture-source".into(),
            cipher_version: format!("{} community", BUNDLED_SQLCIPHER_VERSION),
        };

        let error = ensure_supported_sqlite_engine(&engine, true)
            .expect_err("an older SQLite runtime must be rejected");
        assert!(error.to_string().contains(MIN_SQLITE_VERSION));
    }

    #[test]
    fn configuration_preserves_existing_journal_mode() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("journal-mode.db");
        let conn = Connection::open(path).expect("open database");
        let established: String = conn
            .pragma_update_and_check(None, "journal_mode", "TRUNCATE", |row| row.get(0))
            .expect("set fixture journal mode");
        assert_eq!(established.to_ascii_lowercase(), "truncate");

        let status = configure_connection_pragmas(&conn).expect("configure connection");
        assert_eq!(status.journal_mode, "truncate");
    }

    #[test]
    fn journal_mode_requests_verify_sqlite_result() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("requested-journal-mode.db");
        let conn = Connection::open(path).expect("open database");

        let status = set_journal_mode(&conn, JournalMode::Wal).expect("enable WAL for the test");
        assert_eq!(status.journal_mode, "wal");

        let status = set_journal_mode(&conn, JournalMode::Delete).expect("restore DELETE");
        assert_eq!(status.journal_mode, "delete");
    }

    #[test]
    fn wal_truncate_checkpoint_reports_progress() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("checkpoint.db");
        let wal_path = temp.path().join("checkpoint.db-wal");
        let conn = Connection::open(&path).expect("open database");
        conn.execute_batch(
            "CREATE TABLE records(value TEXT);
             PRAGMA journal_mode=WAL;
             INSERT INTO records VALUES ('committed');",
        )
        .expect("create WAL fixture");
        assert!(
            std::fs::metadata(&wal_path)
                .expect("inspect populated WAL")
                .len()
                > 0
        );

        let result = checkpoint_wal_truncate(&conn).expect("run WAL checkpoint");
        assert_eq!(result.busy, 0);
        assert!(result.log_frames >= result.checkpointed_frames);
        let wal_size_after = std::fs::metadata(&wal_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        assert_eq!(wal_size_after, 0);
    }

    #[test]
    fn persistent_wal_control_keeps_sidecars_after_last_connection_closes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("persistent-wal.db");
        let conn = Connection::open(&path).expect("open database");
        conn.execute_batch("CREATE TABLE records(value TEXT);")
            .expect("create table");
        conn.pragma_update(None, "wal_autocheckpoint", 0)
            .expect("disable autocheckpoint");
        set_journal_mode(&conn, JournalMode::Wal).expect("enable WAL");
        conn.execute("INSERT INTO records VALUES ('committed')", [])
            .expect("insert");
        assert!(path.with_extension("db-wal").exists());
        assert!(path.with_extension("db-shm").exists());

        preserve_wal_sidecars_on_close(&conn).expect("preserve sidecars");
        drop(conn);

        assert!(path.with_file_name("persistent-wal.db-wal").exists());
        assert!(path.with_file_name("persistent-wal.db-shm").exists());
    }

    #[test]
    fn encrypted_database_reopens_with_shared_read_settings() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("encrypted.db");
        let key = [0x5a; 32];

        {
            let conn = Connection::open(&path).expect("open encrypted database");
            let status = configure_sqlcipher_connection(&conn, &key)
                .expect("configure primary encrypted connection");
            assert_eq!(status.journal_mode, "delete");
            conn.execute_batch(
                "CREATE TABLE sample (value TEXT NOT NULL); INSERT INTO sample VALUES ('ready');",
            )
            .expect("write encrypted fixture");
        }

        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("reopen encrypted database read-only");
        let status = configure_sqlcipher_connection(&conn, &key)
            .expect("configure read-only encrypted connection");
        assert_eq!(status.journal_mode, "delete");
        assert_eq!(status.synchronous, "FULL");
        let value: String = conn
            .query_row("SELECT value FROM sample", [], |row| row.get(0))
            .expect("read encrypted fixture");
        assert_eq!(value, "ready");
    }

    #[test]
    fn encrypted_database_rejects_an_incorrect_key() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("wrong-key.db");
        let key = [0x3a; 32];

        {
            let conn = Connection::open(&path).expect("open encrypted database");
            configure_sqlcipher_connection(&conn, &key).expect("configure database");
            conn.execute_batch("CREATE TABLE sample (value TEXT NOT NULL);")
                .expect("create encrypted fixture");
        }

        let conn = Connection::open(&path).expect("reopen encrypted database");
        let error = configure_sqlcipher_connection(&conn, &[0x3b; 32])
            .expect_err("an incorrect key must fail before pragmas are applied");
        assert!(!error.to_string().trim().is_empty());
    }

    #[test]
    fn key_verification_waits_for_transient_database_lock() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("locked-encrypted.db");
        let key = [0x7b; 32];

        let writer = Connection::open(&path).expect("open encrypted database");
        configure_sqlcipher_connection(&writer, &key).expect("configure writer connection");
        writer
            .execute_batch("CREATE TABLE sample (value TEXT); BEGIN EXCLUSIVE;")
            .expect("hold exclusive database lock");

        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("open read-only database");
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let outcome = configure_sqlcipher_connection(&reader, &key)
                .map(|status| status.journal_mode)
                .map_err(|error| error.to_string());
            finished_tx.send(outcome).unwrap();
        });

        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("reader starts configuration");
        assert!(
            finished_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "key verification should wait instead of failing immediately"
        );

        writer
            .execute_batch("COMMIT;")
            .expect("release database lock");
        let journal_mode = finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader finishes after lock release")
            .expect("reader configuration succeeds");
        assert_eq!(journal_mode, "delete");
        worker.join().unwrap();
    }

    #[test]
    fn maintenance_waits_for_readers_and_blocks_new_readers() {
        let gate = ActivityGate::default();
        let held = gate.read("test_reader");
        let (writer_started_tx, writer_started_rx) = mpsc::channel();
        let (writer_release_tx, writer_release_rx) = mpsc::channel();
        let writer_gate = gate.clone();
        let writer = thread::spawn(move || {
            let _writer = writer_gate.write("test_writer");
            writer_started_tx.send(()).unwrap();
            writer_release_rx.recv().unwrap();
        });

        assert!(writer_started_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err());
        drop(held);
        writer_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("writer acquires after reader release");

        let (reader_started_tx, reader_started_rx) = mpsc::channel();
        let (reader_release_tx, reader_release_rx) = mpsc::channel();
        let reader_gate = gate.clone();
        let reader = thread::spawn(move || {
            let _reader = reader_gate.read("test_blocked_reader");
            reader_started_tx.send(()).unwrap();
            reader_release_rx.recv().unwrap();
        });
        assert!(reader_started_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err());

        writer_release_tx.send(()).unwrap();
        reader_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("reader resumes after maintenance");
        reader_release_tx.send(()).unwrap();
        writer.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn background_readers_keep_maintenance_fencing_without_foreground_throttling() {
        let gate = ActivityGate::default();
        let background = gate.background_read("classification_cache_refresh");
        assert_eq!(
            gate.foreground_reads(Duration::from_secs(2)),
            ForegroundReads::Idle
        );
        assert!(gate.try_write("maintenance").is_none());
        drop(background);
        assert_eq!(
            gate.foreground_reads(Duration::from_secs(2)),
            ForegroundReads::Idle
        );
        drop(gate.try_write("maintenance_after_background").unwrap());
        let foreground = gate.read("image_query");
        assert_eq!(
            gate.foreground_reads(Duration::from_secs(2)),
            ForegroundReads::Active
        );
        assert!(gate.try_write("maintenance").is_none());
        drop(foreground);
        assert_eq!(
            gate.foreground_reads(Duration::from_secs(2)),
            ForegroundReads::Recent
        );
        assert_eq!(gate.foreground_reads(Duration::ZERO), ForegroundReads::Idle);
    }

    #[test]
    fn maintenance_guard_drains_both_activity_domains() {
        let foreground = ActivityGate::default();
        let independent = ActivityGate::default();
        let _foreground_reader = foreground.read("test_foreground_reader");
        let _independent_reader = independent.read("test_independent_reader");
        let foreground_for_writer = foreground.clone();
        let independent_for_writer = independent.clone();
        let (foreground_acquired_tx, foreground_acquired_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();
        let (maintenance_acquired_tx, maintenance_acquired_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let pending = MaintenanceRequestGuard::new(Arc::new(AtomicUsize::new(0)));
            let foreground_guard = foreground_for_writer.write("test_maintenance");
            foreground_acquired_tx.send(()).unwrap();
            continue_rx.recv().unwrap();
            let independent_guard = independent_for_writer.write("test_maintenance");
            let _guard =
                DatabaseMaintenanceGuard::from_parts(pending, foreground_guard, independent_guard);
            maintenance_acquired_tx.send(()).unwrap();
        });

        assert!(foreground_acquired_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err());
        drop(_foreground_reader);
        foreground_acquired_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("maintenance acquires foreground domain");
        continue_tx.send(()).unwrap();
        assert!(maintenance_acquired_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err());
        drop(_independent_reader);
        maintenance_acquired_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("maintenance acquires after both readers drain");
        worker.join().unwrap();
    }

    #[test]
    fn independent_connection_closes_while_its_activity_permit_is_still_held() {
        struct OnConnectionClose {
            gate: ActivityGate,
            observations: Arc<Mutex<Vec<bool>>>,
        }
        impl Drop for OnConnectionClose {
            fn drop(&mut self) {
                self.observations
                    .lock()
                    .unwrap()
                    .push(self.gate.try_write("close_probe").is_none());
            }
        }
        let gate = ActivityGate::default();
        let observations = Arc::new(Mutex::new(Vec::new()));
        let probe = OnConnectionClose {
            gate: gate.clone(),
            observations: observations.clone(),
        };
        let conn = Connection::open_in_memory().unwrap();
        // SQLite destroys a registered function's captured state when it closes.
        conn.create_scalar_function(
            "close_probe",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |_| {
                let _ = &probe;
                Ok(1i64)
            },
        )
        .unwrap();
        let reader = IndependentReadConnection::new(conn, gate.read("test_connection"));
        assert!(observations.lock().unwrap().is_empty());
        drop(reader);
        assert_eq!(
            *observations.lock().unwrap(),
            vec![true],
            "connection must close before maintenance is admitted"
        );
        assert!(gate.try_write("after_close").is_some());
    }

    #[test]
    fn query_deadline_interrupts_sql_and_is_cleared_before_connection_reuse() {
        let mut conn = Connection::open_in_memory().unwrap();
        let sql = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<10000)
                   SELECT sum(x) FROM n";
        {
            let guard = QueryDeadline::install(&mut conn, Some(Instant::now())).unwrap();
            let error = guard
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
        }
        assert_eq!(
            conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap(),
            50_005_000
        );
    }

    #[test]
    fn read_only_journal_mode_failure_names_request_and_sqlite_error() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("read-only-journal-mode.db");
        {
            let conn = Connection::open(&path).expect("create database");
            conn.execute_batch("CREATE TABLE sample (value TEXT);")
                .expect("create fixture");
        }

        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("open read-only database");
        let error = set_journal_mode(&conn, JournalMode::Wal).expect_err("WAL must be rejected");
        assert!(
            error.contains("wal"),
            "diagnostic should name request: {error}"
        );
        assert!(
            error.to_ascii_lowercase().contains("readonly")
                || error.to_ascii_lowercase().contains("read-only")
                || error.contains("effective mode is"),
            "diagnostic should preserve SQLite failure context: {error}"
        );
    }

    #[test]
    fn cancelled_sql_queries_remove_their_progress_handler_after_interrupting() {
        let mut conn = Connection::open_in_memory().unwrap();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            worker_cancelled.store(true, Ordering::Release);
        });
        {
            let guard =
                QueryDeadline::install_with_cancellation(&mut conn, None, Some(cancelled)).unwrap();
            let error = guard.query_row(
                "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT SUM(x) FROM n",
                [], |row| row.get::<_, i64>(0),
            ).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
        }
        worker.join().unwrap();
        assert_eq!(
            conn.query_row(
                "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<10000) SELECT SUM(x) FROM n",
                [], |row| row.get::<_, i64>(0),
            ).unwrap(),
            50_005_000
        );
    }
}
