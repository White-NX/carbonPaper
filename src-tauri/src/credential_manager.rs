//! Credential management backed by the Windows CNG (`NCrypt`) API.
//!
//! Security model:
//! - Encryption uses an exported public key and can run unattended in background work.
//! - Decryption uses the persisted private key, whose high-protection UI policy requires
//!   OS-mediated user verification before sensitive data becomes available.
//!
//! The Microsoft Software Key Storage Provider owns the RSA key pair. CarbonPaper sets
//! `NCRYPT_UI_POLICY` to high protection, exports only the public blob for writes, and
//! keeps decrypted master-key material in the bounded authenticated session cache.

use crate::credential_contract::{
    CNG_KEY_NAME, CNG_PROVIDER_NAME, MASTER_KEY_FILE_MAGIC, PUBLIC_KEY_FILE_NAME,
};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

mod verification;
use verification::VerificationCoordinator;

/// Errors produced by credential and key-management operations.
#[derive(Debug, Error)]
#[allow(dead_code)]
pub enum CredentialError {
    /// Windows Hello or the backing credential provider is unavailable.
    #[error("Windows Hello is not available")]
    WindowsHelloNotAvailable,
    /// The user cancelled OS authentication.
    #[error("User cancelled authentication")]
    UserCancelled,
    /// The requested key does not exist.
    #[error("Credential key not found")]
    KeyNotFound,
    /// Persisted public material does not belong to the existing CNG key.
    #[error("Credential public key does not match the existing Windows key; recovery is required")]
    PublicKeyMismatch,
    /// An authenticated session is required.
    #[error("Authentication required")]
    AuthRequired,
    /// Encryption or decryption failed.
    #[error("Crypto error: {0}")]
    CryptoError(String),
    /// A Windows or operating-system operation failed.
    #[error("System error: {0}")]
    SystemError(String),
    /// The key already exists.
    #[error("Credential key already exists")]
    KeyAlreadyExists,
}

/// Default authenticated-session timeout in seconds.
const DEFAULT_SESSION_TIMEOUT_SECS: u64 = 15 * 60; // 15 分钟
const BACKGROUND_PROCESSING_ENABLED_KEY: &str = "background_processing_enabled";
pub(crate) use crate::credential_contract::MASTER_KEY_FILE_NAME;
const MASTER_KEY_LEN: usize = 32;

/// Keep the exact private-key handle used for verification. Opening another
/// handle is not a proof that it can decrypt silently, even in the same process.
/// A still-usable handle requires fresh consent from the verification child;
/// a missing/expired handle is authenticated in the parent and retained here.
fn verify_with_retained_key<K>(
    retained: &mut Option<K>,
    mut probe_retained: impl FnMut(&K) -> Result<(), CredentialError>,
    verify_parent: impl FnOnce() -> Result<(K, Vec<u8>), CredentialError>,
    verify_child: impl FnOnce() -> Result<Vec<u8>, CredentialError>,
) -> Result<Vec<u8>, CredentialError> {
    if let Some(key) = retained.as_ref() {
        match probe_retained(key) {
            Ok(()) => {
                let mut master_key = verify_child()?;
                // Consent in the child must not be mistaken for usable access
                // in the parent if its provider context expired during the UI.
                if let Err(error) = probe_retained(key) {
                    master_key.zeroize();
                    return Err(error);
                }
                return Ok(master_key);
            }
            Err(CredentialError::AuthRequired) => {}
            Err(error) => return Err(error),
        }
    }
    let (key, mut master_key) = verify_parent()?;
    // Do not report an unlocked session until the retained handle can actually
    // serve the same silent reads that indexing and search will perform.
    if let Err(error) = probe_retained(&key) {
        master_key.zeroize();
        return Err(error);
    }
    *retained = Some(key);
    Ok(master_key)
}

/// Shared credential-manager state.
pub struct CredentialManagerState {
    /// One in-flight explicit verification shared by all application windows.
    pub(crate) verification: Arc<VerificationCoordinator>,
    /// Cached SQLCipher database key, available only to an authenticated UI session.
    cached_db_key: Mutex<Option<Vec<u8>>>,
    /// Cached public key used to encrypt new data without user interaction.
    cached_public_key: Mutex<Option<Vec<u8>>>,
    /// Unit fixtures inject an authority rather than opening a persisted user key.
    #[cfg(test)]
    test_public_key_authority: Mutex<Option<Vec<u8>>>,
    #[cfg(test)]
    test_existing_key_missing: AtomicBool,
    #[cfg(test)]
    test_fixture_read_access: AtomicBool,
    #[cfg(test)]
    test_storage_wrapping_key: zeroize::Zeroizing<[u8; 32]>,
    /// Cached master key used by background data encryption.
    cached_master_key: Mutex<Option<Vec<u8>>>,
    /// Private-key context authenticated by the explicit unlock. All readers
    /// borrow this handle. The mutex excludes verification/reset and ordinary
    /// readers while a bounded historical batch shares it with scoped workers.
    #[cfg(windows)]
    cached_private_key: Mutex<Option<CngKeyHandle>>,
    /// Data directory containing persisted key material.
    data_dir: Mutex<PathBuf>,
    /// Time of the last successful authentication, used for session expiry.
    last_auth_time: Mutex<Option<std::time::Instant>>,
    /// Whether the application UI is currently foregrounded.
    app_in_foreground: Mutex<bool>,
    /// Session timeout in seconds; `-1` disables time-based expiry.
    session_timeout_secs: Mutex<i64>,
    /// Persisted user preference controlling unattended processing.
    background_processing_enabled: Mutex<bool>,
    /// Process-scoped lease granted after a successful Windows Hello unlock.
    /// This is intentionally never persisted across application restarts.
    background_lease_active: Mutex<bool>,
    /// A retained CNG context can still be revoked by Windows. Only a native
    /// silent-decrypt denial sets this flag; application policy is separate.
    silent_read_auth_required: AtomicBool,
}

/// In-memory state changed by backup credential import.
///
/// The credential file itself is owned by the durable restore transaction. This
/// snapshot only restores process-local session and cache state after an
/// in-process rollback.
#[derive(Debug)]
pub(crate) struct CredentialImportSnapshot {
    cached_db_key: Option<Vec<u8>>,
    cached_public_key: Option<Vec<u8>>,
    cached_master_key: Option<Vec<u8>>,
    last_auth_time: Option<std::time::Instant>,
    background_lease_active: bool,
    silent_read_auth_required: bool,
}

impl CredentialManagerState {
    #[cfg(test)]
    pub(crate) fn fixture_public_key(&self, key: &[u8]) {
        *self.test_public_key_authority.lock().unwrap() = Some(key.to_vec());
        *self.cached_public_key.lock().unwrap() = Some(key.to_vec());
        self.test_fixture_read_access
            .store(!key.starts_with(b"RSA1"), Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn storage_fixture_for_tests(&self) -> bool {
        self.test_fixture_read_access.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub(crate) fn fixture_read_access_for_tests(&self, allowed: bool) {
        self.test_fixture_read_access
            .store(allowed, Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn background_enabled_for_tests(&self, enabled: bool) {
        *self.background_processing_enabled.lock().unwrap() = enabled;
        if !enabled {
            self.revoke_background_lease();
        }
    }
    pub fn get_hmac_key(&self) -> Result<Vec<u8>, String> {
        let guard = self.cached_master_key.lock().unwrap();
        if let Some(key) = &*guard {
            Ok(derive_hmac_key_from_master(key))
        } else {
            Err("Master key not unlocked".to_string())
        }
    }

    /// Seed the cached master key so unit tests in other modules can exercise
    /// code paths that derive the blind-index HMAC key.
    #[cfg(test)]
    pub(crate) fn cache_master_key_for_tests(&self, master_key: Vec<u8>) {
        assert_eq!(
            master_key.len(),
            MASTER_KEY_LEN,
            "test master key must match the production length"
        );
        *self
            .cached_master_key
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(master_key);
    }

    pub fn new(data_dir: PathBuf) -> Self {
        // Start with secure defaults.
        let default = DEFAULT_SESSION_TIMEOUT_SECS as i64;
        let mut initial_timeout = default;

        // Restore the persisted timeout, which is stored in seconds.
        if let Some(s) = crate::registry_config::get_string("session_timeout_secs") {
            if let Ok(parsed) = s.parse::<i64>() {
                initial_timeout = parsed;
            } else {
                tracing::error!("Failed to parse session_timeout_secs from registry: {}", s);
            }
        }

        let background_processing_enabled =
            crate::registry_config::get_bool(BACKGROUND_PROCESSING_ENABLED_KEY).unwrap_or(true);

        Self::with_settings(data_dir, initial_timeout, background_processing_enabled)
    }

    fn with_settings(
        data_dir: PathBuf,
        initial_timeout: i64,
        background_processing_enabled: bool,
    ) -> Self {
        Self {
            verification: Arc::new(VerificationCoordinator::default()),
            cached_db_key: Mutex::new(None),
            cached_public_key: Mutex::new(None),
            #[cfg(test)]
            test_public_key_authority: Mutex::new(None),
            #[cfg(test)]
            test_existing_key_missing: AtomicBool::new(false),
            #[cfg(test)]
            test_fixture_read_access: AtomicBool::new(false),
            #[cfg(test)]
            test_storage_wrapping_key: zeroize::Zeroizing::new(rand::random()),
            cached_master_key: Mutex::new(None),
            #[cfg(windows)]
            cached_private_key: Mutex::new(None),
            data_dir: Mutex::new(data_dir),
            last_auth_time: Mutex::new(None),
            app_in_foreground: Mutex::new(true),
            session_timeout_secs: Mutex::new(initial_timeout),
            background_processing_enabled: Mutex::new(background_processing_enabled),
            background_lease_active: Mutex::new(false),
            silent_read_auth_required: AtomicBool::new(false),
        }
    }

    /// Whether the user has enabled unattended background processing.
    pub fn background_processing_enabled(&self) -> bool {
        *self
            .background_processing_enabled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns whether the current process may perform protected background
    /// reads. The lease is granted only by a successful unlock and is never
    /// restored from disk.
    pub fn background_authorized(&self) -> bool {
        !self.silent_read_auth_required()
            && self.background_processing_enabled()
            && *self
                .background_lease_active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            && get_cached_master_key(self).is_some()
    }

    /// Explicit jobs may read during a valid UI session even when unattended
    /// processing is disabled. Every private-key operation rechecks this gate.
    pub(crate) fn protected_read_authorized(&self) -> bool {
        self.protected_read_wait_reason().is_none()
    }

    pub(crate) fn protected_read_wait_reason(&self) -> Option<&'static str> {
        if self.silent_read_auth_required() {
            Some("waiting_for_verification")
        } else if self.is_session_valid() || self.background_authorized() {
            None
        } else {
            Some("waiting_for_unlock")
        }
    }

    /// Grant the process-scoped background lease after Windows Hello succeeds.
    pub fn grant_background_lease(&self) {
        if self.background_processing_enabled() {
            let mut lease = self
                .background_lease_active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *lease = true;
        }
    }

    /// Revoke only the process-scoped background lease.
    pub fn revoke_background_lease(&self) {
        let mut lease = self
            .background_lease_active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *lease = false;
    }

    /// Persist the unattended-processing preference. Turning it off also
    /// invalidates the in-memory lease immediately.
    pub fn set_background_processing_enabled(&self, enabled: bool) -> Result<(), String> {
        crate::registry_config::set_bool(BACKGROUND_PROCESSING_ENABLED_KEY, enabled)?;
        {
            let mut value = self
                .background_processing_enabled
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *value = enabled;
        }
        if !enabled {
            self.revoke_background_lease();
        } else if self.is_session_valid() && get_cached_master_key(self).is_some() {
            self.grant_background_lease();
        }
        Ok(())
    }

    /// Sets the session timeout in seconds; `-1` disables time-based expiry.
    #[allow(dead_code)]
    pub fn set_session_timeout(&self, timeout_secs: i64) {
        let mut timeout = self
            .session_timeout_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *timeout = timeout_secs;
    }

    /// Returns the current session timeout setting.
    #[allow(dead_code)]
    pub fn get_session_timeout(&self) -> i64 {
        *self
            .session_timeout_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns whether the authenticated UI session is still valid.
    pub fn is_session_valid(&self) -> bool {
        self.valid_session_marker().is_some()
    }

    /// Check expiry and identify the unlock under the same authentication lock.
    pub(crate) fn valid_session_marker(&self) -> Option<std::time::Instant> {
        let last_auth = self
            .last_auth_time
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let auth_time = (*last_auth)?;
        let in_foreground = *self
            .app_in_foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let timeout_secs = *self
            .session_timeout_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        (timeout_secs == -1
            || (in_foreground && auth_time.elapsed().as_secs() < timeout_secs as u64))
            .then_some(auth_time)
    }

    /// Returns whether the user authenticated within the specified window.
    ///
    /// Reserve this for exceptional operations that explicitly require a fresh
    /// proof of user presence. Normal protected application actions should use
    /// `is_session_valid` so an unlocked session remains sufficient.
    pub fn is_recently_authenticated(&self, max_age_secs: u64) -> bool {
        let in_foreground = *self
            .app_in_foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !in_foreground {
            return false;
        }

        self.last_auth_time
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|auth_time| auth_time.elapsed().as_secs() < max_age_secs)
            .unwrap_or(false)
    }

    /// Records a successful authentication time.
    pub fn update_auth_time(&self) {
        let mut last_auth = self
            .last_auth_time
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *last_auth = Some(std::time::Instant::now());
        self.silent_read_auth_required
            .store(false, Ordering::SeqCst);
    }

    /// Identity for request-local and resident recap reads. A later unlock
    /// cannot authorize work admitted under an earlier session.
    pub(crate) fn session_marker(&self) -> Option<std::time::Instant> {
        *self
            .last_auth_time
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn silent_read_auth_required(&self) -> bool {
        self.silent_read_auth_required.load(Ordering::SeqCst)
    }

    /// Ignore failures from work admitted before a newer successful unlock.
    fn require_silent_read_authentication(&self, attempted_at: std::time::Instant) {
        let last_auth = self
            .last_auth_time
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last_auth.is_none_or(|authenticated_at| authenticated_at <= attempted_at) {
            self.silent_read_auth_required.store(true, Ordering::SeqCst);
        }
    }

    /// Invalidates UI access while retaining the master key for background encryption.
    pub fn invalidate_session(&self) {
        let mut last_auth = self
            .last_auth_time
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *last_auth = None;

        // Clear only the database key used for authenticated UI reads.
        // Retain the master key so background services can continue encrypting new data.
        {
            let mut cached_db = self.cached_db_key.lock().unwrap_or_else(|e| e.into_inner());
            *cached_db = None;
        }
        // Do not clear the master key; background encryption depends on it.
        // {
        //     let mut cached_master = self.cached_master_key.lock().unwrap_or_else(|e| e.into_inner());
        //     *cached_master = None;
        // }
    }

    /// Clears every cached key during shutdown or credential reset.
    pub fn clear_all_cached_keys(&self) {
        // Serialize a full reset with verification's key/session publication.
        #[cfg(windows)]
        let mut retained = self
            .cached_private_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        {
            *retained = None;
        }
        self.invalidate_session();
        self.revoke_background_lease();
        {
            let mut cached_db = self.cached_db_key.lock().unwrap_or_else(|e| e.into_inner());
            *cached_db = None;
        }
        {
            let mut cached_master = self
                .cached_master_key
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *cached_master = None;
        }
        {
            let mut cached_pub = self
                .cached_public_key
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *cached_pub = None;
        }
    }

    /// Updates the foreground/background state used by session policy.
    pub fn set_foreground_state(&self, in_foreground: bool) {
        let mut state = self
            .app_in_foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *state = in_foreground;
        // Do not hold app_in_foreground while invalidating the session.
        // is_session_valid acquires last_auth_time before app_in_foreground,
        // so retaining this guard here would create an AB-BA lock inversion.
        drop(state);

        // Moving to the background immediately expires ordinary UI sessions.
        let timeout = *self
            .session_timeout_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !in_foreground && timeout != -1 {
            self.invalidate_session();
        }
    }

    pub fn set_data_dir(&self, data_dir: PathBuf) {
        let mut guard = self.data_dir.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != data_dir {
            *self
                .cached_public_key
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        *guard = data_dir;
    }

    fn file_path(&self, file_name: &str) -> PathBuf {
        self.data_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .join(file_name)
    }

    fn master_key_file_path(&self) -> PathBuf {
        self.file_path(MASTER_KEY_FILE_NAME)
    }

    pub(crate) fn snapshot_import_state(&self) -> CredentialImportSnapshot {
        CredentialImportSnapshot {
            cached_db_key: self
                .cached_db_key
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
            cached_public_key: self
                .cached_public_key
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
            cached_master_key: self
                .cached_master_key
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
            last_auth_time: *self
                .last_auth_time
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            background_lease_active: *self
                .background_lease_active
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            silent_read_auth_required: self.silent_read_auth_required(),
        }
    }

    pub(crate) fn restore_import_state(&self, snapshot: CredentialImportSnapshot) {
        *self
            .cached_db_key
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.cached_db_key;
        *self
            .cached_public_key
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.cached_public_key;
        *self
            .cached_master_key
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.cached_master_key;
        *self
            .last_auth_time
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.last_auth_time;
        *self
            .background_lease_active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.background_lease_active;
        self.silent_read_auth_required
            .store(snapshot.silent_read_auth_required, Ordering::SeqCst);
    }

    pub(crate) fn prepare_import_master_key_file(
        &self,
        master_key: &[u8],
    ) -> Result<Vec<u8>, CredentialError> {
        if master_key.len() != MASTER_KEY_LEN {
            return Err(CredentialError::CryptoError(format!(
                "Invalid master key length: {} (expected {})",
                master_key.len(),
                MASTER_KEY_LEN
            )));
        }

        let ciphertext = wrap_storage_domain_key(self, master_key)?;
        Ok(encode_master_key_file(&ciphertext))
    }

    pub(crate) fn activate_imported_master_key(
        &self,
        master_key: &[u8],
    ) -> Result<(), CredentialError> {
        if master_key.len() != MASTER_KEY_LEN {
            return Err(CredentialError::CryptoError(format!(
                "Invalid master key length: {} (expected {})",
                master_key.len(),
                MASTER_KEY_LEN
            )));
        }
        // Replacing credentials invalidates both the UI proof and any
        // process-scoped unattended lease. The imported key remains cached so
        // storage can reopen, but protected reads require a fresh unlock.
        self.invalidate_session();
        self.revoke_background_lease();

        // Update caches
        let mut cached_master = self
            .cached_master_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *cached_master = Some(master_key.to_vec());

        let mut cached_db = self.cached_db_key.lock().unwrap_or_else(|e| e.into_inner());
        *cached_db = None; // Force re-derivation

        Ok(())
    }
}

/// Encrypts data with the master key using AES-GCM.
///
/// The result is `nonce (12 bytes) || ciphertext || tag (16 bytes)`.
pub fn encrypt_with_master_key(
    master_key: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    carbonpaper_app_bound::crypto::encrypt_storage_bytes(master_key, plaintext)
        .map_err(CredentialError::CryptoError)
}

/// Decrypts and authenticates data encrypted with the master key.
pub fn decrypt_with_master_key(
    master_key: &[u8],
    encrypted: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    carbonpaper_app_bound::crypto::decrypt_storage_bytes(master_key, encrypted)
        .map_err(CredentialError::CryptoError)
}

/// Encrypts data and encodes it as Base64 for text-only storage fields.
#[allow(dead_code)]
pub fn encrypt_to_base64_with_master_key(
    master_key: &[u8],
    plaintext: &str,
) -> Result<String, CredentialError> {
    let encrypted = encrypt_with_master_key(master_key, plaintext.as_bytes())?;
    Ok(base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        &encrypted,
    ))
}

/// Decodes Base64 and decrypts data with the master key.
#[allow(dead_code)]
pub fn decrypt_from_base64_with_master_key(
    master_key: &[u8],
    encrypted_base64: &str,
) -> Result<String, CredentialError> {
    let encrypted =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encrypted_base64)
            .map_err(|e| CredentialError::CryptoError(format!("Invalid base64: {}", e)))?;

    let decrypted = decrypt_with_master_key(master_key, &encrypted)?;

    String::from_utf8(decrypted)
        .map_err(|e| CredentialError::CryptoError(format!("Invalid UTF-8: {}", e)))
}

/// Derives the SQLCipher database key from the master key.
#[allow(dead_code)]
pub fn derive_db_key_from_master(master_key: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(master_key);
    hasher.update(b"CarbonPaper-SQLCipher-Key-v1");
    hasher.finalize().to_vec()
}

/// Derives the high-entropy HMAC key used by the blind search index.
pub fn derive_hmac_key_from_master(master_key: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(b"CarbonPaper-HMAC-v2-");
    hasher.update(master_key);
    hasher.finalize().to_vec()
}

/// Derives the intentionally weak bootstrap database key from public material.
pub fn derive_db_key_from_public_key(public_key: &[u8]) -> Vec<u8> {
    crate::credential_contract::weak_database_key(public_key).to_vec()
}

/// Formats a database key as a SQLCipher hexadecimal key literal.
#[allow(dead_code)]
pub fn db_key_to_hex(key: &[u8]) -> String {
    format!("x'{}'", hex::encode(key))
}

#[cfg(windows)]
mod windows_impl {
    use super::*;

    /// Export only public material silently. Validation must never create a key.
    pub fn export_cng_public_key() -> Result<Vec<u8>, CredentialError> {
        export_cng_public_key_with_access(CngKeyAccess::Existing)
    }

    fn export_cng_public_key_with_access(access: CngKeyAccess) -> Result<Vec<u8>, CredentialError> {
        export_public_key_with_open(access, |access, flags| {
            open_cng_key_with_flags(access, flags).map(|key| CngKeyHandle { key })
        })
    }

    pub(super) fn export_public_key_with_open(
        access: CngKeyAccess,
        open: impl FnOnce(
            CngKeyAccess,
            windows::Win32::Security::Cryptography::NCRYPT_FLAGS,
        ) -> Result<CngKeyHandle, CredentialError>,
    ) -> Result<Vec<u8>, CredentialError> {
        use windows::core::HSTRING;
        use windows::Win32::Security::Cryptography::{
            NCryptExportKey, NCRYPT_FLAGS, NCRYPT_KEY_HANDLE, NCRYPT_SILENT_FLAG,
        };

        // The Software KSP rejects a silent open of a high-protection key even
        // for public-only access. Opening its handle does not authenticate it;
        // keep the no-UI requirement on both public-export calls below instead.
        let key = open(access, NCRYPT_FLAGS(0))?;

        let blob_type = HSTRING::from("RSAPUBLICBLOB");
        let blob_pcwstr = windows::core::PCWSTR::from_raw(blob_type.as_ptr());

        // Query the output size before allocating the public-key blob.
        let mut out_len: u32 = 0;
        // SAFETY: `key` is a live CNG key handle; the blob type string and output-length
        // pointer remain valid for the synchronous size query, which has no output buffer.
        unsafe {
            NCryptExportKey(
                key.key,
                NCRYPT_KEY_HANDLE::default(),
                blob_pcwstr,
                None,
                None,
                &mut out_len,
                NCRYPT_SILENT_FLAG,
            )
        }
        .map_err(|e| CredentialError::SystemError(format!("NCryptExportKey size failed: {e}")))?;

        let mut output = vec![0u8; out_len as usize];
        // SAFETY: the output slice owns at least the size reported by CNG and remains
        // live and uniquely mutable for the synchronous export call.
        unsafe {
            NCryptExportKey(
                key.key,
                NCRYPT_KEY_HANDLE::default(),
                blob_pcwstr,
                None,
                Some(output.as_mut_slice()),
                &mut out_len,
                NCRYPT_SILENT_FLAG,
            )
        }
        .map_err(|e| CredentialError::SystemError(format!("NCryptExportKey failed: {e}")))?;
        output.truncate(out_len as usize);
        Ok(output)
    }

    pub(super) fn create_public_key_for_new_dataset() -> Result<Vec<u8>, CredentialError> {
        export_cng_public_key_with_access(CngKeyAccess::CreateIfMissing)
    }

    /// Encrypt with an exported RSAPUBLICBLOB only.
    ///
    /// This keeps background writes off the protected persisted key handle. The
    /// persisted key has a high-protection UI policy, so even public operations
    /// through that handle can surface Windows security UI on some systems.
    pub fn encrypt_with_exported_public_key(
        public_key: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CredentialError> {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::Security::Cryptography::{
            NCryptEncrypt, NCryptFreeObject, NCryptImportKey, NCryptOpenStorageProvider,
            NCRYPT_FLAGS, NCRYPT_HANDLE, NCRYPT_KEY_HANDLE, NCRYPT_PAD_PKCS1_FLAG,
            NCRYPT_PROV_HANDLE,
        };

        let mut provider = NCRYPT_PROV_HANDLE::default();
        let provider_name = HSTRING::from(CNG_PROVIDER_NAME);
        // SAFETY: `provider_name` is a live NUL-terminated HSTRING and `provider` points
        // to writable handle storage that CNG initializes synchronously.
        unsafe {
            NCryptOpenStorageProvider(&mut provider, PCWSTR::from_raw(provider_name.as_ptr()), 0)
        }
        .map_err(|e| CredentialError::SystemError(format!("Failed to open CNG provider: {}", e)))?;

        let blob_type = HSTRING::from("RSAPUBLICBLOB");
        let mut key = NCRYPT_KEY_HANDLE::default();
        // SAFETY: provider is live, the blob type and public-key slice remain valid, and
        // `key` points to writable storage for the imported handle.
        unsafe {
            NCryptImportKey(
                provider,
                NCRYPT_KEY_HANDLE::default(),
                PCWSTR::from_raw(blob_type.as_ptr()),
                None,
                &mut key,
                public_key,
                NCRYPT_FLAGS(0),
            )
        }
        .map_err(|e| {
            // SAFETY: provider is owned here and import did not transfer that ownership.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
            CredentialError::SystemError(format!("NCryptImportKey public key failed: {}", e))
        })?;

        let mut out_len: u32 = 0;
        // SAFETY: key and plaintext are live for the call; a null output buffer requests
        // only the required ciphertext length.
        unsafe {
            NCryptEncrypt(
                key,
                Some(plaintext),
                None,
                None,
                &mut out_len,
                NCRYPT_PAD_PKCS1_FLAG,
            )
        }
        .map_err(|e| {
            // SAFETY: both handles remain owned here and are freed once on this path.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(key.0)) };
            // SAFETY: provider remains live and owned after the key is released.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
            CredentialError::SystemError(format!("NCryptEncrypt public size failed: {}", e))
        })?;

        let mut output = vec![0u8; out_len as usize];
        // SAFETY: output is uniquely mutable and at least the size CNG reported; all
        // input slices and handles remain live until the synchronous call returns.
        unsafe {
            NCryptEncrypt(
                key,
                Some(plaintext),
                None,
                Some(output.as_mut_slice()),
                &mut out_len,
                NCRYPT_PAD_PKCS1_FLAG,
            )
        }
        .map_err(|e| {
            // SAFETY: both handles remain owned here and are freed once on this path.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(key.0)) };
            // SAFETY: provider remains live and owned after the key is released.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
            CredentialError::SystemError(format!("NCryptEncrypt public failed: {}", e))
        })?;

        // SAFETY: these are the final uses of the owned imported key and provider handles.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(key.0)) };
        // SAFETY: the provider is no longer needed after the imported key is released.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
        output.truncate(out_len as usize);
        Ok(output)
    }

    /// Forces user verification and unlocks the master key.
    ///
    /// Cold start retains the private-key handle authenticated in the main process.
    /// Re-unlocking with a usable handle uses a short-lived child to require fresh
    /// user verification while keeping the parent's read context alive.
    pub fn force_verify_and_unlock_master_key(
        state: &CredentialManagerState,
        owner_hwnd: Option<isize>,
    ) -> Result<(), CredentialError> {
        let key_file = state.master_key_file_path();
        if !key_file.exists() {
            return Err(CredentialError::KeyNotFound);
        }

        let file_data = std::fs::read(&key_file).map_err(|e| {
            CredentialError::SystemError(format!("Failed to read master key file: {}", e))
        })?;
        let ciphertext = decode_master_key_file(&file_data)?;
        let mut retained = state
            .cached_private_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let master_key = verify_with_retained_key(
            &mut retained,
            |key| {
                let mut probe = key.unwrap_row_key(&ciphertext)?;
                let length = probe.len();
                probe.zeroize();
                if length != MASTER_KEY_LEN {
                    return Err(CredentialError::CryptoError(format!(
                        "Unexpected master key length: {length}"
                    )));
                }
                Ok(())
            },
            || {
                let key = CngKeyHandle::open(CngKeyAccess::Existing)?;
                let master_key = key.decrypt_for_window(&ciphertext, owner_hwnd)?;
                Ok((key, master_key))
            },
            || verify_via_subprocess(&key_file, owner_hwnd),
        )?;
        {
            let mut cached = state
                .cached_master_key
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *cached = Some(master_key);
        }

        // Publish authorization while reset is still excluded by the handle
        // mutex, so reset cannot be followed by a late successful unlock flag.
        state.update_auth_time();
        state.grant_background_lease();
        drop(retained);

        Ok(())
    }

    /// Runs CNG decryption in a child process to bypass the main process PIN cache.
    fn verify_via_subprocess(
        key_file: &std::path::Path,
        owner_hwnd: Option<isize>,
    ) -> Result<Vec<u8>, CredentialError> {
        let exe_path = std::env::current_exe().map_err(|e| {
            CredentialError::SystemError(format!("Failed to get current exe: {}", e))
        })?;

        let mut command = std::process::Command::new(&exe_path);
        command.arg("--cng-unlock").arg(key_file);
        if let Some(hwnd) = owner_hwnd {
            command.arg(hwnd.to_string());
        }
        let output = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                CredentialError::SystemError(format!("Failed to spawn CNG unlock process: {}", e))
            })?
            .wait_with_output()
            .map_err(|e| {
                CredentialError::SystemError(format!(
                    "Failed to wait for CNG unlock process: {}",
                    e
                ))
            })?;

        match output.status.code() {
            Some(0) => {
                let hex_str = String::from_utf8_lossy(&output.stdout);
                let master_key = hex::decode(hex_str.trim()).map_err(|e| {
                    CredentialError::CryptoError(format!("Invalid hex from subprocess: {}", e))
                })?;

                if master_key.len() != MASTER_KEY_LEN {
                    return Err(CredentialError::CryptoError(format!(
                        "Unexpected master key length: {} (expected {})",
                        master_key.len(),
                        MASTER_KEY_LEN
                    )));
                }

                Ok(master_key)
            }
            Some(2) => Err(CredentialError::UserCancelled),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(CredentialError::SystemError(format!(
                    "CNG unlock subprocess failed: {}",
                    stderr.trim()
                )))
            }
        }
    }

    /// Unlocks and caches the master key through Windows Hello/CNG verification.
    #[allow(dead_code)]
    pub async fn unlock_master_key(
        state: &CredentialManagerState,
    ) -> Result<Vec<u8>, CredentialError> {
        if let Some(key) = get_cached_master_key(state) {
            return Ok(key);
        }

        let key_file = state.master_key_file_path();
        if !key_file.exists() {
            return Err(CredentialError::KeyNotFound);
        }

        let file_data = std::fs::read(&key_file).map_err(|e| {
            CredentialError::SystemError(format!("Failed to read master key file: {}", e))
        })?;

        let ciphertext = decode_master_key_file(&file_data)?;
        let mut retained = state
            .cached_private_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = CngKeyHandle::open(CngKeyAccess::Existing)?;
        let master_key = key.decrypt_for_window(&ciphertext, None)?;
        let mut probe = key.unwrap_row_key(&ciphertext)?;
        probe.zeroize();
        *retained = Some(key);
        drop(retained);

        {
            let mut cached = state
                .cached_master_key
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *cached = Some(master_key.clone());
        }

        Ok(master_key)
    }
}

#[cfg(windows)]
pub use windows_impl::*;

#[cfg(not(windows))]
pub fn encrypt_with_exported_public_key(
    _public_key: &[u8],
    _plaintext: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    Err(CredentialError::SystemError(
        "CNG is only available on Windows".to_string(),
    ))
}

/// Creates the master key on first use without invoking Windows Hello.
///
/// Existing cached or persisted keys are left untouched. This bootstrap path prevents
/// `credential_initialize` from prompting twice during a cold start.
#[cfg(windows)]
pub fn ensure_master_key_created(state: &CredentialManagerState) -> Result<(), CredentialError> {
    // An existing cached master key needs no bootstrap work.
    if get_cached_master_key(state).is_some() {
        return Ok(());
    }

    let key_file = state.master_key_file_path();
    if key_file.exists() {
        // A persisted key will be unlocked later by `credential_verify_user`.
        return Ok(());
    }
    if state.file_path("screenshots.db").exists() {
        return Err(CredentialError::KeyNotFound);
    }

    // First use: generate a master key and wrap it with the public key without UI.
    let mut master_key = Zeroizing::new(vec![0u8; MASTER_KEY_LEN]);
    rand::thread_rng().fill_bytes(&mut master_key);

    let ciphertext = wrap_storage_domain_key(state, &master_key)?;
    let file_data = encode_master_key_file(&ciphertext);
    if !persist_new_credential_file(&key_file, &file_data)? {
        // Another initializer committed the durable authority first. Do not
        // cache this process's different master key as the dataset authority.
        return Ok(());
    }

    {
        let mut cached = state
            .cached_master_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *cached = Some(master_key.to_vec());
    }

    Ok(())
}

#[cfg(windows)]
#[allow(dead_code)]
pub async fn ensure_master_key_ready(
    state: &CredentialManagerState,
) -> Result<Vec<u8>, CredentialError> {
    if let Some(key) = get_cached_master_key(state) {
        return Ok(key);
    }

    ensure_master_key_created(state)?;
    if let Some(key) = get_cached_master_key(state) {
        return Ok(key);
    }
    unlock_master_key(state).await
}

/// Returns whether protected UI access requires authentication.
#[allow(dead_code)]
fn ensure_session_valid(state: &CredentialManagerState) -> Result<(), CredentialError> {
    if !state.is_session_valid() {
        return Err(CredentialError::AuthRequired);
    }
    Ok(())
}

/// Returns a copy of the cached master key, if unlocked.
pub fn get_cached_master_key(state: &CredentialManagerState) -> Option<Vec<u8>> {
    state
        .cached_master_key
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Returns a copy of the cached database key, if authenticated.
#[allow(dead_code)]
pub fn get_cached_db_key(state: &CredentialManagerState) -> Option<Vec<u8>> {
    state
        .cached_db_key
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Returns a copy of the cached public key, if loaded.
pub fn get_cached_public_key(state: &CredentialManagerState) -> Option<Vec<u8>> {
    state
        .cached_public_key
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Returns or derives the database key synchronously during storage initialization.
#[allow(dead_code)]
pub fn get_or_create_db_key_sync(
    state: &CredentialManagerState,
) -> Result<Vec<u8>, CredentialError> {
    // Prefer the authenticated database-key cache.
    if let Some(key) = get_cached_db_key(state) {
        return Ok(key);
    }

    // Deriving a read key requires a valid UI session.
    ensure_session_valid(state)?;

    // The master key must already be unlocked and cached.
    let master_key = get_or_create_master_key_sync(state)?;
    let db_key = derive_db_key_from_master(&master_key);

    // Cache the derived database key for the authenticated session.
    {
        let mut cached_db = state
            .cached_db_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *cached_db = Some(db_key.clone());
    }

    Ok(db_key)
}

/// Returns the cached master key or reports that authentication is required.
#[allow(dead_code)]
pub fn get_or_create_master_key_sync(
    state: &CredentialManagerState,
) -> Result<Vec<u8>, CredentialError> {
    if let Some(key) = get_cached_master_key(state) {
        return Ok(key);
    }

    // Refuse private-key access until the user explicitly unlocks the session.
    Err(CredentialError::AuthRequired)
}

#[cfg(windows)]
#[derive(Clone, Copy)]
enum CngKeyAccess {
    CreateIfMissing,
    Existing,
}

#[cfg(windows)]
impl CngKeyAccess {
    /// Only first-use setup may create a key, and only after confirmed absence.
    /// Authentication, cancellation and provider failures must never replace it.
    fn allow_creation_after(self, error: windows::core::Error) -> Result<(), CredentialError> {
        use windows::Win32::Foundation::{
            ERROR_CANCELLED, NTE_BAD_KEYSET, NTE_NOT_FOUND, NTE_SILENT_CONTEXT, NTE_USER_CANCELLED,
        };
        let code = error.code();
        if code == NTE_BAD_KEYSET || code == NTE_NOT_FOUND {
            return match self {
                Self::CreateIfMissing => Ok(()),
                _ => Err(CredentialError::KeyNotFound),
            };
        }
        if code == NTE_SILENT_CONTEXT {
            return Err(CredentialError::AuthRequired);
        }
        if code == NTE_USER_CANCELLED
            || code == windows::core::HRESULT::from_win32(ERROR_CANCELLED.0)
        {
            return Err(CredentialError::UserCancelled);
        }
        Err(CredentialError::SystemError(format!(
            "Failed to open CNG key: {error}"
        )))
    }
}

#[cfg(windows)]
fn open_cng_key(
    access: CngKeyAccess,
) -> Result<windows::Win32::Security::Cryptography::NCRYPT_KEY_HANDLE, CredentialError> {
    open_cng_key_with_flags(
        access,
        windows::Win32::Security::Cryptography::NCRYPT_FLAGS(0),
    )
}

#[cfg(windows)]
fn open_cng_key_with_flags(
    access: CngKeyAccess,
    open_flags: windows::Win32::Security::Cryptography::NCRYPT_FLAGS,
) -> Result<windows::Win32::Security::Cryptography::NCRYPT_KEY_HANDLE, CredentialError> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Security::Cryptography::{
        NCryptCreatePersistedKey, NCryptFinalizeKey, NCryptFreeObject, NCryptOpenKey,
        NCryptOpenStorageProvider, NCryptSetProperty, CERT_KEY_SPEC, NCRYPT_FLAGS, NCRYPT_HANDLE,
        NCRYPT_KEY_HANDLE, NCRYPT_PROV_HANDLE, NCRYPT_RSA_ALGORITHM,
        NCRYPT_UI_FORCE_HIGH_PROTECTION_FLAG, NCRYPT_UI_POLICY,
    };

    // CNG property names.
    const LENGTH_PROP: &str = "Length";
    const UI_POLICY_PROP: &str = "UI Policy";

    // Open the Microsoft Software Key Storage Provider.
    let mut provider = NCRYPT_PROV_HANDLE::default();
    let provider_name = HSTRING::from(CNG_PROVIDER_NAME);
    let provider_pcwstr = PCWSTR::from_raw(provider_name.as_ptr());
    // SAFETY: the provider name is a live NUL-terminated HSTRING and `provider` points
    // to writable storage initialized synchronously by CNG.
    unsafe { NCryptOpenStorageProvider(&mut provider, provider_pcwstr, 0) }
        .map_err(|e| CredentialError::SystemError(format!("Failed to open CNG provider: {}", e)))?;

    // Reuse the persisted key when it already exists.
    let mut key = NCRYPT_KEY_HANDLE::default();
    let key_name = HSTRING::from(CNG_KEY_NAME);
    let key_pcwstr = PCWSTR::from_raw(key_name.as_ptr());
    // SAFETY: provider and key-name storage remain live; `key` is valid writable output
    // storage and CNG does not retain any Rust pointer.
    let open_result =
        unsafe { NCryptOpenKey(provider, &mut key, key_pcwstr, CERT_KEY_SPEC(0), open_flags) };

    match open_result {
        Ok(()) => {
            // SAFETY: the provider handle is owned here; the opened key remains independently
            // valid after the provider reference is released.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
            return Ok(key);
        }
        Err(error) => {
            if let Err(error) = access.allow_creation_after(error) {
                // SAFETY: opening failed and this function still owns the provider.
                let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
                return Err(error);
            }
        }
    }

    // Create only on first use. Never overwrite a key, including one created
    // concurrently after the lookup above.
    let mut new_key = NCRYPT_KEY_HANDLE::default();
    // SAFETY: provider and algorithm/key-name strings are live, and `new_key` is writable
    // handle storage. Ownership of the returned key remains with this function.
    unsafe {
        NCryptCreatePersistedKey(
            provider,
            &mut new_key,
            NCRYPT_RSA_ALGORITHM,
            key_pcwstr,
            CERT_KEY_SPEC(0),
            NCRYPT_FLAGS(0),
        )
    }
    .map_err(|e| {
        // SAFETY: provider is still owned here because key creation failed.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
        CredentialError::SystemError(format!("Failed to create CNG key: {}", e))
    })?;

    // Configure a 2048-bit RSA key before finalization.
    let key_length: u32 = 2048;
    let length_name = HSTRING::from(LENGTH_PROP);
    let length_pcwstr = PCWSTR::from_raw(length_name.as_ptr());
    // SAFETY: `new_key` is an unfinalized live key, the property name is live, and the
    // four-byte property value slice has the documented representation.
    unsafe {
        NCryptSetProperty(
            new_key,
            length_pcwstr,
            &key_length.to_le_bytes(),
            NCRYPT_FLAGS(0),
        )
    }
    .map_err(|e| {
        // SAFETY: both handles remain owned here and are released once on this path.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(new_key.0)) };
        // SAFETY: provider remains owned after releasing the failed key.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
        CredentialError::SystemError(format!("Failed to set key length: {}", e))
    })?;

    // Force high-protection UI so private-key operations require OS-mediated consent.
    let ui_policy = NCRYPT_UI_POLICY {
        dwVersion: 1,
        dwFlags: NCRYPT_UI_FORCE_HIGH_PROTECTION_FLAG,
        pszCreationTitle: PCWSTR::null(),
        pszFriendlyName: PCWSTR::null(),
        pszDescription: PCWSTR::null(),
    };

    let policy_name = HSTRING::from(UI_POLICY_PROP);
    let policy_pcwstr = PCWSTR::from_raw(policy_name.as_ptr());
    // SAFETY: `ui_policy` is a fully initialized plain C-layout structure; the byte slice
    // covers exactly that live value and is used only during the following synchronous call.
    let policy_bytes = unsafe {
        std::slice::from_raw_parts(
            &ui_policy as *const NCRYPT_UI_POLICY as *const u8,
            std::mem::size_of::<NCRYPT_UI_POLICY>(),
        )
    };

    // SAFETY: the key, property name, and policy byte slice are valid and live for the
    // synchronous property update.
    unsafe { NCryptSetProperty(new_key, policy_pcwstr, policy_bytes, NCRYPT_FLAGS(0)) }.map_err(
        |e| {
            // SAFETY: both handles remain owned here and are released once on this path.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(new_key.0)) };
            // SAFETY: provider remains owned after releasing the failed key.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
            CredentialError::SystemError(format!("Failed to set UI policy: {}", e))
        },
    )?;

    // Finalize only after the length and UI policy are installed.
    // SAFETY: `new_key` is a live unfinalized key configured by the calls above.
    unsafe { NCryptFinalizeKey(new_key, NCRYPT_FLAGS(0)) }.map_err(|e| {
        // SAFETY: both handles remain owned here and are released once on this path.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(new_key.0)) };
        // SAFETY: provider remains owned after releasing the failed key.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
        CredentialError::SystemError(format!("Failed to finalize CNG key: {}", e))
    })?;

    // SAFETY: provider ownership ends here; the finalized persisted key handle remains valid.
    let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) };
    Ok(new_key)
}

#[cfg(windows)]
pub fn decrypt_master_key_with_cng_for_window(
    ciphertext: &[u8],
    owner_hwnd: Option<isize>,
) -> Result<Vec<u8>, CredentialError> {
    // Standalone verification child only. The main process keeps its own
    // authenticated handle in CredentialManagerState instead of using this helper.
    CngKeyHandle::open(CngKeyAccess::Existing)?.decrypt_for_window(ciphertext, owner_hwnd)
}

#[cfg(windows)]
struct CngKeyHandle {
    key: windows::Win32::Security::Cryptography::NCRYPT_KEY_HANDLE,
}

#[cfg(windows)]
impl CngKeyHandle {
    fn open(access: CngKeyAccess) -> Result<Self, CredentialError> {
        Ok(Self {
            key: open_cng_key(access)?,
        })
    }

    fn decrypt_for_window(
        &self,
        ciphertext: &[u8],
        owner_hwnd: Option<isize>,
    ) -> Result<Vec<u8>, CredentialError> {
        use windows::Win32::Security::Cryptography::NCRYPT_PAD_PKCS1_FLAG;

        if let Some(hwnd) = owner_hwnd {
            use windows::Win32::Security::Cryptography::{
                NCryptSetProperty, NCRYPT_FLAGS, NCRYPT_WINDOW_HANDLE_PROPERTY,
            };
            let hwnd_bytes = (hwnd as usize).to_ne_bytes();
            // SAFETY: the owned key is live; the value has the native HWND width
            // and remains valid throughout the synchronous property update.
            unsafe {
                NCryptSetProperty(
                    self.key,
                    NCRYPT_WINDOW_HANDLE_PROPERTY,
                    &hwnd_bytes,
                    NCRYPT_FLAGS(0),
                )
            }
            .map_err(|e| {
                CredentialError::SystemError(format!("Failed to set CNG owner window: {e}"))
            })?;
        }
        ncrypt_decrypt_with_key(self.key, ciphertext, NCRYPT_PAD_PKCS1_FLAG)
    }

    fn unwrap_row_key(&self, ciphertext: &[u8]) -> Result<Vec<u8>, CredentialError> {
        use windows::Win32::Foundation::NTE_BUFFER_TOO_SMALL;
        use windows::Win32::Security::Cryptography::{
            NCryptDecrypt, NCRYPT_PAD_PKCS1_FLAG, NCRYPT_SILENT_FLAG,
        };

        let flags = NCRYPT_PAD_PKCS1_FLAG | NCRYPT_SILENT_FLAG;
        let mut output = Zeroizing::new([0u8; MASTER_KEY_LEN]);
        let mut length = 0;
        // SAFETY: the retained key and input are live. Content keys have a fixed
        // 32-byte plaintext contract, so this zeroizing output needs no CNG size
        // query (which performs another expensive private-key operation).
        let result = unsafe {
            NCryptDecrypt(
                self.key,
                Some(ciphertext),
                None,
                Some(output.as_mut_slice()),
                &mut length,
                flags,
            )
        };
        match result {
            Ok(()) if length as usize == MASTER_KEY_LEN => Ok(output.to_vec()),
            Ok(()) => Err(CredentialError::CryptoError(
                "Invalid content key length".into(),
            )),
            // Preserve compatibility with providers requiring a larger output
            // allocation. The recovered plaintext must still be exactly 32 bytes.
            Err(error) if error.code() == NTE_BUFFER_TOO_SMALL => {
                let key = Zeroizing::new(ncrypt_decrypt_with_key(self.key, ciphertext, flags)?);
                if key.len() != MASTER_KEY_LEN {
                    return Err(CredentialError::CryptoError(
                        "Invalid content key length".into(),
                    ));
                }
                Ok(key.to_vec())
            }
            Err(error) => Err(map_cng_decrypt_error("NCryptDecrypt failed", error)),
        }
    }
}

#[cfg(windows)]
impl Drop for CngKeyHandle {
    fn drop(&mut self) {
        use windows::Win32::Security::Cryptography::{NCryptFreeObject, NCRYPT_HANDLE};
        // SAFETY: this object exclusively owns the handle; no reader can keep
        // a raw handle after the credential state's mutex guard is released.
        // Historical batch workers all join before that guard is dropped.
        let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(self.key.0)) };
    }
}

/// Decrypts RSA material against a borrowed key handle. The caller retains
/// ownership, so all readers reuse the authenticated handle.
#[cfg(windows)]
fn ncrypt_decrypt_with_key(
    key: windows::Win32::Security::Cryptography::NCRYPT_KEY_HANDLE,
    ciphertext: &[u8],
    flags: windows::Win32::Security::Cryptography::NCRYPT_FLAGS,
) -> Result<Vec<u8>, CredentialError> {
    use windows::Win32::Security::Cryptography::NCryptDecrypt;

    // RSA PKCS#1 plaintext fits within the modulus-sized ciphertext buffer.
    // A separate size query performs the private-key operation again in the
    // Software KSP, doubling the cost of a large historical row-key backfill.
    let mut out_len: u32 = 0;
    let mut output = vec![0u8; ciphertext.len()];
    // SAFETY: this handle is RSA, output is uniquely mutable and large enough
    // for its plaintext, and all slices remain live for the synchronous call.
    unsafe {
        NCryptDecrypt(
            key,
            Some(ciphertext),
            None,
            Some(output.as_mut_slice()),
            &mut out_len,
            flags,
        )
    }
    .map_err(|e| {
        output.zeroize();
        map_cng_decrypt_error("NCryptDecrypt failed", e)
    })?;

    output.truncate(out_len as usize);
    Ok(output)
}

#[cfg(windows)]
fn map_cng_decrypt_error(stage: &str, error: windows::core::Error) -> CredentialError {
    use windows::Win32::Foundation::{ERROR_CANCELLED, NTE_SILENT_CONTEXT, NTE_USER_CANCELLED};
    if error.code() == NTE_SILENT_CONTEXT {
        CredentialError::AuthRequired
    } else if error.code() == NTE_USER_CANCELLED
        || error.code() == windows::core::HRESULT::from_win32(ERROR_CANCELLED.0)
    {
        CredentialError::UserCancelled
    } else {
        CredentialError::SystemError(format!("{stage}: {error}"))
    }
}

/// Unwrap a row key using the explicit unlock's retained context. Data reads
/// never open a separate interactive authentication flow.
pub fn decrypt_row_key_with_cng(
    state: &CredentialManagerState,
    ciphertext: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    decrypt_row_key_with_cng_silent(state, ciphertext)
}

/// Silently unwraps a row key with CNG and never displays authentication UI.
///
/// Returns [`CredentialError::AuthRequired`] when user interaction would be needed so
/// background callers can wait for an explicit unlock.
pub fn decrypt_row_key_with_cng_silent(
    state: &CredentialManagerState,
    ciphertext: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    decrypt_row_key_with_cng_measured(
        state,
        ciphertext,
        &mut RowKeyDecryptTimings::default(),
        &|| false,
    )
    .map(|value| value.expect("a non-cancellable unwrap always returns a key"))
}

#[derive(Default)]
pub(crate) struct RowKeyDecryptTimings {
    pub calls: usize,
    pub lock_wait: std::time::Duration,
    pub decrypt: std::time::Duration,
}

/// Unwrap one bounded history page with at most four native workers. The
/// existing handle mutex stays held until every scoped worker has joined:
/// verification cannot mutate the handle and reset cannot free it mid-call.
/// Native handles never leave this operation; callers zeroize the returned
/// page keys after hydration.
pub(crate) fn decrypt_row_keys_with_cng_measured(
    state: &CredentialManagerState,
    ciphertexts: &[Vec<u8>],
    timings: &mut RowKeyDecryptTimings,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<zeroize::Zeroizing<Vec<u8>>>>, CredentialError> {
    if cancelled() {
        return Ok(None);
    }
    if !state.protected_read_authorized() {
        return Err(CredentialError::AuthRequired);
    }
    if ciphertexts.is_empty() {
        return Ok(Some(Vec::new()));
    }
    #[cfg(windows)]
    {
        use std::sync::atomic::AtomicUsize;
        use zeroize::Zeroizing;

        let wait_started = std::time::Instant::now();
        let retained = state
            .cached_private_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        timings.lock_wait += wait_started.elapsed();
        if cancelled() {
            return Ok(None);
        }
        if !state.protected_read_authorized() {
            return Err(CredentialError::AuthRequired);
        }
        let key = retained.as_ref().ok_or(CredentialError::AuthRequired)?;
        let workers = std::thread::available_parallelism()
            .map_or(1, |v| v.get())
            .min(4)
            .min(ciphertexts.len());
        let calls = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let decrypt_started = std::time::Instant::now();
        let unwrap = |rows: &[Vec<u8>]| {
            let mut output = Vec::with_capacity(rows.len());
            for ciphertext in rows {
                if failed.load(Ordering::Acquire) || cancelled() {
                    return Ok(None);
                }
                if !state.protected_read_authorized() {
                    failed.store(true, Ordering::Release);
                    return Err(CredentialError::AuthRequired);
                }
                let attempted_at = std::time::Instant::now();
                calls.fetch_add(1, Ordering::Relaxed);
                let result = key.unwrap_row_key(ciphertext);
                if matches!(result, Err(CredentialError::AuthRequired)) {
                    // The retained mutex also prevents an old native denial
                    // from racing a newer verification's publication.
                    state.require_silent_read_authentication(attempted_at);
                }
                match result {
                    Ok(value) => output.push(Zeroizing::new(value)),
                    Err(error) => {
                        failed.store(true, Ordering::Release);
                        return Err(error);
                    }
                }
            }
            Ok(Some(output))
        };
        let results = if workers == 1 {
            vec![unwrap(ciphertexts)]
        } else {
            std::thread::scope(|scope| {
                let readers: Vec<_> = ciphertexts
                    .chunks(ciphertexts.len().div_ceil(workers))
                    .map(|rows| scope.spawn(|| unwrap(rows)))
                    .collect();
                readers
                    .into_iter()
                    .map(|reader| {
                        reader.join().unwrap_or_else(|_| {
                            failed.store(true, Ordering::Release);
                            Err(CredentialError::SystemError(
                                "CNG history worker failed".into(),
                            ))
                        })
                    })
                    .collect()
            })
        };
        timings.calls += calls.load(Ordering::Relaxed);
        // Report wall time, keeping this comparable with the serialized path.
        timings.decrypt += decrypt_started.elapsed();
        let mut output = Vec::with_capacity(ciphertexts.len());
        let mut interrupted = false;
        let mut error = None;
        for result in results {
            match result {
                Ok(Some(rows)) => output.extend(rows),
                Ok(None) => interrupted = true,
                Err(cause) => {
                    if error.is_none() {
                        error = Some(cause);
                    }
                }
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        if interrupted || cancelled() {
            return Ok(None);
        }
        if !state.protected_read_authorized() {
            return Err(CredentialError::AuthRequired);
        }
        Ok(Some(output))
    }
    #[cfg(not(windows))]
    {
        let _ = timings;
        Err(CredentialError::SystemError(
            "CNG is only available on Windows".into(),
        ))
    }
}

/// Measures private-key contention separately from CNG execution. Cancellation
/// is checked again after acquiring the handle, before spending work on a row.
pub(crate) fn decrypt_row_key_with_cng_measured(
    state: &CredentialManagerState,
    ciphertext: &[u8],
    timings: &mut RowKeyDecryptTimings,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<Vec<u8>>, CredentialError> {
    if cancelled() {
        return Ok(None);
    }
    if !state.protected_read_authorized() {
        return Err(CredentialError::AuthRequired);
    }
    #[cfg(windows)]
    {
        let wait_started = std::time::Instant::now();
        let retained = state
            .cached_private_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        timings.lock_wait += wait_started.elapsed();
        if cancelled() {
            return Ok(None);
        }
        // A reader may have waited for another unwrap or an explicit
        // verification; revocation must take effect before its own call.
        if !state.protected_read_authorized() {
            return Err(CredentialError::AuthRequired);
        }
        let key = retained.as_ref().ok_or(CredentialError::AuthRequired)?;
        let attempted_at = std::time::Instant::now();
        timings.calls += 1;
        let result = key.unwrap_row_key(ciphertext);
        timings.decrypt += attempted_at.elapsed();
        if matches!(result, Err(CredentialError::AuthRequired)) {
            tracing::warn!("Retained CNG key requires user verification for silent reads");
            // Keep the handle mutex until the failure is recorded. A newer
            // verification cannot be overwritten by a late reader failure.
            state.require_silent_read_authentication(attempted_at);
        }
        result.map(Some)
    }
    #[cfg(not(windows))]
    {
        let _ = (ciphertext, timings);
        Err(CredentialError::SystemError(
            "CNG is only available on Windows".to_string(),
        ))
    }
}

/// A batch reader of the credential state's authenticated private-key handle.
/// It owns no native handle, so clearing credentials also revokes readers
/// already handed to worker threads. Policy is checked for every row.
pub struct CngKeySession<'a> {
    state: &'a CredentialManagerState,
}

impl<'a> CngKeySession<'a> {
    pub fn open_silent(state: &'a CredentialManagerState) -> Result<Self, CredentialError> {
        if !state.protected_read_authorized() {
            return Err(CredentialError::AuthRequired);
        }
        Ok(Self { state })
    }

    /// Silently unwrap one row key without opening another native handle.
    pub fn unwrap_row_key(&self, ciphertext: &[u8]) -> Result<Vec<u8>, CredentialError> {
        decrypt_row_key_with_cng_silent(self.state, ciphertext)
    }
}

fn encode_master_key_file(ciphertext: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(MASTER_KEY_FILE_MAGIC.len() + ciphertext.len());
    data.extend_from_slice(MASTER_KEY_FILE_MAGIC);
    data.extend_from_slice(ciphertext);
    data
}

pub fn decode_master_key_file(data: &[u8]) -> Result<Vec<u8>, CredentialError> {
    if data.len() <= MASTER_KEY_FILE_MAGIC.len() {
        return Err(CredentialError::CryptoError(
            "Invalid master key file".to_string(),
        ));
    }

    if &data[..MASTER_KEY_FILE_MAGIC.len()] != MASTER_KEY_FILE_MAGIC {
        return Err(CredentialError::CryptoError(
            "Invalid master key file magic".to_string(),
        ));
    }

    Ok(data[MASTER_KEY_FILE_MAGIC.len()..].to_vec())
}

/// Loads public material only after comparing it with the existing CNG key.
pub fn load_public_key_from_file(
    state: &CredentialManagerState,
) -> Result<Vec<u8>, CredentialError> {
    let cached = get_cached_public_key(state);
    #[cfg(test)]
    if let Some(key) = cached.as_ref().filter(|key| !key.starts_with(b"RSA1")) {
        return Ok(key.clone());
    }
    let key_file = state.file_path(PUBLIC_KEY_FILE_NAME);
    let public_key = (|| {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(&key_file)?
            .take(4097)
            .read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    })()
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CredentialError::KeyNotFound
        } else {
            CredentialError::SystemError(format!("Failed to read public key: {e}"))
        }
    })?;
    if public_key.len() > 4096 {
        return Err(CredentialError::PublicKeyMismatch);
    }
    if let Some(authority) = cached {
        validate_public_key_material(&public_key, &authority)?;
        return Ok(authority);
    }
    let authority = existing_public_key_authority(state)?;
    validate_public_key_material(&public_key, &authority)?;

    {
        let mut cached = state
            .cached_public_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *cached = Some(public_key.clone());
    }

    Ok(public_key)
}

fn validate_public_key_material(saved: &[u8], authority: &[u8]) -> Result<(), CredentialError> {
    if saved.is_empty() || saved != authority {
        return Err(CredentialError::PublicKeyMismatch);
    }
    Ok(())
}

fn existing_public_key_authority(
    _state: &CredentialManagerState,
) -> Result<Vec<u8>, CredentialError> {
    #[cfg(test)]
    if _state.test_existing_key_missing.load(Ordering::Relaxed) {
        return Err(CredentialError::KeyNotFound);
    }
    #[cfg(test)]
    if let Some(key) = _state.test_public_key_authority.lock().unwrap().as_ref() {
        return Ok(key.clone());
    }
    #[cfg(windows)]
    {
        export_cng_public_key()
    }
    #[cfg(not(windows))]
    {
        Err(CredentialError::WindowsHelloNotAvailable)
    }
}

/// First-use setup is separate from validation and never repairs an existing dataset.
pub fn initialize_public_key(state: &CredentialManagerState) -> Result<Vec<u8>, CredentialError> {
    match load_public_key_from_file(state) {
        Ok(key) => return Ok(key),
        Err(CredentialError::KeyNotFound) => {}
        Err(error) => return Err(error),
    }
    let directory = state
        .data_dir
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if directory.join(MASTER_KEY_FILE_NAME).exists() || directory.join("screenshots.db").exists() {
        return Err(CredentialError::KeyNotFound);
    }
    #[cfg(windows)]
    {
        let key = windows_impl::create_public_key_for_new_dataset()?;
        save_public_key_to_file(state, &key)?;
        *state
            .cached_public_key
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(key.clone());
        Ok(key)
    }
    #[cfg(not(windows))]
    {
        Err(CredentialError::WindowsHelloNotAvailable)
    }
}

pub(crate) fn wrap_storage_domain_key(
    state: &CredentialManagerState,
    key: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    let public_key = load_public_key_from_file(state)?;
    #[cfg(test)]
    if !public_key.starts_with(b"RSA1") {
        let mut wrapped = b"CPTESTKEY".to_vec();
        wrapped.extend(encrypt_with_master_key(
            &*state.test_storage_wrapping_key,
            key,
        )?);
        return Ok(wrapped);
    }
    encrypt_with_exported_public_key(&public_key, key)
}

pub(crate) fn unwrap_storage_domain_key(
    state: &CredentialManagerState,
    wrapped: &[u8],
) -> Result<Vec<u8>, CredentialError> {
    #[cfg(test)]
    if let Some(ciphertext) = wrapped.strip_prefix(b"CPTESTKEY") {
        return decrypt_with_master_key(&*state.test_storage_wrapping_key, ciphertext);
    }
    decrypt_row_key_with_cng_silent(state, wrapped)
}

/// Persists the public key for future unattended encryption.
pub fn save_public_key_to_file(
    state: &CredentialManagerState,
    public_key: &[u8],
) -> Result<(), CredentialError> {
    #[cfg(test)]
    {
        let mut authority = state.test_public_key_authority.lock().unwrap();
        if authority.is_none() {
            *authority = Some(public_key.to_vec());
            state
                .test_fixture_read_access
                .store(!public_key.starts_with(b"RSA1"), Ordering::Relaxed);
        }
    }
    validate_public_key_material(public_key, &existing_public_key_authority(state)?)?;
    let key_file = state.file_path(PUBLIC_KEY_FILE_NAME);

    match std::fs::read(&key_file) {
        Ok(saved) => return validate_public_key_material(&saved, public_key),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CredentialError::SystemError(format!(
                "Failed to inspect public key: {error}"
            )))
        }
    }

    if persist_new_credential_file(&key_file, public_key)? {
        return Ok(());
    }
    let saved = std::fs::read(&key_file)
        .map_err(|e| CredentialError::SystemError(format!("Failed to inspect public key: {e}")))?;
    validate_public_key_material(&saved, public_key)
}

/// Atomically publish a fully synced credential without replacing an earlier
/// file. `false` means another initializer already owns the durable authority.
fn persist_new_credential_file(
    key_file: &std::path::Path,
    contents: &[u8],
) -> Result<bool, CredentialError> {
    // Create the parent directory before atomically writing the credential.
    if let Some(parent) = key_file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CredentialError::SystemError(format!("Failed to create directory: {}", e))
        })?;
    }

    // Publish the fully synced file without replacing an existing credential.
    // The write-through move fails if another writer won the race and also
    // works on volumes without hard-link support.
    let temporary =
        key_file.with_extension(format!("{}.tmp", hex::encode(rand::random::<[u8; 16]>())));
    let result = (|| {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| {
                CredentialError::SystemError(format!("Failed to stage credential: {e}"))
            })?;
        file.write_all(contents)
            .and_then(|_| file.sync_all())
            .map_err(|e| CredentialError::SystemError(format!("Failed to save credential: {e}")))?;
        drop(file);
        #[cfg(windows)]
        let publish = {
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
            let source = temporary
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            let target = key_file
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            // SAFETY: both paths are live, NUL terminated buffers. Omitting
            // REPLACE_EXISTING prevents this first-use write from replacing a key.
            unsafe {
                MoveFileExW(
                    PCWSTR(source.as_ptr()),
                    PCWSTR(target.as_ptr()),
                    MOVEFILE_WRITE_THROUGH,
                )
            }
            .map_err(|_| std::io::Error::last_os_error())
        };
        #[cfg(not(windows))]
        let publish = std::fs::hard_link(&temporary, &key_file);
        if let Err(error) = publish {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                return Ok(false);
            }
            return Err(CredentialError::SystemError(format!(
                "Failed to publish credential: {error}"
            )));
        }
        Ok(true)
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

#[cfg(all(test, windows))]
pub(crate) mod cng_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_retained_key_is_replaced_only_after_explicit_verification() {
        let mut retained = Some(1);
        let key = verify_with_retained_key(
            &mut retained,
            |handle| {
                if *handle == 1 {
                    Err(CredentialError::AuthRequired)
                } else {
                    Ok(())
                }
            },
            || Ok((2, vec![7; MASTER_KEY_LEN])),
            || panic!("a child cannot renew the parent's CNG PIN cache"),
        )
        .unwrap();
        assert_eq!(key, vec![7; MASTER_KEY_LEN]);
        assert_eq!(retained, Some(2));
    }

    #[test]
    fn a_usable_retained_key_still_requires_fresh_child_verification() {
        let mut retained = Some(1);
        let result = verify_with_retained_key(
            &mut retained,
            |_| Ok(()),
            || panic!("the parent would reuse cached consent"),
            || Err(CredentialError::UserCancelled),
        );
        assert!(matches!(result, Err(CredentialError::UserCancelled)));
        assert_eq!(retained, Some(1));
    }

    #[test]
    fn retained_key_probe_failures_do_not_fall_back_to_interactive_key_access() {
        let mut retained = Some(1);
        let result = verify_with_retained_key(
            &mut retained,
            |_| Err(CredentialError::KeyNotFound),
            || panic!("missing keys must not trigger verification"),
            || panic!("missing keys must not trigger verification"),
        );
        assert!(matches!(result, Err(CredentialError::KeyNotFound)));
    }

    #[test]
    fn first_unlock_keeps_the_verified_handle_instead_of_only_the_master_key() {
        let mut retained = None;
        let result = verify_with_retained_key(
            &mut retained,
            |handle| {
                assert_eq!(*handle, 7);
                Ok(())
            },
            || Ok((7, vec![9; MASTER_KEY_LEN])),
            || panic!("initial verification must authenticate the parent handle"),
        )
        .unwrap();
        assert_eq!(retained, Some(7));
        assert_eq!(result, vec![9; MASTER_KEY_LEN]);
    }

    #[test]
    fn unlock_does_not_succeed_if_the_verified_handle_cannot_read_silently() {
        let mut retained = None;
        let result = verify_with_retained_key(
            &mut retained,
            |_| Err(CredentialError::AuthRequired),
            || Ok((7, vec![9; MASTER_KEY_LEN])),
            || panic!("initial verification must happen in the parent"),
        );
        assert!(matches!(result, Err(CredentialError::AuthRequired)));
        assert_eq!(retained, None);
    }

    #[test]
    fn child_success_cannot_hide_parent_access_expiring_during_verification() {
        let mut retained = Some(1);
        let mut probes = 0;
        let result = verify_with_retained_key(
            &mut retained,
            |_| {
                probes += 1;
                if probes == 1 {
                    Ok(())
                } else {
                    Err(CredentialError::AuthRequired)
                }
            },
            || panic!("the existing handle was initially usable"),
            || Ok(vec![9; MASTER_KEY_LEN]),
        );
        assert!(matches!(result, Err(CredentialError::AuthRequired)));
    }

    #[test]
    fn cancelled_first_unlock_does_not_install_a_private_key_context() {
        let mut retained: Option<usize> = None;
        let result = verify_with_retained_key(
            &mut retained,
            |_| panic!("there is no authenticated key to probe"),
            || Err(CredentialError::UserCancelled),
            || panic!("there is no retained context"),
        );
        assert!(matches!(result, Err(CredentialError::UserCancelled)));
        assert_eq!(retained, None);
    }

    #[test]
    fn silent_read_failures_wait_for_a_new_unlock_without_erasing_encryption_keys() {
        let temp = tempfile::tempdir().unwrap();
        let state = CredentialManagerState::new(temp.path().to_path_buf());
        state.set_session_timeout(-1);
        state.cache_master_key_for_tests(vec![9; MASTER_KEY_LEN]);
        state.update_auth_time();
        let attempt = std::time::Instant::now();
        state.require_silent_read_authentication(attempt);
        assert!(state.is_session_valid());
        assert!(state.silent_read_auth_required());
        assert_eq!(
            state.protected_read_wait_reason(),
            Some("waiting_for_verification")
        );
        assert!(!state.background_authorized());
        assert!(get_cached_master_key(&state).is_some());
        state.update_auth_time();
        assert!(!state.silent_read_auth_required());
        state.require_silent_read_authentication(attempt);
        assert!(
            !state.silent_read_auth_required(),
            "an old attempt must not invalidate a newer unlock"
        );
    }

    #[cfg(windows)]
    #[test]
    fn cng_authentication_and_provider_failures_never_allow_key_creation() {
        use windows::Win32::Foundation::{
            ERROR_CANCELLED, NTE_BAD_DATA, NTE_PERM, NTE_SILENT_CONTEXT, NTE_USER_CANCELLED,
        };
        for access in [CngKeyAccess::CreateIfMissing, CngKeyAccess::Existing] {
            assert!(matches!(
                access.allow_creation_after(NTE_SILENT_CONTEXT.into()),
                Err(CredentialError::AuthRequired)
            ));
            for code in [
                NTE_USER_CANCELLED,
                windows::core::HRESULT::from_win32(ERROR_CANCELLED.0),
            ] {
                assert!(matches!(
                    access.allow_creation_after(code.into()),
                    Err(CredentialError::UserCancelled)
                ));
            }
            for code in [NTE_PERM, NTE_BAD_DATA] {
                assert!(matches!(
                    access.allow_creation_after(code.into()),
                    Err(CredentialError::SystemError(_))
                ));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_cng_key_can_only_be_created_during_setup() {
        use windows::Win32::Foundation::{NTE_BAD_KEYSET, NTE_NOT_FOUND};
        for code in [NTE_BAD_KEYSET, NTE_NOT_FOUND] {
            assert!(CngKeyAccess::CreateIfMissing
                .allow_creation_after(code.into())
                .is_ok());
            assert!(matches!(
                CngKeyAccess::Existing.allow_creation_after(code.into()),
                Err(CredentialError::KeyNotFound)
            ));
        }
    }

    #[test]
    fn locking_ui_session_preserves_background_master_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = CredentialManagerState::new(temp.path().to_path_buf());
        *state
            .cached_master_key
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(vec![9u8; MASTER_KEY_LEN]);
        state.update_auth_time();

        state.invalidate_session();

        assert!(!state.is_session_valid());
        assert_eq!(
            get_cached_master_key(&state),
            Some(vec![9u8; MASTER_KEY_LEN])
        );
    }

    #[test]
    fn import_snapshot_restores_cached_state_without_touching_credential_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = CredentialManagerState::new(temp.path().to_path_buf());
        std::fs::write(state.master_key_file_path(), b"old-credential").unwrap();
        *state.cached_db_key.lock().unwrap() = Some(vec![1, 2, 3]);
        *state.cached_public_key.lock().unwrap() = Some(vec![4, 5, 6]);
        *state.cached_master_key.lock().unwrap() = Some(vec![7; MASTER_KEY_LEN]);
        state.update_auth_time();
        *state.background_lease_active.lock().unwrap() = true;

        let snapshot = state.snapshot_import_state();
        std::fs::write(state.master_key_file_path(), b"replacement").unwrap();
        *state.cached_db_key.lock().unwrap() = None;
        *state.cached_public_key.lock().unwrap() = None;
        *state.cached_master_key.lock().unwrap() = None;
        *state.last_auth_time.lock().unwrap() = None;
        *state.background_lease_active.lock().unwrap() = false;

        state.restore_import_state(snapshot);

        assert_eq!(
            std::fs::read(state.master_key_file_path()).unwrap(),
            b"replacement"
        );
        assert_eq!(*state.cached_db_key.lock().unwrap(), Some(vec![1, 2, 3]));
        assert_eq!(
            *state.cached_public_key.lock().unwrap(),
            Some(vec![4, 5, 6])
        );
        assert_eq!(
            *state.cached_master_key.lock().unwrap(),
            Some(vec![7; MASTER_KEY_LEN])
        );
        assert!(state.last_auth_time.lock().unwrap().is_some());
        assert!(*state.background_lease_active.lock().unwrap());
    }

    #[test]
    fn test_encrypt_decrypt() {
        let public_key = b"12345678901234567890123456789012";
        let plaintext = b"Hello, World!";

        let encrypted = encrypt_with_master_key(public_key, plaintext).unwrap();
        let decrypted = decrypt_with_master_key(public_key, &encrypted).unwrap();

        assert_eq!(plaintext.to_vec(), decrypted);
    }

    #[test]
    fn test_base64_encrypt_decrypt() {
        let public_key = b"12345678901234567890123456789012";
        let plaintext = "测试中文文本";

        let encrypted = encrypt_to_base64_with_master_key(public_key, plaintext).unwrap();
        let decrypted = decrypt_from_base64_with_master_key(public_key, &encrypted).unwrap();

        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn derived_database_keys_are_deterministic_distinct_and_sqlcipher_formatted() {
        let first = derive_db_key_from_master(&[1; 32]);
        assert_eq!(first.len(), 32);
        assert_eq!(first, derive_db_key_from_master(&[1; 32]));
        assert_ne!(first, derive_db_key_from_master(&[2; 32]));
        let encoded = db_key_to_hex(&first);
        let content = encoded
            .strip_prefix("x'")
            .unwrap()
            .strip_suffix("'")
            .unwrap();
        assert_eq!(content.len(), 64);
        assert_eq!(hex::decode(content).unwrap(), first);
        let public = b"synthetic-public-key-blob";
        let mut legacy = Sha256::new();
        legacy.update(public);
        legacy.update(b"CarbonPaper-Weak-DB-Key-v1");
        assert_eq!(
            derive_db_key_from_public_key(public),
            legacy.finalize().to_vec()
        );
        assert_ne!(
            derive_db_key_from_public_key(public),
            derive_db_key_from_master(public)
        );
    }

    #[test]
    fn test_decrypt_invalid_data() {
        let key = b"12345678901234567890123456789012";
        // 5 bytes is too short (need at least 12 nonce + 16 tag = 28 bytes)
        let corrupt_data: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42];
        let result = decrypt_with_master_key(key, &corrupt_data);
        assert!(
            result.is_err(),
            "Decrypting corrupt/short ciphertext should return an error"
        );
    }

    #[test]
    fn test_encrypt_decrypt_empty() {
        let key = b"12345678901234567890123456789012";
        let plaintext: &[u8] = b"";
        let encrypted = encrypt_with_master_key(key, plaintext).unwrap();
        let decrypted = decrypt_with_master_key(key, &encrypted).unwrap();
        assert_eq!(
            decrypted,
            Vec::<u8>::new(),
            "Round-trip of empty plaintext should produce empty Vec"
        );
    }
}
