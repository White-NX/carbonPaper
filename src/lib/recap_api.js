import { invoke } from '@tauri-apps/api/core';
import { withAuth } from './auth_api';

const read = (command, args) => withAuth(() => invoke(command, args), { autoPrompt: false });
const write = (command, args) => withAuth(() => invoke(command, args), { autoPrompt: true });

export const getRecapSettings = () => read('recap_get_settings');
export const getRecapUsage = () => read('recap_get_usage');
export const saveRecapSettings = (settings) => write('recap_save_settings', { settings });
export const listRecapDays = () => read('recap_list_days');
export const getRecapDay = (date, options = {}) => read('recap_get_day', { date, ...options });
export const getSnapshotRecapContext = (screenshotId) => read('recap_get_snapshot_context', { screenshotId });
export const getRecapRecords = (date, batchStartMs = null, cursor = null) => read('recap_get_records', { date, batchStartMs, cursor });
export const getRecapProgress = (date, options = {}) => read('recap_get_progress', { date, ...options });
export const generateRecap = (date, force = false) => write('recap_generate', { date, force });
export const cancelRecap = () => invoke('recap_cancel');
export const deleteRecap = (date) => write('recap_delete', { date });
export const correctRecap = (date, correction) => write('recap_correct', { date, correction });
export const searchRecaps = (request) => read('recap_search', { request });
export const getRecapSearchStatus = () => read('recap_search_status');
export const prepareRecapSearch = () => write('recap_prepare_search');
export const cancelRecapSearchIndex = () => invoke('recap_cancel_search_index');

export function localDate(date = new Date()) {
  return `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, '0')}-${String(date.getDate()).padStart(2, '0')}`;
}

export function sourceResult(source) {
  return { screenshot_id: source.id, timestamp: source.timestamp_ms / 1000, process_name: source.process_name, window_title: source.window_title };
}

/** Rebind an activity deep link after corrections or regeneration. */
export function resolveRecapNavigation(day, navigation) {
  if (!day || day.date !== navigation?.date) return null;
  const activities = (day.batches || []).flatMap((batch) => batch.activities || []);
  const hasSnapshot = Number.isSafeInteger(navigation.screenshot_id) && navigation.screenshot_id > 0;
  const belongs = (activity) => activity.member_ids?.includes(navigation.screenshot_id)
    || activity.sources?.some((source) => source.id === navigation.screenshot_id);
  let activity = activities.find((item) => item.id === navigation.activity_id && (!hasSnapshot || belongs(item)));
  if (!activity && hasSnapshot) activity = activities.find(belongs);
  if (activity) return { taskId: activity.task_id, activityId: activity.id };
  if (!hasSnapshot && day.threads?.some((thread) => thread.id === navigation.task_id)) {
    return { taskId: navigation.task_id, activityId: null };
  }
  return null;
}

export function recapErrorKey(error) {
  const code = String(error?.message ?? error ?? '').match(/\b(RECAP_[A-Z_]+|AI_[A-Z_]+|AUTH_REQUIRED|MAINTENANCE_IN_PROGRESS|PRIVACY_FILTER_UNAVAILABLE)/)?.[1];
  return `recap.errors.${code || 'unknown'}`;
}

/** Only controller-owned token limit codes and numeric fields enter notices. */
export function recapBudgetIssue(error) {
  const value = String(error?.message ?? error ?? '');
  const code = value.split(':', 1)[0];
  const scope = ['RECAP_BUDGET_EXHAUSTED', 'RECAP_DAILY_INPUT_EXHAUSTED', 'RECAP_DAILY_OUTPUT_EXHAUSTED', 'RECAP_MAINLINE_HEADROOM'].includes(code) ? 'daily'
    : ['RECAP_RUN_INPUT_EXHAUSTED', 'RECAP_RUN_OUTPUT_EXHAUSTED'].includes(code) ? 'run'
      : code === 'AI_CONTEXT_LIMIT' ? 'context' : null;
  if (!scope) return null;
  const fields = value.match(/^[A-Z_]+: limit=(\d+), used=(\d+), requested=(\d+), available=(\d+)$/);
  const numbers = fields?.slice(1).map(Number);
  const valid = numbers?.every(number => Number.isSafeInteger(number) && number >= 0) && numbers[2] > numbers[3];
  return { scope, ...(valid ? { requested: numbers[2], available: numbers[3] } : {}) };
}

/** Join adjacent displayed occurrences only when the task and description agree.
 * Keep each original activity so correction controls still address backend IDs.
 */
export function groupRecapActivities(batches) {
  const activities = batches.flatMap((b) => b.activities || []).sort((a, b) => a.start_ms - b.start_ms);
  const groups = [];
  for (const activity of activities) {
    const last = groups.at(-1);
    if (last && last.task_id === activity.task_id && activity.start_ms - last.end_ms <= 600000) {
      last.end_ms = Math.max(last.end_ms, activity.end_ms);
      last.activities.push(activity);
    } else {
      groups.push({ task_id: activity.task_id, task_title: activity.task_title, start_ms: activity.start_ms, end_ms: activity.end_ms, activities: [activity] });
    }
  }
  return groups;
}
