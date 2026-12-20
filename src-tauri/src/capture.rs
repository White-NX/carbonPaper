//! Windows screenshot capture pipeline and capture-session lifecycle.
//!
//! The module prefers Windows Graphics Capture, falls back to GDI where necessary,
//! applies exclusion and activity policy, and commits encoded frames to storage.

use crate::monitor::MonitorState;
use crate::office_protocol::OfficeApplication;
use crate::office_runtime::{OfficeCaptureContext, OfficeRuntimeState};
use crate::storage::{OcrResultInput, SaveScreenshotRequest, StorageState};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tauri::Manager;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowDisplayAffinity, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId,
};

use std::sync::mpsc::{sync_channel, Receiver};
use windows::core::{IInspectable, Interface};
use windows::Foundation::{EventRegistrationToken, IClosable, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

// ==================== Configuration ====================

/// Configuration for screen capture behavior (intervals, quality, dedup thresholds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
    pub interval_secs: u64,
    pub polling_rate_ms: u64,
    pub max_side: u32,
    pub jpeg_quality: u8,
    pub dhash_threshold: u32,
    pub dhash_history_size: usize,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            interval_secs: 10,
            polling_rate_ms: 500,
            max_side: 1600,
            jpeg_quality: 65,
            dhash_threshold: 10,
            dhash_history_size: 3,
        }
    }
}

/// Settings for excluding specific windows and processes from capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExclusionSettings {
    pub exclusion_keywords: Vec<String>,
    pub exclusion_titles: Vec<String>,
    pub user_excluded_processes: HashSet<String>,
    pub user_excluded_titles: HashSet<String>,
    pub ignore_protected_windows: bool,
}

impl Default for ExclusionSettings {
    fn default() -> Self {
        Self {
            exclusion_keywords: vec![
                "InPrivate".to_string(),
                "Incognito".to_string(),
                "隐身".to_string(),
                "私密".to_string(),
                "无痕".to_string(),
            ],
            exclusion_titles: vec![
                "Windows Default Lock Screen".to_string(),
                "Search".to_string(),
                "Program Manager".to_string(),
                "Task Switching".to_string(),
            ],
            user_excluded_processes: HashSet::new(),
            user_excluded_titles: HashSet::new(),
            ignore_protected_windows: true,
        }
    }
}

// ==================== WGC Window Capture ====================

pub struct WgcCaptureSession {
    hwnd: isize,
    session: GraphicsCaptureSession,
    frame_pool: Direct3D11CaptureFramePool,
    frame_arrived_token: Option<EventRegistrationToken>,
    rx: Receiver<Direct3D11CaptureFrame>,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    item: GraphicsCaptureItem,
    current_size: windows::Graphics::SizeInt32,
    last_image: Option<CapturedImage>,
}

// Safety: WGC COM objects are agile, D3D11 context usage is serialized by the Mutex.
unsafe impl Send for WgcCaptureSession {}

impl WgcCaptureSession {
    fn teardown(&mut self) {
        if let Some(token) = self.frame_arrived_token.take() {
            if let Err(e) = self.frame_pool.RemoveFrameArrived(token) {
                tracing::debug!("WGC: RemoveFrameArrived failed during teardown: {:?}", e);
            }
        }

        if let Ok(closable) = self.session.cast::<IClosable>() {
            if let Err(e) = closable.Close() {
                tracing::debug!("WGC: closing GraphicsCaptureSession failed: {:?}", e);
            }
        }
        if let Ok(closable) = self.frame_pool.cast::<IClosable>() {
            if let Err(e) = closable.Close() {
                tracing::debug!("WGC: closing Direct3D11CaptureFramePool failed: {:?}", e);
            }
        }

        self.last_image = None;
        while self.rx.try_recv().is_ok() {}
    }
}

impl Drop for WgcCaptureSession {
    fn drop(&mut self) {
        self.teardown();
    }
}

// ==================== Capture State ====================

/// Shared state for the capture subsystem, including pause/stop flags and OCR backpressure.
pub struct CaptureState {
    pub paused: AtomicBool,
    pub stopped: AtomicBool,
    pub config: Mutex<CaptureConfig>,
    pub exclusion_settings: Mutex<ExclusionSettings>,
    // Serializes filter file loads and writes, including changes from the tray.
    exclusion_settings_directory: Mutex<Option<std::path::PathBuf>>,
    pub in_flight_ocr_count: AtomicU32,
    pub ocr_timeout_secs: AtomicU32,
    pub ocr_cold_start_pending: AtomicBool,
    pub startup_pending_cleanup_cancelled: AtomicBool,
    pub capture_task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    pub wgc_state: Mutex<Option<WgcCaptureSession>>,
    /// Game mode: capture paused because a non-browser fullscreen app is in the foreground
    pub game_mode_capture_paused: AtomicBool,
}

pub(crate) struct OcrSlotReservation {
    capture_state: Arc<CaptureState>,
    active: bool,
}

impl OcrSlotReservation {
    pub(crate) fn into_task_guard(mut self) -> OcrTaskGuard {
        self.active = false;
        OcrTaskGuard {
            capture_state: self.capture_state.clone(),
        }
    }
}

impl Drop for OcrSlotReservation {
    fn drop(&mut self) {
        if self.active {
            release_ocr_slot(&self.capture_state);
        }
    }
}

/// Owns the OCR slot for the complete lifetime of a spawned OCR task.
///
/// The guard also removes the temporary image cache entry. Both operations
/// therefore happen on normal return, error, panic, task cancellation, and
/// runtime shutdown when Tokio drops the task future.
pub(crate) struct OcrTaskGuard {
    capture_state: Arc<CaptureState>,
}

impl Drop for OcrTaskGuard {
    fn drop(&mut self) {
        release_ocr_slot(&self.capture_state);
    }
}

fn release_ocr_slot(capture_state: &CaptureState) {
    // Saturating subtraction avoids wrapping to u32::MAX if an old task
    // finishes after a monitor restart reset the counter to zero.
    let _ =
        capture_state
            .in_flight_ocr_count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                Some(count.saturating_sub(1))
            });
}

impl Default for CaptureState {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureState {
    /// Creates a new, default-initialized `CaptureState` instance with empty filters and caches.
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            config: Mutex::new(CaptureConfig::default()),
            exclusion_settings: Mutex::new(ExclusionSettings::default()),
            exclusion_settings_directory: Mutex::new(None),
            in_flight_ocr_count: AtomicU32::new(0),
            ocr_timeout_secs: AtomicU32::new(120),
            ocr_cold_start_pending: AtomicBool::new(true),
            startup_pending_cleanup_cancelled: AtomicBool::new(false),
            capture_task: Mutex::new(None),
            wgc_state: Mutex::new(None),
            game_mode_capture_paused: AtomicBool::new(false),
        }
    }

    pub(crate) fn try_reserve_ocr_slot(self: &Arc<Self>) -> Option<OcrSlotReservation> {
        self.in_flight_ocr_count
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| OcrSlotReservation {
                capture_state: self.clone(),
                active: true,
            })
    }

    /// Both WGC and native-messaging ingestion obey the same capture gates.
    pub(crate) fn accepts_frames(&self, monitor_running: bool, power_saving: bool) -> bool {
        monitor_running
            && !power_saving
            && !self.stopped.load(Ordering::SeqCst)
            && !self.paused.load(Ordering::SeqCst)
            && !self.game_mode_capture_paused.load(Ordering::SeqCst)
    }

    /// Explicitly drops the current WGC session and releases capture resources.
    pub fn clear_wgc_session(&self, reason: &str) {
        let mut guard = self.wgc_state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            tracing::info!("WGC: clearing capture session ({})", reason);
        }
        *guard = None;
    }

    pub(crate) fn invalidate_exclusion_settings(&self) {
        *self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn ensure_exclusion_settings_loaded(
        &self,
        data_dir: &std::path::Path,
    ) -> Result<(), String> {
        let mut directory = self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if directory.as_deref() == Some(data_dir) {
            return Ok(());
        }
        self.load_filters_locked(data_dir, &mut directory, || true)
    }

    pub(crate) fn with_capture_filters<T>(
        &self,
        data_dir: &std::path::Path,
        evaluate: impl FnOnce(&ExclusionSettings) -> T,
    ) -> Option<T> {
        let directory = self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if directory.as_deref() != Some(data_dir) {
            return None;
        }
        let settings = self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some(evaluate(&settings))
    }

    pub(crate) fn refresh_exclusion_settings(
        &self,
        data_dir: &std::path::Path,
        admitted: impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut directory = self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !admitted() {
            return Err("AUTH_REQUIRED".into());
        }
        self.load_filters_locked(data_dir, &mut directory, admitted)
    }

    fn load_filters_locked(
        &self,
        data_dir: &std::path::Path,
        directory: &mut Option<std::path::PathBuf>,
        admitted: impl Fn() -> bool,
    ) -> Result<(), String> {
        *directory = None;
        let mut next = ExclusionSettings::default();
        let path = data_dir.join("monitor_filters.json");
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                let mut payload: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&content).map_err(|e| e.to_string())?;
                let processes = payload
                    .remove("processes")
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| e.to_string())?;
                let titles = payload
                    .remove("titles")
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| e.to_string())?;
                let ignore_protected = payload
                    .remove("ignore_protected")
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| e.to_string())?;
                Self::patch_filters(&mut next, processes, titles, ignore_protected);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && data_dir.is_dir()
                    && std::fs::symlink_metadata(&path)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error.to_string()),
        }
        if !admitted() {
            return Err("AUTH_REQUIRED".into());
        }
        *self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next;
        *directory = Some(data_dir.to_path_buf());
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn saved_exclusion_settings(
        &self,
        data_dir: &std::path::Path,
    ) -> Result<Option<serde_json::Value>, String> {
        self.saved_exclusion_settings_guarded(data_dir, || true)
    }

    pub(crate) fn saved_exclusion_settings_guarded(
        &self,
        data_dir: &std::path::Path,
        admitted: impl Fn() -> bool,
    ) -> Result<Option<serde_json::Value>, String> {
        let mut directory = self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !admitted() {
            return Err("AUTH_REQUIRED".into());
        }
        self.load_filters_locked(data_dir, &mut directory, &admitted)?;
        if !data_dir
            .join("monitor_filters.json")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Ok(None);
        }
        let settings = self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(Some(Self::filter_payload(&settings)))
    }

    fn filter_payload(settings: &ExclusionSettings) -> serde_json::Value {
        let mut processes: Vec<_> = settings.user_excluded_processes.iter().cloned().collect();
        let mut titles: Vec<_> = settings.user_excluded_titles.iter().cloned().collect();
        processes.sort();
        titles.sort();
        serde_json::json!({ "processes": processes, "titles": titles, "ignore_protected": settings.ignore_protected_windows })
    }

    fn persist_filters(
        data_dir: &std::path::Path,
        settings: &ExclusionSettings,
    ) -> Result<(), String> {
        let path = data_dir.join("monitor_filters.json");
        let temporary = path.with_extension("json.tmp");
        let content = serde_json::to_vec_pretty(&Self::filter_payload(settings))
            .map_err(|e| e.to_string())?;
        std::fs::write(&temporary, content).map_err(|e| e.to_string())?;
        std::fs::rename(&temporary, &path).map_err(|e| e.to_string())
    }

    /// Publish the in-memory patch only after the complete filter file is saved.
    pub fn update_exclusion_settings(
        &self,
        data_dir: &std::path::Path,
        processes: Option<Vec<String>>,
        titles: Option<Vec<String>>,
        ignore_protected: Option<bool>,
    ) -> Result<(), String> {
        let mut directory = self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.load_filters_locked(data_dir, &mut directory, || true)?;
        let mut next = self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Self::patch_filters(&mut next, processes, titles, ignore_protected);
        Self::persist_filters(data_dir, &next)?;
        *self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn toggle_process_exclusion(
        &self,
        data_dir: &std::path::Path,
        process: &str,
    ) -> Result<(), String> {
        self.toggle_process_exclusion_guarded(data_dir, process, || true)
    }

    pub(crate) fn toggle_process_exclusion_guarded(
        &self,
        data_dir: &std::path::Path,
        process: &str,
        admitted: impl Fn() -> bool,
    ) -> Result<(), String> {
        let process = process.trim().to_lowercase();
        if process.is_empty() {
            return Err("Missing process".into());
        }
        let mut directory = self
            .exclusion_settings_directory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !admitted() {
            return Err("AUTH_REQUIRED".into());
        }
        self.load_filters_locked(data_dir, &mut directory, &admitted)?;
        let mut next = self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !next.user_excluded_processes.remove(&process) {
            next.user_excluded_processes.insert(process);
        }
        Self::persist_filters(data_dir, &next)?;
        *self
            .exclusion_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next;
        if admitted() {
            Ok(())
        } else {
            Err("AUTH_REQUIRED".into())
        }
    }

    fn patch_filters(
        settings: &mut ExclusionSettings,
        processes: Option<Vec<String>>,
        titles: Option<Vec<String>>,
        ignore_protected: Option<bool>,
    ) {
        if let Some(procs) = processes {
            settings.user_excluded_processes = procs
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_lowercase())
                .collect();
        }
        if let Some(t) = titles {
            settings.user_excluded_titles = t
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_lowercase())
                .collect();
        }
        if let Some(ip) = ignore_protected {
            settings.ignore_protected_windows = ip;
        }
    }
}

// ==================== Active Window Detection ====================

// Keep the browser metadata limit in background.js aligned with this UTF-16
// payload limit. GetWindowTextW also needs a separate terminator slot.
pub(crate) const MAX_WINDOW_TITLE_UNITS: usize = 512;

pub(crate) fn window_title_from_utf16(units: &[u16]) -> String {
    // Both native and extension truncation must leave complete surrogate pairs.
    let units = if units
        .last()
        .is_some_and(|last| (0xd800..=0xdbff).contains(last))
    {
        &units[..units.len() - 1]
    } else {
        units
    };
    String::from_utf16_lossy(units)
}

pub(crate) fn window_title_prefix(title: &str) -> &str {
    let mut units = 0;
    for (index, character) in title.char_indices() {
        units += character.len_utf16();
        if units > MAX_WINDOW_TITLE_UNITS {
            return &title[..index];
        }
    }
    title
}

/// Information about the currently focused window (handle, title, rect, PID).
pub struct ActiveWindowInfo {
    pub(crate) hwnd_raw: isize,
    pub(crate) title: String,
    pub(crate) title_at_limit: bool,
    rect: RECT,
    pub(crate) pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveWindowFingerprint {
    hwnd_raw: isize,
    pid: u32,
    title: String,
    office_document_hwnd: Option<i64>,
}

impl ActiveWindowFingerprint {
    fn new(info: &ActiveWindowInfo, office_document_hwnd: Option<i64>) -> Self {
        Self {
            hwnd_raw: info.hwnd_raw,
            pid: info.pid,
            // Window titles are part of the Office identity because a reused
            // Office root HWND can switch documents without changing handles.
            // Keep non-Office fingerprints title-free so dynamic browser,
            // terminal, or media titles do not create artificial focus scans.
            title: if office_document_hwnd.is_some() {
                info.title.clone()
            } else {
                Default::default()
            },
            office_document_hwnd,
        }
    }

    fn matches_window_info(&self, info: &ActiveWindowInfo) -> bool {
        self.hwnd_raw == info.hwnd_raw
            && self.pid == info.pid
            && (self.office_document_hwnd.is_none() || self.title == info.title)
    }

    fn storage_image_hash(&self, image_bytes: &[u8]) -> String {
        let content_hash = md5_hash(image_bytes);
        let Some(document_hwnd) = self.office_document_hwnd else {
            return content_hash;
        };

        // `screenshots.image_hash` is globally unique for historical storage
        // and vector-index contracts. Scope identical Office frames to the
        // native document window so two documents with the same pixels still
        // remain separate timeline records without changing that schema.
        let scope = format!(
            "office\0{}\0{}\0{}\0{}\0{}",
            self.hwnd_raw, document_hwnd, self.pid, self.title, content_hash,
        );
        md5_hash(scope.as_bytes())
    }
}

struct ProcessIdentity {
    pid: u32,
    hwnd_raw: isize,
    path: String,
    name: String,
    refreshed_at: std::time::Instant,
}

const PROCESS_IDENTITY_FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

impl ProcessIdentity {
    fn should_refresh(&self, info: &ActiveWindowInfo) -> bool {
        self.pid != info.pid
            || self.hwnd_raw != info.hwnd_raw
            || (self.path.is_empty() && self.refreshed_at.elapsed() >= PROCESS_IDENTITY_FAILURE_TTL)
    }
}

fn process_identity_for_window(
    info: &ActiveWindowInfo,
    cache: &mut Option<ProcessIdentity>,
) -> (String, String) {
    if cache
        .as_ref()
        .is_none_or(|identity| identity.should_refresh(info))
    {
        let path = get_process_path_from_pid(info.pid).unwrap_or_default();
        let name = if path.is_empty() {
            String::new()
        } else {
            get_process_name_from_path(&path)
        };
        *cache = Some(ProcessIdentity {
            pid: info.pid,
            hwnd_raw: info.hwnd_raw,
            path,
            name,
            refreshed_at: std::time::Instant::now(),
        });
    }

    let identity = cache
        .as_ref()
        .expect("process identity cache is populated for the requested PID");
    (identity.path.clone(), identity.name.clone())
}

/// Retrieves information about the currently focused foreground window,
/// including its handle, title, screen bounds, and the owning process ID.
pub fn get_active_window_info() -> Option<ActiveWindowInfo> {
    // SAFETY: all output pointers reference initialized stack buffers of the documented
    // size, and the foreground HWND is checked for null before further Win32 calls.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }

        // Get window title
        let mut title_buf = [0u16; MAX_WINDOW_TITLE_UNITS + 1];
        let len = GetWindowTextW(hwnd, &mut title_buf);
        let title = if len > 0 {
            window_title_from_utf16(&title_buf[..len as usize])
        } else {
            String::new()
        };

        // Get window rect
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }

        // Get PID
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));

        Some(ActiveWindowInfo {
            hwnd_raw: hwnd.0 as isize,
            title,
            title_at_limit: len as usize == MAX_WINDOW_TITLE_UNITS,
            rect,
            pid,
        })
    }
}

/// Known browser executable names (lowercase, without extension).
const BROWSER_EXECUTABLES: &[&str] = &[
    "chrome",
    "chrome.exe",
    "msedge",
    "msedge.exe",
    "firefox",
    "firefox.exe",
    "brave",
    "brave.exe",
    "opera",
    "opera.exe",
    "vivaldi",
    "vivaldi.exe",
    "iexplore",
    "iexplore.exe",
    "360se",
    "360se.exe",
    "sogouexplorer",
    "sogouexplorer.exe",
    "qqbrowser",
    "qqbrowser.exe",
    "2345explorer",
    "2345explorer.exe",
    "maxthon",
    "maxthon.exe",
    "seamonkey",
    "seamonkey.exe",
    "waterfox",
    "waterfox.exe",
    "floorp",
    "floorp.exe",
    "librewolf",
    "librewolf.exe",
    "arc",
    "arc.exe",
];

/// Check if a process name (e.g. "chrome.exe") is a known browser.
pub fn is_browser_process(process_name: &str) -> bool {
    let lower = process_name.to_lowercase();
    BROWSER_EXECUTABLES.iter().any(|&name| lower == name)
}

/// Known system window classes that may appear fullscreen but are not games.
/// These are used to prevent false-positive game detection for elevated processes
/// whose process name cannot be queried.
const SYSTEM_FULLSCREEN_CLASSES: &[&str] = &[
    "progman",                    // Desktop Program Manager
    "workerw",                    // Desktop worker window
    "shell_traywnd",              // Taskbar
    "shell_secondarytraywnd",     // Secondary monitor taskbar
    "windows.ui.core.corewindow", // UWP system windows (Start menu, Action Center)
    "applicationframewindow",     // UWP app host frame
    "lockapp",                    // Lock screen (Windows 10+)
    "foregroundstaging",          // Window transition staging
    "multitaskingviewframe",      // Alt+Tab / Task View
    "ghost",                      // "Not Responding" ghost window
    "tooltips_class32",           // Tooltip
    "#32769",                     // Desktop
    "xaml_windowedpopupclass",    // XAML popup
];

/// Check whether a window class name belongs to a known system/shell window.
pub fn is_system_window_class(class_name: &str) -> bool {
    let lower = class_name.to_lowercase();
    SYSTEM_FULLSCREEN_CLASSES.iter().any(|&name| lower == name)
}

/// Detect whether the foreground window is covering the entire monitor (fullscreen).
/// Returns `Some((process_name, window_class, is_fullscreen))` or `None` if the
/// foreground window cannot be determined.
pub fn check_foreground_fullscreen() -> Option<(String, String, bool)> {
    // SAFETY: the foreground HWND is checked for null; every mutable pointer targets a
    // correctly sized stack structure or buffer that remains alive for the call.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }

        // Get PID
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));

        let process_name = get_process_path_from_pid(pid)
            .map(|p| get_process_name_from_path(&p))
            .unwrap_or_default();

        // Get window class name (for system window filtering)
        let window_class = {
            let mut buf = [0u16; 256];
            let len = GetClassNameW(hwnd, &mut buf);
            if len > 0 {
                String::from_utf16_lossy(&buf[..len as usize])
            } else {
                String::new()
            }
        };

        // Get window rect
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return Some((process_name, window_class, false));
        }

        // Get monitor info for the window's monitor
        let hmonitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut monitor_info: MONITORINFO = std::mem::zeroed();
        monitor_info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if !GetMonitorInfoW(hmonitor, &mut monitor_info).as_bool() {
            return Some((process_name, window_class, false));
        }
        let mon_rect = monitor_info.rcMonitor;

        // A window is considered fullscreen if it covers the entire monitor
        let is_fullscreen = rect.left <= mon_rect.left
            && rect.top <= mon_rect.top
            && rect.right >= mon_rect.right
            && rect.bottom >= mon_rect.bottom;

        Some((process_name, window_class, is_fullscreen))
    }
}

pub(crate) use crate::windows_platform::process_image_path as get_process_path_from_pid;

/// Extracts the lowercase file name (e.g., "chrome.exe") from a full executable path.
pub fn get_process_name_from_path(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn get_process_command_line(pid: u32) -> Option<String> {
    use sysinfo::{Pid, ProcessRefreshKind, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_process_specifics(
        Pid::from_u32(pid),
        ProcessRefreshKind::new().with_cmd(UpdateKind::Always),
    );
    sys.process(Pid::from_u32(pid)).and_then(|p| {
        let cmd = p.cmd();
        if cmd.is_empty() {
            None
        } else {
            Some(
                cmd.iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase(),
            )
        }
    })
}

pub(crate) fn process_has_privacy_flag(pid: u32) -> bool {
    get_process_command_line(pid).is_some_and(|command| {
        ["--incognito", "-inprivate", "-private", "--private-window"]
            .iter()
            .any(|flag| command.contains(flag))
    })
}

// ==================== Window Exclusion ====================

fn is_window_protected(hwnd_raw: isize) -> bool {
    // SAFETY: `hwnd_raw` was obtained from Windows foreground-window enumeration; the
    // affinity output points to valid stack storage and is not retained.
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let mut affinity: u32 = 0;
        GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != 0
    }
}

fn is_excluded(info: &ActiveWindowInfo, settings: &ExclusionSettings) -> bool {
    let process = if settings.user_excluded_processes.is_empty() {
        String::new()
    } else {
        get_process_path_from_pid(info.pid)
            .map(|p| get_process_name_from_path(&p))
            .unwrap_or_default()
    };
    if usage_window_excluded(info, settings, &process) {
        return true;
    }
    let title_lower = info.title.to_lowercase();
    let browser_keywords = ["edge", "chrome", "firefox", "browser", "浏览器"];
    browser_keywords.iter().any(|bk| title_lower.contains(bk)) && process_has_privacy_flag(info.pid)
}

/// Uses the recorder's cached process identity; never enumerates processes.
pub(crate) fn usage_window_excluded(
    info: &ActiveWindowInfo,
    settings: &ExclusionSettings,
    process: &str,
) -> bool {
    // Empty title
    if info.title.is_empty() {
        return true;
    }

    let title = &info.title;

    // Hardcoded keyword matching (case-sensitive, matching Python behavior)
    for kw in &settings.exclusion_keywords {
        if title.contains(kw.as_str()) {
            return true;
        }
    }

    // Hardcoded title exclusion
    for t in &settings.exclusion_titles {
        if title == t || title.starts_with(t.as_str()) {
            return true;
        }
    }

    // User-defined title exclusion (case-insensitive)
    if user_excludes_title(settings, title) {
        return true;
    }

    // Protected window check
    if settings.ignore_protected_windows && is_window_protected(info.hwnd_raw) {
        return true;
    }

    // User-defined process name exclusion
    settings.user_excluded_processes.contains(process)
}

pub(crate) fn user_excludes_title(settings: &ExclusionSettings, value: &str) -> bool {
    if settings.user_excluded_titles.is_empty() {
        return false;
    }
    let value = value.to_lowercase();
    settings
        .user_excluded_titles
        .iter()
        .any(|rule| !rule.is_empty() && value.contains(rule))
}

// ==================== dHash ====================

type DHash = [u64; 4];

fn compute_dhash(img: &RgbImage, hash_size: u32) -> DHash {
    let gray = image::imageops::grayscale(img);
    let resized = image::imageops::resize(
        &gray,
        hash_size + 1,
        hash_size,
        image::imageops::FilterType::Triangle,
    );

    let mut hash = [0u64; 4];
    let mut bit_index = 0usize;

    for row in 0..hash_size {
        for col in 0..hash_size {
            let left = resized.get_pixel(col, row)[0];
            let right = resized.get_pixel(col + 1, row)[0];
            if left > right {
                let word = bit_index / 64;
                let bit = bit_index % 64;
                hash[word] |= 1u64 << bit;
            }
            bit_index += 1;
        }
    }
    hash
}

fn hamming_distance(a: &DHash, b: &DHash) -> u32 {
    let mut dist = 0u32;
    for i in 0..4 {
        dist += (a[i] ^ b[i]).count_ones();
    }
    dist
}

fn is_redundant(current: &DHash, history: &[DHash], threshold: u32) -> bool {
    for h in history {
        if hamming_distance(current, h) < threshold {
            return true;
        }
    }
    false
}

// ==================== Window Screenshot (DXGI Desktop Duplication) ====================

#[derive(Clone)]
struct CapturedImage {
    jpeg_bytes: Arc<[u8]>,
    width: u32,
    height: u32,
    rgb_image: Arc<RgbImage>,
    observed_at: std::time::Instant,
}

pub(crate) fn encode_rgb_jpeg(image: &RgbImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
    encoder
        .encode(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|error| format!("JPEG encoding failed: {error}"))?;
    Ok(jpeg)
}

fn capture_foreground_window(
    hwnd_raw: isize,
    _rect: &RECT, // Not used strictly because WGC directly captures window
    max_side: u32,
    jpeg_quality: u8,
    wgc_state: &Mutex<Option<WgcCaptureSession>>,
) -> Option<CapturedImage> {
    // SAFETY: the WGC/Direct3D calls below use COM objects owned by the session guard;
    // mapped texture pointers are read only within their reported row pitch and are
    // unmapped before the guard or backing resources can be released.
    unsafe {
        let mut session_guard = wgc_state.lock().unwrap_or_else(|e| e.into_inner());

        let need_create = match session_guard.as_ref() {
            Some(s) => {
                if s.hwnd != hwnd_raw {
                    true
                } else if let Ok(size) = s.item.Size() {
                    size.Width != s.current_size.Width || size.Height != s.current_size.Height
                } else {
                    true
                }
            }
            None => true,
        };

        if need_create {
            let reused_devices = session_guard.as_ref().map(|s| {
                (
                    s.d3d_device.clone(),
                    s.d3d_context.clone(),
                    s.winrt_device.clone(),
                )
            });

            if session_guard.is_some() {
                tracing::info!("WGC: window changed, recreating session");
            }

            // Explicitly drop previous session first so event handlers/pools are torn down.
            *session_guard = None;

            // 1. Reuse existing D3D device/context when possible.
            let (d3d_device, d3d_context, winrt_device) =
                if let Some((d3d_device, d3d_context, winrt_device)) = reused_devices {
                    (d3d_device, d3d_context, winrt_device)
                } else {
                    let mut d3d_device: Option<ID3D11Device> = None;
                    let mut d3d_context: Option<ID3D11DeviceContext> = None;
                    let mut feature_level = D3D_FEATURE_LEVEL_11_0;

                    let hr = D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_HARDWARE,
                        None,
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&[D3D_FEATURE_LEVEL_11_0]),
                        D3D11_SDK_VERSION,
                        Some(&mut d3d_device),
                        Some(&mut feature_level),
                        Some(&mut d3d_context),
                    );

                    if hr.is_err() {
                        tracing::warn!("D3D11CreateDevice failed: {:?}", hr);
                        *session_guard = None;
                        return None;
                    }

                    let d3d_device = d3d_device.unwrap();
                    let d3d_context = d3d_context.unwrap();

                    let dxgi_device: IDXGIDevice = match d3d_device.cast() {
                        Ok(d) => d,
                        Err(e) => {
                            tracing::warn!("Failed to cast D3D11Device to DXGIDevice: {:?}", e);
                            *session_guard = None;
                            return None;
                        }
                    };

                    let inspectable = match CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) {
                        Ok(i) => i,
                        Err(e) => {
                            tracing::warn!("CreateDirect3D11DeviceFromDXGIDevice failed: {:?}", e);
                            *session_guard = None;
                            return None;
                        }
                    };

                    let winrt_device: IDirect3DDevice = match inspectable.cast() {
                        Ok(d) => d,
                        Err(e) => {
                            tracing::warn!(
                                "Failed to cast inspectable to IDirect3DDevice: {:?}",
                                e
                            );
                            *session_guard = None;
                            return None;
                        }
                    };

                    (d3d_device, d3d_context, winrt_device)
                };

            // 2. Create GraphicsCaptureItem
            let interop = match windows::core::factory::<
                GraphicsCaptureItem,
                IGraphicsCaptureItemInterop,
            >() {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("Failed to get IGraphicsCaptureItemInterop: {:?}", e);
                    *session_guard = None;
                    return None;
                }
            };

            let hwnd = HWND(hwnd_raw as *mut _);
            let item: GraphicsCaptureItem = match interop.CreateForWindow(hwnd) {
                Ok(i) => i,
                Err(e) => {
                    tracing::debug!("CreateForWindow failed for hwnd {:?}: {:?}", hwnd_raw, e);
                    *session_guard = None;
                    return None;
                }
            };

            let item_size = match item.Size() {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("Failed to get item Size: {:?}", e);
                    *session_guard = None;
                    return None;
                }
            };

            if item_size.Width <= 0 || item_size.Height <= 0 {
                tracing::debug!("Target window size is 0x0, skipping capture");
                *session_guard = None;
                return None;
            }

            // 3. Create frame pool and session
            let frame_pool = match Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                1,
                item_size,
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("CreateFreeThreaded frame pool failed: {:?}", e);
                    *session_guard = None;
                    return None;
                }
            };

            let session = match frame_pool.CreateCaptureSession(&item) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("CreateCaptureSession failed: {:?}", e);
                    *session_guard = None;
                    return None;
                }
            };

            if let Err(e) = session.SetIsBorderRequired(false) {
                tracing::debug!("Failed to hide capture border (maybe older OS): {:?}", e);
            }
            if let Err(e) = session.SetIsCursorCaptureEnabled(false) {
                tracing::debug!("Failed to hide capture cursor: {:?}", e);
            }

            let (tx, rx) = sync_channel(1);
            let handler = TypedEventHandler::new(
                move |pool: &Option<Direct3D11CaptureFramePool>, _: &Option<IInspectable>| {
                    if let Some(pool) = pool {
                        if let Ok(frame) = pool.TryGetNextFrame() {
                            let _ = tx.try_send(frame);
                        }
                    }
                    Ok(())
                },
            );

            let frame_arrived_token = match frame_pool.FrameArrived(&handler) {
                Ok(token) => token,
                Err(e) => {
                    tracing::warn!("Failed to register FrameArrived event: {:?}", e);
                    *session_guard = None;
                    return None;
                }
            };

            if let Err(e) = session.StartCapture() {
                tracing::warn!("StartCapture failed: {:?}", e);
                let _ = frame_pool.RemoveFrameArrived(frame_arrived_token);
                *session_guard = None;
                return None;
            }

            *session_guard = Some(WgcCaptureSession {
                hwnd: hwnd_raw,
                session,
                frame_pool,
                frame_arrived_token: Some(frame_arrived_token),
                rx,
                d3d_device,
                d3d_context,
                winrt_device,
                item,
                current_size: item_size,
                last_image: None,
            });
        }

        let session = session_guard.as_mut().unwrap();

        // 4. Wait for a frame (up to 500ms)
        let frame = match session
            .rx
            .recv_timeout(std::time::Duration::from_millis(500))
        {
            Ok(f) => f,
            Err(_) => {
                // Timeout means the window hasn't updated its content. Very common.
                // DXGI used to uniformly return the last desktop frame, so we replicate it
                // by returning the cached frame. This helps the fixed-interval polling correctly
                // trigger OCR retries if the scene hasn't visually changed.
                return session.last_image.clone();
            }
        };

        let content_size = match frame.ContentSize() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("Failed to get frame ContentSize: {:?}", e);
                *session_guard = None;
                return None;
            }
        };

        let width = content_size.Width as u32;
        let height = content_size.Height as u32;

        if width == 0 || height == 0 {
            tracing::warn!("WGC frame has 0x0 resolution");
            *session_guard = None;
            return None;
        }

        let surface = match frame.Surface() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("Failed to get frame Surface: {:?}", e);
                *session_guard = None;
                return None;
            }
        };

        let dxgi_interface: IDirect3DDxgiInterfaceAccess = match surface.cast() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(
                    "Failed to cast surface to IDirect3DDxgiInterfaceAccess: {:?}",
                    e
                );
                *session_guard = None;
                return None;
            }
        };

        let source_texture: ID3D11Texture2D = match dxgi_interface.GetInterface() {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("Failed to get ID3D11Texture2D: {:?}", e);
                *session_guard = None;
                return None;
            }
        };

        // 5. Create staging texture to read pixels to CPU
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        source_texture.GetDesc(&mut desc);

        // The canonical pattern to handle window resizing:
        // Verification that ContentSize matches our locally allocated texture bounds.
        // If the window grew or shrunk, ContentSize differs from the Surface (desc) dimension.
        if width != desc.Width || height != desc.Height {
            tracing::info!(
                "WGC: Window content size changed ({}x{} -> {}x{}), invalidating session to force recreation.",
                desc.Width,
                desc.Height,
                width,
                height
            );
            *session_guard = None;
            return None;
        }

        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;

        let mut staging_texture: Option<ID3D11Texture2D> = None;
        if let Err(e) = session
            .d3d_device
            .CreateTexture2D(&desc, None, Some(&mut staging_texture))
        {
            tracing::warn!("Failed to create staging texture: {:?}", e);
            *session_guard = None;
            return None;
        }
        let staging_texture = staging_texture.unwrap();

        // Copy resource from GPU to staging
        session
            .d3d_context
            .CopyResource(&staging_texture, &source_texture);

        // 6. Map and extract pixels
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if let Err(e) =
            session
                .d3d_context
                .Map(&staging_texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        {
            tracing::warn!("Failed to map staging texture: {:?}", e);
            *session_guard = None;
            return None;
        }

        // WGC uses B8G8R8A8 normalized
        let row_pitch = mapped.RowPitch as usize;
        let mut rgb_pixels = Vec::with_capacity((width * height * 3) as usize);
        let raw =
            std::slice::from_raw_parts(mapped.pData as *const u8, row_pitch * height as usize);

        for row in 0..height {
            let row_start = (row as usize) * row_pitch;
            for col in 0..width {
                let offset = row_start + (col as usize) * 4;
                let b = raw[offset];
                let g = raw[offset + 1];
                let r = raw[offset + 2];
                rgb_pixels.push(r);
                rgb_pixels.push(g);
                rgb_pixels.push(b);
            }
        }

        session.d3d_context.Unmap(&staging_texture, 0);

        // 7. Create image and scale if needed
        let rgb_image = match RgbImage::from_raw(width, height, rgb_pixels) {
            Some(img) => img,
            None => {
                tracing::warn!("Failed to create RgbImage from WGC pixels");
                *session_guard = None;
                return None;
            }
        };

        let max_dim = width.max(height);
        let rgb_image = if max_dim > max_side {
            let ratio = max_side as f64 / max_dim as f64;
            let new_w = (width as f64 * ratio) as u32;
            let new_h = (height as f64 * ratio) as u32;
            image::imageops::resize(
                &rgb_image,
                new_w,
                new_h,
                image::imageops::FilterType::Lanczos3,
            )
        } else {
            rgb_image
        };

        let final_w = rgb_image.width();
        let final_h = rgb_image.height();

        // 8. Encode as JPEG
        let jpeg_buf = match encode_rgb_jpeg(&rgb_image, jpeg_quality) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!("{}", error);
                *session_guard = None;
                return None;
            }
        };

        let captured = CapturedImage {
            jpeg_bytes: Arc::from(jpeg_buf),
            width: final_w,
            height: final_h,
            rgb_image: Arc::new(rgb_image),
            observed_at: crate::usage::frame_observed_at(&frame),
        };

        session.last_image = Some(captured.clone());
        Some(captured)
    }
}

// ==================== Process Icon Extraction ====================

mod process_icon;
pub(crate) use process_icon::extract_process_icon_base64;

// ==================== Main Capture Loop ====================

/// Main loop that periodically captures screenshots of the active window,
/// deduplicates via dHash, and dispatches raw RGB frames to the Rust ML worker.
pub async fn run_capture_loop(
    capture_state: Arc<CaptureState>,
    storage: Arc<StorageState>,
    app: tauri::AppHandle,
    session_id: u64,
) {
    tracing::info!("Rust capture loop started");

    let mut last_window_fingerprint: Option<ActiveWindowFingerprint> = None;
    // Use checked_sub to avoid panic when system uptime < 999s (Instant can't go before boot)
    let mut last_capture_time = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(999))
        .unwrap_or(std::time::Instant::now());
    let mut force_first_capture = true;
    let mut history_hashes: Vec<DHash> = Vec::new();
    let mut icon_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut current_process_identity: Option<ProcessIdentity> = None;
    let mut waiting_for_filters = false;
    let office_runtime = app.state::<Arc<OfficeRuntimeState>>().inner().clone();

    // Load config
    let (
        interval_secs,
        polling_rate_ms,
        max_side,
        jpeg_quality,
        dhash_threshold,
        dhash_history_size,
    ) = {
        let config = capture_state
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (
            config.interval_secs,
            config.polling_rate_ms,
            config.max_side,
            config.jpeg_quality,
            config.dhash_threshold,
            config.dhash_history_size,
        )
    };

    let polling_duration = tokio::time::Duration::from_millis(polling_rate_ms);

    loop {
        tokio::time::sleep(polling_duration).await;

        // Check stop
        if capture_state.stopped.load(Ordering::SeqCst) {
            tracing::info!("Capture loop: stop signal received");
            break;
        }

        let power_saving = crate::power::is_saving_power(&app);
        if !capture_state.accepts_frames(true, power_saving) {
            if power_saving {
                capture_state.clear_wgc_session("power_saving");
                // The policy monitor normally stops this loop. If maintenance
                // owns control, stay suspended without hot polling or WGC.
                tokio::time::sleep(crate::power::POLL_INTERVAL).await;
            }
            continue;
        }
        let data_dir = storage
            .data_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Err(error) = capture_state.ensure_exclusion_settings_loaded(&data_dir) {
            if !waiting_for_filters {
                capture_state.clear_wgc_session("capture_filters_unavailable");
                tracing::warn!("Waiting for capture filters: {error}");
                waiting_for_filters = true;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }
        waiting_for_filters = false;

        // Get active window
        let mut window_info = match get_active_window_info() {
            Some(info) => info,
            None => continue,
        };
        let base_window_fingerprint = ActiveWindowFingerprint::new(&window_info, None);

        // Recording the resident panel would replace its preview with itself.
        if crate::tray_panel::is_panel_window(&app, window_info.hwnd_raw) {
            last_window_fingerprint = Some(base_window_fingerprint);
            continue;
        }

        // Exclusion check
        if capture_state
            .with_capture_filters(&data_dir, |settings| !is_excluded(&window_info, settings))
            != Some(true)
        {
            last_window_fingerprint = Some(base_window_fingerprint);
            continue;
        }

        // Process lookup and native child-window fingerprinting are cheap Win32
        // operations. They happen before OCR/dHash early exits so Office document
        // switches are observed even when no screenshot is written.
        let (mut process_path, mut process_name) =
            process_identity_for_window(&window_info, &mut current_process_identity);
        let mut office_context: Option<OfficeCaptureContext> =
            OfficeApplication::from_process_name(&process_name).and_then(|application| {
                office_runtime.observe_window(
                    application,
                    window_info.hwnd_raw as i64,
                    window_info.pid,
                    &window_info.title,
                )
            });
        let mut current_window_fingerprint = ActiveWindowFingerprint::new(
            &window_info,
            office_context
                .as_ref()
                .map(OfficeCaptureContext::document_hwnd),
        );

        // Raw RGB frames are never queued. Keep capture and OCR strictly single-flight.
        let in_flight = capture_state.in_flight_ocr_count.load(Ordering::SeqCst);
        if in_flight > 0 {
            continue;
        }

        let mut should_capture = false;
        let mut scan_reason = "";

        // Focus change detection
        if last_window_fingerprint.as_ref() != Some(&current_window_fingerprint) {
            should_capture = true;
            scan_reason = "focus_change";
        }
        // Interval trigger
        else if force_first_capture || last_capture_time.elapsed().as_secs() >= interval_secs {
            should_capture = true;
            scan_reason = "interval";
        }

        if !should_capture {
            last_window_fingerprint = Some(current_window_fingerprint);
            continue;
        }

        force_first_capture = false;

        // Focus change: wait for window to stabilize
        if scan_reason == "focus_change" {
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

            // Re-check that we haven't been stopped/paused during the wait
            if capture_state.stopped.load(Ordering::SeqCst) {
                break;
            }
            if !capture_state.accepts_frames(true, crate::power::is_saving_power(&app)) {
                continue;
            }

            // Never capture with the pre-sleep HWND/title. If focus or document
            // title changed during stabilization, let the next poll establish a
            // fresh 500 ms stable interval and observation generation.
            let stabilized = match get_active_window_info() {
                Some(info) => info,
                None => continue,
            };
            if !current_window_fingerprint.matches_window_info(&stabilized) {
                continue;
            }
            if capture_state
                .with_capture_filters(&data_dir, |settings| !is_excluded(&stabilized, settings))
                != Some(true)
            {
                last_window_fingerprint = Some(current_window_fingerprint);
                continue;
            }
            window_info = stabilized;
            (process_path, process_name) =
                process_identity_for_window(&window_info, &mut current_process_identity);
            let stabilized_office_context = OfficeApplication::from_process_name(&process_name)
                .and_then(|application| {
                    office_runtime.observe_window(
                        application,
                        window_info.hwnd_raw as i64,
                        window_info.pid,
                        &window_info.title,
                    )
                });
            let stabilized_window_fingerprint = ActiveWindowFingerprint::new(
                &window_info,
                stabilized_office_context
                    .as_ref()
                    .map(OfficeCaptureContext::document_hwnd),
            );
            if stabilized_window_fingerprint != current_window_fingerprint {
                continue;
            }
            office_context = stabilized_office_context;
            current_window_fingerprint = stabilized_window_fingerprint;
        }

        if !capture_state.accepts_frames(true, crate::power::is_saving_power(&app)) {
            continue;
        }
        // Capture screenshot
        let captured = match capture_foreground_window(
            window_info.hwnd_raw,
            &window_info.rect,
            max_side,
            jpeg_quality,
            &capture_state.wgc_state,
        ) {
            Some(c) => c,
            None => {
                last_window_fingerprint = Some(current_window_fingerprint);
                continue;
            }
        };

        // dHash dedup
        if let Some(usage) = app.try_state::<Arc<crate::usage::UsageRuntime>>() {
            usage.observe_normal(
                window_info.hwnd_raw,
                window_info.pid,
                &captured.rgb_image,
                captured.observed_at,
            );
        }
        let current_hash = compute_dhash(&captured.rgb_image, 16);
        let preserve_office_context = scan_reason == "focus_change"
            && current_window_fingerprint.office_document_hwnd.is_some();
        if !preserve_office_context && is_redundant(&current_hash, &history_hashes, dhash_threshold)
        {
            last_capture_time = std::time::Instant::now();
            last_window_fingerprint = Some(current_window_fingerprint);
            continue;
        }

        // Update history
        history_hashes.push(current_hash);
        if history_hashes.len() > dhash_history_size {
            history_hashes.remove(0);
        }

        // Route to a registered browser-extension session (matched by the
        // foreground window's PID) when extension enhancement is enabled.
        // The extension captures with richer metadata (URL, title, favicon,
        // links). If no session matches or the request fails, fall through
        // to the normal capture path — never skip a frame on a guess.
        if let Some(session) =
            crate::reverse_ipc::find_nmh_session_for_pid(window_info.pid, &process_path)
        {
            tracing::debug!(
                "Requesting extension capture from {} (pid {})",
                session.browser_exe_name,
                session.browser_pid
            );
            match crate::reverse_ipc::request_extension_capture_session(
                &session,
                &window_info,
                session_id,
                storage.db_generation(),
            )
            .await
            {
                Ok(()) => {
                    // Extension confirmed it received the capture request;
                    // skip normal capture for this frame.
                    last_capture_time = std::time::Instant::now();
                    last_window_fingerprint = Some(current_window_fingerprint);
                    continue;
                }
                Err(e) => {
                    // Session dropped by request_extension_capture_session;
                    // fall back to normal capture path.
                    tracing::warn!(
                        "Extension capture via {} failed, falling back to normal capture: {}",
                        session.browser_exe_name,
                        e
                    );
                    if !get_active_window_info().is_some_and(|current| {
                        current.hwnd_raw == window_info.hwnd_raw
                            && current.pid == window_info.pid
                            && current.title == window_info.title
                    }) {
                        continue;
                    }
                }
            }
        }

        // Get/cache process icon
        let process_icon = if !process_path.is_empty() {
            if let Some(cached) = icon_cache.get(&process_path) {
                cached.clone()
            } else {
                let icon = extract_process_icon_base64(&process_path);
                icon_cache.insert(process_path.clone(), icon.clone());
                icon
            }
        } else {
            None
        };

        // Compute image hash (MD5)
        let image_hash = current_window_fingerprint.storage_image_hash(&captured.jpeg_bytes);

        let ts_str = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();

        let mut s = std::collections::hash_map::DefaultHasher::new();

        let window_title = &window_info.title.chars().take(50).collect::<String>();

        // Hash the combination of window title for identity and privacy protection
        std::hash::Hash::hash(&window_title, &mut s);

        let title_hash = std::hash::Hasher::finish(&s);

        tracing::info!(
            "[{}] Captured ({}): {} bytes, {}x{} - {} ({})",
            ts_str,
            scan_reason,
            captured.jpeg_bytes.len(),
            captured.width,
            captured.height,
            &title_hash,
            &process_name
        );

        // Build metadata
        let metadata = serde_json::json!({
            "monitor": {
                "left": window_info.rect.left,
                "top": window_info.rect.top,
                "width": window_info.rect.right - window_info.rect.left,
                "height": window_info.rect.bottom - window_info.rect.top,
            },
            "process_path": process_path,
            "process_icon": process_icon,
            "timestamp": ts_str,
        });

        // Native capture and extension round trips can span a power change.
        // Do not persist a frame after its capture policy has been revoked.
        if !capture_state.accepts_frames(true, crate::power::is_saving_power(&app)) {
            continue;
        }
        if capture_state.with_capture_filters(&data_dir, |settings| {
            !usage_window_excluded(&window_info, settings, &process_name)
        }) != Some(true)
        {
            continue;
        }
        let Some(ocr_slot) = capture_state.try_reserve_ocr_slot() else {
            tracing::debug!(
                "OCR slot was claimed while capture was being prepared; dropping frame"
            );
            last_capture_time = std::time::Instant::now();
            last_window_fingerprint = Some(current_window_fingerprint);
            continue;
        };

        // Save screenshot temp (directly, no IPC needed)
        let save_request = SaveScreenshotRequest {
            image_data: String::new(),
            image_hash: image_hash.clone(),
            width: captured.width as i32,
            height: captured.height as i32,
            window_title: Some(window_info.title.clone()),
            process_name: Some(process_name.clone()),
            metadata: Some(metadata.clone()),
            ocr_results: None,
            source: Some("capture".to_string()),
            page_url: None,
            page_icon: None,
            visible_links: None,
        };

        // Read before the row is written, and again in `associate_screenshot`
        // after it. Two equal readings mean no database swap happened around
        // the insert, which is what makes the returned id attributable to the
        // database that is open now.
        let db_generation_before_save = storage.db_generation();
        let screenshot_id =
            match storage.save_screenshot_temp_bytes(&save_request, &captured.jpeg_bytes) {
                Ok(resp) => {
                    if resp.status == "duplicate" {
                        tracing::debug!("Duplicate screenshot, skipping OCR");
                        last_capture_time = std::time::Instant::now();
                        last_window_fingerprint = Some(current_window_fingerprint);
                        continue;
                    }
                    match resp.screenshot_id {
                        Some(id) => id,
                        None => {
                            tracing::error!("save_screenshot_temp_bytes returned no ID");
                            last_capture_time = std::time::Instant::now();
                            last_window_fingerprint = Some(current_window_fingerprint);
                            continue;
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("save_screenshot_temp_bytes failed: {}", e);
                    last_capture_time = std::time::Instant::now();
                    last_window_fingerprint = Some(current_window_fingerprint);
                    continue;
                }
            };
        crate::tray_panel::records_changed(&app);
        if let Some(context) = office_context {
            office_runtime.associate_screenshot(
                app.clone(),
                storage.clone(),
                screenshot_id,
                context,
                db_generation_before_save,
            );
        }
        capture_state
            .startup_pending_cleanup_cancelled
            .store(true, Ordering::SeqCst);

        // Spawn async OCR task
        let storage_clone = storage.clone();
        let capture_state_clone = capture_state.clone();
        let rgb_image = captured.rgb_image.clone();
        let image_hash_clone = image_hash.clone();
        let window_title_clone = window_info.title.clone();
        let process_name_clone = process_name.clone();
        let timestamp_ms = chrono::Utc::now().timestamp_millis();
        let app_clone = app.clone();

        let ocr_guard = ocr_slot.into_task_guard();
        tokio::spawn(async move {
            let _ocr_guard = ocr_guard;
            process_ocr_async(
                &app_clone,
                storage_clone,
                capture_state_clone,
                screenshot_id,
                rgb_image,
                image_hash_clone,
                window_title_clone,
                process_name_clone,
                timestamp_ms,
            )
            .await;
        });

        last_capture_time = std::time::Instant::now();
        last_window_fingerprint = Some(current_window_fingerprint);
    }

    capture_state.clear_wgc_session("capture_loop_ended");
    tracing::info!("Rust capture loop ended");
}

#[expect(
    clippy::too_many_arguments,
    reason = "The handoff carries the capture identity and its owned image and state."
)]
async fn process_ocr_async(
    app: &tauri::AppHandle,
    storage: Arc<StorageState>,
    capture_state: Arc<CaptureState>,
    screenshot_id: i64,
    rgb_image: Arc<RgbImage>,
    image_hash: String,
    window_title: String,
    process_name: String,
    timestamp_ms: i64,
) {
    const OCR_ASYNC_WARN_MS: u128 = 60_000;
    let in_flight_after_inc = capture_state.in_flight_ocr_count.load(Ordering::SeqCst);

    let task_started = std::time::Instant::now();
    let route = OcrRouteConfig::from_app(app);
    let initial_engine = "rust";
    let initial_provider = if route.use_directml {
        "directml"
    } else {
        "cpu"
    };
    if let Err(error) = storage.set_ocr_status(
        screenshot_id,
        "running",
        Some(initial_engine),
        Some("ppocrv5-ch-mobile"),
        Some(initial_provider),
        None,
        None,
    ) {
        tracing::warn!(
            "Failed to mark OCR running for {}: {}",
            screenshot_id,
            error
        );
    }
    tracing::debug!(
        "[DIAG:CAPTURE] process_ocr_async start screenshot_id={} in_flight={} process={}",
        screenshot_id,
        in_flight_after_inc,
        process_name
    );

    let timeout_secs = if capture_state
        .ocr_cold_start_pending
        .swap(false, Ordering::SeqCst)
    {
        180
    } else {
        capture_state.ocr_timeout_secs.load(Ordering::SeqCst).max(1)
    };

    let result = process_ocr_inner(
        app,
        &storage,
        screenshot_id,
        rgb_image,
        &image_hash,
        &window_title,
        &process_name,
        timestamp_ms,
        timeout_secs,
        route,
    )
    .await;

    if let Err(e) = result {
        if e == crate::power::POWER_SAVING_ACTIVE {
            tracing::info!("OCR interrupted by power saving for screenshot {screenshot_id}");
        } else {
            crate::ml_runtime::schedule_ocr_model_health_notification(app.clone());
            tracing::error!(
                "OCR processing failed for screenshot {}: {}",
                screenshot_id,
                e
            );
        }
        // OCR failure must never delete an already captured screenshot. Commit
        // it without OCR rows; the persistent OCR status is updated separately.
        if let Err(commit_err) = storage.commit_screenshot(screenshot_id, None, None, None) {
            tracing::error!(
                "Failed to preserve screenshot {} after OCR failure: {}",
                screenshot_id,
                commit_err
            );
        }
        let _ = storage.set_ocr_status(
            screenshot_id,
            "failed",
            Some(initial_engine),
            Some("ppocrv5-ch-mobile"),
            Some(initial_provider),
            Some(&e),
            Some(task_started.elapsed().as_secs_f64() * 1000.0),
        );
    }

    let total_ms = task_started.elapsed().as_millis();
    let in_flight_after = capture_state.in_flight_ocr_count.load(Ordering::SeqCst);
    if total_ms >= OCR_ASYNC_WARN_MS {
        tracing::warn!(
            "[DIAG:CAPTURE] process_ocr_async slow screenshot_id={} total={}ms in_flight_after={}",
            screenshot_id,
            total_ms,
            in_flight_after
        );
    } else {
        tracing::debug!(
            "[DIAG:CAPTURE] process_ocr_async end screenshot_id={} total={}ms in_flight_after={}",
            screenshot_id,
            total_ms,
            in_flight_after
        );
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OcrRouteConfig {
    pub(crate) use_directml: bool,
}

impl OcrRouteConfig {
    pub(crate) fn from_app(app: &tauri::AppHandle) -> Self {
        let configured = crate::registry_config::get_bool("use_dml").unwrap_or(false);
        Self {
            use_directml: app.state::<MonitorState>().allows_directml(configured),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The OCR boundary carries capture metadata and the selected execution route."
)]
pub(crate) async fn process_ocr_inner(
    app: &tauri::AppHandle,
    storage: &StorageState,
    screenshot_id: i64,
    rgb_image: Arc<RgbImage>,
    image_hash: &str,
    window_title: &str,
    process_name: &str,
    timestamp_ms: i64,
    timeout_secs: u32,
    route: OcrRouteConfig,
) -> Result<(), String> {
    // Re-check suppression at the request boundary in case game mode changed
    // after the capture task read its initial route.
    let use_directml = app
        .state::<MonitorState>()
        .allows_directml(route.use_directml);
    tracing::info!(
        "[ML:ROUTER] Raw RGB Rust OCR selected screenshot_id={} directml={} dimensions={}x{} bytes={} timeout_secs={}",
        screenshot_id,
        use_directml,
        rgb_image.width(),
        rgb_image.height(),
        rgb_image.as_raw().len(),
        timeout_secs
    );
    let ml_state = app
        .state::<Arc<crate::ml_runtime::MlRuntimeState>>()
        .inner()
        .clone();
    // Kept past the OCR call for the CLIP pre-resize below, which needs the
    // decrypted pixels and is the reason capture-side CLIP indexing works with
    // the session locked. Cloning an `Arc` here costs a refcount, not a frame.
    let clip_pixels = rgb_image.clone();
    let output = ml_state
        .run_ocr(
            app.clone(),
            rgb_image,
            std::time::Duration::from_secs(timeout_secs as u64),
            use_directml,
        )
        .await?;
    let ocr_results = convert_ml_ocr_blocks(output.blocks)?;
    tracing::info!(
        "[ML:ROUTER] Rust OCR commit screenshot_id={} blocks={} prepare_ms={:.1} model_ms={:.1} worker_total_ms={:.1}",
        screenshot_id,
        ocr_results.len(),
        output.timings.image_prepare_ms,
        output.timings.model_total_ms,
        output.timings.request_total_ms
    );
    storage.commit_screenshot(screenshot_id, Some(&ocr_results), None, None)?;
    if let Err(error) = storage.set_ocr_status(
        screenshot_id,
        "completed",
        Some("rust"),
        Some("ppocrv5-ch-mobile"),
        Some(if use_directml { "directml" } else { "cpu" }),
        None,
        Some(output.timings.request_total_ms),
    ) {
        tracing::warn!(
            "Rust OCR data was committed but completion status update failed screenshot_id={}: {}",
            screenshot_id,
            error
        );
        // Preserve the recovery path when recording the OCR telemetry failed.
        if let Err(error) = storage.set_ocr_postprocess_status(screenshot_id, "pending", None) {
            tracing::warn!(
                "Postprocess initialization failed screenshot_id={screenshot_id}: {error}"
            );
        }
    }
    finish_ocr_processing(
        app,
        storage,
        screenshot_id,
        clip_pixels,
        image_hash,
        window_title,
        process_name,
        timestamp_ms,
        &ocr_results,
        storage.db_generation(),
    )
    .await
}

/// Reuse capture's durable indexing and protected-processing path after an edit.
#[expect(
    clippy::too_many_arguments,
    reason = "Carries the original capture identity and new OCR evidence."
)]
pub(crate) async fn finish_ocr_processing(
    app: &tauri::AppHandle,
    storage: &StorageState,
    screenshot_id: i64,
    clip_pixels: Arc<RgbImage>,
    image_hash: &str,
    window_title: &str,
    process_name: &str,
    timestamp_ms: i64,
    ocr_results: &[OcrResultInput],
    expected_generation: u64,
) -> Result<(), String> {
    let runtime = app
        .state::<Arc<crate::screenshot_editor::ScreenshotEditRuntime>>()
        .inner()
        .clone();
    let gate = runtime.snapshot_gate(screenshot_id);
    let _publication = gate.lock().await;
    let _archive = storage.background_db_read();
    if storage.db_generation() != expected_generation
        || !storage.screenshot_image_is_current(screenshot_id, image_hash)?
    {
        return Ok(());
    }
    // M2.5 step 5: record the semantic-index debt now, encode it later. The
    // ledger row is what makes a missed capture observable; the encoding itself
    // is idle-gated in `minilm_index`. A failure here is repaired by that
    // worker's reconciliation pass, so it must not fail the OCR commit.
    let joined_ocr = ocr_results
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if let Err(error) = crate::minilm_index::enqueue_captured_input(
        storage,
        screenshot_id,
        process_name,
        window_title,
        &joined_ocr,
    ) {
        tracing::warn!(
            "[SEMANTIC:INDEX] enqueue failed screenshot_id={}: {}",
            screenshot_id,
            error
        );
    }
    // M2.5 step 8: the same debt for the CLIP image index. Keyed by image hash
    // rather than screenshot id, because that is what the Chroma collection this
    // replaces was keyed by and what the migrated rows already carry.
    //
    // Corpus membership is the `ocr_text.strip()` rule, answered from the
    // results still in hand. Reading it back would decrypt, and a capture taken
    // while the app is locked would then never get a ledger row at all.
    let has_ocr_text = ocr_results
        .iter()
        .any(|result| !result.text.trim().is_empty());
    let stage_storage = app.state::<Arc<StorageState>>().inner().clone();
    let stage_pixels = clip_pixels.clone();
    let stage_hash = image_hash.to_string();
    let stage_title = window_title.to_string();
    let stage_process = process_name.to_string();
    let stage_blocks = crate::processing_stage::recap::CaptureEvidence::from_blocks(ocr_results);
    let stage_app = app.clone();
    let staged = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if !stage_storage.background_processing_enabled() {
            return Ok(false);
        }
        if stage_storage.processing_stage.status().reason.is_none()
            && !stage_storage.processing_stage.available()
        {
            let _ = stage_storage.processing_stage.refresh();
        }
        if !stage_storage.processing_stage.available() {
            return Ok(false);
        }
        let (mut input, mut consumers) = crate::processing_stage::captured_input(
            screenshot_id,
            &stage_storage,
            &stage_hash,
            &stage_title,
            &stage_process,
            timestamp_ms,
            joined_ocr,
            &stage_pixels,
        )?;
        if let Some(config) = stage_storage
            .processing_stage
            .get_recap::<crate::processing_stage::recap::RecapConfig>(
            &stage_storage,
            "config",
        )? {
            if config.settings.enabled {
                let mut recap = stage_blocks;
                recap.date = chrono::DateTime::from_timestamp_millis(timestamp_ms)
                    .ok_or("RECAP_INVALID_DATE")?
                    .with_timezone(&chrono::Local)
                    .date_naive()
                    .to_string();
                let (start, end) = crate::ai::recap::day_bounds(&recap.date)?;
                stage_storage.recap_day_revision(
                    &recap.date,
                    start,
                    end,
                    &crate::ai::recap::PrivacyFingerprint::new(
                        stage_app
                            .state::<Arc<crate::sensitive_filter::SensitiveFilterState>>()
                            .get_config(),
                    )?,
                )?;
                if stage_storage.is_silent_read_authorized() {
                    recap.page_url = stage_storage
                        .recap_page_url(screenshot_id)
                        .unwrap_or_default();
                    recap.document_identity = stage_storage
                        .get_screenshot_document_ref(screenshot_id)
                        .ok()
                        .flatten()
                        .map(|d| {
                            crate::ai::recap::digest(
                                d.locator.as_deref().unwrap_or(&d.display_name),
                            )
                        })
                        .unwrap_or_default();
                }
                input.recap = Some(recap);
                consumers |= carbonpaper_app_bound::protocol::Consumer::Recap.bit();
            }
        }
        stage_storage
            .processing_stage
            .stage(screenshot_id, input, consumers)
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));
    let staged = match staged {
        Ok(staged) => staged,
        Err(error) => {
            tracing::warn!(
                "[APP_BOUND] capture input staging deferred screenshot_id={} code={}",
                screenshot_id,
                error
            );
            false
        }
    };
    if has_ocr_text && !staged {
        // Resize to the CLIP input while the plaintext is still here, so the
        // encode never has to read the encrypted file back. Blocking because
        // the resize is real CPU work — roughly 0.25 s per source megapixel —
        // and awaited so the prepared pixels are in place before the ledger row
        // that advertises them. The model inference stays idle-gated in
        // `clip_index`; this is only the preprocessing it would have paid.
        let hash = image_hash.to_string();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            crate::clip_index::remember_captured_pixels(screenshot_id, &hash, &clip_pixels);
        })
        .await
        {
            tracing::warn!(
                "[CLIP:INDEX] pre-resize failed screenshot_id={}: {}",
                screenshot_id,
                error
            );
        }
    }
    if let Err(error) =
        crate::clip_index::enqueue_captured_screenshot(storage, image_hash, has_ocr_text)
    {
        tracing::warn!(
            "[CLIP:INDEX] enqueue failed screenshot_id={}: {}",
            screenshot_id,
            error
        );
    }
    if let Some(scheduler) =
        app.try_state::<Arc<crate::background_scheduler::BackgroundSchedulerState>>()
    {
        // Smart Cluster retrieval consumes the automatically indexed text.
        let semantic_consumers =
            crate::registry_config::get_bool("smart_cluster_enabled").unwrap_or(false);
        if semantic_consumers {
            let _ = scheduler.enqueue(
                app,
                crate::background_scheduler::BackgroundTaskKind::SemanticIndex,
                false,
            );
        }
        // Empty OCR sources already have a terminal exclusion. Don't
        // enqueue an empty slice and write scheduler state for that frame.
        if has_ocr_text {
            let _ = scheduler.enqueue(
                app,
                crate::background_scheduler::BackgroundTaskKind::ClipIndex,
                false,
            );
        }
    }
    if staged {
        return Ok(());
    }
    match enqueue_ocr_postprocess(
        app,
        screenshot_id,
        image_hash,
        window_title,
        process_name,
        timestamp_ms,
        ocr_results,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            // The durable pending row will be retried; backpressure is not an
            // inference failure and must not spend its retry budget.
        }
        Err(error) => {
            let _ = storage.record_ocr_postprocess_retry(screenshot_id, &error);
            tracing::warn!(
                "[ML:POSTPROCESS] Rust OCR saved but postprocess enqueue failed screenshot_id={}: {}",
                screenshot_id,
                error
            );
        }
    }

    Ok(())
}

pub(crate) fn convert_ml_ocr_blocks(
    blocks: Vec<crate::ml_protocol::MlOcrBlock>,
) -> Result<Vec<OcrResultInput>, String> {
    const MAX_BLOCKS: usize = 10_000;
    const MAX_TEXT_CHARS: usize = 16_384;
    if blocks.len() > MAX_BLOCKS {
        return Err(format!(
            "Rust OCR returned too many blocks: {}",
            blocks.len()
        ));
    }
    let mut results = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.into_iter().enumerate() {
        if block.text.chars().count() > MAX_TEXT_CHARS {
            tracing::warn!("[ML:OCR] dropping oversized text block index={}", index);
            continue;
        }
        if !block.confidence.is_finite()
            || block
                .points
                .iter()
                .flatten()
                .any(|coordinate| !coordinate.is_finite())
        {
            tracing::warn!("[ML:OCR] dropping non-finite OCR block index={}", index);
            continue;
        }
        results.push(OcrResultInput {
            text_layout: block
                .text_layout
                .filter(|layout| crate::ocr_layout::validate(&block.text, layout).is_ok()),
            text: block.text,
            confidence: block.confidence.clamp(0.0, 1.0) as f64,
            box_coords: block
                .points
                .into_iter()
                .map(|point| vec![point[0] as f64, point[1] as f64])
                .collect(),
        });
    }
    Ok(results)
}

pub(crate) async fn enqueue_ocr_postprocess(
    app: &tauri::AppHandle,
    screenshot_id: i64,
    _image_hash: &str,
    window_title: &str,
    process_name: &str,
    _timestamp_ms: i64,
    ocr_results: &[OcrResultInput],
) -> Result<bool, String> {
    let input = crate::classification::scoring::Input {
        title: window_title.to_string(),
        process_name: process_name.to_string(),
        ocr_text: ocr_results
            .iter()
            .map(|result| result.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    };
    crate::classification::enqueue_capture(app, screenshot_id, input)
}

// ==================== Utility ====================

pub(crate) fn md5_hash(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    let mut hasher = Md5::new();
    hasher.update(data);
    let result = hasher.finalize();
    hex::encode(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_filter_files_are_reloaded_before_capture_and_native_edits() {
        let directory = tempfile::tempdir().unwrap();
        let state = CaptureState::new();
        state
            .update_exclusion_settings(directory.path(), Some(vec!["code.exe".into()]), None, None)
            .unwrap();
        let restored = serde_json::json!({ "processes": ["chrome.exe"], "titles": ["private"], "ignore_protected": false });
        std::fs::write(
            directory.path().join("monitor_filters.json"),
            restored.to_string(),
        )
        .unwrap();
        state
            .refresh_exclusion_settings(directory.path(), || true)
            .unwrap();
        assert!(state
            .exclusion_settings
            .lock()
            .unwrap()
            .user_excluded_processes
            .contains("chrome.exe"));
        assert!(!state
            .exclusion_settings
            .lock()
            .unwrap()
            .user_excluded_processes
            .contains("code.exe"));
        state
            .toggle_process_exclusion(directory.path(), "obsidian.exe")
            .unwrap();
        let saved = state
            .saved_exclusion_settings(directory.path())
            .unwrap()
            .unwrap();
        assert_eq!(
            saved["processes"],
            serde_json::json!(["chrome.exe", "obsidian.exe"])
        );
        assert_eq!(saved["titles"], serde_json::json!(["private"]));
        assert_eq!(saved["ignore_protected"], false);
        assert!(state
            .refresh_exclusion_settings(directory.path(), || false)
            .is_err());
        assert_eq!(
            state
                .saved_exclusion_settings(directory.path())
                .unwrap()
                .unwrap(),
            saved
        );
    }

    #[test]
    fn tray_exclusion_preserves_other_rules_and_survives_a_capture_restart() {
        let directory = tempfile::tempdir().unwrap();
        let state = CaptureState::new();
        state
            .update_exclusion_settings(
                directory.path(),
                Some(vec!["code".into()]),
                Some(vec!["private".into()]),
                Some(false),
            )
            .unwrap();
        state
            .toggle_process_exclusion(directory.path(), " chrome ")
            .unwrap();
        state
            .refresh_exclusion_settings(directory.path(), || true)
            .unwrap();
        let reopened = CaptureState::new();
        let saved = reopened
            .saved_exclusion_settings(directory.path())
            .unwrap()
            .unwrap();
        assert_eq!(saved["processes"], serde_json::json!(["chrome", "code"]));
        assert_eq!(saved["titles"], serde_json::json!(["private"]));
        assert_eq!(saved["ignore_protected"], false);
        reopened
            .toggle_process_exclusion(directory.path(), "chrome")
            .unwrap();
        assert_eq!(
            reopened
                .saved_exclusion_settings(directory.path())
                .unwrap()
                .unwrap()["processes"],
            serde_json::json!(["code"])
        );
    }

    #[test]
    fn malformed_saved_rules_block_capture_until_the_file_is_readable() {
        let directory = tempfile::tempdir().unwrap();
        let state = CaptureState::new();
        let path = directory.path().join("monitor_filters.json");
        for invalid in [
            r#"{"titles": ["private"],"#,
            r#"{"titles": "private"}"#,
            r#"["private"]"#,
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(state
                .ensure_exclusion_settings_loaded(directory.path())
                .is_err());
            assert_eq!(state.with_capture_filters(directory.path(), |_| true), None);
        }
        std::fs::write(&path, r#"{"titles":["Private"]}"#).unwrap();
        state
            .ensure_exclusion_settings_loaded(directory.path())
            .unwrap();
        assert_eq!(
            state.with_capture_filters(directory.path(), |settings| {
                user_excludes_title(settings, "Private page")
            }),
            Some(true)
        );

        std::fs::write(&path, r#"{"ignore_protected": 1}"#).unwrap();
        assert!(state
            .refresh_exclusion_settings(directory.path(), || true)
            .is_err());
        assert_eq!(state.with_capture_filters(directory.path(), |_| true), None);
    }

    #[test]
    fn a_failed_tray_filter_save_keeps_the_previous_memory_and_file_state() {
        let directory = tempfile::tempdir().unwrap();
        let state = CaptureState::new();
        state
            .update_exclusion_settings(directory.path(), Some(vec!["code".into()]), None, None)
            .unwrap();
        std::fs::create_dir(directory.path().join("monitor_filters.json.tmp")).unwrap();
        assert!(state
            .toggle_process_exclusion(directory.path(), "chrome")
            .is_err());
        assert!(!state
            .exclusion_settings
            .lock()
            .unwrap()
            .user_excluded_processes
            .contains("chrome"));
        let reopened = CaptureState::new();
        assert_eq!(
            reopened
                .saved_exclusion_settings(directory.path())
                .unwrap()
                .unwrap()["processes"],
            serde_json::json!(["code"])
        );
    }

    #[test]
    fn capture_and_extension_frames_obey_all_pause_reasons() {
        let state = CaptureState::new();
        assert!(!state.accepts_frames(false, false));
        assert!(!state.accepts_frames(true, true));
        assert!(state.accepts_frames(true, false));
        for flag in [
            &state.stopped,
            &state.paused,
            &state.game_mode_capture_paused,
        ] {
            flag.store(true, Ordering::SeqCst);
            assert!(!state.accepts_frames(true, false));
            flag.store(false, Ordering::SeqCst);
        }
        assert!(state.accepts_frames(true, false));
    }

    #[test]
    fn office_document_hwnd_participates_in_focus_fingerprint() {
        let window = ActiveWindowInfo {
            hwnd_raw: 100,
            title: "Roadmap - PowerPoint".to_string(),
            title_at_limit: false,
            rect: RECT::default(),
            pid: 200,
        };
        let first = ActiveWindowFingerprint::new(&window, Some(300));
        let second = ActiveWindowFingerprint::new(&window, Some(301));

        assert!(first.matches_window_info(&window));
        assert_ne!(first, second);
    }

    #[test]
    fn office_storage_hash_scopes_identical_frames_to_document_windows() {
        let window = ActiveWindowInfo {
            hwnd_raw: 100,
            title: "Roadmap - PowerPoint".to_string(),
            title_at_limit: false,
            rect: RECT::default(),
            pid: 200,
        };
        let first = ActiveWindowFingerprint::new(&window, Some(300));
        let same = ActiveWindowFingerprint::new(&window, Some(300));
        let other = ActiveWindowFingerprint::new(&window, Some(301));
        let bytes = b"same pixels";

        assert_eq!(
            first.storage_image_hash(bytes),
            same.storage_image_hash(bytes)
        );
        assert_ne!(
            first.storage_image_hash(bytes),
            other.storage_image_hash(bytes)
        );
        assert_eq!(
            ActiveWindowFingerprint::new(&window, None).storage_image_hash(bytes),
            md5_hash(bytes)
        );
    }

    #[test]
    fn non_office_title_changes_do_not_trigger_focus_identity_changes() {
        let first_window = ActiveWindowInfo {
            hwnd_raw: 100,
            title: "Terminal - bash".to_string(),
            title_at_limit: false,
            rect: RECT::default(),
            pid: 200,
        };
        let second_window = ActiveWindowInfo {
            hwnd_raw: first_window.hwnd_raw,
            title: "Terminal - cargo test".to_string(),
            title_at_limit: false,
            rect: RECT::default(),
            pid: first_window.pid,
        };

        assert_eq!(
            ActiveWindowFingerprint::new(&first_window, None),
            ActiveWindowFingerprint::new(&second_window, None)
        );
        assert!(
            ActiveWindowFingerprint::new(&first_window, None).matches_window_info(&second_window)
        );
    }

    #[test]
    fn failed_process_identity_lookup_retries_and_window_changes_invalidate() {
        let window = ActiveWindowInfo {
            hwnd_raw: 100,
            title: "Document1 - Word".to_string(),
            title_at_limit: false,
            rect: RECT::default(),
            pid: 200,
        };
        let recent_failure = ProcessIdentity {
            pid: window.pid,
            hwnd_raw: window.hwnd_raw,
            path: String::new(),
            name: String::new(),
            refreshed_at: std::time::Instant::now(),
        };
        assert!(!recent_failure.should_refresh(&window));

        let expired_failure = ProcessIdentity {
            refreshed_at: std::time::Instant::now()
                .checked_sub(PROCESS_IDENTITY_FAILURE_TTL)
                .unwrap(),
            ..recent_failure
        };
        assert!(expired_failure.should_refresh(&window));

        let replacement_window = ActiveWindowInfo {
            hwnd_raw: 101,
            ..window
        };
        assert!(expired_failure.should_refresh(&replacement_window));
    }

    #[test]
    fn hamming_distance_counts_bits_across_every_word() {
        for (label, left, right, expected) in [
            ("identical", [0; 4], [0; 4], 0),
            ("all bits", [0; 4], [u64::MAX; 4], 256),
            ("low bit", [0; 4], [1, 0, 0, 0], 1),
            ("last word", [0; 4], [0, 0, 0, 1 << 63], 1),
            ("mixed", [1, 2, 4, 8], [3, 2, 0, 8], 2),
        ] {
            assert_eq!(hamming_distance(&left, &right), expected, "{label}");
            assert_eq!(
                hamming_distance(&right, &left),
                expected,
                "{label}: symmetry"
            );
        }
    }

    #[test]
    fn process_paths_resolve_to_normalized_names() {
        for (path, expected) in [
            (r"C:\Program Files\app.exe", "app.exe"),
            ("", ""),
            ("notepad.exe", "notepad.exe"),
            (r"C:\Windows\System32\Notepad.EXE", "notepad.exe"),
        ] {
            assert_eq!(get_process_name_from_path(path), expected, "{path}");
        }
    }

    #[test]
    fn image_hash_uses_the_persisted_lowercase_md5_format() {
        for (input, expected) in [
            (b"hello".as_slice(), "5d41402abc4b2a76b9719d911017c592"),
            (b"".as_slice(), "d41d8cd98f00b204e9800998ecf8427e"),
        ] {
            assert_eq!(md5_hash(input), expected, "input={input:?}");
        }
    }

    #[test]
    fn dhash_distinguishes_gradient_direction_from_uniform_images() {
        for size in [8, 16] {
            for value in [0, 127, 255] {
                let image = RgbImage::from_pixel(size + 1, size, image::Rgb([value; 3]));
                assert_eq!(
                    compute_dhash(&image, size),
                    [0; 4],
                    "uniform {value}, size {size}"
                );
            }
            let ascending =
                RgbImage::from_fn(size + 1, size, |x, _| image::Rgb([(x * 12) as u8; 3]));
            let descending = image::imageops::flip_horizontal(&ascending);
            let up = compute_dhash(&ascending, size);
            let down = compute_dhash(&descending, size);
            assert_eq!(up, [0; 4], "ascending, size {size}");
            assert_eq!(
                hamming_distance(&up, &down),
                size * size,
                "descending, size {size}"
            );
        }
    }

    #[test]
    fn redundancy_requires_a_history_match_strictly_below_the_threshold() {
        let current = [0; 4];
        for (label, history, threshold, expected) in [
            ("no history", vec![], 2, false),
            ("identical", vec![current], 2, true),
            ("below", vec![[1, 0, 0, 0]], 2, true),
            ("boundary", vec![[3, 0, 0, 0]], 2, false),
            ("above", vec![[7, 0, 0, 0]], 2, false),
            ("later match", vec![[7, 0, 0, 0], current], 2, true),
            ("zero threshold", vec![current], 0, false),
        ] {
            assert_eq!(
                is_redundant(&current, &history, threshold),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn rust_ocr_conversion_clamps_confidence_and_preserves_four_points() {
        let converted = convert_ml_ocr_blocks(vec![crate::ml_protocol::MlOcrBlock {
            text_layout: None,
            text: "hello".to_string(),
            confidence: 1.5,
            points: [[1.0, 2.0], [3.0, 4.0], [5.0, 6.0], [7.0, 8.0]],
        }])
        .unwrap();
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].confidence, 1.0);
        assert_eq!(converted[0].box_coords.len(), 4);
    }

    #[test]
    fn rust_ocr_conversion_drops_non_finite_and_oversized_blocks() {
        let converted = convert_ml_ocr_blocks(vec![
            crate::ml_protocol::MlOcrBlock {
                text: "bad".to_string(),
                text_layout: None,
                confidence: f32::NAN,
                points: [[0.0; 2]; 4],
            },
            crate::ml_protocol::MlOcrBlock {
                text: "x".repeat(16_385),
                text_layout: None,
                confidence: 0.5,
                points: [[0.0; 2]; 4],
            },
        ])
        .unwrap();
        assert!(converted.is_empty());
    }

    #[test]
    fn ocr_slot_reservation_is_strictly_single_flight() {
        let state = Arc::new(CaptureState::new());
        let first = state.try_reserve_ocr_slot().expect("first slot");
        assert!(state.try_reserve_ocr_slot().is_none());
        drop(first);
        assert!(state.try_reserve_ocr_slot().is_some());
    }

    #[test]
    fn ocr_task_guard_releases_slot_on_drop() {
        let state = Arc::new(CaptureState::new());
        let reservation = state.try_reserve_ocr_slot().expect("first slot");
        let guard = reservation.into_task_guard();
        drop(guard);

        assert_eq!(state.in_flight_ocr_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ocr_task_guard_release_does_not_underflow_after_reset() {
        let state = Arc::new(CaptureState::new());
        let guard = OcrTaskGuard {
            capture_state: state.clone(),
        };
        drop(guard);

        assert_eq!(state.in_flight_ocr_count.load(Ordering::SeqCst), 0);
    }
}
