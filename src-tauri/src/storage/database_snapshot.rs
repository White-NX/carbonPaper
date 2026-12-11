//! Consistent database-file snapshots and backup archive validation.
//!
//! SQLite's WAL state is a file group, not a single file.  This module keeps
//! `screenshots.db`, `screenshots.db-wal`, and `screenshots.db-shm` together,
//! fingerprints copied files, and provides the strict extraction boundary used
//! by backup restore and data-directory migration.

use super::connection;
use crate::credential_manager::MASTER_KEY_FILE_NAME;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

pub(crate) const DATABASE_FILE_NAME: &str = "screenshots.db";
pub(crate) const DATABASE_WAL_FILE_NAME: &str = "screenshots.db-wal";
pub(crate) const DATABASE_SHM_FILE_NAME: &str = "screenshots.db-shm";
pub(crate) const DATABASE_JOURNAL_FILE_NAME: &str = "screenshots.db-journal";
pub(crate) const BACKUP_MANIFEST_FILE_NAME: &str = "backup_manifest.json";
pub(crate) const BACKUP_METADATA_FILE_NAME: &str = "metadata.json";
pub(crate) const BACKUP_MASTER_KEY_FILE_NAME: &str = "master_key.enc";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LEGACY_METADATA_BYTES: u64 = 16 * 1024;
const MAX_LEGACY_KEY_BYTES: u64 = 4 * 1024;
const RESTORE_FREE_SPACE_RESERVE: u64 = 16 * 1024 * 1024;
pub(super) const INSUFFICIENT_RESTORE_SPACE: &str = "BACKUP_INSUFFICIENT_SPACE";
const METADATA_TOO_LARGE: &str = "BACKUP_METADATA_TOO_LARGE";
pub(crate) const DATABASE_FILE_NAMES: [&str; 3] = [
    DATABASE_FILE_NAME,
    DATABASE_WAL_FILE_NAME,
    DATABASE_SHM_FILE_NAME,
];
pub(crate) const DATABASE_RUNTIME_FILE_NAMES: [&str; 4] = [
    DATABASE_FILE_NAME,
    DATABASE_WAL_FILE_NAME,
    DATABASE_SHM_FILE_NAME,
    DATABASE_JOURNAL_FILE_NAME,
];

pub(crate) const BACKUP_FORMAT_VERSION: u32 = 2;
// Complete exports retain format 2 compatibility. Only declared omissions use
// format 3, so older importers explicitly reject archives they cannot preserve.
pub(crate) const PORTABLE_BACKUP_FORMAT_VERSION: u32 = 3;
const RESTORE_ENTRY_NAMES: [&str; 8] = [
    DATABASE_FILE_NAME,
    DATABASE_WAL_FILE_NAME,
    DATABASE_SHM_FILE_NAME,
    DATABASE_JOURNAL_FILE_NAME,
    "chroma_db",
    "screenshots",
    "derived-indexes",
    MASTER_KEY_FILE_NAME,
];

const RESTORE_TRANSACTION_FORMAT_VERSION: u32 = 1;
const RESTORE_PREPARING_PREFIX: &str = ".carbonpaper-restore-preparing-";
const RESTORE_TRANSACTION_PREFIX: &str = ".carbonpaper-restore-transaction-";
const RESTORE_COMMITTED_CLEANUP_PREFIX: &str = ".carbonpaper-restore-cleanup-committed-";
const RESTORE_ROLLBACK_CLEANUP_PREFIX: &str = ".carbonpaper-restore-cleanup-rolled-back-";
const LEGACY_RESTORE_ROLLBACK_PREFIX: &str = ".carbonpaper-restore-rollback-";
const LEGACY_RESTORE_RECOVERY_PREFIX: &str = ".carbonpaper-restore-legacy-recovery-";
const LEGACY_RESTORE_CLEANUP_PREFIX: &str = ".carbonpaper-restore-cleanup-legacy-";
const RESTORE_TRANSACTION_MANIFEST_NAME: &str = "transaction.json";
const LEGACY_RECOVERY_MANIFEST_NAME: &str = "legacy-recovery.json";
const RESTORE_INSTALLING_MARKER_NAME: &str = "installing-new";
const RESTORE_COMMITTED_MARKER_NAME: &str = "committed";
pub(crate) const STORAGE_INITIALIZED_MARKER_NAME: &str = ".carbonpaper-storage-initialized";

static NEXT_TEMP_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotJournalMode {
    Delete,
    Wal,
}

impl SnapshotJournalMode {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "delete" => Ok(Self::Delete),
            "wal" => Ok(Self::Wal),
            other => Err(format!(
                "Unsupported database journal mode in backup: {other}"
            )),
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Wal => "wal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BackupDatabaseFile {
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BackupManifest {
    pub(crate) format_version: u32,
    pub(crate) journal_mode: String,
    pub(crate) database_files: Vec<BackupDatabaseFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) missing_screenshots: Vec<MissingScreenshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MissingScreenshot {
    pub(crate) screenshot_id: i64,
    pub(crate) image_path: String,
    pub(crate) reason: MissingScreenshotReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MissingScreenshotReason {
    NotFound,
}

impl BackupManifest {
    pub(crate) fn mode(&self) -> Result<SnapshotJournalMode, String> {
        if !matches!(
            self.format_version,
            BACKUP_FORMAT_VERSION | PORTABLE_BACKUP_FORMAT_VERSION
        ) {
            return Err(format!(
                "Unsupported backup format version: {}",
                self.format_version
            ));
        }
        if self.format_version == BACKUP_FORMAT_VERSION && !self.missing_screenshots.is_empty() {
            return Err("Missing screenshot declarations require backup format 3".into());
        }
        SnapshotJournalMode::parse(&self.journal_mode)
    }
}

/// A unique temporary directory that is removed unless ownership is released.
#[derive(Debug)]
pub(crate) struct TemporaryDirectory {
    path: PathBuf,
    cleanup: bool,
}

impl TemporaryDirectory {
    pub(crate) fn create(parent: &Path, prefix: &str) -> Result<Self, String> {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Failed to create temporary-directory parent {}: {error}",
                parent.display()
            )
        })?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..128 {
            let sequence = NEXT_TEMP_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{prefix}-{}-{timestamp:x}-{sequence:x}",
                std::process::id()
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    return Ok(Self {
                        path: candidate,
                        cleanup: true,
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "Failed to create temporary directory {}: {error}",
                        candidate.display()
                    ))
                }
            }
        }

        Err(format!(
            "Failed to allocate a unique temporary directory beside {}",
            parent.display()
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn release(mut self) -> PathBuf {
        self.cleanup = false;
        self.path.clone()
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        if self.cleanup && self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Debug)]
#[cfg(test)]
pub(crate) struct DatabaseSnapshot {
    directory: TemporaryDirectory,
    pub(crate) manifest: BackupManifest,
}

#[cfg(test)]
impl DatabaseSnapshot {
    pub(crate) fn path(&self) -> &Path {
        self.directory.path()
    }
}

pub(crate) struct ExtractedBackup {
    directory: TemporaryDirectory,
    pub(crate) manifest: BackupManifest,
    pub(crate) legacy: bool,
    pub(crate) portable_keys: Option<Zeroizing<Vec<u8>>>,
}

impl std::fmt::Debug for ExtractedBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtractedBackup")
            .field("directory", &self.directory)
            .field("manifest", &self.manifest)
            .field("legacy", &self.legacy)
            .finish_non_exhaustive()
    }
}

impl ExtractedBackup {
    pub(crate) fn path(&self) -> &Path {
        self.directory.path()
    }
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|error| format!("Failed to open {} for hashing: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("Failed to hash {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn fingerprint_file(path: &Path) -> Result<BackupDatabaseFile, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("Failed to inspect {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Snapshot file must not be a symbolic link: {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!(
            "Database snapshot entry is not a file: {}",
            path.display()
        ));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Invalid database file name: {}", path.display()))?;
    Ok(BackupDatabaseFile {
        path: name.to_string(),
        size: metadata.len(),
        sha256: sha256_file(path)?,
    })
}

pub(crate) fn copy_file_verified(source: &Path, target: &Path) -> Result<u64, String> {
    Ok(copy_file_fingerprinted(source, target)?.size)
}

fn copy_file_fingerprinted(source: &Path, target: &Path) -> Result<BackupDatabaseFile, String> {
    let source_metadata = std::fs::symlink_metadata(source).map_err(|error| {
        format!(
            "Failed to inspect source file {}: {error}",
            source.display()
        )
    })?;
    if source_metadata.file_type().is_symlink() {
        return Err(format!(
            "Cannot copy symbolic link as a data file: {}",
            source.display()
        ));
    }
    if !source_metadata.is_file() {
        return Err(format!(
            "Source is not a regular file: {}",
            source.display()
        ));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create directory {}: {error}", parent.display()))?;
    }
    let mut input = File::open(source)
        .map_err(|error| format!("Failed to open {}: {error}", source.display()))?;
    // Never follow or truncate a preexisting target, including a symlink.
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|error| format!("Failed to create {}: {error}", target.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|error| format!("Failed to read {}: {error}", source.display()))?;
        if read == 0 {
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(|error| format!("Failed to write {}: {error}", target.display()))?;
        hasher.update(&buffer[..read]);
    }
    output.flush().map_err(|error| error.to_string())?;
    drop(output);

    let source_size = source_metadata.len();
    let target_metadata = std::fs::symlink_metadata(target)
        .map_err(|error| format!("Failed to inspect {}: {error}", target.display()))?;
    if target_metadata.file_type().is_symlink() || !target_metadata.is_file() {
        return Err(format!(
            "Copied target is not a regular file: {}",
            target.display()
        ));
    }
    let target_size = target_metadata.len();
    if source_size != target_size {
        return Err(format!(
            "Copied file size mismatch for {}: expected {source_size}, got {target_size}",
            source.display()
        ));
    }
    let source_hash = hex::encode(hasher.finalize());
    let target_hash = sha256_file(target)?;
    if source_hash != target_hash {
        return Err(format!(
            "Copied file hash mismatch for {}",
            source.display()
        ));
    }
    Ok(BackupDatabaseFile {
        path: target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Invalid copied file name")?
            .to_string(),
        size: target_size,
        sha256: target_hash,
    })
}

fn database_names_for_snapshot(
    directory: &Path,
    mode: SnapshotJournalMode,
) -> Result<Vec<&'static str>, String> {
    let database = directory.join(DATABASE_FILE_NAME);
    let database_metadata = std::fs::symlink_metadata(&database).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("Database file is missing: {}", database.display())
        } else {
            format!(
                "Failed to inspect database file {}: {error}",
                database.display()
            )
        }
    })?;
    if database_metadata.file_type().is_symlink() {
        return Err(format!(
            "Database snapshot entry must not be a symbolic link: {}",
            database.display()
        ));
    }
    if !database_metadata.is_file() {
        return Err(format!("Database file is missing: {}", database.display()));
    }

    let sidecar_exists = |name: &str| -> Result<bool, String> {
        let path = directory.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
                "Database snapshot entry must not be a symbolic link: {}",
                path.display()
            )),
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => Err(format!(
                "Database snapshot entry is not a file: {}",
                path.display()
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!(
                "Failed to inspect database snapshot entry {}: {error}",
                path.display()
            )),
        }
    };
    let wal_exists = sidecar_exists(DATABASE_WAL_FILE_NAME)?;
    let shm_exists = sidecar_exists(DATABASE_SHM_FILE_NAME)?;
    if wal_exists != shm_exists {
        return Err("Database WAL sidecars are incomplete; both -wal and -shm are required".into());
    }

    let mut names = vec![DATABASE_FILE_NAME];
    if mode == SnapshotJournalMode::Wal && wal_exists {
        names.push(DATABASE_WAL_FILE_NAME);
        names.push(DATABASE_SHM_FILE_NAME);
    }
    Ok(names)
}

pub(crate) fn copy_database_group(
    source_directory: &Path,
    target_directory: &Path,
    journal_mode: &str,
) -> Result<BackupManifest, String> {
    let mode = SnapshotJournalMode::parse(journal_mode)?;
    std::fs::create_dir_all(target_directory).map_err(|error| {
        format!(
            "Failed to create database snapshot directory {}: {error}",
            target_directory.display()
        )
    })?;

    let names = database_names_for_snapshot(source_directory, mode)?;
    let mut database_files = Vec::with_capacity(names.len());
    for name in names {
        let source = source_directory.join(name);
        let target = target_directory.join(name);
        database_files.push(copy_file_fingerprinted(&source, &target)?);
    }

    Ok(BackupManifest {
        format_version: BACKUP_FORMAT_VERSION,
        journal_mode: mode.as_str().to_string(),
        database_files,
        missing_screenshots: Vec::new(),
    })
}

#[cfg(test)]
pub(crate) fn create_database_snapshot(
    source_directory: &Path,
    journal_mode: &str,
    temporary_parent: &Path,
) -> Result<DatabaseSnapshot, String> {
    let directory = TemporaryDirectory::create(temporary_parent, "carbonpaper-db-snapshot")?;
    let manifest = copy_database_group(source_directory, directory.path(), journal_mode)?;
    Ok(DatabaseSnapshot {
        directory,
        manifest,
    })
}

/// Copy a consistent SQLCipher view, including committed WAL pages, without
/// closing the resident store. The caller fences producers and owns its primary
/// connection for this operation. This mutable export copy has no fingerprint:
/// its final bytes are hashed once, while writing the archive after normalization.
pub(crate) fn create_export_snapshot(
    source: &Connection,
    database_key: &[u8],
    temporary_parent: &Path,
    mut check: impl FnMut() -> Result<(), String>,
    mut progress: impl FnMut(u64, u64),
) -> Result<TemporaryDirectory, String> {
    use rusqlite::backup::{Backup, StepResult};
    use std::time::{Duration, Instant};

    check()?;
    progress(0, 0);
    let started = Instant::now();
    let directory = TemporaryDirectory::create(temporary_parent, "carbonpaper-export-snapshot")?;
    let mut destination = Connection::open(directory.path().join(DATABASE_FILE_NAME))
        .map_err(|error| format!("Failed to open export snapshot: {error}"))?;
    connection::configure_sqlcipher_connection(&destination, database_key)
        .map_err(|error| format!("Failed to configure encrypted export snapshot: {error}"))?;
    {
        let backup = Backup::new(source, &mut destination)
            .map_err(|error| format!("Failed to start database snapshot: {error}"))?;
        let mut stalled_since = None;
        loop {
            check()?;
            let result = backup
                .step(256)
                .map_err(|error| format!("Failed to copy database snapshot: {error}"))?;
            let status = backup.progress();
            progress(
                (status.pagecount - status.remaining).max(0) as u64,
                status.pagecount.max(0) as u64,
            );
            match result {
                StepResult::Done => break,
                StepResult::More => stalled_since = None,
                StepResult::Busy | StepResult::Locked => {
                    if stalled_since.get_or_insert_with(Instant::now).elapsed()
                        >= connection::BUSY_TIMEOUT
                    {
                        return Err("Database snapshot remained busy".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => return Err("Unexpected database snapshot state".into()),
            }
        }
    }
    check()?;
    // SQLite copies the source journal-mode header. Checkpoint and normalize
    // only the destination so subsequent key/path edits need no WAL sidecars.
    let checkpoint: (i64, i64, i64) = destination
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|error| error.to_string())?;
    if checkpoint.0 != 0 {
        return Err("Export snapshot checkpoint is busy".into());
    }
    let mode: String = destination
        .pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err("Export snapshot could not leave WAL mode".into());
    }
    destination
        .close()
        .map_err(|(_, error)| error.to_string())?;
    tracing::info!(
        phase = "snapshot",
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Backup export phase completed"
    );
    Ok(directory)
}

/// Directories a backup carries besides the database group. `chroma_db` is
/// no longer among them: the retired vector store is discarded on upgrade and
/// its contents are rebuilt from what is here, so archiving it would only
/// inflate the backup with data the restored app deletes on first launch.
/// Archives written by older releases that do contain it are still accepted
/// by `validate_backup_entry_name` and restored by the transaction, after
/// which the same discard removes it.
#[cfg(test)]
const BACKUP_PAYLOAD_ROOTS: [&str; 1] = ["screenshots"];

/// Copy the user-facing payload directories into a staging tree.  Database
/// files are intentionally excluded because they must come from
/// `copy_database_group`; thumbnail and derived-index caches are rebuildable.
#[cfg(test)]
pub(crate) fn copy_payload_tree(
    source_directory: &Path,
    target_directory: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut copied = Vec::new();
    for root_name in BACKUP_PAYLOAD_ROOTS {
        let source_root = source_directory.join(root_name);
        if !source_root.exists() {
            continue;
        }
        let thumbnail_root = source_directory.join("screenshots").join("thumbs");
        for entry in walkdir::WalkDir::new(&source_root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| entry.path() != thumbnail_root)
        {
            let entry = entry.map_err(|error| {
                format!(
                    "Failed to scan backup payload {}: {error}",
                    source_root.display()
                )
            })?;
            if entry.file_type().is_symlink() {
                return Err(format!(
                    "Symbolic links are not supported in backup payloads: {}",
                    entry.path().display()
                ));
            }
            let relative = entry
                .path()
                .strip_prefix(source_directory)
                .map_err(|error| format!("Failed to compute backup path: {error}"))?;
            let target = target_directory.join(relative);
            if entry.file_type().is_dir() {
                std::fs::create_dir_all(&target).map_err(|error| {
                    format!(
                        "Failed to create backup directory {}: {error}",
                        target.display()
                    )
                })?;
            } else if entry.file_type().is_file() {
                copy_file_verified(entry.path(), &target)?;
                copied.push(target);
            }
        }
    }
    Ok(copied)
}

pub(crate) fn copy_directory_tree<F, P>(
    source_directory: &Path,
    target_directory: &Path,
    mut skip: F,
    mut progress: P,
) -> Result<usize, String>
where
    F: FnMut(&Path, bool) -> bool,
    P: FnMut(usize, &Path) -> Result<(), String>,
{
    let mut copied = 0usize;
    for entry in walkdir::WalkDir::new(source_directory)
        .follow_links(false)
        .into_iter()
    {
        let entry = entry.map_err(|error| format!("Failed to scan data directory: {error}"))?;
        let relative = entry
            .path()
            .strip_prefix(source_directory)
            .map_err(|error| format!("Failed to compute migration path: {error}"))?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        if skip(relative, entry.file_type().is_dir()) {
            continue;
        }
        if entry.file_type().is_symlink() {
            return Err(format!(
                "Symbolic links are not supported in the data directory: {}",
                entry.path().display()
            ));
        }
        let target = target_directory.join(relative);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).map_err(|error| {
                format!(
                    "Failed to create migration directory {}: {error}",
                    target.display()
                )
            })?;
        } else if entry.file_type().is_file() {
            copy_file_verified(entry.path(), &target)?;
            copied += 1;
            progress(copied, relative)?;
        }
    }
    Ok(copied)
}

#[cfg(test)]
pub(crate) fn write_manifest(path: &Path, manifest: &BackupManifest) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|error| format!("Failed to serialize backup manifest: {error}"))?;
    std::fs::write(path, bytes).map_err(|error| {
        format!(
            "Failed to write backup manifest {}: {error}",
            path.display()
        )
    })
}

pub(super) fn normalize_archive_name(raw_name: &str, is_directory: bool) -> Result<String, String> {
    if raw_name.is_empty() || raw_name.contains('\0') || raw_name.contains('\\') {
        return Err(format!("Unsafe backup entry path: {raw_name:?}"));
    }
    let trimmed = if is_directory {
        raw_name.strip_suffix('/').unwrap_or(raw_name)
    } else {
        raw_name
    };
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return Err(format!("Unsafe backup entry path: {raw_name:?}"));
    }

    let path = Path::new(trimmed);
    let mut normalized = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => {
                let value = value
                    .to_str()
                    .ok_or_else(|| format!("Backup entry path is not UTF-8: {raw_name:?}"))?;
                if value.is_empty()
                    || value == "."
                    || value == ".."
                    || value.contains(':')
                    || value.ends_with(' ')
                    || value.ends_with('.')
                {
                    return Err(format!("Unsafe backup entry path: {raw_name:?}"));
                }
                normalized.push(value);
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(format!("Unsafe backup entry path: {raw_name:?}"));
            }
        }
    }
    if normalized.is_empty() {
        return Err(format!("Unsafe backup entry path: {raw_name:?}"));
    }
    Ok(normalized.join("/"))
}

fn validate_archive_payload_path(name: &str) -> Result<(), String> {
    if matches!(
        name,
        BACKUP_METADATA_FILE_NAME | BACKUP_MASTER_KEY_FILE_NAME | BACKUP_MANIFEST_FILE_NAME
    ) || DATABASE_FILE_NAMES.contains(&name)
    {
        return Ok(());
    }

    let file_name = name.rsplit('/').next().unwrap_or(name);
    if file_name.starts_with(DATABASE_FILE_NAME) {
        return Err(format!("Illegal database sidecar in backup: {name}"));
    }

    if name == "chroma_db"
        || name.starts_with("chroma_db/")
        || name == "screenshots"
        || name.starts_with("screenshots/")
    {
        if name == "screenshots/thumbs" || name.starts_with("screenshots/thumbs/") {
            return Err("Derived screenshot thumbnails are not valid backup payloads".into());
        }
        return Ok(());
    }
    Err(format!("Unsupported backup entry: {name}"))
}

fn actual_database_file_map(root: &Path) -> Result<BTreeMap<String, BackupDatabaseFile>, String> {
    let mut files = BTreeMap::new();
    for name in DATABASE_FILE_NAMES {
        let path = root.join(name);
        if path.exists() {
            if !path.is_file() {
                return Err(format!("Database backup entry is not a file: {name}"));
            }
            files.insert(name.to_string(), fingerprint_file(&path)?);
        }
    }
    Ok(files)
}

fn validate_database_file_set(
    manifest: &BackupManifest,
    actual: &BTreeMap<String, BackupDatabaseFile>,
) -> Result<(), String> {
    let mode = manifest.mode()?;
    if !actual.contains_key(DATABASE_FILE_NAME) {
        return Err("screenshots.db missing in backup".into());
    }
    let wal_exists = actual.contains_key(DATABASE_WAL_FILE_NAME);
    let shm_exists = actual.contains_key(DATABASE_SHM_FILE_NAME);
    if wal_exists != shm_exists {
        return Err("Database WAL sidecars are incomplete; both -wal and -shm are required".into());
    }
    if mode == SnapshotJournalMode::Delete && (wal_exists || shm_exists) {
        return Err("DELETE-mode backup must not contain WAL sidecars".into());
    }

    let mut declared = BTreeMap::new();
    for file in &manifest.database_files {
        if !DATABASE_FILE_NAMES.contains(&file.path.as_str()) {
            return Err(format!(
                "Manifest contains an illegal database file: {}",
                file.path
            ));
        }
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "Manifest contains an invalid SHA-256 for {}",
                file.path
            ));
        }
        if declared.insert(file.path.clone(), file).is_some() {
            return Err(format!("Manifest contains duplicate file: {}", file.path));
        }
    }

    let declared_names: BTreeSet<_> = declared.keys().cloned().collect();
    let actual_names: BTreeSet<_> = actual.keys().cloned().collect();
    if declared_names != actual_names {
        return Err(format!(
            "Backup manifest database file list does not match archive contents (manifest={declared_names:?}, archive={actual_names:?})"
        ));
    }

    for (name, expected) in declared {
        let observed = actual
            .get(&name)
            .ok_or_else(|| format!("Database file missing after extraction: {name}"))?;
        if expected.size != observed.size {
            return Err(format!(
                "Database file size mismatch for {name}: expected {}, got {}",
                expected.size, observed.size
            ));
        }
        if !expected.sha256.eq_ignore_ascii_case(&observed.sha256) {
            return Err(format!("Database file SHA-256 mismatch for {name}"));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn extract_backup_archive<F>(
    archive_path: &Path,
    temporary_parent: &Path,
    progress: F,
) -> Result<ExtractedBackup, String>
where
    F: FnMut(usize, usize, &str),
{
    let archive_file = File::open(archive_path).map_err(|error| {
        format!(
            "Failed to open backup file {}: {error}",
            archive_path.display()
        )
    })?;
    let archive = open_backup_zip(archive_file)?;
    extract_backup_zip(archive, temporary_parent, false, progress)
}

pub(super) fn open_backup_zip<R: Read + Seek>(reader: R) -> Result<zip::ZipArchive<R>, String> {
    zip::ZipArchive::new(reader).map_err(|error| format!("Invalid ZIP: {error}"))
}

pub(super) struct LegacyBackupKeys {
    pub metadata: Zeroizing<Vec<u8>>,
    pub encrypted_master_key: Zeroizing<Vec<u8>>,
}

pub(super) fn read_legacy_backup_keys<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<LegacyBackupKeys, String> {
    let metadata = read_archive_metadata(
        archive,
        BACKUP_METADATA_FILE_NAME,
        MAX_LEGACY_METADATA_BYTES,
    )?
    .ok_or("metadata.json missing from legacy backup")?;
    let encrypted_master_key =
        read_archive_metadata(archive, BACKUP_MASTER_KEY_FILE_NAME, MAX_LEGACY_KEY_BYTES)?
            .ok_or("master_key.enc missing from legacy backup")?;
    Ok(LegacyBackupKeys {
        metadata,
        encrypted_master_key,
    })
}

fn read_archive_metadata<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    limit: u64,
) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(format!("Failed to read backup entry {name}: {error}")),
    };
    if entry.is_dir() || entry.is_symlink() {
        return Err(format!("Backup metadata must be a regular file: {name}"));
    }
    if entry.size() > limit {
        return Err(format!("{METADATA_TOO_LARGE}: {name}"));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    entry
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Failed to read backup entry {name}: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{METADATA_TOO_LARGE}: {name}"));
    }
    Ok(Some(bytes))
}

#[cfg(windows)]
pub(super) fn restore_available_bytes(path: &Path) -> Result<u64, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let directory = std::fs::canonicalize(path)
        .map_err(|error| format!("Cannot resolve backup staging directory: {error}"))?;
    let wide: Vec<u16> = directory
        .as_os_str()
        .encode_wide()
        .chain([b'\\' as u16, 0])
        .collect();
    let mut available = 0;
    // SAFETY: the directory is NUL-terminated and the output points to a live u64.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }
        .map_err(|error| {
            format!("Cannot check free space on the backup staging volume: {error}")
        })?;
    Ok(available.saturating_sub(RESTORE_FREE_SPACE_RESERVE))
}

#[cfg(not(windows))]
pub(super) fn restore_available_bytes(path: &Path) -> Result<u64, String> {
    super::policy::disk_totals_for_path(path)
        .map(|(_, available)| available.saturating_sub(RESTORE_FREE_SPACE_RESERVE))
        .ok_or_else(|| "Cannot check free space on the backup staging volume".into())
}

struct BackupBudgetWriter<'a, W> {
    writer: W,
    remaining: &'a mut u64,
    limit_error: &'static str,
}

impl<W: Write> Write for BackupBudgetWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > *self.remaining {
            return Err(io::Error::other(self.limit_error));
        }
        let written = self.writer.write(bytes)?;
        *self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

pub(super) fn write_backup_manifest(
    writer: impl Write,
    manifest: &BackupManifest,
) -> Result<(), String> {
    let mut remaining = MAX_MANIFEST_BYTES;
    serde_json::to_writer(
        BackupBudgetWriter {
            writer,
            remaining: &mut remaining,
            limit_error: METADATA_TOO_LARGE,
        },
        manifest,
    )
    .map_err(|error| error.to_string())
}

pub(super) fn extract_backup_zip<R, F>(
    mut archive: zip::ZipArchive<R>,
    temporary_parent: &Path,
    portable: bool,
    mut progress: F,
) -> Result<ExtractedBackup, String>
where
    R: Read + Seek,
    F: FnMut(usize, usize, &str),
{
    archive
        .validate_header_consistency()
        .map_err(|error| format!("Inconsistent backup ZIP headers: {error}"))?;
    let manifest =
        read_archive_metadata(&mut archive, BACKUP_MANIFEST_FILE_NAME, MAX_MANIFEST_BYTES)?
            .map(|bytes| {
                serde_json::from_slice::<BackupManifest>(&bytes)
                    .map_err(|error| format!("Invalid backup manifest: {error}"))
            })
            .transpose()?;
    let portable_keys = if portable {
        if manifest.is_none() {
            return Err("Portable backup manifest is missing".into());
        }
        Some(
            read_archive_metadata(
                &mut archive,
                super::backup_keys::FILE_NAME,
                super::backup_keys::MAX_BUNDLE_BYTES as u64,
            )?
            .ok_or("Portable backup key bundle is missing")?,
        )
    } else {
        None
    };
    let directory = TemporaryDirectory::create(temporary_parent, "carbonpaper-restore-staging")?;
    let mut remaining = restore_available_bytes(directory.path())?;
    let total = archive.len();
    let mut names = HashSet::new();

    for index in 0..total {
        // Reconcile directory allocation and other processes' writes without
        // querying the volume separately for every screenshot.
        if index != 0 && index % 128 == 0 {
            remaining = remaining.min(restore_available_bytes(directory.path())?);
        }
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("Failed to read ZIP entry {index}: {error}"))?;
        let raw_name = entry
            .name()
            .map_err(|error| format!("Invalid backup ZIP entry name: {error}"))?
            .into_owned();
        if entry.is_symlink() {
            return Err(format!(
                "Symbolic links are not allowed in backups: {}",
                raw_name
            ));
        }
        let is_directory = entry.is_dir() || raw_name.ends_with('/');
        let name = normalize_archive_name(&raw_name, is_directory)?;
        let is_key_bundle = portable && name == super::backup_keys::FILE_NAME;
        if !is_key_bundle {
            validate_archive_payload_path(&name)?;
        }
        if portable
            && matches!(
                name.as_str(),
                BACKUP_METADATA_FILE_NAME | BACKUP_MASTER_KEY_FILE_NAME
            )
        {
            return Err("Legacy key files are not valid in a portable backup".into());
        }
        let duplicate_key = name.to_ascii_lowercase();
        if !names.insert(duplicate_key) {
            return Err(format!("Duplicate backup entry: {name}"));
        }

        if is_key_bundle
            || matches!(
                name.as_str(),
                BACKUP_MANIFEST_FILE_NAME | BACKUP_METADATA_FILE_NAME | BACKUP_MASTER_KEY_FILE_NAME
            )
        {
            if is_directory {
                return Err(format!("Backup metadata must be a regular file: {name}"));
            }
            progress(index + 1, total, &name);
            continue;
        }
        // Even empty entries need filesystem metadata on the staging volume.
        if remaining == 0 || (!is_directory && entry.size() > remaining) {
            return Err(INSUFFICIENT_RESTORE_SPACE.into());
        }
        let output = directory.path().join(Path::new(&name));
        if is_directory {
            std::fs::create_dir_all(&output).map_err(|error| {
                format!(
                    "Failed to create extracted directory {}: {error}",
                    output.display()
                )
            })?;
        } else {
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "Failed to create extracted directory {}: {error}",
                        parent.display()
                    )
                })?;
            }
            let mut output_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)
                .map_err(|error| {
                    format!(
                        "Failed to create extracted file {}: {error}",
                        output.display()
                    )
                })?;
            let mut writer = BackupBudgetWriter {
                writer: &mut output_file,
                remaining: &mut remaining,
                limit_error: INSUFFICIENT_RESTORE_SPACE,
            };
            io::copy(&mut entry, &mut writer)
                .and_then(|_| writer.flush())
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::StorageFull {
                        INSUFFICIENT_RESTORE_SPACE.into()
                    } else {
                        format!("Failed to extract {}: {error}", output.display())
                    }
                })?;
        }
        progress(index + 1, total, &name);
    }

    let actual = actual_database_file_map(directory.path())?;
    let (manifest, legacy) = if let Some(manifest) = manifest {
        (manifest, false)
    } else {
        if actual.contains_key(DATABASE_WAL_FILE_NAME)
            || actual.contains_key(DATABASE_SHM_FILE_NAME)
        {
            return Err("Legacy backups must contain a DELETE-mode single database file".into());
        }
        let database = actual
            .get(DATABASE_FILE_NAME)
            .ok_or_else(|| "screenshots.db missing in backup".to_string())?
            .clone();
        (
            BackupManifest {
                format_version: BACKUP_FORMAT_VERSION,
                journal_mode: SnapshotJournalMode::Delete.as_str().to_string(),
                database_files: vec![database],
                missing_screenshots: Vec::new(),
            },
            true,
        )
    };
    if !portable && !manifest.missing_screenshots.is_empty() {
        return Err(
            "Missing screenshot declarations require an authenticated portable backup".into(),
        );
    }
    validate_database_file_set(&manifest, &actual)?;

    Ok(ExtractedBackup {
        directory,
        manifest,
        legacy,
        portable_keys,
    })
}

pub(crate) fn validate_database_snapshot(
    directory: &Path,
    manifest: &BackupManifest,
    database_key: &[u8],
) -> Result<(), String> {
    let expected_mode = manifest.mode()?;
    let actual = actual_database_file_map(directory)?;
    validate_database_file_set(manifest, &actual)?;

    // SQLite can recover or checkpoint WAL files merely by opening them. Run
    // semantic validation against a disposable clone so the already-hashed
    // staging group remains byte-for-byte identical until it is installed.
    let validation_parent = directory.parent().unwrap_or(directory);
    let validation_directory =
        TemporaryDirectory::create(validation_parent, "carbonpaper-db-validation")?;
    for file in &manifest.database_files {
        copy_file_verified(
            &directory.join(&file.path),
            &validation_directory.path().join(&file.path),
        )?;
    }

    let database_path = validation_directory.path().join(DATABASE_FILE_NAME);
    let connection = Connection::open_with_flags(
        &database_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("Failed to open staged database: {error}"))?;
    let status = connection::configure_sqlcipher_connection(&connection, database_key)
        .map_err(|error| format!("Failed database key or schema validation: {error}"))?;

    connection
        .prepare("SELECT name FROM sqlite_master ORDER BY name LIMIT 1")
        .and_then(|mut statement| statement.query([]).map(|_| ()))
        .map_err(|error| format!("Staged database schema is unreadable: {error}"))?;

    let mut statement = connection
        .prepare("PRAGMA integrity_check")
        .map_err(|error| format!("Failed to start database integrity_check: {error}"))?;
    let results = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("Failed to run database integrity_check: {error}"))?;
    let mut messages = Vec::new();
    for result in results {
        let message =
            result.map_err(|error| format!("Failed to read database integrity_check: {error}"))?;
        if !message.eq_ignore_ascii_case("ok") {
            messages.push(message);
        }
    }
    if !messages.is_empty() {
        return Err(format!(
            "Staged database failed integrity_check: {}",
            messages.join("; ")
        ));
    }
    if status.journal_mode != expected_mode.as_str() {
        return Err(format!(
            "Backup journal mode mismatch: manifest={}, database={}",
            expected_mode.as_str(),
            status.journal_mode
        ));
    }
    Ok(())
}

/// File-system transaction used by backup restore.
#[derive(Debug)]
pub(crate) struct RestoreFileTransaction {
    data_directory: PathBuf,
    transaction_directory: PathBuf,
    manifest: RestoreTransactionManifest,
    committed: bool,
    complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreTransactionManifest {
    format_version: u32,
    old_entries: BTreeSet<String>,
    new_entries: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRecoveryManifest {
    old_entries: BTreeSet<String>,
    partial_new_entries: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct RestoreDirectoryScan {
    preparing: Vec<PathBuf>,
    active: Vec<PathBuf>,
    cleanup: Vec<PathBuf>,
    legacy_rollback: Vec<PathBuf>,
    legacy_recovery: Vec<PathBuf>,
}

/// Atomic target-directory swap used by data-directory migration.
#[derive(Debug)]
pub(crate) struct DirectorySwapTransaction {
    target: PathBuf,
    displaced_target: Option<PathBuf>,
    installed: bool,
    complete: bool,
}

impl DirectorySwapTransaction {
    pub(crate) fn install(staging: TemporaryDirectory, target: &Path) -> Result<Self, String> {
        let parent = target
            .parent()
            .ok_or_else(|| format!("Target data directory has no parent: {}", target.display()))?;
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Failed to create target parent {}: {error}",
                parent.display()
            )
        })?;
        let displaced_target = if target.exists() {
            let holder = TemporaryDirectory::create(parent, "carbonpaper-target-backup")?;
            let backup = holder.path().to_path_buf();
            std::fs::remove_dir(&backup).map_err(|error| {
                format!(
                    "Failed to prepare target backup path {}: {error}",
                    backup.display()
                )
            })?;
            std::fs::rename(target, &backup).map_err(|error| {
                format!(
                    "Failed to move existing target {} to {}: {error}",
                    target.display(),
                    backup.display()
                )
            })?;
            Some(holder.release())
        } else {
            None
        };

        let staging_path = staging.release();
        if let Err(error) = std::fs::rename(&staging_path, target) {
            let mut recovery_errors = Vec::new();
            if let Some(backup) = displaced_target.as_ref() {
                if let Err(restore_error) = std::fs::rename(backup, target) {
                    recovery_errors.push(format!(
                        "failed to restore displaced target from {}: {restore_error}",
                        backup.display()
                    ));
                }
            }
            if let Err(cleanup_error) = remove_path(&staging_path) {
                recovery_errors.push(cleanup_error);
            }
            let mut message = format!(
                "Failed to install staged data directory {} at {}: {error}",
                staging_path.display(),
                target.display()
            );
            if !recovery_errors.is_empty() {
                message.push_str(&format!(
                    "; target recovery failures: {}",
                    recovery_errors.join("; ")
                ));
            }
            return Err(message);
        }
        Ok(Self {
            target: target.to_path_buf(),
            displaced_target,
            installed: true,
            complete: false,
        })
    }

    pub(crate) fn rollback(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if self.installed && self.target.exists() {
            if let Err(error) = remove_path(&self.target) {
                errors.push(error);
            } else {
                self.installed = false;
            }
        }
        if let Some(backup) = self.displaced_target.as_ref() {
            if backup.exists() && !self.target.exists() {
                if let Err(error) = std::fs::rename(backup, &self.target) {
                    errors.push(format!(
                        "Failed to restore previous target {}: {error}",
                        self.target.display()
                    ));
                }
            }
        }
        if errors.is_empty() {
            self.complete = true;
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub(crate) fn commit(mut self) -> Result<(), String> {
        // Installation and runtime validation have already succeeded. Cleanup
        // failure must leave the new target active and report a redundant
        // rollback directory, rather than undoing a valid migration from Drop.
        let backup = self.displaced_target.take();
        self.complete = true;
        if let Some(backup) = backup {
            remove_path(&backup)?;
        }
        Ok(())
    }
}

impl Drop for DirectorySwapTransaction {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.rollback();
        }
    }
}

impl RestoreTransactionManifest {
    fn validate(&self) -> Result<(), String> {
        if self.format_version != RESTORE_TRANSACTION_FORMAT_VERSION {
            return Err(format!(
                "Unsupported restore transaction format: {}",
                self.format_version
            ));
        }
        for name in self.old_entries.iter().chain(self.new_entries.iter()) {
            if !RESTORE_ENTRY_NAMES.contains(&name.as_str()) {
                return Err(format!(
                    "Restore transaction contains unsupported entry: {name}"
                ));
            }
        }
        for required in [DATABASE_FILE_NAME, MASTER_KEY_FILE_NAME] {
            if !self.new_entries.contains(required) {
                return Err(format!(
                    "Restore transaction is missing required staged entry: {required}"
                ));
            }
        }
        Ok(())
    }

    fn old_contains(&self, name: &str) -> bool {
        self.old_entries.contains(name)
    }

    fn new_contains(&self, name: &str) -> bool {
        self.new_entries.contains(name)
    }
}

fn checked_path_exists(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "Restore transaction path must not be a symbolic link: {}",
            path.display()
        )),
        Ok(metadata) if metadata.is_file() || metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "Restore transaction path has an unsupported type: {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Failed to inspect {}: {error}", path.display())),
    }
}

fn write_durable_new_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create {}: {error}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("Failed to create {}: {error}", path.display()))?;
    file.write_all(contents)
        .map_err(|error| format!("Failed to write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("Failed to sync {}: {error}", path.display()))
}

pub(crate) fn write_staged_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    write_durable_new_file(path, contents)
}

fn create_durable_marker(directory: &Path, name: &str) -> Result<(), String> {
    let path = directory.join(name);
    if checked_path_exists(&path)? {
        return if std::fs::read(&path).ok().as_deref() == Some(b"1\n") {
            Ok(())
        } else {
            Err(format!(
                "Restore transaction marker is incomplete: {}",
                path.display()
            ))
        };
    }
    // Publish only after the marker bytes are synced. A failed sync must not
    // leave a complete-looking commit marker that would disable rollback.
    let pending = TemporaryDirectory::create(directory, "carbonpaper-marker")?;
    let staged = pending.path().join(name);
    write_durable_new_file(&staged, b"1\n")?;
    rename_durable(&staged, &path)
}

fn durable_marker_exists(directory: &Path, name: &str) -> Result<bool, String> {
    let path = directory.join(name);
    if !checked_path_exists(&path)? {
        return Ok(false);
    }
    if !path.is_file() {
        return Err(format!(
            "Restore transaction marker is not a file: {}",
            path.display()
        ));
    }
    Ok(std::fs::read(&path)
        .map_err(|error| format!("Failed to read marker {}: {error}", path.display()))?
        == b"1\n")
}

fn marker_path_exists(directory: &Path, name: &str) -> Result<bool, String> {
    checked_path_exists(&directory.join(name))
}

#[cfg(windows)]
fn rename_durable(source: &Path, target: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

    let source_wide: Vec<u16> = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target_wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both path buffers are live, NUL-terminated UTF-16 strings for
    // the duration of the synchronous move call.
    unsafe {
        MoveFileExW(
            PCWSTR(source_wide.as_ptr()),
            PCWSTR(target_wide.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|error| {
        format!(
            "Failed to move {} to {}: {error}",
            source.display(),
            target.display()
        )
    })
}

#[cfg(not(windows))]
fn rename_durable(source: &Path, target: &Path) -> Result<(), String> {
    std::fs::rename(source, target).map_err(|error| {
        format!(
            "Failed to move {} to {}: {error}",
            source.display(),
            target.display()
        )
    })?;
    for parent in [source.parent(), target.parent()].into_iter().flatten() {
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("Failed to sync directory {}: {error}", parent.display()))?;
    }
    Ok(())
}

fn sync_restore_tree(root: &Path) -> Result<(), String> {
    if !checked_path_exists(root)? {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(root).follow_links(false).into_iter() {
        let entry = entry.map_err(|error| {
            format!(
                "Failed to scan staged restore tree {}: {error}",
                root.display()
            )
        })?;
        if entry.file_type().is_symlink() {
            return Err(format!(
                "Symbolic links are not allowed in restore transactions: {}",
                entry.path().display()
            ));
        }
        if entry.file_type().is_file() {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(entry.path())
                .and_then(|file| file.sync_all())
                .map_err(|error| {
                    format!(
                        "Failed to sync staged file {}: {error}",
                        entry.path().display()
                    )
                })?;
        }
    }
    Ok(())
}

fn path_with_reclassified_prefix(
    path: &Path,
    source_prefix: &str,
    target_prefix: &str,
) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Restore transaction has no parent: {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Invalid restore transaction name: {}", path.display()))?;
    let suffix = name.strip_prefix(source_prefix).ok_or_else(|| {
        format!(
            "Restore transaction {} does not use expected prefix {source_prefix}",
            path.display()
        )
    })?;
    Ok(parent.join(format!("{target_prefix}{suffix}")))
}

fn read_restore_manifest(directory: &Path) -> Result<RestoreTransactionManifest, String> {
    let path = directory.join(RESTORE_TRANSACTION_MANIFEST_NAME);
    let bytes = std::fs::read(&path).map_err(|error| {
        format!(
            "Failed to read restore transaction {}: {error}",
            path.display()
        )
    })?;
    let manifest: RestoreTransactionManifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Invalid restore transaction {}: {error}", path.display()))?;
    manifest.validate()?;
    Ok(manifest)
}

fn scan_restore_directories(parent: &Path) -> Result<RestoreDirectoryScan, String> {
    let mut scan = RestoreDirectoryScan::default();
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
        Err(error) => {
            return Err(format!(
                "Failed to scan restore transaction directory {}: {error}",
                parent.display()
            ))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "Failed to inspect restore transaction under {}: {error}",
                parent.display()
            )
        })?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let target = if name.starts_with(RESTORE_PREPARING_PREFIX) {
            Some(&mut scan.preparing)
        } else if name.starts_with(RESTORE_TRANSACTION_PREFIX) {
            Some(&mut scan.active)
        } else if name.starts_with(RESTORE_COMMITTED_CLEANUP_PREFIX)
            || name.starts_with(RESTORE_ROLLBACK_CLEANUP_PREFIX)
            || name.starts_with(LEGACY_RESTORE_CLEANUP_PREFIX)
        {
            Some(&mut scan.cleanup)
        } else if name.starts_with(LEGACY_RESTORE_ROLLBACK_PREFIX) {
            Some(&mut scan.legacy_rollback)
        } else if name.starts_with(LEGACY_RESTORE_RECOVERY_PREFIX) {
            Some(&mut scan.legacy_recovery)
        } else {
            None
        };
        let Some(target) = target else {
            continue;
        };
        let file_type = entry.file_type().map_err(|error| {
            format!(
                "Failed to inspect restore path {}: {error}",
                entry.path().display()
            )
        })?;
        if file_type.is_symlink() || !file_type.is_dir() {
            return Err(format!(
                "Restore transaction path is not a regular directory: {}",
                entry.path().display()
            ));
        }
        target.push(entry.path());
    }
    scan.preparing.sort();
    scan.active.sort();
    scan.cleanup.sort();
    scan.legacy_rollback.sort();
    scan.legacy_recovery.sort();
    Ok(scan)
}

fn finish_transaction_directory(
    transaction_directory: &Path,
    cleanup_prefix: &str,
) -> Result<(), String> {
    let cleanup = path_with_reclassified_prefix(
        transaction_directory,
        RESTORE_TRANSACTION_PREFIX,
        cleanup_prefix,
    )?;
    if checked_path_exists(transaction_directory)? {
        if checked_path_exists(&cleanup)? {
            return Err(format!(
                "Restore cleanup target already exists: {}",
                cleanup.display()
            ));
        }
        rename_durable(transaction_directory, &cleanup)?;
    }
    if let Err(error) = remove_path(&cleanup) {
        tracing::warn!("Restore transaction cleanup deferred: {error}");
    }
    Ok(())
}

fn live_restore_is_committable(
    data_directory: &Path,
    manifest: &RestoreTransactionManifest,
) -> Result<bool, String> {
    for name in RESTORE_ENTRY_NAMES {
        let exists = checked_path_exists(&data_directory.join(name))?;
        if manifest.new_contains(name) && !exists {
            return Ok(false);
        }
        // Opening SQLite can create runtime sidecars even when a clean WAL
        // snapshot did not need to archive them. They are part of the restored
        // database generation, not evidence that an old entry survived.
        let optional_runtime_entry = matches!(
            name,
            DATABASE_WAL_FILE_NAME | DATABASE_SHM_FILE_NAME | DATABASE_JOURNAL_FILE_NAME
        );
        if !manifest.new_contains(name) && exists && !optional_runtime_entry {
            return Ok(false);
        }
    }
    Ok(true)
}

fn rollback_transaction_directory(
    data_directory: &Path,
    transaction_directory: &Path,
    manifest: &RestoreTransactionManifest,
) -> Result<(), String> {
    manifest.validate()?;
    let old_directory = transaction_directory.join("old");
    let install_started =
        marker_path_exists(transaction_directory, RESTORE_INSTALLING_MARKER_NAME)?
            || marker_path_exists(transaction_directory, RESTORE_COMMITTED_MARKER_NAME)?;

    for name in RESTORE_ENTRY_NAMES.iter().rev().copied() {
        let old = old_directory.join(name);
        let current = data_directory.join(name);
        let old_exists = checked_path_exists(&old)?;
        let current_exists = checked_path_exists(&current)?;
        if old_exists {
            if current_exists {
                remove_path(&current)?;
            }
            rename_durable(&old, &current)?;
        } else if manifest.old_contains(name) {
            if !current_exists {
                return Err(format!(
                    "Cannot recover previous restore entry; both copies are missing: {}",
                    current.display()
                ));
            }
        } else if install_started && current_exists {
            remove_path(&current)?;
        } else if !install_started && current_exists {
            return Err(format!(
                "Unexpected entry appeared while preparing restore rollback: {}",
                current.display()
            ));
        }
    }

    for name in RESTORE_ENTRY_NAMES {
        let exists = checked_path_exists(&data_directory.join(name))?;
        if exists != manifest.old_contains(name) {
            return Err(format!(
                "Restore rollback verification failed for {}",
                data_directory.join(name).display()
            ));
        }
    }
    finish_transaction_directory(transaction_directory, RESTORE_ROLLBACK_CLEANUP_PREFIX)
}

fn read_legacy_recovery_manifest(directory: &Path) -> Result<LegacyRecoveryManifest, String> {
    let path = directory.join(LEGACY_RECOVERY_MANIFEST_NAME);
    let bytes = std::fs::read(&path).map_err(|error| {
        format!(
            "Failed to read legacy restore recovery state {}: {error}",
            path.display()
        )
    })?;
    let manifest: LegacyRecoveryManifest = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "Invalid legacy restore recovery state {}: {error}",
            path.display()
        )
    })?;
    for name in manifest
        .old_entries
        .iter()
        .chain(manifest.partial_new_entries.iter())
    {
        if name == MASTER_KEY_FILE_NAME || !RESTORE_ENTRY_NAMES.contains(&name.as_str()) {
            return Err(format!(
                "Legacy restore recovery contains unsupported entry: {name}"
            ));
        }
    }
    if !manifest.old_entries.contains(DATABASE_FILE_NAME) {
        return Err("Legacy restore recovery does not contain screenshots.db".to_string());
    }
    Ok(manifest)
}

fn prepare_legacy_recovery(
    data_directory: &Path,
    rollback_directory: &Path,
) -> Result<PathBuf, String> {
    let mut old_entries = BTreeSet::new();
    let mut partial_new_entries = BTreeSet::new();
    for name in RESTORE_ENTRY_NAMES {
        if name == MASTER_KEY_FILE_NAME {
            continue;
        }
        if checked_path_exists(&rollback_directory.join(name))? {
            old_entries.insert(name.to_string());
        }
        if checked_path_exists(&data_directory.join(name))? {
            partial_new_entries.insert(name.to_string());
        }
    }
    let manifest = LegacyRecoveryManifest {
        old_entries,
        partial_new_entries,
    };
    if !manifest.old_entries.contains(DATABASE_FILE_NAME) {
        return Err(format!(
            "Legacy restore rollback does not contain screenshots.db: {}",
            rollback_directory.display()
        ));
    }
    let manifest_path = rollback_directory.join(LEGACY_RECOVERY_MANIFEST_NAME);
    if checked_path_exists(&manifest_path)? {
        read_legacy_recovery_manifest(rollback_directory)?;
    } else {
        let bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("Failed to encode legacy recovery state: {error}"))?;
        write_durable_new_file(&manifest_path, &bytes)?;
    }

    let recovery_directory = path_with_reclassified_prefix(
        rollback_directory,
        LEGACY_RESTORE_ROLLBACK_PREFIX,
        LEGACY_RESTORE_RECOVERY_PREFIX,
    )?;
    rename_durable(rollback_directory, &recovery_directory)?;
    Ok(recovery_directory)
}

fn resume_legacy_restore_recovery(
    data_directory: &Path,
    recovery_directory: &Path,
) -> Result<(), String> {
    let manifest = read_legacy_recovery_manifest(recovery_directory)?;
    for name in RESTORE_ENTRY_NAMES.iter().rev().copied() {
        if name == MASTER_KEY_FILE_NAME {
            continue;
        }
        let old = recovery_directory.join(name);
        let current = data_directory.join(name);
        let old_exists = checked_path_exists(&old)?;
        let current_exists = checked_path_exists(&current)?;
        if manifest.old_entries.contains(name) {
            if old_exists {
                if current_exists {
                    remove_path(&current)?;
                }
                rename_durable(&old, &current)?;
            } else if !current_exists {
                return Err(format!(
                    "Legacy restore recovery lost both copies of {}",
                    current.display()
                ));
            }
        } else if manifest.partial_new_entries.contains(name) && current_exists {
            remove_path(&current)?;
        }
    }
    for name in RESTORE_ENTRY_NAMES {
        if name == MASTER_KEY_FILE_NAME {
            continue;
        }
        if checked_path_exists(&data_directory.join(name))? != manifest.old_entries.contains(name) {
            return Err(format!(
                "Legacy restore recovery verification failed for {}",
                data_directory.join(name).display()
            ));
        }
    }
    let cleanup = path_with_reclassified_prefix(
        recovery_directory,
        LEGACY_RESTORE_RECOVERY_PREFIX,
        LEGACY_RESTORE_CLEANUP_PREFIX,
    )?;
    if checked_path_exists(recovery_directory)? {
        rename_durable(recovery_directory, &cleanup)?;
    }
    if let Err(error) = remove_path(&cleanup) {
        tracing::warn!("Legacy restore cleanup deferred: {error}");
    }
    Ok(())
}

pub(crate) fn recover_interrupted_restore(data_directory: &Path) -> Result<bool, String> {
    let parent = data_directory.parent().unwrap_or(data_directory);
    let scan = scan_restore_directories(parent)?;
    let stateful_count =
        scan.active.len() + scan.legacy_rollback.len() + scan.legacy_recovery.len();
    if stateful_count > 1 {
        return Err(format!(
            "Multiple incomplete restore transactions were found beside {}",
            data_directory.display()
        ));
    }

    let mut recovered = false;
    for directory in scan.preparing.iter().chain(scan.cleanup.iter()) {
        if let Err(error) = remove_path(directory) {
            // These directories are no longer part of an active transaction.
            // A failed best-effort cleanup must not prevent the database from
            // opening; the next startup can retry it.
            tracing::warn!(
                "Failed to remove stale restore transaction directory {}: {error}",
                directory.display()
            );
        } else {
            recovered = true;
        }
    }

    if let Some(transaction_directory) = scan.active.first() {
        let manifest = read_restore_manifest(transaction_directory)?;
        if durable_marker_exists(transaction_directory, RESTORE_COMMITTED_MARKER_NAME)? {
            // A valid commit marker is the irreversible transaction boundary.
            // Runtime may already have modified the restored files, so rolling
            // them back based on a later shape check could discard new data.
            finish_transaction_directory(transaction_directory, RESTORE_COMMITTED_CLEANUP_PREFIX)?;
        } else {
            rollback_transaction_directory(data_directory, transaction_directory, &manifest)?;
        }
        recovered = true;
    } else if let Some(recovery_directory) = scan.legacy_recovery.first() {
        resume_legacy_restore_recovery(data_directory, recovery_directory)?;
        recovered = true;
    } else if let Some(rollback_directory) = scan.legacy_rollback.first() {
        if checked_path_exists(&data_directory.join(DATABASE_FILE_NAME))? {
            return Err(format!(
                "An incomplete legacy restore was found at {}; automatic recovery is ambiguous",
                rollback_directory.display()
            ));
        }
        let recovery_directory = prepare_legacy_recovery(data_directory, rollback_directory)?;
        resume_legacy_restore_recovery(data_directory, &recovery_directory)?;
        recovered = true;
    }
    Ok(recovered)
}

pub(crate) fn ensure_database_creation_is_safe(data_directory: &Path) -> Result<(), String> {
    let marker = data_directory.join(STORAGE_INITIALIZED_MARKER_NAME);
    if checked_path_exists(&marker)?
        && !checked_path_exists(&data_directory.join(DATABASE_FILE_NAME))?
    {
        return Err(format!(
            "Refusing to create an empty database because initialized storage is missing {}",
            data_directory.join(DATABASE_FILE_NAME).display()
        ));
    }
    Ok(())
}

pub(crate) fn mark_storage_initialized(data_directory: &Path) -> Result<(), String> {
    let marker = data_directory.join(STORAGE_INITIALIZED_MARKER_NAME);
    if checked_path_exists(&marker)? {
        return Ok(());
    }
    write_durable_new_file(&marker, b"1\n")
}

impl RestoreFileTransaction {
    pub(crate) fn install(data_directory: &Path, staged_directory: &Path) -> Result<Self, String> {
        Self::install_inner(data_directory, staged_directory, None)
    }

    fn prepare(data_directory: &Path, staged_directory: &Path) -> Result<Self, String> {
        let parent = data_directory.parent().unwrap_or(data_directory);
        let scan = scan_restore_directories(parent)?;
        if !scan.active.is_empty()
            || !scan.legacy_rollback.is_empty()
            || !scan.legacy_recovery.is_empty()
        {
            return Err(
                "An earlier restore transaction must be recovered before importing another backup"
                    .to_string(),
            );
        }
        for directory in scan.preparing.iter().chain(scan.cleanup.iter()) {
            remove_path(directory)?;
        }

        std::fs::create_dir_all(data_directory).map_err(|error| {
            format!(
                "Failed to create data directory {}: {error}",
                data_directory.display()
            )
        })?;
        let preparing = TemporaryDirectory::create(parent, "carbonpaper-restore-preparing")?;
        let old_directory = preparing.path().join("old");
        let new_directory = preparing.path().join("new");
        std::fs::create_dir(&old_directory)
            .map_err(|error| format!("Failed to create restore rollback directory: {error}"))?;
        std::fs::create_dir(&new_directory)
            .map_err(|error| format!("Failed to create staged restore directory: {error}"))?;

        let mut old_entries = BTreeSet::new();
        let mut new_entries = BTreeSet::new();
        for name in RESTORE_ENTRY_NAMES {
            if checked_path_exists(&data_directory.join(name))? {
                old_entries.insert(name.to_string());
            }
            let staged = staged_directory.join(name);
            if checked_path_exists(&staged)? {
                rename_durable(&staged, &new_directory.join(name))?;
                new_entries.insert(name.to_string());
            }
        }
        // Storage initialization always creates the screenshot directory. Keep
        // an empty directory in the durable transaction even when the backup
        // archive omitted it (ZIP archives commonly omit empty directories).
        let screenshots_directory = new_directory.join("screenshots");
        if !checked_path_exists(&screenshots_directory)? {
            std::fs::create_dir(&screenshots_directory).map_err(|error| {
                format!(
                    "Failed to create staged screenshots directory {}: {error}",
                    screenshots_directory.display()
                )
            })?;
        }
        new_entries.insert("screenshots".to_string());
        let manifest = RestoreTransactionManifest {
            format_version: RESTORE_TRANSACTION_FORMAT_VERSION,
            old_entries,
            new_entries,
        };
        manifest.validate()?;
        sync_restore_tree(&new_directory)?;
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("Failed to encode restore transaction: {error}"))?;
        write_durable_new_file(
            &preparing.path().join(RESTORE_TRANSACTION_MANIFEST_NAME),
            &manifest_bytes,
        )?;

        let transaction_directory = path_with_reclassified_prefix(
            preparing.path(),
            RESTORE_PREPARING_PREFIX,
            RESTORE_TRANSACTION_PREFIX,
        )?;
        rename_durable(preparing.path(), &transaction_directory)?;
        let _ = preparing.release();
        Ok(Self {
            data_directory: data_directory.to_path_buf(),
            transaction_directory,
            manifest,
            committed: false,
            complete: false,
        })
    }

    fn move_old_entries(&mut self, fail_after_moves: Option<usize>) -> Result<(), String> {
        let old_directory = self.transaction_directory.join("old");
        let mut moved = 0usize;
        for name in RESTORE_ENTRY_NAMES {
            if !self.manifest.old_contains(name) {
                continue;
            }
            let current = self.data_directory.join(name);
            if !checked_path_exists(&current)? {
                return Err(format!(
                    "Current restore entry disappeared before activation: {}",
                    current.display()
                ));
            }
            rename_durable(&current, &old_directory.join(name))?;
            moved += 1;
            if fail_after_moves == Some(moved) {
                return Err("Injected restore interruption while moving old data".to_string());
            }
        }
        Ok(())
    }

    fn install_new_entries(&mut self, fail_after_installs: Option<usize>) -> Result<(), String> {
        create_durable_marker(&self.transaction_directory, RESTORE_INSTALLING_MARKER_NAME)?;
        let new_directory = self.transaction_directory.join("new");
        let mut installed = 0usize;
        for name in RESTORE_ENTRY_NAMES {
            if !self.manifest.new_contains(name) {
                continue;
            }
            let staged = new_directory.join(name);
            if !checked_path_exists(&staged)? {
                return Err(format!(
                    "Staged restore entry disappeared before activation: {}",
                    staged.display()
                ));
            }
            rename_durable(&staged, &self.data_directory.join(name))?;
            installed += 1;
            if fail_after_installs == Some(installed) {
                return Err("Injected restore installation failure".to_string());
            }
        }
        Ok(())
    }

    fn install_inner(
        data_directory: &Path,
        staged_directory: &Path,
        fail_after_installs: Option<usize>,
    ) -> Result<Self, String> {
        let mut transaction = Self::prepare(data_directory, staged_directory)?;
        let install_result = transaction
            .move_old_entries(None)
            .and_then(|()| transaction.install_new_entries(fail_after_installs));
        if let Err(error) = install_result {
            let rollback_error = transaction.rollback().err();
            return Err(match rollback_error {
                Some(rollback_error) => {
                    format!("{error}; restore rollback also failed: {rollback_error}")
                }
                None => error,
            });
        }
        Ok(transaction)
    }

    pub(crate) fn rollback(&mut self) -> Result<(), String> {
        if self.committed
            || durable_marker_exists(&self.transaction_directory, RESTORE_COMMITTED_MARKER_NAME)?
        {
            return Err("A committed restore transaction cannot be rolled back".to_string());
        }
        rollback_transaction_directory(
            &self.data_directory,
            &self.transaction_directory,
            &self.manifest,
        )?;
        self.complete = true;
        Ok(())
    }

    pub(crate) fn mark_committed(&mut self) -> Result<(), String> {
        if self.committed {
            return Ok(());
        }
        if !live_restore_is_committable(&self.data_directory, &self.manifest)? {
            return Err("Restored data set is incomplete and cannot be committed".to_string());
        }
        create_durable_marker(&self.transaction_directory, RESTORE_COMMITTED_MARKER_NAME)?;
        self.committed = true;
        Ok(())
    }

    pub(crate) fn commit(&mut self) -> Result<(), String> {
        self.mark_committed()?;
        self.complete = true;
        if let Err(error) = finish_transaction_directory(
            &self.transaction_directory,
            RESTORE_COMMITTED_CLEANUP_PREFIX,
        ) {
            tracing::warn!(
                "Restored data is committed but transaction cleanup was deferred: {error}"
            );
        }
        Ok(())
    }
}

impl Drop for RestoreFileTransaction {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        if self.committed
            || durable_marker_exists(&self.transaction_directory, RESTORE_COMMITTED_MARKER_NAME)
                .unwrap_or(false)
        {
            let _ = finish_transaction_directory(
                &self.transaction_directory,
                RESTORE_COMMITTED_CLEANUP_PREFIX,
            );
        } else {
            let _ = rollback_transaction_directory(
                &self.data_directory,
                &self.transaction_directory,
                &self.manifest,
            );
        }
    }
}

pub(crate) fn remove_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    if path.is_dir() {
        std::fs::remove_dir_all(path)
            .map_err(|error| format!("Failed to remove directory {}: {error}", path.display()))
    } else {
        std::fs::remove_file(path)
            .map_err(|error| format!("Failed to remove file {}: {error}", path.display()))
    }
}

#[cfg(test)]
mod tests;
