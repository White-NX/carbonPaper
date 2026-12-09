import { useCallback, useEffect, useMemo, useRef } from 'react';
import { fetchThumbnailBatch } from '../lib/monitor_api';
import { createTimelineBatchQueue } from '../lib/timeline_batch_queue';
import { subscribeTimelineImageInvalidation } from '../lib/timeline_image_cache';
import { timelineIndexedPreviewEvents } from '../lib/timeline_index';
import {
  createTimelinePreviewCache,
  TIMELINE_PREVIEW_THUMBNAIL_BYTES,
  TIMELINE_PREVIEW_THUMBNAIL_ITEMS,
} from '../lib/timeline_preview_cache';

/** Prefetch screen targets and yield to foreground hover work. */
export default function useTimelinePreviewThumbnails({
  index, viewStart, viewEnd, width, trackLeft,
  enabled, paused = false, revision, onLoad,
}) {
  const cache = useMemo(() => createTimelinePreviewCache({
    maxItems: TIMELINE_PREVIEW_THUMBNAIL_ITEMS, maxBytes: TIMELINE_PREVIEW_THUMBNAIL_BYTES,
  }), []);
  const planned = useMemo(() => {
    const events = timelineIndexedPreviewEvents(index, viewStart, viewEnd, {
      width, trackLeft, pixelRatio: globalThis.devicePixelRatio || 1, limit: TIMELINE_PREVIEW_THUMBNAIL_ITEMS,
    });
    return new Map(events.map((event) => [event.id, event]));
  }, [index, viewStart, viewEnd, width, trackLeft]);
  const plannedRef = useRef(planned);
  const sampledRef = useRef(false);
  const priorityRef = useRef(null);
  const enabledRef = useRef(enabled);
  const pausedRef = useRef(paused);
  const foregroundBusyRef = useRef(false);
  const onLoadRef = useRef(onLoad);
  plannedRef.current = planned;
  sampledRef.current = Boolean(index?.sampled);
  enabledRef.current = enabled;
  pausedRef.current = paused;
  onLoadRef.current = onLoad;

  const queue = useMemo(() => createTimelineBatchQueue(
    (ids, { signal }) => fetchThumbnailBatch(ids, { signal, cachedOnly: true }),
    {
      batchSize: () => sampledRef.current ? 12 : 4,
      isLoaded: cache.has,
      onResult: (batch, ids) => {
        if (!enabledRef.current) return [];
        const loaded = [];
        for (const id of ids) {
          const event = priorityRef.current?.id === id ? priorityRef.current : plannedRef.current.get(id);
          if (event && cache.set(id, batch?.[id])) loaded.push({ event, imageSrc: batch[id] });
        }
        const accepted = loaded.filter(({ event }) => cache.has(event.id));
        if (accepted.length) onLoadRef.current?.(accepted);
        return accepted.map(({ event }) => event.id);
      },
      // Missing/corrupt disk thumbnails are skipped; originals remain available.
      onError: () => {},
    },
  ), [cache]);

  useEffect(() => subscribeTimelineImageInvalidation((id) => {
    cache.delete(id);
    priorityRef.current = null;
    queue.reset();
  }), [cache, queue]);

  useEffect(() => {
    cache.clear();
    priorityRef.current = null;
    foregroundBusyRef.current = false;
    queue.setPaused(true);
    queue.reset();
    return () => {
      queue.setPaused(true);
      queue.reset();
      cache.clear();
    };
  }, [enabled, revision, cache, queue]);

  useEffect(() => {
    const ids = [...planned.keys()];
    const priority = priorityRef.current;
    cache.retain(priority && !planned.has(priority.id) ? [...ids, priority.id] : ids);
    queue.setIds(ids, { paused: !enabled || paused || foregroundBusyRef.current });
  }, [planned, enabled, paused, revision, cache, queue]);

  const setForegroundBusy = useCallback((busy) => {
    if (foregroundBusyRef.current === busy) return;
    foregroundBusyRef.current = busy;
    queue.setPaused(!enabledRef.current || pausedRef.current || busy);
  }, [queue]);

  const prioritize = useCallback((event) => {
    const sameId = priorityRef.current?.id === event?.id;
    priorityRef.current = event;
    if (sameId && (!event || cache.has(event.id))) return;
    if (event && !cache.has(event.id)) queue.invalidate(event.id);
    queue.setPriority(event?.id ?? null);
  }, [cache, queue]);

  const remove = useCallback((id) => {
    cache.delete(id);
    queue.invalidate(id);
  }, [cache, queue]);

  return useMemo(() => ({ has: cache.has, read: cache.get, remove, prioritize, setForegroundBusy }), [cache, remove, prioritize, setForegroundBusy]);
}
