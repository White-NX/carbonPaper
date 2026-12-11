import React, { useCallback, useEffect, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import { emitTo, listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { Image as ImageIcon, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import SnapshotPreviewDock from './SnapshotPreviewDock';
import { checkAuthSession } from '../lib/auth_api';
import { getTimelineDetails } from '../lib/monitor_api';
import {
  getSnapshotPreviewKey,
  normalizeSnapshotPreviewItem,
  persistSnapshotPreviewState,
  readSnapshotPreviewState,
} from '../lib/snapshot_preview';

function getSnapshotTitle(tab, t) {
  if (!tab) return t('snapshotPreview.windowTitle');
  const id = tab.screenshot_id || tab.id;
  return tab.window_title
    || tab.metadata?.window_title
    || tab.process_name
    || tab.metadata?.process_name
    || (id ? t('snapshotPreview.snapshotWithId', { id }) : t('snapshotPreview.windowTitle'));
}

function applyThemeFromStorage() {
  const saved = localStorage.getItem('theme');
  const prefersDark = window.matchMedia?.('(prefers-color-scheme: dark)').matches;
  const dark = saved ? saved === 'dark' : prefersDark;
  document.documentElement.classList.toggle('dark', !!dark);
}

function StandaloneTitleBar({ title }) {
  const { t } = useTranslation();
  const appWindow = getCurrentWindow();

  const startDrag = (event) => {
    if (event.button !== 0) return;
    appWindow.startDragging().catch(() => {});
  };

  const closeWindow = () => {
    appWindow.close().catch(() => {});
  };

  return (
    <div
      className="flex h-10 shrink-0 select-none items-center gap-2 border-b border-ide-border bg-ide-panel px-3"
      onMouseDown={startDrag}
      data-tauri-drag-region
    >
      <ImageIcon className="h-4 w-4 shrink-0 text-ide-accent" />
      <div className="min-w-0 flex-1 truncate text-sm font-medium text-ide-text" title={title}>
        {title}
      </div>
      <button
        type="button"
        className="rounded p-1.5 text-ide-muted transition-colors hover:bg-red-500/15 hover:text-red-400"
        onMouseDown={(event) => event.stopPropagation()}
        onClick={closeWindow}
        title={t('common.close')}
      >
        <X className="h-4 w-4" />
      </button>
    </div>
  );
}

export default function SnapshotPreviewStandalone() {
  const { t } = useTranslation();
  const [tabs, setTabs] = useState([]);
  const [activeKey, setActiveKey] = useState(null);
  const [sessionChecked, setSessionChecked] = useState(false);
  const sessionActiveRef = useRef(false);
  const suppressNextEmitRef = useRef(false);
  const closeTimerRef = useRef(null);

  const activeTab = tabs.find((tab) => getSnapshotPreviewKey(tab) === activeKey) || tabs[0] || null;
  const title = getSnapshotTitle(activeTab, t);

  const persistAndNotify = useCallback((nextTabs, nextActiveKey) => {
    const state = {
      tabs: nextTabs,
      activeKey: nextActiveKey,
    };
    persistSnapshotPreviewState(state);
    emitTo('main', 'snapshot-preview-state-changed', state).catch(() => {});
  }, []);

  useEffect(() => {
    applyThemeFromStorage();
    const handleStorage = (event) => {
      if (event.key === 'theme') applyThemeFromStorage();
    };
    window.addEventListener('storage', handleStorage);
    return () => window.removeEventListener('storage', handleStorage);
  }, []);

  useEffect(() => {
    let disposed = false;
    let revoked = false;
    let checking = false;
    let pendingState = null;
    const restore = new AbortController();
    const applyState = (state) => {
      if (disposed || !sessionActiveRef.current) return;
      suppressNextEmitRef.current = true;
      setTabs(state.tabs);
      setActiveKey(state.activeKey);
      setSessionChecked(true);
    };
    const revoke = () => {
      if (disposed || revoked) return;
      revoked = true;
      sessionActiveRef.current = false;
      pendingState = null;
      restore.abort();
      // Unmount the dock and its decrypted caches before another UI action.
      flushSync(() => {
        setTabs([]);
        setActiveKey(null);
        setSessionChecked(true);
      });
      persistSnapshotPreviewState(null);
    };

    const restoreSavedTabs = async () => {
      const state = readSnapshotPreviewState();
      if (state.tabs.length) {
        try {
          const ids = state.tabs.map((tab) => tab.screenshot_id);
          const records = await getTimelineDetails(ids, { signal: restore.signal });
          const byId = new Map(records.map((record) => [record.id, record]));
          state.tabs = state.tabs.map((tab) => {
            const record = byId.get(tab.screenshot_id);
            if (!record) return tab;
            const { id, image_path, created_at, window_title, process_name, category } = record;
            return normalizeSnapshotPreviewItem({ id, image_path, created_at, window_title, process_name, category });
          });
        } catch { /* An ID-only tab can still load its details when selected. */ }
      }
      if (!restore.signal.aborted) applyState(state);
    };

    const check = async () => {
      if (disposed || revoked || checking) return;
      checking = true;
      const valid = await checkAuthSession({ fresh: true });
      checking = false;
      if (disposed || revoked) return;
      if (!valid) {
        revoke();
      } else if (!sessionActiveRef.current) {
        sessionActiveRef.current = true;
        if (pendingState) {
          applyState(pendingState);
          pendingState = null;
        } else {
          void restoreSavedTabs();
        }
        emitTo('main', 'snapshot-preview-ready').catch(() => {});
      }
    };

    const subscriptions = [
      listen('auth-session-changed', ({ payload }) => { if (payload !== true) revoke(); }),
      listen('snapshot-preview-state', ({ payload }) => {
        if (disposed || revoked) return;
        restore.abort();
        const state = { tabs: Array.isArray(payload?.tabs) ? payload.tabs : [], activeKey: payload?.activeKey || null };
        if (sessionActiveRef.current) applyState(state);
        else pendingState = state;
      }),
    ];
    let timer;
    Promise.all(subscriptions).then(() => {
      if (disposed || revoked) return;
      void check();
      timer = setInterval(check, 1000);
      window.addEventListener('focus', check);
    }).catch(revoke);
    window.addEventListener('cp-auth-required', revoke);

    return () => {
      disposed = true;
      sessionActiveRef.current = false;
      restore.abort();
      clearInterval(timer);
      subscriptions.forEach((subscription) => subscription.then((dispose) => dispose()).catch(() => {}));
      window.removeEventListener('focus', check);
      window.removeEventListener('cp-auth-required', revoke);
    };
  }, []);

  useEffect(() => {
    if (!sessionChecked) return undefined;
    if (tabs.length > 0) {
      if (closeTimerRef.current) {
        clearTimeout(closeTimerRef.current);
        closeTimerRef.current = null;
      }
      return undefined;
    }

    closeTimerRef.current = setTimeout(() => {
      getCurrentWindow().close().catch(() => {});
    }, 120);

    return () => {
      if (closeTimerRef.current) {
        clearTimeout(closeTimerRef.current);
        closeTimerRef.current = null;
      }
    };
  }, [sessionChecked, tabs.length]);

  useEffect(() => {
    if (!sessionActiveRef.current) return;
    if (suppressNextEmitRef.current) {
      suppressNextEmitRef.current = false;
      return;
    }
    persistAndNotify(tabs, activeKey);
  }, [activeKey, persistAndNotify, tabs]);

  const handleActiveChange = useCallback((key) => {
    setActiveKey(key);
  }, []);

  const closeTab = useCallback((key) => {
    setTabs((prev) => {
      const closingIndex = prev.findIndex((tab) => getSnapshotPreviewKey(tab) === key);
      const next = prev.filter((tab) => getSnapshotPreviewKey(tab) !== key);
      if (activeKey === key) {
        const fallback = next[closingIndex] || next[closingIndex - 1] || next[0] || null;
        setActiveKey(fallback ? getSnapshotPreviewKey(fallback) : null);
      }
      return next;
    });
  }, [activeKey]);

  const clearTabs = useCallback(() => {
    setTabs([]);
    setActiveKey(null);
  }, []);

  const openInMainPreview = useCallback((tab) => {
    const target = tab || activeTab;
    if (!sessionActiveRef.current || !target) return;
    emitTo('main', 'snapshot-preview-open-main', target).catch(() => {});
  }, [activeTab]);

  return (
    <div className="h-screen w-screen overflow-hidden bg-transparent p-[3px] text-ide-text">
      <div className="flex h-full w-full flex-col overflow-hidden rounded-md border border-ide-border bg-ide-bg shadow-2xl">
        <StandaloneTitleBar title={title} />
        <div className="min-h-0 flex-1">
          {tabs.length > 0 && (
            <SnapshotPreviewDock
              tabs={tabs}
              activeKey={activeKey}
              onActiveChange={handleActiveChange}
              onCloseTab={closeTab}
              onClear={clearTabs}
              onOpenInMainPreview={openInMainPreview}
              standalone
            />
          )}
        </div>
      </div>
    </div>
  );
}
