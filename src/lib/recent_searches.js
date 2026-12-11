import { invoke } from '@tauri-apps/api/core';
import { withAuth } from './auth_api';

const LEGACY_KEY = 'carbonpaper.recentSearches';
let legacyEntries = [];
let pending = Promise.resolve();

// Called at WebView startup, before the lock screen. Keep the old history in
// memory until the first unlocked write to encrypted storage succeeds.
export function stageLegacyRecentSearches() {
  try {
    const raw = localStorage.getItem(LEGACY_KEY);
    if (raw === null) return;
    localStorage.removeItem(LEGACY_KEY);
    const entries = JSON.parse(raw);
    if (!Array.isArray(entries)) return;
    legacyEntries = entries.filter((entry) => typeof entry?.query === 'string' && entry.query.trim())
      .slice(0, 8).map(({ query, mode, at }) => ({
        query: query.trim(),
        mode: mode === 'nl' ? 'nl' : 'ocr',
        at: Number.isSafeInteger(at) ? at : 0,
      }));
  } catch { /* An unavailable WebView store or an invalid legacy list has no history to import. */ }
}

function updateRecentSearches(action) {
  // Keep the order of UI actions and only retire the pending legacy import
  // after an authenticated command succeeds.
  const result = pending.then(async () => {
    const entries = await withAuth(() => invoke('storage_recent_searches', { action, legacy: legacyEntries }));
    legacyEntries = [];
    return entries;
  });
  pending = result.then(() => {}, () => {});
  return result;
}

export const loadRecentSearches = () => updateRecentSearches({ type: 'load' });

export function migrateLegacyRecentSearches() {
  if (legacyEntries.length) void loadRecentSearches().catch(() => {});
}

export function pushRecentSearch(query, mode) {
  return updateRecentSearches({ type: 'record', entry: { query, mode, at: Date.now() } });
}

export const clearRecentSearches = () => updateRecentSearches({ type: 'clear' });
