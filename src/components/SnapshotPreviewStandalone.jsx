import React, { useCallback, useEffect, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import { emitTo, listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { Image as ImageIcon, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import SnapshotPreviewDock from './SnapshotPreviewDock';
import { checkAuthSession } from '../lib/auth_api';
import {
  getSnapshotPreviewKey,
  sanitizeSnapshotPreviewState,
  SNAPSHOT_PREVIEW_WINDOW_STATE_KEY,
} from '../lib/snapshot_preview';

function readPreviewState() {
  try {
    const raw = localStorage.getItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY);
    if (!raw) return { tabs: [], activeKey: null };
    const parsed = JSON.parse(raw);
    return sanitizeSnapshotPreviewState(parsed);
  } catch {
    return { tabs: [], activeKey: null };
  }
}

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
      updatedAt: Date.now(),
    };
    try {
      localStorage.setItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY, JSON.stringify(sanitizeSnapshotPreviewState(state)));
      emitTo('main', 'snapshot-preview-state-changed', state).catch(() => {});
    } catch {
      // best-effort POC sync
    }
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
    document.title = title;
  }, [title]);

  useEffect(() => {
    let disposed = false;
    let revoked = false;
    let checking = false;
    const applyState = (state) => {
      if (disposed || !sessionActiveRef.current) return;
      suppressNextEmitRef.current = true;
      setTabs(state.tabs);
      setActiveKey(state.activeKey);
    };
    const revoke = () => {
      if (disposed || revoked) return;
      revoked = true;
      sessionActiveRef.current = false;
      // Unmount the dock and its decrypted caches before another UI action.
      flushSync(() => {
        setTabs([]);
        setActiveKey(null);
        setSessionChecked(true);
      });
      try { localStorage.removeItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY); } catch { }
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
        applyState(readPreviewState());
        setSessionChecked(true);
      }
    };

    const handleStorage = (event) => {
      if (event.key === SNAPSHOT_PREVIEW_WINDOW_STATE_KEY) applyState(readPreviewState());
    };
    const subscriptions = [
      listen('auth-session-changed', ({ payload }) => { if (payload !== true) revoke(); }),
      listen('snapshot-preview-state', ({ payload }) => applyState({
        tabs: Array.isArray(payload?.tabs) ? payload.tabs : [],
        activeKey: payload?.activeKey || null,
      })),
    ];
    let timer;
    Promise.all(subscriptions).then(() => {
      if (disposed || revoked) return;
      void check();
      timer = setInterval(check, 1000);
      window.addEventListener('focus', check);
    }).catch(revoke);
    window.addEventListener('cp-auth-required', revoke);
    window.addEventListener('storage', handleStorage);

    return () => {
      disposed = true;
      sessionActiveRef.current = false;
      clearInterval(timer);
      subscriptions.forEach((subscription) => subscription.then((dispose) => dispose()).catch(() => {}));
      window.removeEventListener('focus', check);
      window.removeEventListener('cp-auth-required', revoke);
      window.removeEventListener('storage', handleStorage);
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
