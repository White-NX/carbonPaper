import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchImage, getTimelineDetails, getTimelineNearest } from '../lib/monitor_api';
import { createTimelineBatchQueue } from '../lib/timeline_batch_queue';
import { subscribeTimelineImageInvalidation } from '../lib/timeline_image_cache';
import { createTimelineRequestQueue } from '../lib/timeline_requests';
import {
  isTimelinePreviewNearby, timelineEventFromRecord, timelinePreviewLookup,
} from '../lib/timeline_interaction';
import { createTimelinePreviewCache } from '../lib/timeline_preview_cache';
import useTimelinePreviewThumbnails from './useTimelinePreviewThumbnails';

const HOVER_DELAY_MS = 100;
const HOLD_MS = 180;
const EXIT_MS = 180;
const CACHE_BYTES = 16 * 1024 * 1024;
const CACHE_ITEMS = 6;
const WARM_OVERVIEW_RADIUS_PX = 4;
const NO_EVENTS = [];
const empty = { target: null, event: null, imageSrc: null, source: null, visible: false, error: false };

function cancelTimer(timer) {
  clearTimeout(timer.current);
  timer.current = null;
}

async function decodeOriginal(imageSrc, signal) {
  if (imageSrc && typeof Image !== 'undefined' && typeof Image.prototype.decode === 'function') {
    const image = new Image();
    image.decoding = 'async';
    image.src = imageSrc;
    await image.decode();
  }
  if (signal.aborted) throw new DOMException('Preview cancelled', 'AbortError');
  return imageSrc;
}

/** Select one screenshot for both the moving thumbnail and the settled preview. */
export default function useTimelineHoverPreview({
  enabled, revision, onBusyChange, events = NO_EVENTS, viewStart, viewEnd, width, trackLeft, prefetchPaused,
  previewIndex,
}) {
  const [state, setState] = useState(empty);
  const targetRef = useRef(null);
  const resolvedRef = useRef(null);
  const cache = useMemo(() => createTimelinePreviewCache({ maxItems: CACHE_ITEMS, maxBytes: CACHE_BYTES }), []);
  const metadata = useMemo(() => new Map(), []);
  const eventsRef = useRef(null);
  eventsRef.current = useMemo(() => new Map(events.map((event) => [event.id, event])), [events]);
  const hoverTimerRef = useRef(null);
  const holdTimerRef = useRef(null);
  const exitTimerRef = useRef(null);
  const enabledRef = useRef(enabled);
  const nearestBusyRef = useRef(false);
  const foregroundRef = useRef(false);
  const imageQueueRef = useRef(null);
  const detailsQueueRef = useRef(null);
  const busyCallbackRef = useRef(onBusyChange);
  enabledRef.current = enabled;
  busyCallbackRef.current = onBusyChange;

  const index = previewIndex;
  const indexRef = useRef(index);
  indexRef.current = index;
  const decorate = useCallback((event) => event ? {
    ...eventsRef.current.get(event.id), ...event, ...metadata.get(event.id), id: event.id, timestamp: event.timestamp,
  } : event, [metadata]);
  const remember = useCallback((record) => {
    const event = timelineEventFromRecord(record);
    if (!event) return null;
    metadata.delete(event.id);
    metadata.set(event.id, event);
    while (metadata.size > 128) metadata.delete(metadata.keys().next().value);
    return event;
  }, [metadata]);

  const present = useCallback((target, event, imageSrc, source, { error = false, waiting = false } = {}) => {
    if (!waiting) cancelTimer(holdTimerRef);
    cancelTimer(exitTimerRef);
    setState((previous) => {
      if (previous.visible && previous.imageSrc) {
        if (previous.event.id === event.id && ((!imageSrc && !error) || (source === 'thumbnail' && previous.source === 'original'))) {
          return { ...previous, target, event };
        }
        if (waiting) return previous;
      }
      return { target, event, imageSrc, source, visible: true, error };
    });
  }, []);

  const fade = useCallback(() => {
    cancelTimer(holdTimerRef);
    if (exitTimerRef.current !== null) return;
    setState((previous) => previous.visible ? { ...previous, visible: false } : previous);
    exitTimerRef.current = setTimeout(() => {
      exitTimerRef.current = null;
      setState(empty);
    }, EXIT_MS);
  }, []);

  const hold = useCallback(() => {
    if (holdTimerRef.current !== null) return;
    // A stream of mousemoves in the same gap must not extend the grace period.
    holdTimerRef.current = setTimeout(() => {
      const target = targetRef.current;
      const resolved = resolvedRef.current;
      if (target && resolved?.time === target.time && resolved.event) {
        present(target, resolved.event, null, null);
      } else {
        fade();
      }
    }, HOLD_MS);
  }, [fade, present]);

  const handleThumbnailsLoaded = useCallback((loaded) => {
    const target = targetRef.current;
    const resolved = resolvedRef.current;
    if (!enabledRef.current || !target) return;
    const event = resolved?.time === target.time ? resolved.event : null;
    const matching = event && loaded.find((entry) => entry.event.id === event.id);
    if (matching) present(target, event, matching.imageSrc, 'thumbnail');
  }, [present]);
  const thumbnails = useTimelinePreviewThumbnails({
    index: index.index, viewStart, viewEnd, width, trackLeft,
    enabled, paused: prefetchPaused, revision, onLoad: handleThumbnailsLoaded,
  });

  const notifyBusy = useCallback(() => {
    const id = resolvedRef.current?.event?.id;
    const busy = Boolean(targetRef.current) && (nearestBusyRef.current
      || (foregroundRef.current && id != null
        && (imageQueueRef.current?.isBusy([id]) || detailsQueueRef.current?.isBusy([id]))));
    thumbnails.setForegroundBusy(busy);
    busyCallbackRef.current?.(busy);
  }, [thumbnails]);

  const imageQueue = useMemo(() => createTimelineBatchQueue(async ([id], { signal }) => {
    if (signal.aborted) throw new DOMException('Preview cancelled', 'AbortError');
    const imageSrc = await fetchImage(id);
    if (signal.aborted) throw new DOMException('Preview cancelled', 'AbortError');
    return decodeOriginal(imageSrc, signal);
  }, {
    batchSize: 1,
    isLoaded: cache.has,
    onResult: (imageSrc, [id]) => {
      const target = targetRef.current;
      if (!enabledRef.current || !target) return [];
      cache.set(id, imageSrc);
      const resolved = resolvedRef.current;
      if (resolved?.time === target.time && resolved.event?.id === id) {
        const thumbnailSrc = !imageSrc ? thumbnails.read(id) : null;
        present(target, resolved.event, imageSrc || thumbnailSrc,
          imageSrc ? 'original' : thumbnailSrc ? 'thumbnail' : null, { error: !imageSrc });
      }
      return imageSrc ? [id] : [];
    },
    onError: () => {
      const target = targetRef.current;
      const resolved = resolvedRef.current;
      if (enabledRef.current && target && target.time === resolved?.time && resolved.event) {
        const imageSrc = thumbnails.read(resolved.event.id);
        present(target, resolved.event, imageSrc, imageSrc ? 'thumbnail' : null, { error: true });
      }
    },
    onSettled: notifyBusy,
  }), [cache, thumbnails, notifyBusy, present]);
  imageQueueRef.current = imageQueue;

  const detailsQueue = useMemo(() => createTimelineBatchQueue(getTimelineDetails, {
    batchSize: 1,
    isLoaded: (id) => metadata.has(id) || eventsRef.current.get(id)?.appName != null,
    onResult: (records) => {
      if (!enabledRef.current) return [];
      const accepted = (records || []).map(remember).filter(Boolean);
      const resolved = resolvedRef.current;
      if (targetRef.current?.time === resolved?.time && accepted.some((event) => event.id === resolved?.event?.id)) {
        const event = decorate(resolved.event);
        resolvedRef.current = { ...resolved, event };
        setState((previous) => previous.event?.id === event.id ? { ...previous, event } : previous);
      }
      return accepted.map((event) => event.id);
    },
    onError: () => {},
    onSettled: notifyBusy,
  }), [metadata, remember, decorate, notifyBusy]);
  detailsQueueRef.current = detailsQueue;

  const startForeground = useCallback(() => {
    const resolved = resolvedRef.current;
    const target = targetRef.current;
    if (!target || target.time !== resolved?.time || !resolved.event) return;
    const event = resolved.event;
    const original = cache.get(event.id);
    const thumbnail = original ? null : thumbnails.read(event.id);
    present(target, event, original || thumbnail, original ? 'original' : thumbnail ? 'thumbnail' : null);
    const ids = [event.id];
    imageQueue.setIds(ids, { paused: false });
    detailsQueue.setIds(ids, { paused: false });
    notifyBusy();
  }, [cache, thumbnails, present, imageQueue, detailsQueue, notifyBusy]);

  const resolve = useCallback((time, selected) => {
    const target = targetRef.current;
    if (!enabledRef.current || target?.time !== time || selected === undefined
      || (resolvedRef.current?.time === time && resolvedRef.current.event)) return;
    const { lookup } = target;
    let candidate = isTimelinePreviewNearby(time, selected, lookup) ? selected : null;
    const sampled = indexRef.current.index;
    if (candidate && !lookup.atOrBefore && !foregroundRef.current && sampled?.sampled
      && !thumbnails.has(candidate.id) && !cache.has(candidate.id)) {
      // While the viewport warms, a cached capture within a few pixels keeps
      // the sweep moving. This becomes the selection for this pointer position.
      const reach = WARM_OVERVIEW_RADIUS_PX / target.zoom;
      let bestDistance = Infinity;
      for (const entry of sampled.between(time - reach, time + reach, 16) || NO_EVENTS) {
        const distance = Math.abs(time - entry.timestamp);
        if (distance < bestDistance && (thumbnails.has(entry.id) || cache.has(entry.id))) {
          candidate = entry;
          bestDistance = distance;
        }
      }
    }
    const event = decorate(candidate);
    resolvedRef.current = { time, event, lookup, resolvedAt: performance.now() };
    if (!event) {
      hold();
      thumbnails.prioritize(null);
      return;
    }
    if (foregroundRef.current) {
      startForeground();
    } else {
      const originalSrc = cache.get(event.id);
      const imageSrc = originalSrc || thumbnails.read(event.id);
      if (!imageSrc) hold();
      present(target, event, imageSrc, originalSrc ? 'original' : imageSrc ? 'thumbnail' : null, { waiting: !imageSrc });
      thumbnails.prioritize(imageSrc ? null : event);
    }
  }, [decorate, cache, thumbnails, startForeground, hold, present]);

  const nearestQueue = useMemo(() => createTimelineRequestQueue(
    ({ start, lookup }, signal) => getTimelineNearest(start, { signal, ...lookup }),
    {
      onResult: (record, { start }) => {
        if (!enabledRef.current || targetRef.current?.time !== start) return;
        resolve(start, record ? remember(record) : null);
      },
      onError: (_error, { start }) => {
        if (enabledRef.current && targetRef.current?.time === start && !resolvedRef.current?.event) hold();
      },
      onBusyChange: (busy) => { nearestBusyRef.current = busy; notifyBusy(); },
    },
  ), [resolve, remember, notifyBusy, hold]);

  const show = useCallback((target) => {
    if (!enabledRef.current) return;
    const previousTarget = targetRef.current;
    const lookup = timelinePreviewLookup(target.zoom, width);
    const nextTarget = { ...target, width, lookup };
    targetRef.current = nextTarget;
    if (previousTarget?.time === target.time && previousTarget.zoom === target.zoom && previousTarget.width === width) {
      setState((previous) => previous.visible && previous.target === previousTarget
        ? { ...previous, target: nextTarget } : previous);
      return;
    }
    cancelTimer(hoverTimerRef);
    const previous = resolvedRef.current;
    nearestQueue.cancel();
    imageQueue.setIds([], { paused: true });
    detailsQueue.setIds([], { paused: true });
    foregroundRef.current = false;
    resolvedRef.current = null;
    const indexed = indexRef.current.read(target.time, lookup.atOrBefore);
    const selected = indexed !== undefined ? indexed
      : previous?.time === target.time && previous.lookup.atOrBefore === lookup.atOrBefore
        && previous.lookup.maxDistanceMs === lookup.maxDistanceMs
        && performance.now() - previous.resolvedAt < 500 ? previous.event : undefined;
    if (selected !== undefined) resolve(target.time, selected);
    else {
      hold();
      thumbnails.prioritize(null);
    }
    notifyBusy();
    hoverTimerRef.current = setTimeout(() => {
      foregroundRef.current = true;
      if (resolvedRef.current?.time === target.time) startForeground();
      else nearestQueue.request({ start: target.time, end: target.time, lookup });
      notifyBusy();
    }, HOVER_DELAY_MS);
  }, [width, resolve, imageQueue, detailsQueue, nearestQueue, thumbnails, notifyBusy, startForeground, hold]);

  // A late index or new capture can reveal a nearby snapshot in a hidden gap.
  // Refreshes cannot replace an ID already previewed for a stationary pointer.
  useEffect(() => {
    const target = targetRef.current;
    if (target && !resolvedRef.current?.event) {
      resolve(target.time, index.read(target.time, target.lookup.atOrBefore));
      if (resolvedRef.current?.event) nearestQueue.cancel();
    }
  }, [index.index, index.read, resolve, nearestQueue]);

  useEffect(() => subscribeTimelineImageInvalidation((id) => {
    cache.delete(id);
    imageQueue.reset();
    setState((previous) => previous.event?.id === id
      ? { ...previous, imageSrc: null, source: null, error: false } : previous);
  }), [cache, imageQueue]);

  const hide = useCallback(() => {
    cancelTimer(hoverTimerRef);
    targetRef.current = null;
    foregroundRef.current = false;
    nearestQueue.cancel();
    imageQueue.setIds([], { paused: true });
    detailsQueue.setIds([], { paused: true });
    thumbnails.prioritize(null);
    notifyBusy();
    fade();
  }, [imageQueue, detailsQueue, nearestQueue, thumbnails, notifyBusy, fade]);

  const clear = useCallback(() => {
    cancelTimer(hoverTimerRef);
    cancelTimer(holdTimerRef);
    cancelTimer(exitTimerRef);
    targetRef.current = null;
    resolvedRef.current = null;
    foregroundRef.current = false;
    nearestQueue.cancel();
    imageQueue.setPaused(true);
    imageQueue.reset();
    detailsQueue.setPaused(true);
    detailsQueue.reset();
    cache.clear();
    metadata.clear();
    notifyBusy();
    setState(empty);
  }, [cache, metadata, imageQueue, detailsQueue, nearestQueue, notifyBusy]);

  useEffect(() => {
    clear();
    return () => {
      cancelTimer(hoverTimerRef);
      cancelTimer(holdTimerRef);
      cancelTimer(exitTimerRef);
      nearestQueue.cancel();
      imageQueue.setPaused(true);
      imageQueue.reset();
      detailsQueue.setPaused(true);
      detailsQueue.reset();
      cache.clear();
      metadata.clear();
      targetRef.current = null;
      busyCallbackRef.current?.(false);
    };
  }, [enabled, revision, clear, cache, metadata, imageQueue, detailsQueue, nearestQueue]);

  const read = useCallback((time, atOrBefore) => {
    const resolved = resolvedRef.current;
    // Pointer-down hides the card before click selects it. Retain that chosen
    // identity until a new hover or revision, even after a long stationary hover.
    if (resolved?.time === time && (atOrBefore == null || resolved.lookup.atOrBefore === atOrBefore)) return resolved.event;
    if (indexRef.current.index?.sampled) return null;
    return decorate(indexRef.current.read(time, atOrBefore)) || null;
  }, [decorate]);
  const reportImageError = useCallback((id, source = 'original') => {
    if (source === 'thumbnail') thumbnails.remove(id);
    else cache.delete(id);
    setState((previous) => {
      if (previous.event?.id !== id || previous.source !== source) return previous;
      const imageSrc = source === 'original' ? thumbnails.read(id) : null;
      return { ...previous, imageSrc, source: imageSrc ? 'thumbnail' : null, error: source === 'original' };
    });
  }, [cache, thumbnails]);
  return { state, show, hide, read, reportImageError };
}
