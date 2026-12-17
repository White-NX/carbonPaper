//! CarbonPaper's Tauri backend composition root.
//!
//! This crate wires native capture, encrypted storage, monitor/ML processes, IPC,
//! commands, tray behavior, and application lifecycle into the desktop runtime.

mod agent_access;
mod ai;
mod analysis;
mod ann_format;
mod ann_protocol;
mod app_bound;
#[cfg(feature = "app-bound-dev")]
mod app_bound_dev;
mod autostart;
mod background_activity;
mod background_policy;
mod background_resources;
mod background_scheduler;
mod blind_index_repair;
mod calendar;
mod capture;
mod classification;
mod classification_runtime;
mod clip_ann;
mod clip_contract;
mod clip_index;
mod clip_preprocess;
mod clip_query;
mod clip_text_model;
pub mod commands;
mod credential_contract;
mod credential_manager;
pub mod error;
mod error_window;
mod i18n;
mod idle;
mod index_pipeline;
mod index_progress;
mod legacy_python_cleanup;
mod legacy_vector_discard;
mod logging;
mod main_window;
mod maintenance;
mod maintenance_support;
pub mod mcp_contract;
mod mcp_server;
mod mcp_smoke;
mod mcp_token;
mod minilm_contract;
mod minilm_index;
#[allow(dead_code)]
mod ml_protocol;
mod ml_runtime;
mod model_management;
mod monitor;
mod native_messaging;
mod nmh_pipe;
mod nmh_protocol;
mod ocr_layout;
mod office_protocol;
mod office_runtime;
mod office_window;
mod onboarding;
mod pii;
mod power;
mod processing_stage;
mod screenshot_editor;
mod windows_platform;
pub use app_bound::delegate_startup as delegate_protected_runtime;
pub use app_bound::uninstall_for_package as uninstall_protected_component;
mod recap_text_contract;
mod registry_config;
mod rerank;
mod resource_utils;
mod reverse_ipc;
mod reverse_ipc_protocol;
#[allow(dead_code)]
mod semantic_models;
mod semantic_query;
#[allow(dead_code)]
mod semantic_runtime;
mod sensitive_filter;
mod settings_window;
mod smart_cluster_scoring;
mod storage;
mod storage_startup;
mod task_error;
mod tray_panel;
mod updater;
mod usage;
pub use updater::verify_update_manifest_file;

use analysis::AnalysisState;
use autostart::{get_autostart_status, set_autostart};
use capture::CaptureState;
use credential_manager::CredentialManagerState;
use idle::IdleState;
use monitor::MonitorState;
use power::PowerState;
use sensitive_filter::SensitiveFilterState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use storage::{database_mode_policy_from_environment, StorageState};
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::Emitter;
use tauri::Manager;
use tauri_plugin_notification::NotificationExt;
use window_vibrancy::apply_acrylic;

const MENU_ID_OPEN: &str = "open";
const MENU_ID_TOGGLE_CAPTURE: &str = "toggle_capture";
const MENU_ID_RESTART: &str = "restart";
const MENU_ID_LIGHTWEIGHT: &str = "lightweight";
const MENU_ID_QUIT: &str = "quit";

pub static IS_UPDATING: AtomicBool = AtomicBool::new(false);
pub static IS_QUITTING: AtomicBool = AtomicBool::new(false);

type TrayMenuItem = MenuItem<tauri::Wry>;

pub struct TrayMenuState {
    pub open: TrayMenuItem,
    pub toggle_capture: TrayMenuItem,
    pub restart: TrayMenuItem,
    pub lightweight: TrayMenuItem,
    pub quit: TrayMenuItem,
}

#[derive(Clone, Copy)]
struct TrayTexts {
    open: &'static str,
    screenshot_running: &'static str,
    screenshot_paused: &'static str,
    screenshot_stopped: &'static str,
    restart: &'static str,
    lightweight: &'static str,
    lightweight_active: &'static str,
    quit: &'static str,
    open_error: &'static str,
}

const TRAY_TEXTS_ZH: TrayTexts = TrayTexts {
    open: "打开界面",
    screenshot_running: "截图：运行中（点击暂停）",
    screenshot_paused: "截图：已暂停（点击恢复）",
    screenshot_stopped: "截图：未运行",
    restart: "重启截图",
    lightweight: "切换到轻量模式",
    lightweight_active: "轻量模式已开启",
    quit: "彻底退出",
    open_error: "无法打开界面",
};

const TRAY_TEXTS_EN: TrayTexts = TrayTexts {
    open: "Open Window",
    screenshot_running: "Screenshots: On (click to pause)",
    screenshot_paused: "Screenshots: Paused (click to resume)",
    screenshot_stopped: "Screenshots: Not Running",
    restart: "Restart Screenshots",
    lightweight: "Switch to Lightweight Mode",
    lightweight_active: "Lightweight Mode On",
    quit: "Quit Completely",
    open_error: "Failed to open window",
};

fn normalize_app_language(language: &str) -> String {
    i18n::supported_locale(language)
}

fn tray_texts() -> &'static TrayTexts {
    let language = registry_config::get_string("language").unwrap_or_else(|| "zh-CN".to_string());
    match normalize_app_language(&language).as_str() {
        "en" => &TRAY_TEXTS_EN,
        _ => &TRAY_TEXTS_ZH,
    }
}

pub(crate) fn set_app_language(app: &tauri::AppHandle, language: &str) -> Result<(), String> {
    let language = normalize_app_language(language);
    let previous =
        normalize_app_language(&registry_config::get_string("language").unwrap_or_default());
    registry_config::set_string("language", &language)?;
    tray_panel::refresh_appearance(app);
    refresh_tray_menu(app);
    if language != previous {
        if let Some(recap) = app.try_state::<ai::recap::RecapRuntime>() {
            recap.cancel();
        }
        let _ = app.emit("recap-changed", ());
    }
    Ok(())
}

pub(crate) fn refresh_tray_menu(app: &tauri::AppHandle) {
    tray_panel::refresh_public(app);
    let Some(menu_state) = app.try_state::<TrayMenuState>() else {
        return;
    };

    let texts = tray_texts();
    let _ = menu_state.open.set_text(texts.open);
    let _ = menu_state.restart.set_text(texts.restart);
    let _ = menu_state.quit.set_text(texts.quit);

    let monitor_running = app
        .try_state::<MonitorState>()
        .map(|state| state.is_running())
        .unwrap_or(false);

    let capture_paused = app
        .try_state::<Arc<CaptureState>>()
        .map(|state| state.paused.load(Ordering::SeqCst))
        .unwrap_or(false);

    if monitor_running {
        let _ = menu_state.toggle_capture.set_enabled(true);
        let _ = menu_state.toggle_capture.set_text(if capture_paused {
            texts.screenshot_paused
        } else {
            texts.screenshot_running
        });
    } else {
        let _ = menu_state.toggle_capture.set_text(texts.screenshot_stopped);
        let _ = menu_state.toggle_capture.set_enabled(false);
    }

    let is_lightweight = app
        .try_state::<Arc<LightweightModeState>>()
        .map(|state| {
            *state
                .is_lightweight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        })
        .unwrap_or(false);

    let _ = menu_state.lightweight.set_text(if is_lightweight {
        texts.lightweight_active
    } else {
        texts.lightweight
    });
    let _ = menu_state.lightweight.set_enabled(!is_lightweight);
}

// 轻量模式状态管理
pub struct LightweightModeState {
    pub is_lightweight: Mutex<bool>,
    pub auto_switch_timer: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

impl Default for LightweightModeState {
    fn default() -> Self {
        Self::new()
    }
}

impl LightweightModeState {
    pub fn new() -> Self {
        Self {
            is_lightweight: Mutex::new(false),
            auto_switch_timer: Mutex::new(None),
        }
    }
}

async fn run_delete_queue_maintenance_loop(app_handle: tauri::AppHandle) {
    const OCR_BATCH_SIZE: i64 = 500;
    const SCREENSHOT_BATCH_SIZE: i64 = 100;
    const POLICY_CHECK_INTERVAL_SECS: u64 = 60;
    const ACTIVE_YIELD_MILLIS: u64 = 25;
    const IDLE_SLEEP_SECS: u64 = 5;

    let mut last_policy_check =
        std::time::Instant::now() - std::time::Duration::from_secs(POLICY_CHECK_INTERVAL_SECS);
    let mut blind_index_repair_deferred = false;
    // Log the locked state once per lock period rather than every idle tick.
    let mut waiting_for_unlock_logged = false;

    loop {
        // Retention and delete-queue work must yield while maintenance owns
        // the archive and its derived indexes.
        if maintenance::is_active() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            continue;
        }

        let storage = app_handle.state::<Arc<StorageState>>().inner().clone();

        let policy_pruned = if !power::is_saving_power(&app_handle)
            && last_policy_check.elapsed()
                >= std::time::Duration::from_secs(POLICY_CHECK_INTERVAL_SECS)
        {
            last_policy_check = std::time::Instant::now();
            match tokio::task::spawn_blocking({
                let storage = storage.clone();
                move || storage.enforce_snapshot_storage_policy_once()
            })
            .await
            {
                Ok(Ok(Some(summary))) => {
                    tracing::info!("[POLICY] {}", summary);
                    true
                }
                Ok(Ok(None)) => false,
                Ok(Err(e)) => {
                    tracing::warn!("[POLICY] enforce failed: {}", e);
                    false
                }
                Err(e) => {
                    tracing::warn!("[POLICY] enforce join error: {:?}", e);
                    false
                }
            }
        } else {
            false
        };

        let mut ocr_failed = false;
        let ocr_batch = match tokio::task::spawn_blocking({
            let storage = storage.clone();
            move || storage.process_ocr_delete_queue_batch(OCR_BATCH_SIZE)
        })
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => {
                tracing::warn!("[DELETE_QUEUE] OCR batch cleanup failed: {}", e);
                ocr_failed = true;
                storage::OcrDeleteBatchResult::default()
            }
            Err(e) => {
                tracing::warn!("[DELETE_QUEUE] OCR cleanup join error: {:?}", e);
                ocr_failed = true;
                storage::OcrDeleteBatchResult::default()
            }
        };
        blind_index_repair_deferred |= ocr_batch.blind_index_repair_requested;
        if ocr_batch.waiting_for_unlock {
            if !waiting_for_unlock_logged {
                tracing::info!(
                    "[DELETE_QUEUE] OCR delete queue is waiting for unlock before protected rows can be unlinked"
                );
                waiting_for_unlock_logged = true;
            }
        } else {
            waiting_for_unlock_logged = false;
        }

        let screenshot_candidates = match tokio::task::spawn_blocking({
            let storage = storage.clone();
            move || storage.fetch_screenshot_delete_candidates(SCREENSHOT_BATCH_SIZE)
        })
        .await
        {
            Ok(Ok(rows)) => rows,
            Ok(Err(e)) => {
                tracing::warn!("[DELETE_QUEUE] Screenshot queue read failed: {}", e);
                Vec::new()
            }
            Err(e) => {
                tracing::warn!("[DELETE_QUEUE] Screenshot queue join error: {:?}", e);
                Vec::new()
            }
        };

        let mut finalized_screenshots = 0usize;
        if !screenshot_candidates.is_empty() {
            // SQLite triggers remove Rust-owned semantic and CLIP derived rows
            // in the same transaction as the screenshot lifecycle update, so
            // physical cleanup needs no further acknowledgement.
            for item in &screenshot_candidates {
                if let Err(error) = storage.remove_screenshot_files(&item.image_path) {
                    tracing::debug!("[DELETE_QUEUE] Screenshot file cleanup failed: {error}");
                }
            }

            let ids: Vec<i64> = screenshot_candidates.iter().map(|item| item.id).collect();
            finalized_screenshots = match tokio::task::spawn_blocking({
                let storage = storage.clone();
                move || storage.finalize_screenshot_delete_batch(&ids)
            })
            .await
            {
                Ok(Ok(count)) => count,
                Ok(Err(e)) => {
                    tracing::warn!("[DELETE_QUEUE] Screenshot finalize failed: {}", e);
                    0
                }
                Err(e) => {
                    tracing::warn!("[DELETE_QUEUE] Screenshot finalize join error: {:?}", e);
                    0
                }
            };
        }

        let vacuum = if !power::is_saving_power(&app_handle)
            && ocr_batch.queue_rows == 0
            && finalized_screenshots == 0
            && !ocr_failed
            && !ocr_batch.waiting_for_unlock
        {
            match tokio::task::spawn_blocking({
                let storage = storage.clone();
                move || {
                    if let Err(error) = storage.reconcile_orphaned_dedup_batch() {
                        tracing::warn!("[DELETE_QUEUE] reference reconciliation failed: {error}");
                    }
                    storage.run_incremental_vacuum_if_idle(500, 500)
                }
            })
            .await
            {
                Ok(Ok(result)) => result,
                Ok(Err(e)) => {
                    tracing::warn!("[DB_VACUUM] incremental vacuum failed: {}", e);
                    storage::IncrementalVacuumResult::default()
                }
                Err(e) => {
                    tracing::warn!("[DB_VACUUM] incremental vacuum join error: {:?}", e);
                    storage::IncrementalVacuumResult::default()
                }
            }
        } else {
            storage::IncrementalVacuumResult::default()
        };

        if ocr_batch.queue_rows > 0
            || ocr_batch.retry_rows > 0
            || finalized_screenshots > 0
            || policy_pruned
        {
            tracing::info!(
                "[DELETE_QUEUE] cycle complete: policy_pruned={}, ocr_queue_processed={}, ocr_rows_deleted={}, ocr_queue_stale={}, ocr_retry_rows={}, ocr_fallback_deleted={}, screenshots_finalized={}",
                policy_pruned,
                ocr_batch.queue_rows,
                ocr_batch.deleted_rows,
                ocr_batch.stale_queue_rows,
                ocr_batch.retry_rows,
                ocr_batch.fallback_deleted_rows,
                finalized_screenshots
            );
        }

        if vacuum.attempted {
            if vacuum.reclaimed_pages > 0 {
                tracing::info!(
                    "[DB_VACUUM] incremental cycle: requested_pages={}, stepped_pages={}, reclaimed_pages={}, freelist_before={}, freelist_after={}",
                    vacuum.requested_pages,
                    vacuum.stepped_pages,
                    vacuum.reclaimed_pages,
                    vacuum.freelist_before,
                    vacuum.freelist_after
                );
            } else {
                tracing::debug!(
                    "[DB_VACUUM] incremental cycle made no progress: requested_pages={}, stepped_pages={}, freelist_before={}, freelist_after={}",
                    vacuum.requested_pages,
                    vacuum.stepped_pages,
                    vacuum.freelist_before,
                    vacuum.freelist_after
                );
            }
        }

        if blind_index_repair_deferred && ocr_batch.queue_empty {
            blind_index_repair::spawn_blind_index_auto_repair(app_handle.clone());
            blind_index_repair_deferred = false;
        }

        let active = (ocr_batch.queue_rows > 0 || finalized_screenshots > 0)
            && !ocr_batch.waiting_for_unlock;
        let delay = if power::is_saving_power(&app_handle) {
            // Keep explicit deletions progressing, without a 25 ms drain loop
            // or five-second empty-queue queries while recording is suspended.
            std::time::Duration::from_secs(if active { 1 } else { 30 })
        } else if active && !ocr_failed {
            std::time::Duration::from_millis(ACTIVE_YIELD_MILLIS)
        } else {
            std::time::Duration::from_secs(IDLE_SLEEP_SECS)
        };
        tokio::time::sleep(delay).await;
    }
}

fn is_open_tray_click(button: MouseButton, button_state: MouseButtonState) -> bool {
    matches!(
        (button, button_state),
        (MouseButton::Left, MouseButtonState::Up)
    )
}

fn open_main_window(app: &tauri::AppHandle, show_ocr_model_repair: bool) {
    cancel_auto_lightweight_timer(app);
    if let Some(credential_state) = app.try_state::<Arc<CredentialManagerState>>() {
        credential_state.set_foreground_state(true);
    }

    if app.get_webview_window("main").is_some() {
        let _ = main_window::request_show(app);
        if show_ocr_model_repair {
            let _ = app.emit("show-ocr-model-repair", ());
        }
        if let Some(lightweight_state) = app.try_state::<Arc<LightweightModeState>>() {
            *lightweight_state
                .is_lightweight
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = false;
        }
        refresh_tray_menu(app);
        return;
    }

    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        match create_main_window(&app_handle) {
            Ok(()) => {
                let lightweight_state = app_handle.state::<Arc<LightweightModeState>>();
                *lightweight_state
                    .is_lightweight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = false;
                refresh_tray_menu(&app_handle);
                if show_ocr_model_repair {
                    let _ = app_handle.emit("show-ocr-model-repair", ());
                }
            }
            Err(e) => {
                tray_panel::finish_handoff(&app_handle);
                settings_window::refresh_ui_foreground(&app_handle);
                tracing::error!("Failed to create main window: {}", e);
                let texts = tray_texts();
                let _ = app_handle
                    .notification()
                    .builder()
                    .title("CarbonPaper")
                    .body(format!("{}: {}", texts.open_error, e))
                    .show();
            }
        }
    });
}

pub(crate) fn open_main_window_from_tray(app: &tauri::AppHandle) {
    open_main_window(app, false);
}

pub(crate) fn open_main_window_for_ocr_model_repair(app: &tauri::AppHandle) {
    open_main_window(app, true);
}

fn build_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let app_handle = app.handle().clone();
    if let Err(error) = tray_panel::prepare(&app_handle) {
        tracing::warn!("Native tray panel unavailable; retaining standard menu: {error}");
    }
    let texts = tray_texts();

    let open_item = MenuItemBuilder::with_id(MENU_ID_OPEN, texts.open).build(&app_handle)?;
    let toggle_capture_item =
        MenuItemBuilder::with_id(MENU_ID_TOGGLE_CAPTURE, texts.screenshot_stopped)
            .enabled(false)
            .build(&app_handle)?;
    let restart_item =
        MenuItemBuilder::with_id(MENU_ID_RESTART, texts.restart).build(&app_handle)?;
    let lightweight_item =
        MenuItemBuilder::with_id(MENU_ID_LIGHTWEIGHT, texts.lightweight).build(&app_handle)?;
    let quit_item = MenuItemBuilder::with_id(MENU_ID_QUIT, texts.quit).build(&app_handle)?;

    let menu = MenuBuilder::new(&app_handle)
        .item(&open_item)
        .item(&toggle_capture_item)
        .item(&restart_item)
        .item(&lightweight_item)
        .separator()
        .item(&quit_item)
        .build()?;

    let mut tray_builder = TrayIconBuilder::new().show_menu_on_left_click(false);
    if !tray_panel::available(&app_handle) {
        tray_builder = tray_builder.menu(&menu);
    }
    if let Some(icon) = app.default_window_icon().cloned() {
        tray_builder = tray_builder.icon(icon);
    }
    let tray = tray_builder
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button,
                button_state,
                position,
                ..
            } = event
            {
                if is_open_tray_click(button, button_state) {
                    open_main_window_from_tray(tray.app_handle());
                } else if button == MouseButton::Right && button_state == MouseButtonState::Up {
                    tray_panel::show(tray.app_handle(), (position.x as i32, position.y as i32));
                }
            }
        })
        .on_menu_event(|app, event| match event.id.as_ref() {
            MENU_ID_OPEN => {
                open_main_window_from_tray(app);
            }
            MENU_ID_TOGGLE_CAPTURE => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ =
                        monitor::control(&app_handle, monitor::MonitorAction::TogglePause).await;
                });
            }
            MENU_ID_RESTART => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = monitor::control(&app_handle, monitor::MonitorAction::Restart).await;
                });
            }
            MENU_ID_LIGHTWEIGHT => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let lightweight_state = app_handle.state::<Arc<LightweightModeState>>();
                    if let Err(e) = commands::utility::switch_to_lightweight_mode(
                        app_handle.clone(),
                        lightweight_state,
                    )
                    .await
                    {
                        tracing::error!("Failed to switch to lightweight mode from tray: {}", e);
                    }
                    refresh_tray_menu(&app_handle);
                });
            }
            MENU_ID_QUIT => {
                quit_from_tray(app);
            }
            _ => {}
        })
        .build(&app_handle)?;

    app.manage(TrayMenuState {
        open: open_item,
        toggle_capture: toggle_capture_item,
        restart: restart_item,
        lightweight: lightweight_item,
        quit: quit_item,
    });

    // 将托盘图标保存到应用状态中，防止被释放
    app.manage(tray);
    refresh_tray_menu(&app_handle);

    Ok(())
}

pub(crate) fn quit_from_tray(app: &tauri::AppHandle) {
    IS_QUITTING.store(true, Ordering::Relaxed);
    cancel_auto_lightweight_timer(app);
    if let Some(usage) = app.try_state::<Arc<usage::UsageRuntime>>() {
        usage.stop();
    }
    if let Some(credentials) = app.try_state::<Arc<CredentialManagerState>>() {
        credentials.clear_all_cached_keys();
    }
    if let Some(scheduler) = app.try_state::<Arc<background_scheduler::BackgroundSchedulerState>>()
    {
        scheduler.stop();
    }
    app.state::<MonitorState>()
        .stopping
        .store(true, Ordering::SeqCst);
    let capture = app.state::<Arc<CaptureState>>();
    capture.stopped.store(true, Ordering::SeqCst);
    capture.paused.store(false, Ordering::SeqCst);
    if let Some(handle) = capture
        .capture_task
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        handle.abort();
    }
    capture.clear_wgc_session("app_quit");
    app.exit(0);
}

pub fn get_data_dir() -> std::path::PathBuf {
    if let Some(dir) = registry_config::get_string("data_dir") {
        return std::path::PathBuf::from(dir);
    }

    let local_appdata = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| {
        dirs::data_local_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string())
    });

    let cfg_path = std::path::PathBuf::from(&local_appdata)
        .join("CarbonPaper")
        .join("config.json");
    if cfg_path.exists() {
        if let Ok(s) = std::fs::read_to_string(&cfg_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                if let Some(dd) = v.get("data_dir").and_then(|d| d.as_str()) {
                    let _ = registry_config::set_string("data_dir", dd);
                    let _ = std::fs::remove_file(&cfg_path);
                    return std::path::PathBuf::from(dd);
                }
            }
        }
    }

    std::path::PathBuf::from(local_appdata)
        .join("CarbonPaper")
        .join("data")
}

// 动态创建主窗口，复用并显示并发请求已创建的窗口
pub fn create_main_window(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::WebviewWindowBuilder;

    let state = app.state::<main_window::MainWindowPresentationState>();
    let created = state.create_if_missing(
        || app.get_webview_window("main").is_some(),
        |generation| -> Result<(), Box<dyn std::error::Error>> {
            tracing::info!("Creating main window");
            let url = format!("index.html?startup={generation}");
            let window = WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App(url.into()))
                .title("carbonpaper")
                .inner_size(1300.0, 750.0)
                .decorations(false)
                .transparent(true)
                .visible(false)
                .disable_drag_drop_handler()
                .build()?;

            // 应用 Acrylic 效果
            let _ = apply_acrylic(&window, Some((0, 0, 0, 0)));
            tracing::info!("Main window created successfully");
            Ok(())
        },
    )?;
    if !created {
        main_window::request_show(app)?;
    }
    Ok(())
}

// 启动自动切换到轻量模式的定时器
fn start_auto_lightweight_timer(app: tauri::AppHandle) {
    if app.get_webview_window(settings_window::LABEL).is_some() {
        return;
    }
    // 检查是否启用自动切换
    let auto_enabled = registry_config::get_bool("auto_lightweight_enabled").unwrap_or(false);
    if !auto_enabled {
        return;
    }

    let delay_minutes = registry_config::get_u32("auto_lightweight_delay_minutes").unwrap_or(5);

    tracing::info!("Starting auto-lightweight timer: {} minutes", delay_minutes);

    let lightweight_state = app.state::<Arc<LightweightModeState>>();

    // 取消之前的定时器（如果有）
    if let Some(old_timer) = lightweight_state.auto_switch_timer.lock().unwrap().take() {
        old_timer.abort();
    }

    // 启动新定时器
    let app_clone = app.clone();
    let timer = tauri::async_runtime::spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_secs(delay_minutes as u64 * 60)).await;

        tracing::info!("Auto-lightweight timer expired, checking window state");

        if app_clone
            .get_webview_window(settings_window::LABEL)
            .is_some()
        {
            return;
        }
        // 检查窗口是否仍然隐藏
        if let Some(window) = app_clone.get_webview_window("main") {
            if !window.is_visible().unwrap_or(true) {
                tracing::info!("Window still hidden, switching to lightweight mode");

                // 销毁窗口
                if let Err(e) = window.destroy() {
                    tracing::error!("Failed to destroy window: {}", e);
                    return;
                }

                // 更新状态
                let lightweight_state = app_clone.state::<Arc<LightweightModeState>>();
                *lightweight_state.is_lightweight.lock().unwrap() = true;
                refresh_tray_menu(&app_clone);

                tracing::info!("Successfully switched to lightweight mode");
            } else {
                tracing::info!("Window is visible, canceling auto-lightweight");
            }
        }
    });

    // 保存定时器句柄
    *lightweight_state.auto_switch_timer.lock().unwrap() = Some(timer);
}

pub(crate) fn hide_main_window_to_tray(window: &tauri::Window) -> Result<(), String> {
    main_window::hide(window)?;
    let app = window.app_handle();
    settings_window::refresh_ui_foreground(app);
    let _ = app.emit("app-hidden", ());
    start_auto_lightweight_timer(app.clone());
    Ok(())
}

// 取消自动切换定时器
fn cancel_auto_lightweight_timer(app: &tauri::AppHandle) {
    let lightweight_state = app.state::<Arc<LightweightModeState>>();
    let mut timer_guard = lightweight_state.auto_switch_timer.lock().unwrap();
    if let Some(timer) = timer_guard.take() {
        timer.abort();
        tracing::info!("Auto-lightweight timer canceled");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if app_bound::is_protected_runtime() {
        let _ = autostart::refresh_protected_autostart();
        let _ = native_messaging::refresh_protected_host_paths();
    }
    let data_dir = get_data_dir();
    let _log_guard = logging::init_logging(&data_dir);
    app_bound::log_startup_diagnostics();

    // Resolve the journal-mode override once. The resulting policy is carried by
    // StorageState so reopens after restore or directory migration cannot
    // change mode halfway through a process.
    let database_mode_policy = database_mode_policy_from_environment();
    tracing::info!(
        "Database startup journal mode policy target={} debug_build={}",
        database_mode_policy.as_str(),
        cfg!(debug_assertions)
    );

    // 检查是否应该隐藏启动
    let start_hidden = std::env::var("CARBONPAPER_START_HIDDEN").is_ok()
        || registry_config::get_bool("start_with_window_hidden").unwrap_or(false);

    if start_hidden {
        tracing::info!("Starting in lightweight mode (window hidden)");
    }

    let credential_state = Arc::new(CredentialManagerState::new(data_dir.clone()));
    if start_hidden {
        // A hidden/lightweight launch has no foreground UI. Do this before the
        // state is managed so every startup path observes the same lifecycle
        // state, including the interval before setup creates the tray.
        credential_state.set_foreground_state(false);
    }
    let storage_state = Arc::new(StorageState::new_with_mode_policy(
        data_dir.clone(),
        credential_state.clone(),
        database_mode_policy,
    ));
    let lightweight_state = Arc::new(LightweightModeState::new());

    // 如果隐藏启动，标记为轻量模式
    if start_hidden {
        *lightweight_state.is_lightweight.lock().unwrap() = true;
    }

    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .manage(MonitorState::new())
        .manage(Arc::new(usage::UsageRuntime::default()))
        .manage(ai::AiRuntimeState::default())
        .manage(ai::recap::RecapRuntime::default())
        .manage(ai::recap::RecapSearchRuntime::default())
        .manage(settings_window::SettingsWindowState::default())
        .manage(Arc::new(ml_runtime::MlRuntimeState::new()))
        .manage(Arc::new(office_runtime::OfficeRuntimeState::new()))
        .manage(Arc::new(semantic_runtime::SemanticRuntimeState::new()))
        .manage(Arc::new(classification::ClassificationState::default()))
        .manage(Arc::new(background_scheduler::BackgroundSchedulerState::default()))
        .manage(Arc::new(blind_index_repair::BlindIndexRepairState::new()))
        .manage(Arc::new(clip_index::ClipIndexRunState::default()))
        .manage(Arc::new(clip_ann::ClipAnnState::default()))
        .manage(clip_query::ClipQueryRequests::default())
        .manage(Arc::new(CaptureState::default()))
        .manage(AnalysisState::default())
        .manage(updater::UpdaterState::new())
        .manage(mcp_server::McpRuntimeState::new())
        .manage(Arc::new(SensitiveFilterState::default()))
        .manage(credential_state)
        .manage(storage_state)
        .manage(Arc::new(screenshot_editor::ScreenshotEditRuntime::default()))
        .manage(Arc::new(storage_startup::StorageStartupState::new()))
        .manage(Arc::new(commands::migration::HmacMigrationRuntime::default()))
        .manage(main_window::MainWindowPresentationState::new(!start_hidden))
        .manage(lightweight_state.clone())
        .manage(Arc::new(PowerState::new()))
        .manage(Arc::new(IdleState::new()))
        .manage(Arc::new(
            smart_cluster_scoring::SmartClusterWorkerState::default(),
        ))
        .manage(Arc::new(minilm_index::SemanticIndexRunState::default()))
        .manage(Arc::new(rerank::RerankQueryState::default()))
        .on_window_event(|window, event| {
            settings_window::on_window_event(window, event);
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                window
                    .app_handle()
                    .state::<main_window::MainWindowPresentationState>()
                    .destroyed();
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    if error_window::HAS_CRITICAL_ERROR.load(Ordering::Relaxed) {
                        std::process::exit(1);
                    }
                    if !IS_UPDATING.load(Ordering::Relaxed) {
                        api.prevent_close();
                        if let Err(e) = hide_main_window_to_tray(window) {
                            tracing::error!("Failed to hide main window to tray: {}", e);
                        }
                    }
                }
            }
        })
        .on_page_load(main_window::on_page_load)
        .setup({
            let data_dir = data_dir.clone();
            move |app| {
                error_window::set_app_handle(app.handle().clone());
                error_window::install_panic_hook();
                // Finish preference migrations before exposing runtime controls
                // or spawning any task that can start an inference worker.
                commands::utility::migrate_dml_config();

                build_tray(app)?;

                match storage::database_snapshot::recover_interrupted_restore(&data_dir) {
                    Ok(true) => tracing::warn!(
                        "Recovered an interrupted backup restore before storage startup"
                    ),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::error!("Failed to recover interrupted backup restore: {error}");
                        error_window::show_error_window(
                            app.handle(),
                            &format!(
                                "CarbonPaper could not safely recover an interrupted backup restore. Your existing data has been left untouched.\n\n{error}"
                            ),
                        );
                        return Ok(());
                    }
                }

                // Background launches have no main window in the context.
                if !start_hidden {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = apply_acrylic(&window, Some((0, 0, 0, 0)));
                    }
                }

                logging::spawn_maintenance_task(data_dir.clone());
                legacy_python_cleanup::spawn_legacy_venv_cleanup();

                tracing::info!(
                    r#"
  _____               _                    _____
 / ____|             | |                  |  __ \
| |       __ _  _ __ | |__    ___   _ __  | |__) |  __ _  _ __    ___  _ __
| |      / _` || '__|| '_ \  / _ \ | '_ \ |  ___/  / _` || '_ \  / _ \| '__|
| |____ | (_| || |   | |_) || (_) || | | || |     | (_| || |_) ||  __/| |
 \_____| \__,_||_|   |_.__/  \___/ |_| |_||_|      \__,_|| .__/  \___||_|
                                                         | |
                                                         |_|
    "#
                );

                storage_startup::spawn(app.handle().clone());

                // Start power monitor (power saving mode)
                power::start_power_monitor(app.handle().clone());
                idle::start_idle_monitor(app.handle().clone());
                monitor::start_automation(app.handle().clone());
                usage::start(app.handle().clone());

                match native_messaging::sync_installed_extension() {
                    Ok(true) => tracing::info!("Browser extension synced to latest version"),
                    Ok(false) => {}
                    Err(e) => tracing::warn!("Extension sync check failed: {}", e),
                }

                commands::utility::migrate_extension_enhancement_config();

                ml_runtime::schedule_ocr_model_health_notification(app.handle().clone());

                Ok(())
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::usage::usage_get_day,
            commands::usage::usage_get_recorded_dates,
            commands::usage::usage_get_app_details,
            commands::usage::usage_set_app_category,
            commands::utility::set_app_language,
            commands::utility::set_app_theme,
            commands::utility::tray_take_navigation,
            monitor::start_monitor,
            monitor::get_monitor_autostart,
            monitor::set_monitor_autostart,
            monitor::stop_monitor,
            monitor::pause_monitor,
            monitor::resume_monitor,
            monitor::get_monitor_status,
            monitor::monitor_search_nl,
            monitor::monitor_search_similar,
            monitor::monitor_fetch_image_url,
            monitor::monitor_cancel_search_nl,
            monitor::monitor_update_filters,
            monitor::monitor_get_filters,
            monitor::monitor_update_advanced_config,
            monitor::monitor_nl_cluster_query,
            monitor::monitor_nl_cluster_reranker_status,
            monitor::monitor_smart_cluster_worker_status,
            monitor::monitor_smart_cluster_drain_now,
            monitor::monitor_smart_cluster_stop_drain,
            monitor::monitor_classify_debug,
            ml_runtime::get_ml_ocr_status,
            ml_runtime::restart_ml_ocr_worker,
            ml_runtime::get_rust_ocr_model_status,
            ml_runtime::download_rust_ocr_model,
            ml_runtime::take_ocr_model_repair_request,
            ml_runtime::debug_trigger_ocr_model_repair_notification,
            office_runtime::office_resume_document,
            semantic_runtime::get_ml_semantic_status,
            semantic_runtime::get_background_index_progress,
            minilm_index::semantic_index_run_now,
            minilm_index::semantic_index_stop_now,
            clip_index::clip_index_run_now,
            clip_index::clip_index_stop_now,
            clip_index::get_clip_backfill_offer,
            clip_index::set_clip_backfill_decision,
            clip_ann::get_clip_search_status,
            clip_ann::clip_ann_retry_now,
            clip_ann::clip_ann_take_failure_notification,
            clip_ann::clip_ann_ack_failure_notification,
            rerank::nl_rerank_stop_now,
            blind_index_repair::get_blind_index_repair_status,
            maintenance::get_maintenance_status,
            monitor::monitor_remove_local_anchors_by_process,
            // 安全告警调试触发（设置 → 高级 → 调试）
            // 存储相关命令
            commands::storage::storage_get_timeline,
            commands::storage::storage_get_timeline_details,
            commands::storage::storage_get_timeline_nearest,
            commands::storage::storage_get_timeline_index,
            commands::storage::storage_get_timeline_usage,
            commands::storage::storage_cancel_timeline,
            commands::storage::storage_get_timeline_density,
            commands::storage::storage_search,
            commands::storage::storage_recent_searches,
            commands::storage::storage_search_unified,
            commands::storage::storage_list_recent_screenshots,
            commands::storage::storage_get_image,
            commands::storage::storage_get_thumbnail,
            commands::storage::storage_batch_get_thumbnails,
            commands::storage::storage_warmup_thumbnails,
            commands::storage::storage_get_thumbnail_warmup_status,
            commands::storage::storage_cancel_thumbnail_warmup,
            commands::storage::storage_get_screenshot_details,
            commands::storage::storage_save_edited_screenshot,
            commands::storage::storage_retry_edited_screenshot_ocr,
            commands::storage::storage_delete_screenshot,
            commands::storage::storage_delete_by_time_range,
            commands::storage::storage_list_processes,
            commands::storage::storage_get_process_stats,
            commands::storage::storage_get_process_monthly_thumbnails,
            commands::storage::storage_soft_delete,
            commands::storage::storage_soft_delete_screenshots,
            commands::storage::storage_get_delete_queue_status,
            commands::storage::storage_get_index_health,
            commands::storage::storage_set_policy,
            commands::storage::storage_get_policy,
            commands::storage::storage_compute_link_scores,
            commands::storage::storage_update_category,
            commands::storage::storage_get_categories_from_db,
            commands::storage::storage_batch_get_categories,
            storage_startup::storage_get_initialization_status,
            storage_startup::storage_retry_initialization,
            commands::migration::storage_is_startup_vacuum_in_progress,
            commands::migration::storage_run_manual_vacuum,
            commands::migration::storage_check_hmac_migration_status,
            commands::migration::storage_run_hmac_migration,
            commands::migration::storage_export_backup,
            commands::migration::storage_import_backup,
            commands::migration::storage_backup_cancel,
            analysis::get_analysis_overview,
            // MCP 服务命令
            commands::ai::ai_get_settings,
            commands::ai::ai_get_model_catalog,
            commands::ai::ai_discover_models,
            commands::ai::ai_test_image_input,
            commands::ai::ai_save_provider,
            commands::ai::ai_delete_provider,
            commands::ai::ai_set_default_provider,
            commands::ai::ai_test_provider,
            commands::ai::ai_grant_remote_consent,
            commands::ai::ai_search,
            commands::ai::ai_search_cancel,
            commands::recap::recap_get_settings,
            commands::recap::recap_get_usage,
            commands::recap::recap_search,
            commands::recap::recap_search_status,
            commands::recap::recap_prepare_search,
            commands::recap::recap_cancel_search_index,
            commands::recap::recap_save_settings,
            commands::recap::recap_list_days,
            commands::recap::recap_get_day,
            commands::recap::recap_get_snapshot_context,
            commands::recap::recap_get_records,
            commands::recap::recap_generate,
            commands::recap::recap_cancel,
            commands::recap::recap_delete,
            commands::recap::recap_get_progress,
            commands::recap::recap_correct,
            commands::mcp::mcp_set_enabled,
            commands::agent_access::agent_access_get_status,
            commands::security::security_get_policy,
            commands::security::security_set_policy,
            commands::security::security_acknowledge_intro,
            commands::agent_access::agent_access_set_enabled,
            commands::agent_access::agent_access_resume,
            commands::agent_access::agent_access_issue_credential,
            commands::agent_access::agent_access_revoke_credential,
            commands::mcp::mcp_get_status,
            commands::mcp::mcp_run_smoke_test,
            commands::mcp::mcp_ack_privacy_warning,
            commands::mcp::mcp_reset_token,
            commands::mcp::mcp_copy_token_to_clipboard,
            commands::mcp::mcp_get_sensitive_filter_config,
            commands::mcp::mcp_set_sensitive_filter_config,
            commands::mcp::mcp_retry_privacy_dictionaries,
            // 高级配置命令
            commands::utility::get_advanced_config,
            settings_window::open_settings_window,
            settings_window::close_settings_window,
            settings_window::settings_set_busy,
            settings_window::settings_monitor_action,
            settings_window::settings_preferences_changed,
            settings_window::settings_debug_preview,
            commands::utility::set_advanced_config,
            monitor::enumerate_gpus,
            commands::utility::toggle_game_mode,
            commands::utility::get_game_mode_status,
            // 数据迁移命令
            commands::migration::storage_list_plaintext_files,
            commands::migration::storage_migrate_plaintext,
            commands::migration::storage_migrate_data_dir,
            commands::migration::storage_migration_cancel,
            commands::migration::storage_delete_plaintext,
            // 凭证管理相关命令
            commands::credential::credential_initialize,
            commands::credential::credential_verify_user,
            commands::credential::credential_check_session,
            commands::credential::credential_lock_session,
            commands::credential::credential_set_foreground,
            commands::credential::credential_set_session_timeout,
            commands::credential::credential_get_session_timeout,
            commands::credential::credential_get_background_processing_enabled,
            commands::credential::credential_set_background_processing_enabled,
            app_bound::app_bound_status,
            app_bound::app_bound_acknowledge_offer,
            app_bound::app_bound_set_policy,
            app_bound::app_bound_install,
            app_bound::app_bound_repair,
            app_bound::app_bound_uninstall,
            background_scheduler::background_scheduler_status,
            get_autostart_status,
            set_autostart,
            model_management::download_model,
            model_management::check_model_files,
            model_management::get_model_inventory,
            // Updater commands
            updater::updater_check,
            updater::updater_install,
            // Native messaging commands
            native_messaging::get_nm_host_status,
            native_messaging::install_browser_extension,
            onboarding::get_onboarding_state,
            onboarding::complete_onboarding,
            native_messaging::detect_installed_browsers,
            commands::utility::get_extension_enhancement_config,
            commands::utility::set_extension_enhancement,
            commands::utility::get_nmh_sessions,
            // Smart Cluster commands
            commands::smart_cluster::smart_cluster_list,
            commands::smart_cluster::smart_cluster_get,
            commands::smart_cluster::smart_cluster_get_examples,
            commands::smart_cluster::smart_cluster_create,
            commands::smart_cluster::smart_cluster_delete,
            commands::smart_cluster::smart_cluster_rename,
            commands::smart_cluster::smart_cluster_update_threshold,
            commands::smart_cluster::smart_cluster_toggle_enabled,
            commands::smart_cluster::smart_cluster_assignments,
            commands::smart_cluster::smart_cluster_ocr_corpus,
            commands::smart_cluster::smart_cluster_get_summary,
            commands::smart_cluster::smart_cluster_upsert_summary,
            commands::smart_cluster::smart_cluster_delete_summary,
            commands::smart_cluster::smart_cluster_rescan,
            commands::smart_cluster::smart_cluster_rescan_all,
            commands::smart_cluster::smart_cluster_clear_assignments,
            commands::smart_cluster::smart_cluster_status,
            // Idle / power
            // Error window commands
            commands::utility::get_log_dir,
            commands::utility::get_critical_errors,
            commands::utility::restart_app,
            commands::utility::trigger_test_error,
            commands::utility::exit_app,
            commands::utility::hide_to_tray,
            main_window::main_window_ready,
            // 轻量模式命令
            commands::utility::switch_to_lightweight_mode,
            commands::utility::switch_to_standard_mode,
            commands::utility::get_lightweight_status,
            commands::utility::get_lightweight_config,
            commands::utility::set_lightweight_config,
            commands::utility::open_path,
            // Power saving mode commands
            power::get_power_saving_status,
            power::set_power_saving_enabled,
        ]);

    #[cfg(desktop)]
    {
        // 单实例保护应该始终启用，无论窗口是否隐藏
        // 这样可以防止多个实例竞争共享资源（SQLite、命名管道等）
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_main_window_from_tray(app);
        }));
    }

    let mut context = tauri::generate_context!();
    apply_startup_window_policy(&mut context.config_mut().app.windows, start_hidden);
    builder
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // 阻止应用在所有窗口关闭时退出
            if let tauri::RunEvent::ExitRequested { ref api, .. } = event {
                if !IS_UPDATING.load(Ordering::Relaxed) && !IS_QUITTING.load(Ordering::Relaxed) {
                    api.prevent_exit();
                }
            }
            if let tauri::RunEvent::Exit = event {
                agent_access::stop();
                if let Some(storage) = app_handle.try_state::<Arc<StorageState>>() {
                    storage.stop_agent_exporter();
                }
                if let Some(usage) = app_handle.try_state::<Arc<usage::UsageRuntime>>() {
                    usage.stop();
                }
                tray_panel::destroy(app_handle);
                if let Some(scheduler) =
                    app_handle.try_state::<Arc<background_scheduler::BackgroundSchedulerState>>()
                {
                    scheduler.stop();
                }
                if let Some(credential_state) =
                    app_handle.try_state::<Arc<CredentialManagerState>>()
                {
                    credential_state.clear_all_cached_keys();
                }
            }
        });
}

fn apply_startup_window_policy(
    windows: &mut Vec<tauri::utils::config::WindowConfig>,
    start_hidden: bool,
) {
    // Tauri creates configured windows before setup. Removing the main window
    // here prevents both a visible flash and unnecessary WebView startup.
    if start_hidden {
        windows.retain(|window| window.label != "main");
    }
}

pub fn run_cng_unlock(key_file_path: &str, owner_hwnd: Option<isize>) {
    use std::process::exit;

    let file_data = match std::fs::read(key_file_path) {
        Ok(data) => data,
        Err(e) => {
            eprintln!("Failed to read master key file: {}", e);
            exit(1);
        }
    };

    let ciphertext = match credential_manager::decode_master_key_file(&file_data) {
        Ok(ct) => ct,
        Err(e) => {
            eprintln!("Failed to decode master key file: {}", e);
            exit(1);
        }
    };

    match credential_manager::decrypt_master_key_with_cng_for_window(&ciphertext, owner_hwnd) {
        Ok(master_key) => {
            print!("{}", hex::encode(&master_key));
            exit(0);
        }
        Err(credential_manager::CredentialError::UserCancelled) => {
            eprintln!("UserCancelled");
            exit(2);
        }
        Err(e) => {
            eprintln!("{}", e);
            exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_cold_start_never_creates_the_configured_main_window() {
        let config: tauri::utils::config::Config =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let mut foreground = config.app.windows.clone();
        apply_startup_window_policy(&mut foreground, false);
        assert!(foreground.iter().any(|window| window.label == "main"));
        assert!(
            !foreground
                .iter()
                .find(|window| window.label == "main")
                .unwrap()
                .visible
        );

        let mut background = config.app.windows;
        apply_startup_window_policy(&mut background, true);
        assert!(background.is_empty());
    }

    #[test]
    fn only_left_button_release_opens_window_from_tray() {
        assert!(is_open_tray_click(MouseButton::Left, MouseButtonState::Up));
        assert!(!is_open_tray_click(
            MouseButton::Left,
            MouseButtonState::Down
        ));
        assert!(!is_open_tray_click(
            MouseButton::Right,
            MouseButtonState::Up
        ));
    }
}
