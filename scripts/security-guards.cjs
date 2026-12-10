const fs = require('fs');
const path = require('path');

const ROOT = path.resolve(__dirname, '..');
const COMMAND_TIERS = {
  'commands::usage::usage_get_day': 'session_required',
  'commands::usage::usage_get_recorded_dates': 'session_required',
  'commands::usage::usage_get_app_details': 'session_required',
  'commands::usage::usage_set_app_category': 'session_required',
  'commands::recap::recap_search': 'session_required',
  'commands::recap::recap_search_status': 'session_required',
  'commands::recap::recap_prepare_search': 'session_required',
  'commands::recap::recap_cancel_search_index': 'runtime_public',
  'commands::recap::recap_get_settings': 'session_required',
  'commands::recap::recap_get_usage': 'session_required',
  'commands::recap::recap_save_settings': 'session_required',
  'commands::recap::recap_list_days': 'session_required',
  'commands::recap::recap_get_day': 'session_required',
  'commands::recap::recap_get_snapshot_context': 'session_required',
  'commands::recap::recap_get_records': 'session_required',
  'commands::recap::recap_generate': 'session_required',
  'commands::recap::recap_correct': 'session_required',
  'commands::recap::recap_delete': 'session_required',
  'commands::recap::recap_cancel': 'runtime_public',
  'commands::recap::recap_get_progress': 'session_required',
  'commands::ai::ai_get_settings': 'public',
  'commands::ai::ai_get_model_catalog': 'public',
  'commands::ai::ai_discover_models': 'session_required',
  'commands::ai::ai_test_image_input': 'session_required',
  'commands::ai::ai_save_provider': 'session_required',
  'commands::ai::ai_delete_provider': 'session_required',
  'commands::ai::ai_set_default_provider': 'session_required',
  'commands::ai::ai_test_provider': 'session_required',
  'commands::ai::ai_grant_remote_consent': 'session_required',
  'commands::ai::ai_search': 'session_required',
  'commands::ai::ai_search_cancel': 'runtime_public',
  'settings_window::settings_debug_preview': 'session_required',
  'settings_window::open_settings_window': 'lifecycle_public',
  'settings_window::close_settings_window': 'lifecycle_public',
  'settings_window::settings_set_busy': 'public',
  'settings_window::settings_monitor_action': 'runtime_public',
  'settings_window::settings_preferences_changed': 'public',
  'app_bound::app_bound_status': 'public',
  'app_bound::app_bound_acknowledge_offer': 'public',
  'app_bound::app_bound_set_policy': 'session_required',
  'app_bound::app_bound_install': 'session_required',
  'app_bound::app_bound_repair': 'session_required',
  'app_bound::app_bound_uninstall': 'session_required',
  'commands::utility::set_app_language': 'public',
  'commands::utility::set_app_theme': 'public',
  'commands::utility::tray_take_navigation': 'session_required',
  'monitor::monitor_get_filters': 'session_required',
  'monitor::start_monitor': 'runtime_public',
  'monitor::get_monitor_autostart': 'public',
  'monitor::set_monitor_autostart': 'session_required',
  'monitor::stop_monitor': 'runtime_public',
  'monitor::pause_monitor': 'runtime_public',
  'monitor::resume_monitor': 'runtime_public',
  'monitor::get_monitor_status': 'public',
  'monitor::monitor_search_nl': 'session_required',
  'monitor::monitor_search_similar': 'session_required',
  'monitor::monitor_fetch_image_url': 'session_required',
  'monitor::monitor_cancel_search_nl': 'session_required',
  'monitor::monitor_update_filters': 'session_required',
  'monitor::monitor_update_advanced_config': 'session_required',
  'monitor::monitor_nl_cluster_query': 'session_required',
  'monitor::monitor_nl_cluster_reranker_status': 'session_required',
  'monitor::monitor_smart_cluster_worker_status': 'session_required',
  'monitor::monitor_smart_cluster_drain_now': 'session_required',
  'monitor::monitor_smart_cluster_stop_drain': 'session_required',
  'monitor::monitor_classify_debug': 'session_required',
  'monitor::monitor_remove_local_anchors_by_process': 'session_required',
  'commands::storage::storage_get_timeline': 'session_required',
  'commands::storage::storage_get_timeline_details': 'session_required',
  'commands::storage::storage_get_timeline_nearest': 'session_required',
  'commands::storage::storage_get_timeline_index': 'session_required',
  'commands::storage::storage_get_timeline_usage': 'session_required',
  'commands::storage::storage_cancel_timeline': 'session_required',
  'commands::storage::storage_list_recent_screenshots': 'session_required',
  'commands::storage::storage_get_timeline_density': 'session_required',
  'commands::storage::storage_search': 'session_required',
  'commands::storage::storage_recent_searches': 'session_required',
  'commands::storage::storage_search_unified': 'session_required',
  'commands::storage::storage_get_image': 'session_required',
  'commands::storage::storage_get_thumbnail': 'session_required',
  'commands::storage::storage_batch_get_thumbnails': 'session_required',
  'commands::storage::storage_warmup_thumbnails': 'session_required',
  'commands::storage::storage_get_thumbnail_warmup_status': 'session_required',
  'commands::storage::storage_cancel_thumbnail_warmup': 'session_required',
  'commands::storage::storage_get_screenshot_details': 'session_required',
  'commands::storage::storage_save_edited_screenshot': 'session_required',
  'commands::storage::storage_retry_edited_screenshot_ocr': 'session_required',
  'office_runtime::office_resume_document': 'session_required',
  'commands::storage::storage_delete_screenshot': 'session_required',
  'commands::storage::storage_delete_by_time_range': 'session_required',
  'commands::storage::storage_list_processes': 'session_required',
  'commands::storage::storage_get_process_stats': 'session_required',
  'commands::storage::storage_get_process_monthly_thumbnails': 'session_required',
  'commands::storage::storage_soft_delete': 'session_required',
  'commands::storage::storage_soft_delete_screenshots': 'session_required',
  'commands::storage::storage_get_delete_queue_status': 'session_required',
  'commands::storage::storage_get_index_health': 'session_required',
  'commands::storage::storage_set_policy': 'session_required',
  'commands::storage::storage_get_policy': 'session_required',
  'commands::storage::storage_compute_link_scores': 'public',
  'commands::storage::storage_update_category': 'session_required',
  'commands::storage::storage_get_categories_from_db': 'session_required',
  'commands::storage::storage_batch_get_categories': 'session_required',
  'storage_startup::storage_get_initialization_status': 'public',
  'storage_startup::storage_retry_initialization': 'background_policy',
  'commands::migration::storage_is_startup_vacuum_in_progress': 'public',
  'commands::migration::storage_run_manual_vacuum': 'session_required',
  'commands::migration::storage_check_hmac_migration_status': 'public',
  'commands::migration::storage_run_hmac_migration': 'session_required',
  'commands::migration::storage_export_backup': 'session_required',
  'commands::migration::storage_import_backup': 'session_required',
  'commands::migration::storage_backup_cancel': 'session_required',
  'analysis::get_analysis_overview': 'session_required',
  'commands::mcp::mcp_set_enabled': 'session_required',
  'commands::agent_access::agent_access_get_status': 'public',
  'commands::security::security_get_policy': 'public',
  'commands::security::security_set_policy': 'session_required',
  'commands::security::security_acknowledge_intro': 'public',
  'commands::agent_access::agent_access_set_enabled': 'session_required',
  'commands::agent_access::agent_access_resume': 'session_required',
  'commands::agent_access::agent_access_issue_credential': 'session_required',
  'commands::agent_access::agent_access_revoke_credential': 'session_required',
  'commands::mcp::mcp_get_status': 'public',
  'commands::mcp::mcp_run_smoke_test': 'session_required',
  'commands::mcp::mcp_ack_privacy_warning': 'public',
  'commands::mcp::mcp_reset_token': 'session_required',
  'commands::mcp::mcp_copy_token_to_clipboard': 'session_required',
  'commands::mcp::mcp_get_sensitive_filter_config': 'session_required',
  'commands::mcp::mcp_set_sensitive_filter_config': 'session_required',
  'commands::mcp::mcp_retry_privacy_dictionaries': 'session_required',
  'commands::utility::get_advanced_config': 'public',
  'commands::utility::set_advanced_config': 'session_required',
  'monitor::enumerate_gpus': 'public',
  'commands::utility::toggle_game_mode': 'session_required',
  'commands::utility::get_game_mode_status': 'public',
  'commands::migration::storage_list_plaintext_files': 'session_required',
  'commands::migration::storage_migrate_plaintext': 'session_required',
  'commands::migration::storage_migrate_data_dir': 'session_required',
  'commands::migration::storage_migration_cancel': 'session_required',
  'commands::migration::storage_delete_plaintext': 'session_required',
  'commands::credential::credential_initialize': 'public',
  'commands::credential::credential_verify_user': 'public',
  'commands::credential::credential_check_session': 'public',
  'commands::credential::credential_lock_session': 'public',
  'commands::credential::credential_set_foreground': 'public',
  'commands::credential::credential_set_session_timeout': 'session_required',
  'commands::credential::credential_get_session_timeout': 'public',
  'commands::credential::credential_get_background_processing_enabled': 'public',
  'commands::credential::credential_set_background_processing_enabled': 'session_required',
  'background_scheduler::background_scheduler_status': 'public',
  'get_autostart_status': 'public',
  'set_autostart': 'session_required',
  'model_management::download_model': 'bootstrap_policy',
  'model_management::check_model_files': 'public',
  'model_management::get_model_inventory': 'session_required',
  'updater::updater_check': 'public',
  'updater::updater_install': 'session_required',
  'native_messaging::get_nm_host_status': 'public',
  'native_messaging::detect_installed_browsers': 'public',
  'onboarding::get_onboarding_state': 'public',
  'onboarding::complete_onboarding': 'public',
  'native_messaging::install_browser_extension': 'session_required',
  'commands::utility::get_extension_enhancement_config': 'public',
  'commands::utility::set_extension_enhancement': 'session_required',
  'commands::utility::get_nmh_sessions': 'public',
  'commands::smart_cluster::smart_cluster_list': 'session_required',
  'commands::smart_cluster::smart_cluster_get': 'session_required',
  'commands::smart_cluster::smart_cluster_get_examples': 'session_required',
  'commands::smart_cluster::smart_cluster_create': 'session_required',
  'commands::smart_cluster::smart_cluster_delete': 'session_required',
  'commands::smart_cluster::smart_cluster_rename': 'session_required',
  'commands::smart_cluster::smart_cluster_update_threshold': 'session_required',
  'commands::smart_cluster::smart_cluster_toggle_enabled': 'session_required',
  'commands::smart_cluster::smart_cluster_assignments': 'session_required',
  'commands::smart_cluster::smart_cluster_ocr_corpus': 'session_required',
  'commands::smart_cluster::smart_cluster_get_summary': 'session_required',
  'commands::smart_cluster::smart_cluster_upsert_summary': 'session_required',
  'commands::smart_cluster::smart_cluster_delete_summary': 'session_required',
  'commands::smart_cluster::smart_cluster_rescan': 'session_required',
  'commands::smart_cluster::smart_cluster_rescan_all': 'session_required',
  'commands::smart_cluster::smart_cluster_clear_assignments': 'session_required',
  'commands::smart_cluster::smart_cluster_status': 'session_required',
  'commands::utility::get_log_dir': 'public',
  'commands::utility::get_critical_errors': 'public',
  'commands::utility::restart_app': 'lifecycle_public',
  'commands::utility::trigger_test_error': 'session_required',
  'commands::utility::exit_app': 'lifecycle_public',
  'commands::utility::hide_to_tray': 'lifecycle_public',
  'main_window::main_window_ready': 'lifecycle_public',
  'commands::utility::switch_to_lightweight_mode': 'public',
  'commands::utility::switch_to_standard_mode': 'public',
  'commands::utility::get_lightweight_status': 'public',
  'commands::utility::get_lightweight_config': 'public',
  'commands::utility::set_lightweight_config': 'session_required',
  'commands::utility::open_path': 'session_required',
  'power::get_power_saving_status': 'public',
  'power::set_power_saving_enabled': 'session_required',
  'ml_runtime::get_ml_ocr_status': 'public',
  'ml_runtime::restart_ml_ocr_worker': 'session_required',
  'ml_runtime::get_rust_ocr_model_status': 'public',
  'ml_runtime::download_rust_ocr_model': 'bootstrap_policy',
  'ml_runtime::take_ocr_model_repair_request': 'public',
  'ml_runtime::debug_trigger_ocr_model_repair_notification': 'session_required',
  'semantic_runtime::get_ml_semantic_status': 'public',
  'semantic_runtime::get_background_index_progress': 'public',
  'minilm_index::semantic_index_run_now': 'session_required',
  'minilm_index::semantic_index_stop_now': 'runtime_public',
  'clip_index::clip_index_run_now': 'session_required',
  'clip_index::clip_index_stop_now': 'runtime_public',
  'clip_index::get_clip_backfill_offer': 'public',
  'clip_index::set_clip_backfill_decision': 'session_required',
  'clip_ann::get_clip_search_status': 'public',
  'rerank::nl_rerank_stop_now': 'runtime_public',
  'blind_index_repair::get_blind_index_repair_status': 'public',
  'clip_ann::clip_ann_retry_now': 'session_required',
  'clip_ann::clip_ann_take_failure_notification': 'public',
  'clip_ann::clip_ann_ack_failure_notification': 'public',
  'maintenance::get_maintenance_status': 'public',
};

function read(file) {
  return fs.readFileSync(path.join(ROOT, file), 'utf8');
}

function registeredCommands() {
  const lib = read('src-tauri/src/lib.rs');
  const match = lib.match(/generate_handler!\s*\[([\s\S]*?)\]\);/);
  if (!match) throw new Error('Could not find tauri::generate_handler! list');
  return match[1]
    .split('\n')
    .map((line) => line.replace(/\/\/[^\r\n]*/, '').trim().replace(/,$/, ''))
    .filter(Boolean);
}

function walk(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'node_modules' || entry.name === 'dist') continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, out);
    else out.push(full);
  }
  return out;
}

function checkCommandPolicies() {
  const commands = registeredCommands();
  const missing = commands.filter((cmd) => !COMMAND_TIERS[cmd]);
  const stale = Object.keys(COMMAND_TIERS).filter((cmd) => !commands.includes(cmd));
  const invalid = Object.entries(COMMAND_TIERS)
    .filter(([, tier]) => !['public', 'runtime_public', 'background_policy', 'bootstrap_policy', 'lifecycle_public', 'session_required'].includes(tier))
    .map(([cmd]) => cmd);

  if (missing.length || stale.length || invalid.length) {
    throw new Error([
      missing.length ? `Missing command policy:\n${missing.join('\n')}` : '',
      stale.length ? `Stale command policy:\n${stale.join('\n')}` : '',
      invalid.length ? `Invalid command policy tier:\n${invalid.join('\n')}` : '',
    ].filter(Boolean).join('\n\n'));
  }
}

function commandSourceFile(command) {
  const parts = command.split('::');
  if (parts[0] === 'commands') {
    return path.join(ROOT, 'src-tauri', 'src', 'commands', `${parts[1]}.rs`);
  }
  if (!command.includes('::')) {
    return path.join(ROOT, 'src-tauri', 'src', 'autostart.rs');
  }
  return path.join(ROOT, 'src-tauri', 'src', `${parts[0]}.rs`);
}

function commandFunctionBody(command) {
  const file = commandSourceFile(command);
  const source = fs.readFileSync(file, 'utf8');
  const name = command.split('::').at(-1);
  const match = new RegExp(`(?:pub\\s+)?(?:async\\s+)?fn\\s+${name}\\s*\\(`).exec(source);
  if (!match) throw new Error(`Could not find implementation for ${command} in ${path.relative(ROOT, file)}`);
  const start = source.indexOf('{', match.index + match[0].length);
  if (start < 0) throw new Error(`Could not find function body for ${command}`);
  let depth = 0;
  for (let i = start; i < source.length; i += 1) {
    if (source[i] === '{') depth += 1;
    if (source[i] === '}') depth -= 1;
    if (depth === 0) return source.slice(start, i + 1);
  }
  throw new Error(`Unbalanced function body for ${command}`);
}

function checkCommandGuardImplementations() {
  const acceptedSessionGuards = /\b(check_auth_required|authenticated_monitor_command)\b/;
  const missing = Object.entries(COMMAND_TIERS)
    .filter(([, tier]) => tier === 'session_required')
    .filter(([command]) => !acceptedSessionGuards.test(commandFunctionBody(command)))
    .map(([command]) => command);
  if (missing.length) {
    throw new Error(`Session-required commands missing a backend guard:\n${missing.join('\n')}`);
  }

  const mainWindowCommands = [
    'commands::utility::tray_take_navigation',
    'storage_startup::storage_retry_initialization',
    'settings_window::open_settings_window',
    'ml_runtime::debug_trigger_ocr_model_repair_notification',
    'monitor::start_monitor',
    'monitor::stop_monitor',
    'monitor::pause_monitor',
    'monitor::resume_monitor',
    'commands::utility::restart_app',
    'commands::utility::exit_app',
    'commands::utility::hide_to_tray',
    'main_window::main_window_ready',
    'commands::utility::trigger_test_error',
    'onboarding::complete_onboarding',
  ];
  const missingWindowGuard = mainWindowCommands
    .filter((command) => !commandFunctionBody(command).includes('check_main_window'));
  if (missingWindowGuard.length) {
    throw new Error(`High-impact commands missing main-window guard:\n${missingWindowGuard.join('\n')}`);
  }
  const settingsCommands = [
  'commands::agent_access::agent_access_get_status',
  'commands::security::security_get_policy',
  'commands::security::security_set_policy',
  'commands::security::security_acknowledge_intro',
  'commands::agent_access::agent_access_set_enabled',
  'commands::agent_access::agent_access_resume',
  'commands::agent_access::agent_access_issue_credential',
  'commands::agent_access::agent_access_revoke_credential',
  'commands::utility::set_app_theme',
  'monitor::monitor_get_filters',
  'settings_window::settings_monitor_action',
  "minilm_index::semantic_index_run_now",
  "minilm_index::semantic_index_stop_now",
  "clip_index::clip_index_run_now",
  "clip_index::clip_index_stop_now",
  "clip_ann::clip_ann_retry_now",
  "set_autostart",
  "model_management::download_model",
  "updater::updater_install",
  "native_messaging::install_browser_extension",
  "commands::utility::set_lightweight_config",
  "commands::utility::open_path",
  "power::set_power_saving_enabled",
  "ml_runtime::restart_ml_ocr_worker",
  "ml_runtime::download_rust_ocr_model",
  "monitor::set_monitor_autostart",
  "app_bound::app_bound_status",
  "app_bound::app_bound_set_policy",
  "app_bound::app_bound_install",
  "app_bound::app_bound_repair",
  "app_bound::app_bound_uninstall"
];
  for (const command of settingsCommands) {
    if (!commandFunctionBody(command).includes('check_settings_ui')) {
      throw new Error(command + ' must restrict access to main/settings windows');
    }
  }

}

function checkRuntimeControlInvariants() {
  const runtimeCommands = [
    'monitor::start_monitor',
    'monitor::stop_monitor',
    'monitor::pause_monitor',
    'monitor::resume_monitor',
  ];
  for (const command of runtimeCommands) {
    const body = commandFunctionBody(command);
    if (!body.includes('check_main_window')) {
      throw new Error(`${command} must remain restricted to the main window`);
    }
    if (/check_auth_required|is_session_valid|AUTH_REQUIRED/.test(body)) {
      throw new Error(`${command} must remain available while the UI session is locked`);
    }
  }

  const sharedControl = commandFunctionBody('settings_window::settings_monitor_action');
  if (!sharedControl.includes('check_settings_ui') || !sharedControl.includes('monitor::control')) {
    throw new Error('Settings runtime actions must use the finite native control boundary');
  }
  if (/check_auth_required|is_session_valid|AUTH_REQUIRED/.test(sharedControl)) {
    throw new Error('Settings runtime actions must remain available while the UI session is locked');
  }

  const interactiveAuthRuntimeCalls = walk(path.join(ROOT, 'src'))
    .filter((file) => /\.(js|jsx|ts|tsx)$/.test(file))
    .filter((file) => /withAuth\s*\(\s*\(\)\s*=>\s*invoke\(['"](?:start_monitor|stop_monitor|pause_monitor|resume_monitor)['"]/.test(fs.readFileSync(file, 'utf8')))
    .map((file) => path.relative(ROOT, file));
  if (interactiveAuthRuntimeCalls.length) {
    throw new Error(`Runtime controls must not request interactive authentication:\n${interactiveAuthRuntimeCalls.join('\n')}`);
  }

  const credentials = read('src-tauri/src/credential_manager.rs');
  const foregroundSetter = credentials.match(/pub fn set_foreground_state[\s\S]*?\n    }/);
  const dropIndex = foregroundSetter?.[0].indexOf('drop(state)') ?? -1;
  const invalidateIndex = foregroundSetter?.[0].indexOf('invalidate_session') ?? -1;
  if (!foregroundSetter || dropIndex < 0 || invalidateIndex < 0 || dropIndex > invalidateIndex) {
    throw new Error('set_foreground_state must release app_in_foreground before invalidating the session');
  }
  const invalidateStart = credentials.indexOf('pub fn invalidate_session');
  const invalidateEnd = credentials.indexOf('pub fn clear_all_cached_keys', invalidateStart);
  const invalidate = invalidateStart >= 0 && invalidateEnd > invalidateStart
    ? credentials.slice(invalidateStart, invalidateEnd)
    : '';
  const executableInvalidate = invalidate.replace(/\/\/.*$/gm, '');
  if (!invalidate.includes('Retain the master key') || /\bcached_master_key\b/.test(executableInvalidate)) {
    throw new Error('Session invalidation must preserve the background encryption key');
  }
}

function checkProtectedStartupBoundary() {
  const imageDirectory = commandFunctionBody('app_bound::executable_directory');
  if (!imageDirectory.includes('identity::inspect_process(std::process::id())')) {
    throw new Error('Protected startup must classify the same kernel image path as the service');
  }
  const startup = commandFunctionBody('app_bound::delegate_startup');
  const boundary = startup.indexOf('delegate_startup_in_directory(');
  const delegate = startup.indexOf('try_delegate_startup(');
  if (boundary < 0 || delegate < boundary) {
    throw new Error('Production startup must delegate through the protected environment boundary');
  }
  const guarded = commandFunctionBody('app_bound::delegate_startup_in_directory');
  const sanitize = guarded.indexOf('sanitize_runtime_environment(directory)?;');
  const recoverableStartup = guarded.indexOf('match delegate()');
  if (sanitize < 0 || recoverableStartup < sanitize) {
    throw new Error('Protected environment sanitization must succeed before startup or repair fallback');
  }
}

function checkDomSinks() {
  const sinkPattern = /\b(dangerouslySetInnerHTML|innerHTML|insertAdjacentHTML|eval\s*\(|new\s+Function\s*\()/;
  const offenders = walk(path.join(ROOT, 'src'))
    .filter((file) => /\.(js|jsx|ts|tsx)$/.test(file))
    .flatMap((file) => {
      const rel = path.relative(ROOT, file);
      return fs.readFileSync(file, 'utf8').split(/\r?\n/).flatMap((line, idx) => {
        if (!sinkPattern.test(line)) return [];
        return [`${rel}:${idx + 1}: ${line.trim()}`];
      });
    });
  if (offenders.length) {
    throw new Error(`High-risk DOM sink found:\n${offenders.join('\n')}`);
  }
}

function checkBrowserDialogs() {
  const dialogPattern = /\bwindow\.(?:confirm|alert|prompt)\b|\b(?:confirm|alert|prompt)\s*\(/;
  const offenders = walk(path.join(ROOT, 'src'))
    .filter((file) => /\.(js|jsx|ts|tsx)$/.test(file))
    .flatMap((file) => {
      const rel = path.relative(ROOT, file);
      return fs.readFileSync(file, 'utf8').split(/\r?\n/).flatMap((line, idx) => (
        dialogPattern.test(line) ? [`${rel}:${idx + 1}: ${line.trim()}`] : []
      ));
    });
  if (offenders.length) {
    throw new Error(`Browser-native dialogs are forbidden; use project-managed ConfirmDialog flows:\n${offenders.join('\n')}`);
  }
}

function checkRecapToolGuards() {
  const source = read('src-tauri/src/mcp_server/recap.rs');
  for (const name of ['tool_get_recap_days', 'tool_get_recap_day', 'tool_search_recaps']) {
    const start = source.indexOf(`async fn ${name}(`);
    const end = source.indexOf('\n}', start);
    const body = source.slice(start, end);
    const auth = body.indexOf('require_authenticated_session(app_handle)?');
    const args = body.indexOf('serde_json::from_value');
    if (start < 0 || auth < 0 || args < 0 || auth > args) {
      throw new Error(`${name} must authenticate before processing tool arguments`);
    }
  }
  if (!source.includes('recap::with_current_day(')) {
    throw new Error('Daily recap tool must retain the session, privacy and revision fence');
  }
}

checkRecapToolGuards();
function checkProtectedRecapBoundary() {
  const source = read('src-tauri/src/storage/recap.rs');
  for (const name of ['recap_read', 'recap_write']) {
    const body = source.slice(source.indexOf(`fn ${name}<`));
    const end = body.indexOf('\n    }');
    if (!body.slice(0, end).includes('if !self.is_session_valid()')) {
      throw new Error(`${name} must retain its public session gate`);
    }
  }
  const commit = read('src-tauri/src/storage/recap_protected.rs');
  if (!commit.includes('authorization.check(self)?') || !commit.includes('check_sources_on_connection')) {
    throw new Error('Protected recap commits must validate service authorization and transactional source fences');
  }
  const runner = read('src-tauri/src/ai/recap/runner.rs');
  const check = runner.slice(runner.indexOf('pub fn check(&self)'));
  if (!check.slice(0, check.indexOf('\n    }')).includes('is_silent_read_authorized()')) {
    throw new Error('Recap generation must retain the process background authorization gate');
  }
}
function checkUpdaterTrustBoundary() {
  for (const file of ['src-tauri/src/updater.rs', 'src-tauri/src/lib.rs']) {
    if (/CARBONPAPER_UPDATE_(?:SMOKE|MANIFEST_URL)|is_update_smoke_test_enabled|maybe_run_update_smoke_test/.test(read(file))) {
      throw new Error('Production updater must not expose environment-driven smoke installation or key overrides');
    }
  }
  if (/update\.ps1|powershell\.exe/.test(read('src-tauri/src/updater.rs'))) {
    throw new Error('Updater handoff must use a verified native executable');
  }
}
checkUpdaterTrustBoundary();
checkProtectedRecapBoundary();
checkCommandPolicies();
checkCommandGuardImplementations();
checkRuntimeControlInvariants();
checkProtectedStartupBoundary();
checkDomSinks();
checkBrowserDialogs();
console.log('Security guards passed');
