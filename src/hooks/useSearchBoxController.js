import { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import {
  searchScreenshots,
  fetchThumbnailBatch,
  getSoftDeleteQueueStatus,
  getSmartClusterWorkerStatus,
  normalizeSmartClusterWorkerStatus,
} from '../lib/monitor_api';
import { smartClusterStopDrain } from '../lib/semantic_api';
import { useHmacMigrationStatus } from './useHmacMigrationStatus';
import { isIndexTaskPending, useBackgroundIndexProgress } from './useBackgroundIndexProgress';
import { createLatestTaskQueue } from '../lib/latest_task_queue';

function useDebounce(value, delay) {
  const [debouncedValue, setDebouncedValue] = useState(value);

  useEffect(() => {
    const handler = setTimeout(() => {
      setDebouncedValue(value);
    }, delay);
    return () => {
      clearTimeout(handler);
    };
  }, [value, delay]);

  return debouncedValue;
}

const EMPTY_DELETE_QUEUE_STATUS = {
  pending_screenshots: 0,
  pending_ocr: 0,
  running: false,
};

const EMPTY_CLUSTER_QUEUE_STATUS = {
  pending_count: 0,
  running: false,
  forceRunning: false,
  manualActive: false,
  phase: 'idle',
  total: 0,
  processed: 0,
};

/** Counted progress remains available while a task is waiting or has failed. */
function indexRunPercent(run) {
  if (run.total_known === false || !Number.isFinite(run.total) || run.total <= 0
    || !Number.isFinite(run.processed)) return null;
  return Math.max(0, Math.min(100, (run.processed / run.total) * 100));
}

function indexTaskLabel(run, percent, kind, t) {
  const state = {
    queued: 'Queued', waiting_for_unlock: 'WaitingForUnlock',
    waiting_for_verification: 'WaitingForVerification',
    retry_wait: 'RetryWait', stopping: 'Stopping',
  }[run.phase];
  return t(`search.task.${kind}Index${state || (percent === null ? 'Preparing' : 'SummaryPlaceholder')}`, {
    progress: percent === null ? '…' : Math.round(percent),
  });
}

function annTaskLabel(run, percent, t) {
  const state = {
    waiting_for_unlock: 'WaitingForUnlock',
    waiting_for_verification: 'WaitingForVerification',
    retry_wait: 'RetryWait', failed: 'Failed',
  }[run?.phase] || {
    waiting_for_ac_power: 'WaitingForPower',
    waiting_for_idle: 'WaitingForIdle', input_resumed: 'WaitingForIdle',
  }[run?.wait_reason];
  return t(`search.task.annIndex${state || (percent === null ? 'Preparing' : 'SummaryPlaceholder')}`, {
    progress: percent === null ? '…' : Math.round(percent),
  });
}

function storageCompactionTaskLabel(run, percent, t) {
  const state = {
    waiting_for_unlock: 'WaitingForUnlock',
    waiting_for_verification: 'WaitingForVerification',
    waiting_for_maintenance: 'WaitingForMaintenance',
    retry_wait: 'RetryWait',
  }[run?.phase];
  if (!state && Number.isSafeInteger(run?.optimized_images)) {
    return t('search.task.screenshotOptimizationProgress', { optimized: run.optimized_images });
  }
  return t(`search.task.storageCompaction${state || (percent === null ? 'RunningTitle' : 'SummaryPlaceholder')}`, {
    progress: percent === null ? '…' : Math.round(percent),
  });
}

export function useSearchBoxController({
  onSelectResult,
  onSubmit,
  disabled = false,
  monitorPaused,
  handlePauseMonitor,
  handleResumeMonitor,
  t,
}) {
  const [query, setQuery] = useState('');
  const [results, setResults] = useState([]);
  const [error, setError] = useState(null);
  const [loading, setLoading] = useState(false);
  const [showResults, setShowResults] = useState(false);
  const [thumbCache, setThumbCache] = useState({});
  const [editRevision, setEditRevision] = useState(0);
  const [deleteQueueStatus, setDeleteQueueStatus] = useState(EMPTY_DELETE_QUEUE_STATUS);
  const [deleteQueuePeak, setDeleteQueuePeak] = useState(0);
  const [smartClusterQueueStatus, setSmartClusterQueueStatus] = useState(EMPTY_CLUSTER_QUEUE_STATUS);
  const [smartClusterQueuePeak, setSmartClusterQueuePeak] = useState(0);
  const [downloadProgress, setDownloadProgress] = useState(0);
  const [isDownloadingModels, setIsDownloadingModels] = useState(false);
  const { progress: backgroundIndex } = useBackgroundIndexProgress();

  const debouncedQuery = useDebounce(query, 500);
  const wrapperRef = useRef(null);
  const inputRef = useRef(null);
  const submittedQueryRef = useRef(null);
  const searchQueue = useMemo(() => createLatestTaskQueue(), []);
  const wasPausedRef = useRef(null);
  const handleResumeMonitorRef = useRef(handleResumeMonitor);
  const isMigrating = useHmacMigrationStatus();

  useEffect(() => {
    let disposed = false;
    const changed = (event) => {
      if (disposed || !event.payload?.screenshot_id) return;
      searchQueue.cancel();
      setResults((previous) => previous.filter((item) => item.screenshot_id !== event.payload.screenshot_id));
      setEditRevision((previous) => previous + 1);
    };
    const subscriptions = Promise.all([
      listen('screenshot-edited', changed),
      listen('screenshot-ocr-updated', (event) => { if (event.payload?.status === 'completed') changed(event); }),
    ]);
    return () => { disposed = true; subscriptions.then((unlisten) => unlisten.forEach((dispose) => dispose())); };
  }, [searchQueue]);

  useEffect(() => {
    if (query.trim() !== submittedQueryRef.current) submittedQueryRef.current = null;
  }, [query]);

  useEffect(() => {
    function handleClickOutside(event) {
      if (wrapperRef.current && !wrapperRef.current.contains(event.target)) {
        setShowResults(false);
      }
    }
    document.addEventListener('mousedown', handleClickOutside);
    return () => {
      document.removeEventListener('mousedown', handleClickOutside);
    };
  }, []);

  useEffect(() => {
    searchQueue.cancel();
    if (disabled || !query.trim() || query.trim() !== debouncedQuery.trim()) {
      setResults([]);
      setError(null);
      setLoading(false);
      setShowResults(false);
      return;
    }
    let active = true;
    const doSearch = async () => {
      setLoading(true);
      setError(null);
      try {
        const res = await searchQueue.run(debouncedQuery.trim(),
          (signal) => searchScreenshots(debouncedQuery, 'ocr', { signal }));
        if (!active) return;
        setResults(res);
        const isFocused = document.activeElement === inputRef.current;
        if (isFocused && submittedQueryRef.current !== debouncedQuery.trim()) {
          setShowResults(true);
        }
      } catch (e) {
        if (!active || e?.name === 'AbortError') return;
        console.error('Search failed:', e);
        setError(e.message || String(e));
        setResults([]);
        setShowResults(true);
      } finally {
        if (active) setLoading(false);
      }
    };

    doSearch();
    return () => {
      active = false;
      searchQueue.cancel();
    };
  }, [debouncedQuery, query, disabled, editRevision, searchQueue]);

  useEffect(() => {
    if (!results.length || disabled) {
      setThumbCache({});
      return undefined;
    }
    let active = true;
    const ids = results
      .map((item) => {
        const sid = item.screenshot_id;
        return typeof sid === 'number' && sid > 0 ? sid : null;
      })
      .filter(Boolean);

    if (ids.length === 0) return undefined;
    fetchThumbnailBatch([...new Set(ids)])
      .then((batch) => {
        if (active && batch) setThumbCache(batch);
      })
      .catch(() => {});

    return () => {
      active = false;
    };
  }, [results, disabled]);

  useEffect(() => {
    const handleProgress = (event) => {
      if (event.detail) {
        setDownloadProgress(event.detail.progress ?? 0);
        setIsDownloadingModels(event.detail.active ?? false);
      }
    };
    window.addEventListener('model-download-progress', handleProgress);
    return () => {
      window.removeEventListener('model-download-progress', handleProgress);
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    let timer;
    const loadQueueStatus = async () => {
      try {
        const status = await getSoftDeleteQueueStatus();
        if (!cancelled) {
          setDeleteQueueStatus(status || EMPTY_DELETE_QUEUE_STATUS);
        }
      } catch {
        if (!cancelled) {
          setDeleteQueueStatus(EMPTY_DELETE_QUEUE_STATUS);
        }
      } finally {
        if (!cancelled) timer = setTimeout(loadQueueStatus, 4000);
      }
    };

    loadQueueStatus();
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    let timer;
    const loadClusterStatus = async () => {
      try {
        const config = await invoke('get_advanced_config');
        if (cancelled) return;
        if (config && config.smart_cluster_enabled) {
          const status = await getSmartClusterWorkerStatus();
          if (!cancelled) {
            setSmartClusterQueueStatus(status || EMPTY_CLUSTER_QUEUE_STATUS);
          }
        } else {
          setSmartClusterQueueStatus(EMPTY_CLUSTER_QUEUE_STATUS);
        }
      } catch {
        if (!cancelled) {
          setSmartClusterQueueStatus(EMPTY_CLUSTER_QUEUE_STATUS);
        }
      } finally {
        if (!cancelled) timer = setTimeout(loadClusterStatus, 4000);
      }
    };

    loadClusterStatus();
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, []);

  useEffect(() => {
    let unlisten = null;
    let cancelled = false;
    listen('smart-cluster-progress', ({ payload }) => {
      if (!payload || cancelled) return;
      const normalized = typeof normalizeSmartClusterWorkerStatus === 'function'
        ? normalizeSmartClusterWorkerStatus(payload)
        : payload;
      setSmartClusterQueueStatus((previous) => ({
        ...previous,
        ...normalized,
      }));
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlisten = dispose;
    }).catch((err) => console.warn('Failed to subscribe to smart-cluster-progress:', err));
    return () => {
      cancelled = true;
      if (unlisten) unlisten();
    };
  }, []);

  const pendingDeleteTotal = Number(deleteQueueStatus?.pending_ocr || 0)
    + Number(deleteQueueStatus?.pending_screenshots || 0);
  const hasDeleteTask = Boolean(deleteQueueStatus?.running) || pendingDeleteTotal > 120;
  const deleteProgress = (() => {
    if (!hasDeleteTask) return 0;
    if (pendingDeleteTotal <= 0) return 100;
    if (deleteQueuePeak <= 0) return 0;
    const ratio = ((deleteQueuePeak - pendingDeleteTotal) / deleteQueuePeak) * 100;
    return Math.max(0, Math.min(100, ratio));
  })();

  const clusterManualActive = Boolean(smartClusterQueueStatus?.manualActive)
    || Boolean(smartClusterQueueStatus?.forceRunning);
  const clusterActive = clusterManualActive || Boolean(smartClusterQueueStatus?.running);
  const hasClusterTask = clusterActive
    && (Number(smartClusterQueueStatus?.pending_count || 0) > 0
      || ['queued', 'running', 'waiting', 'stopping', 'retrying']
        .includes(smartClusterQueueStatus?.phase));
  const canCancelClusterTask = hasClusterTask && clusterManualActive;
  const clusterProgress = (() => {
    if (!hasClusterTask) return 0;
    const pending = Number(smartClusterQueueStatus.pending_count || 0);
    const total = Number(smartClusterQueueStatus.total || smartClusterQueuePeak || 0);
    if (pending <= 0) return 100;
    if (total <= 0) return 0;
    const processed = Number(smartClusterQueueStatus.processed || 0);
    const ratio = (processed / total) * 100;
    return Math.max(0, Math.min(100, ratio));
  })();

  const hasSemanticIndexTask = isIndexTaskPending(backgroundIndex.semantic);
  const semanticIndexPercent = indexRunPercent(backgroundIndex.semantic);

  const hasClipIndexTask = isIndexTaskPending(backgroundIndex.clip);
  const clipIndexPercent = indexRunPercent(backgroundIndex.clip);
  const semanticIndexTaskLabel = indexTaskLabel(backgroundIndex.semantic, semanticIndexPercent, 'semantic', t);
  const clipIndexTaskLabel = indexTaskLabel(backgroundIndex.clip, clipIndexPercent, 'clip', t);
  const hasAnnIndexTask = Boolean(backgroundIndex.ann?.recovery_needed
    && (isIndexTaskPending(backgroundIndex.ann) || backgroundIndex.ann.phase === 'failed'));
  const annIndexPercent = Number.isFinite(backgroundIndex.ann?.percent)
    ? Math.max(0, Math.min(100, backgroundIndex.ann.percent)) : null;
  const annIndexTaskLabel = annTaskLabel(backgroundIndex.ann, annIndexPercent, t);
  const hasStorageCompactionTask = isIndexTaskPending(backgroundIndex.storage_compaction);
  const hasScreenshotOptimization = Number.isSafeInteger(backgroundIndex.storage_compaction?.optimized_images);
  const storageCompactionPercent = !hasScreenshotOptimization && Number.isFinite(backgroundIndex.storage_compaction?.percent)
    ? Math.max(0, Math.min(100, backgroundIndex.storage_compaction.percent)) : null;
  const storageCompactionLabel = storageCompactionTaskLabel(
    backgroundIndex.storage_compaction, storageCompactionPercent, t,
  );

  const showProgressBar = hasDeleteTask || hasClusterTask || isDownloadingModels
    || hasStorageCompactionTask || hasSemanticIndexTask || hasClipIndexTask || hasAnnIndexTask;
  const progressFillPercent = (() => {
    if (hasDeleteTask) return deleteProgress <= 0 ? 8 : Math.min(100, deleteProgress);
    if (hasClusterTask) return clusterProgress <= 0 ? 8 : Math.min(100, clusterProgress);
    if (isDownloadingModels) return downloadProgress <= 0 ? 8 : Math.min(100, downloadProgress);
    if (hasStorageCompactionTask) return storageCompactionPercent;
    // Cleanup and downloads take precedence over long index backfills; the
    // dropdown still shows each pending task independently.
    if (hasAnnIndexTask) return annIndexPercent;
    if (hasClipIndexTask) {
      return clipIndexPercent;
    }
    if (hasSemanticIndexTask) {
      return semanticIndexPercent;
    }
    return 0;
  })();
  const progressActive = (() => {
    if (hasDeleteTask || hasClusterTask || isDownloadingModels) return true;
    if (hasStorageCompactionTask) return backgroundIndex.storage_compaction.running;
    if (hasAnnIndexTask) return backgroundIndex.ann.running;
    if (hasClipIndexTask) return backgroundIndex.clip.running;
    if (hasSemanticIndexTask) return backgroundIndex.semantic.running;
    return false;
  })();

  const taskSummaryPlaceholder = (() => {
    if (hasDeleteTask) {
      return t('search.task.summaryPlaceholder', { progress: Math.round(deleteProgress) });
    }
    if (hasClusterTask) {
      return t('search.task.smartClusterSummaryPlaceholder', { progress: Math.round(clusterProgress) });
    }
    if (isDownloadingModels) {
      return t('search.task.modelDownloadSummaryPlaceholder', { progress: Math.round(downloadProgress) });
    }
    if (hasStorageCompactionTask) return storageCompactionLabel;
    if (hasAnnIndexTask) return annIndexTaskLabel;
    if (hasClipIndexTask) {
      return clipIndexTaskLabel;
    }
    if (hasSemanticIndexTask) {
      return semanticIndexTaskLabel;
    }
    return '';
  })();

  useEffect(() => {
    if (!hasDeleteTask) {
      setDeleteQueuePeak(0);
      return;
    }
    if (pendingDeleteTotal > 0) {
      setDeleteQueuePeak((prev) => Math.max(prev, pendingDeleteTotal));
    }
  }, [hasDeleteTask, pendingDeleteTotal]);

  useEffect(() => {
    const running = clusterActive;
    const pending = Number(smartClusterQueueStatus?.pending_count || 0);
    if (!running || pending <= 0) {
      setSmartClusterQueuePeak(0);
      return;
    }
    setSmartClusterQueuePeak((prev) => Math.max(prev, pending));
  }, [clusterActive, smartClusterQueueStatus?.pending_count]);

  useEffect(() => {
    handleResumeMonitorRef.current = handleResumeMonitor;
  }, [handleResumeMonitor]);

  useEffect(() => {
    if (hasClusterTask) {
      if (wasPausedRef.current === null) {
        wasPausedRef.current = !!monitorPaused;
        if (!monitorPaused && handlePauseMonitor) {
          handlePauseMonitor();
        }
      }
    } else if (wasPausedRef.current !== null) {
      const wasPaused = wasPausedRef.current;
      wasPausedRef.current = null;
      if (!wasPaused && handleResumeMonitor) {
        handleResumeMonitor();
      }
    }
  }, [hasClusterTask, monitorPaused, handlePauseMonitor, handleResumeMonitor]);

  useEffect(() => {
    return () => {
      if (wasPausedRef.current === false && handleResumeMonitorRef.current) {
        try {
          handleResumeMonitorRef.current();
        } catch (e) {
          console.warn('[SmartCluster] resume on unmount failed', e);
        }
      }
      wasPausedRef.current = null;
    };
  }, []);

  const handleSelect = (item) => {
    const id = item.screenshot_id;
    onSelectResult({
      id,
      ...item,
      path: item.image_path || item.path,
    });
    setShowResults(false);
  };

  const handleViewMore = (event) => {
    event?.preventDefault?.();
    submittedQueryRef.current = query.trim();
    setShowResults(false);
    onSubmit?.({ query });
  };

  const handleInputFocus = () => {
    submittedQueryRef.current = null;
    setShowResults(true);
  };

  const handleSubmit = (event) => {
    if (event.key !== 'Enter') return;
    event.preventDefault();
    handleViewMore(event);
  };

  const handleCancelCluster = async (event) => {
    event?.stopPropagation();
    try {
      await smartClusterStopDrain();
      const status = await getSmartClusterWorkerStatus();
      setSmartClusterQueueStatus(status || EMPTY_CLUSTER_QUEUE_STATUS);
    } catch (err) {
      console.error('Failed to cancel cluster process:', err);
    }
  };

  return {
    query,
    setQuery,
    results,
    error,
    loading,
    showResults,
    setShowResults,
    debouncedQuery,
    wrapperRef,
    inputRef,
    handleInputFocus,
    thumbCache,
    isMigrating,
    deleteQueueStatus,
    smartClusterQueueStatus,
    downloadProgress,
    hasDeleteTask,
    deleteProgress,
    hasClusterTask,
    canCancelClusterTask,
    clusterProgress,
    hasSemanticIndexTask,
    semanticIndexPercent,
    semanticIndexTaskLabel,
    hasClipIndexTask,
    clipIndexPercent,
    clipIndexTaskLabel,
    hasAnnIndexTask,
    annIndexTaskLabel,
    hasStorageCompactionTask,
    hasScreenshotOptimization,
    storageCompactionLabel,
    showProgressBar,
    progressFillPercent,
    progressActive,
    taskSummaryPlaceholder,
    isDownloadingModels,
    handleSelect,
    handleSubmit,
    handleViewMore,
    handleCancelCluster,
  };
}
