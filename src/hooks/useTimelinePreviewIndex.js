import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getTimelineIndex, getTimelineUsage } from '../lib/monitor_api';
import { createTimelineIndex } from '../lib/timeline_index';
import { TIMELINE_PREVIEW_THUMBNAIL_ITEMS } from '../lib/timeline_preview_cache';
import { createTimelineRequestQueue } from '../lib/timeline_requests';

const REFRESH_MS = 5000;
const OVERVIEW_REFRESH_MS = 60_000;
const OVERSCAN = 0.25;

/** Use full detail coverage and a pixel-sized sample at overview zooms. */
export default function useTimelinePreviewIndex({ enabled, paused, revision, viewStart, viewEnd, overviewWidth = 0, includeUsage = false }) {
  const [index, setIndex] = useState(null);
  const [usage, setUsage] = useState(null);
  const indexRef = useRef(null);
  const requestedRef = useRef(null);
  const usageRequestedRef = useRef(null);
  const viewRef = useRef(null);
  const sampled = overviewWidth > 0;
  viewRef.current = { enabled, paused, start: viewStart, end: viewEnd, overviewWidth };

  const queue = useMemo(() => createTimelineRequestQueue(
    ({ start, end, sampleMs }, signal) => getTimelineIndex(start, end, { signal, sampleBucketMs: sampleMs }),
    {
      onResult: (entries, { start, end, sampleMs }) => {
        if (!viewRef.current.enabled) return;
        const loaded = createTimelineIndex(entries, start, end, { sampled: sampleMs != null });
        indexRef.current = loaded;
        setIndex(loaded);
      },
      onError: (error) => {
        requestedRef.current = null;
        console.error('[Timeline] Preview index load error:', error);
      },
    },
  ), []);

  const usageQueue = useMemo(() => createTimelineRequestQueue(
    ({ start, end }, signal) => getTimelineUsage(start, end, { signal }),
    {
      onResult: (usage) => setUsage(usage),
      onError: (error) => {
        usageRequestedRef.current = null;
        console.error('[Timeline] Usage range load error:', error);
      },
    },
  ), []);

  const ensure = useCallback((refresh = false) => {
    const { enabled: live, paused: busy, start, end, overviewWidth: width } = viewRef.current;
    if (!live || busy || !Number.isFinite(start) || !Number.isFinite(end) || start >= end) return;
    const span = end - start;
    const range = { start: start - span * OVERSCAN, end: end + span * OVERSCAN };
    const covers = (requested) => requested
      && requested.start <= start - span * 0.1 && requested.end >= end + span * 0.1;
    // Reserve two entries for the range neighbours and one for bucket alignment.
    const count = Math.min(TIMELINE_PREVIEW_THUMBNAIL_ITEMS - 3, Math.ceil(width * (1 + 2 * OVERSCAN)));
    const sampleMs = sampled ? 1000 * Math.ceil((range.end - range.start) / count / 1000) : undefined;
    const requested = requestedRef.current;
    const densityCovered = !sampled || (requested?.sampleMs >= sampleMs * 0.8 && requested.sampleMs <= sampleMs * 1.25);
    const covered = covers(requested) && densityCovered;
    const now = Date.now();
    const refreshIndex = refresh && (!sampled || (requested?.end >= now - OVERVIEW_REFRESH_MS
      && now - requested.requestedAt >= OVERVIEW_REFRESH_MS));
    if (!covered || refreshIndex) {
      const next = { ...range, sampleMs, requestedAt: now };
      requestedRef.current = next;
      queue.request(next, { refresh: refresh && covered });
    }
    const usageCovered = covers(usageRequestedRef.current);
    // Completed history only needs a new usage read on navigation or invalidation.
    if (includeUsage && (!usageCovered || (refresh && range.end >= Date.now() - 60_000))) {
      usageRequestedRef.current = range;
      usageQueue.request(range, { refresh: refresh && usageCovered });
    }
  }, [includeUsage, sampled, queue, usageQueue]);

  useEffect(() => {
    queue.cancel();
    usageQueue.cancel();
    requestedRef.current = null;
    usageRequestedRef.current = null;
    indexRef.current = null;
    setIndex(null);
    setUsage(null);
    return () => {
      queue.cancel();
      usageQueue.cancel();
      requestedRef.current = null;
      usageRequestedRef.current = null;
      indexRef.current = null;
    };
  }, [enabled, revision, sampled, queue, usageQueue]);

  useEffect(() => { ensure(); }, [enabled, paused, revision, viewStart, viewEnd, overviewWidth, ensure]);
  useEffect(() => {
    if (!enabled) return undefined;
    const timer = setInterval(() => ensure(true), REFRESH_MS);
    return () => clearInterval(timer);
  }, [enabled, ensure]);

  const read = useCallback((time, atOrBefore = !sampled) => {
    const loaded = indexRef.current;
    if (loaded?.sampled !== sampled || (sampled && atOrBefore)) return undefined;
    return loaded.nearest(time, atOrBefore);
  }, [sampled]);
  return { index: index?.sampled === sampled ? index : null, usage, read };
}
