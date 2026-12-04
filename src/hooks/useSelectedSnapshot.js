import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { fetchImage, getScreenshotDetails } from '../lib/monitor_api';
import { invalidateTimelineImage } from '../lib/timeline_image_cache';

/**
 * 把后端给的时间统一换算成毫秒。
 *
 * 数字大于 1e10 视为已经是毫秒，否则按 Unix 秒放大一千倍。
 *
 * 字符串如果不带时区标记，一律按世界协调时（UTC）解释：数据库里的时间列都由
 * SQLite 的 `CURRENT_TIMESTAMP` 写入，存的就是 UTC。原先这里由调用方通过
 * assumeUtc 选项决定，因为 OCR 检索返回 UTC 而自然语言检索返回本地时间；两条
 * 路径的格式统一之后（见 `storage/wire_time.rs`），这个区分就没有意义了。
 */
export function normalizeTimestampToMs(value) {
  if (value === null || value === undefined || value === '') return null;

  if (typeof value === 'number' && !Number.isNaN(value)) {
    if (value > 1e12) return value;
    if (value > 1e10) return value;
    return value * 1000;
  }

  const raw = typeof value === 'string' ? value.trim() : String(value);
  if (!raw) return null;

  const numeric = Number(raw);
  if (!Number.isNaN(numeric)) {
    if (numeric > 1e12) return numeric;
    if (numeric > 1e10) return numeric;
    return numeric * 1000;
  }

  let iso = raw;
  if (/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}/.test(raw)) {
    iso = raw.replace(' ', 'T');
  }
  if (!/[zZ]|[+-]\d{2}:\d{2}$/.test(iso)) {
    iso = `${iso}Z`;
  }
  const parsed = new Date(iso);
  if (!Number.isNaN(parsed.getTime())) return parsed.getTime();

  return null;
}

export function useSelectedSnapshot() {
  const [selectedEvent, setSelectedEvent] = useState(null);
  const [selectedDetails, setSelectedDetails] = useState(null);
  const [selectedImageSrc, setSelectedImageSrc] = useState(null);
  const [isLoadingDetails, setIsLoadingDetails] = useState(false);
  const [lastError, setLastError] = useState(null);
  const [highlightedEventId, setHighlightedEventId] = useState(null);
  const [timelineJump, setTimelineJump] = useState(null);
  const [timelineRefreshKey, setTimelineRefreshKey] = useState(0);
  const selectedIdRef = useRef(null);
  const detailsRef = useRef(null);
  const detailsVersionRef = useRef(0);
  const imageVersionRef = useRef(0);
  selectedIdRef.current = selectedEvent?.id ?? null;
  detailsRef.current = selectedDetails;

  useEffect(() => {
    const detailsVersion = ++detailsVersionRef.current;
    const imageVersion = ++imageVersionRef.current;
    if (!selectedEvent) {
      setSelectedDetails(null);
      setSelectedImageSrc(null);
      setLastError(null);
      setIsLoadingDetails(false);
      return;
    }

    setIsLoadingDetails(true);
    setLastError(null);
    setSelectedImageSrc(null);
    setSelectedDetails(null);

    let cancelled = false;

    const targetId = Number.isSafeInteger(selectedEvent.id) && selectedEvent.id > 0 ? selectedEvent.id : null;
    const targetPath = selectedEvent.path || selectedEvent.image_path;
    const reportError = (err) => {
      if (cancelled) return;
      console.error('Failed to load snapshot', err);
      setLastError(err?.message || 'Failed to load image details');
    };

    const loadDetails = async () => {
      try {
        const det = await getScreenshotDetails(targetId, targetPath);
        if (cancelled || detailsVersion !== detailsVersionRef.current) return;
        if (det && det.error) {
          throw new Error(det.error);
        }
        detailsRef.current = det;
        setSelectedDetails(det);

        if (selectedEvent._fromNlSearch) {
          const recordCreatedAt = det?.record?.created_at;
          if (recordCreatedAt) {
            const dbTimestampMs = normalizeTimestampToMs(recordCreatedAt);
            if (dbTimestampMs && Math.abs((selectedEvent.timestamp || 0) - dbTimestampMs) > 5000) {
              setTimelineJump({ time: dbTimestampMs, ts: Date.now() });
            }
          }
        }
      } catch (err) {
        reportError(err);
      }
    };

    const loadImage = async () => {
      try {
        const img = await fetchImage(targetId, targetPath);
        if (cancelled || imageVersion !== imageVersionRef.current) return;
        if (!img) {
          console.warn('Image fetch returned null for ID:', selectedEvent.id);
        }
        setSelectedImageSrc(img);
      } catch (err) {
        reportError(err);
      }
    };

    // Each result paints when ready; OCR/metadata never delays the image.
    void Promise.all([loadDetails(), loadImage()]).then(() => {
      if (!cancelled) setIsLoadingDetails(false);
    });

    return () => {
      cancelled = true;
    };
  }, [selectedEvent]);

  useEffect(() => {
    if (!selectedEvent) return undefined;
    const targetId = Number.isSafeInteger(selectedEvent.id) && selectedEvent.id > 0 ? selectedEvent.id : null;
    if (!targetId) return undefined;
    let disposed = false;
    let unlisten;
    listen('office-document-ref-updated', async (event) => {
      if (event.payload?.screenshot_id !== targetId) return;
      const version = ++detailsVersionRef.current;
      const details = await getScreenshotDetails(targetId, selectedEvent.path || selectedEvent.image_path, { fresh: true });
      if (!disposed && version === detailsVersionRef.current && details && !details.error) {
        detailsRef.current = details;
        setSelectedDetails(details);
      }
    }).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [selectedEvent]);

  const refreshDetails = useCallback(async (id, imageHash, version) => {
    const details = await getScreenshotDetails(id, null, { fresh: true });
    if (selectedIdRef.current === id && detailsVersionRef.current === version
      && details?.record?.image_hash === imageHash && !details.error) {
      detailsRef.current = details;
      setSelectedDetails(details);
    }
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten;
    listen('screenshot-ocr-updated', (event) => {
      const status = event.payload;
      if (disposed || status?.screenshot_id !== selectedIdRef.current
        || status.image_hash !== detailsRef.current?.record?.image_hash) return;
      const next = { ...detailsRef.current, edit_ocr: status };
      detailsRef.current = next;
      setSelectedDetails(next);
      if (status.status === 'completed') setTimelineRefreshKey((previous) => previous + 1);
      const version = ++detailsVersionRef.current;
      refreshDetails(status.screenshot_id, status.image_hash, version).catch((error) => {
        console.warn('Failed to refresh snapshot recognition:', error);
      });
    }).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    });
    return () => { disposed = true; unlisten?.(); };
  }, [refreshDetails]);

  const ocrBoxes = useMemo(() => {
    return (selectedDetails?.ocr_results || []).map((item, index) => {
      const points = item.box_coords || item.box;
      if (!points || !Array.isArray(points) || points.length === 0) {
        return null;
      }
      const xs = points.map((p) => p[0]);
      const ys = points.map((p) => p[1]);
      const minX = Math.min(...xs);
      const maxX = Math.max(...xs);
      const minY = Math.min(...ys);
      const maxY = Math.max(...ys);

      return {
        id: String(item.id ?? index),
        label: item.text,
        type: 'text',
        box: {
          x: minX,
          y: minY,
          width: maxX - minX,
          height: maxY - minY,
          unit: 'pixel',
        },
        isSensitive: false,
      };
    }).filter(Boolean);
  }, [selectedDetails]);

  const clearSelection = useCallback(() => {
    setSelectedEvent(null);
    setSelectedDetails(null);
    setSelectedImageSrc(null);
    setHighlightedEventId(null);
  }, []);

  const bumpTimelineRefresh = useCallback(() => {
    setTimelineRefreshKey((prev) => prev + 1);
  }, []);

  const refreshEditedSnapshot = useCallback((result, imageSrc) => {
    invalidateTimelineImage(result.screenshot_id);
    setTimelineRefreshKey((previous) => previous + 1);
    if (selectedIdRef.current !== result.screenshot_id) return;
    const version = ++detailsVersionRef.current;
    const next = {
      ...detailsRef.current,
      record: { ...detailsRef.current?.record, id: result.screenshot_id, image_hash: result.image_hash,
        image_path: result.image_path, status: 'committed' },
      ocr_results: [],
      edit_ocr: { screenshot_id: result.screenshot_id, image_hash: result.image_hash, status: result.ocr_status || 'pending' },
    };
    detailsRef.current = next;
    setSelectedDetails(next);
    if (imageSrc) {
      imageVersionRef.current += 1;
      setSelectedImageSrc(imageSrc);
    }
    refreshDetails(result.screenshot_id, result.image_hash, version).catch((error) => {
      console.warn('Failed to refresh the saved snapshot:', error);
    });
  }, [refreshDetails]);

  return {
    selectedEvent,
    setSelectedEvent,
    selectedDetails,
    selectedImageSrc,
    isLoadingDetails,
    lastError,
    highlightedEventId,
    setHighlightedEventId,
    timelineJump,
    setTimelineJump,
    timelineRefreshKey,
    ocrBoxes,
    clearSelection,
    bumpTimelineRefresh,
    refreshEditedSnapshot,
  };
}
