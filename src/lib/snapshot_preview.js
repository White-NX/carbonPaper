import { captureDateOf } from './search_grouping';

export const SNAPSHOT_PREVIEW_TAB_LIMIT = 8;
export const SNAPSHOT_PREVIEW_WINDOW_LABEL = 'snapshot-preview';
export const SNAPSHOT_PREVIEW_WINDOW_STATE_KEY = 'carbonpaper:snapshot-preview-window-state';

const pickFirst = (...values) => values.find((value) => value !== undefined && value !== null) ?? null;
const pickScreenshotId = (...values) => values.find((value) => Number.isSafeInteger(value) && value > 0) ?? null;

/** CLIP's top-level id identifies an index document; storage uses integer screenshot ids. */
export function getSnapshotScreenshotId(item) {
  return pickScreenshotId(item?.screenshot_id, item?.metadata?.screenshot_id, item?.id);
}

/** The main preview and timeline consume milliseconds, including epoch zero. */
export function searchResultToSnapshotEvent(item) {
  const screenshotId = pickScreenshotId(item?.screenshot_id, item?.metadata?.screenshot_id);
  const path = item?.image_path || item?.metadata?.image_path || item?.path;
  if (screenshotId === null && !path) return null;
  return {
    id: screenshotId ?? -1,
    path,
    appName: item?.process_name || item?.metadata?.process_name,
    windowTitle: item?.window_title || item?.metadata?.window_title,
    timestamp: captureDateOf(item)?.getTime() ?? null,
    _fromNlSearch: item?.similarity !== undefined || item?.distance !== undefined
      || (item?.metadata?.screenshot_id !== undefined && item?.screenshot_id === undefined),
  };
}

function previewCreatedAt(item) {
  if (item?.captured_at_ms !== undefined) return captureDateOf(item)?.toISOString() ?? null;
  return pickFirst(item?.screenshot_created_at, item?.metadata?.screenshot_created_at, item?.created_at, item?.metadata?.created_at);
}

function explicitCaptureTime(item) {
  return item?.captured_at_ms === undefined ? {} : { captured_at_ms: captureDateOf(item)?.getTime() ?? null };
}

export function getSnapshotPreviewKey(item) {
  const id = getSnapshotScreenshotId(item);
  if (id !== null) return `id:${id}`;
  const path = item?.image_path || item?.path || item?.metadata?.image_path;
  return path ? `path:${path}` : null;
}

export function normalizeSnapshotPreviewItem(item, options = {}) {
  const {
    thumbnailSrc = null,
    sourceLabel = null,
    sourceDetail = null,
    sourceType = null,
  } = options;

  const screenshotId = getSnapshotScreenshotId(item);
  const imagePath = item?.image_path || item?.path || item?.metadata?.image_path;
  // screenshot_created_at 排在前面：搜索结果的 created_at 是 OCR 行的写入时间，
  // 晚于截图本身，拿它当截图时刻会偏。其他来源没有这个字段，自然落到 created_at。
  const createdAt = previewCreatedAt(item);

  return {
    ...item,
    ...explicitCaptureTime(item),
    screenshot_id: screenshotId,
    id: screenshotId,
    image_path: imagePath,
    path: imagePath,
    created_at: createdAt,
    process_name: item?.process_name || item?.appName || item?.metadata?.process_name || null,
    window_title: item?.window_title || item?.windowTitle || item?.metadata?.window_title || null,
    category: item?.category || item?.metadata?.category || null,
    thumbnailSrc: thumbnailSrc || item?.thumbnailSrc || null,
    sourceLabel: sourceLabel || item?.sourceLabel || item?.source?.label || null,
    sourceDetail: sourceDetail || item?.sourceDetail || item?.source?.detail || null,
    sourceType: sourceType || item?.sourceType || item?.source?.type || null,
  };
}

export function snapshotPreviewRestoreIds(state) {
  const tabs = Array.isArray(state?.tabs) ? state.tabs : [];
  const ids = [...new Set(tabs.map(getSnapshotScreenshotId).filter((id) => id !== null))]
    .slice(-SNAPSHOT_PREVIEW_TAB_LIMIT);
  const activeId = ids.find((id) => `id:${id}` === state?.activeKey) ?? ids[0] ?? null;
  return { ids, activeId };
}

export function persistSnapshotPreviewState(state) {
  const restore = snapshotPreviewRestoreIds(state);
  try {
    if (restore.ids.length) {
      localStorage.setItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY, JSON.stringify(restore));
    } else {
      localStorage.removeItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY);
    }
  } catch { /* The live preview uses window events even without WebView storage. */ }
}

/** Also replaces any older state that included titles, paths and search terms. */
export function readSnapshotPreviewState() {
  try {
    const raw = localStorage.getItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY);
    if (raw !== null) {
      const stored = JSON.parse(raw);
      const restore = snapshotPreviewRestoreIds(Array.isArray(stored?.ids) ? {
        tabs: stored.ids.map((id) => ({ screenshot_id: id })),
        activeKey: `id:${stored.activeId}`,
      } : stored);
      if (!restore.ids.length || JSON.stringify(restore) !== raw) {
        localStorage.removeItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY);
        if (restore.ids.length) localStorage.setItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY, JSON.stringify(restore));
      }
      return {
        tabs: restore.ids.map((id) => ({ screenshot_id: id })),
        activeKey: restore.activeId === null ? null : `id:${restore.activeId}`,
      };
    }
  } catch {
    try { localStorage.removeItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY); } catch { }
  }
  return { tabs: [], activeKey: null };
}
