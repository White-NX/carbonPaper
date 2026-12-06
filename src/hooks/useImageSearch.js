import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchImage, fetchThumbnail, fetchThumbnailBatch, MAX_IMAGE_SEARCH_BYTES, searchSimilarScreenshots } from '../lib/monitor_api';
import { createLatestTaskQueue } from '../lib/latest_task_queue';
import { normalizeVisualSearchResult } from '../lib/visual_search_result';

export function imageFromClipboard(clipboardData) {
  for (const item of clipboardData?.items || []) {
    if (item.kind === 'file' && item.type.startsWith('image/')) {
      const file = item.getAsFile();
      if (file) return file;
    }
  }
  return Array.from(clipboardData?.files || []).find((file) => file.type.startsWith('image/'));
}

export function imageSearchFailure(error, t) {
  const message = typeof error === 'string' ? error : error?.message || String(error || '');
  if (message.includes('image_query_size')) return { message: t('advancedSearch.image.tooLarge') };
  if (message.includes('image_query_format')) return { message: t('advancedSearch.image.formats') };
  if (message.includes('image_query_url_invalid')) return { message: t('advancedSearch.image.urlInvalid') };
  if (message.includes('image_query_url_blocked')) return { message: t('advancedSearch.image.urlBlocked') };
  if (message.includes('image_query_network_disabled')) return { message: t('advancedSearch.image.networkDisabled') };
  if (message.includes('image_query_url_fetch_failed')) return { message: t('advancedSearch.image.urlFetchFailed') };
  if (message.includes('image_query_invalid')) return { message: t('advancedSearch.image.unreadable') };
  if (message.includes('image_query_source_missing')) return { message: t('advancedSearch.image.captureMissing') };
  if (message.includes('rust_index_empty')) return { message: t('advancedSearch.image.indexEmpty'), retry: true };
  if (message.includes('model_missing') || message.includes('model_mismatch')) {
    return { message: t('advancedSearch.image.modelMissing'), retry: true };
  }
  return {
    message: t(message.includes('query_deadline_exceeded')
      ? 'advancedSearch.visual.timeout_hint'
      : 'advancedSearch.visual.retry_hint'),
    retry: true,
  };
}

/** Resolve a preview URL for an image file or screenshot ID, revoking Blob URLs on cleanup. */
export function useReferencePreview(source, revision, { fullResolution = false } = {}) {
  const [preview, setPreview] = useState(null);
  useEffect(() => {
    setPreview(null);
    if (!source) return undefined;
    if (source.kind === 'file') {
      if (!source.file?.size || source.file.size > MAX_IMAGE_SEARCH_BYTES) return undefined;
      const url = URL.createObjectURL(source.file);
      setPreview({ source, url });
      return () => URL.revokeObjectURL(url);
    }
    let disposed = false;
    fetchThumbnail(source.screenshotId).then((url) => {
      if (!disposed && url) {
        setPreview((current) => (current?.source === source && current?.full ? current : { source, url, full: false }));
      }
    }).catch(() => {});
    if (fullResolution) {
      fetchImage(source.screenshotId).then((url) => {
        if (!disposed && url) setPreview({ source, url, full: true });
      }).catch(() => {});
    }
    return () => { disposed = true; };
  }, [source, revision, fullResolution]);
  return preview?.source === source ? preview?.url : null;
}

/** Keep the completed search when opening a result in the main preview. */
export function useImageSearch(source, active, revision) {
  const queue = useMemo(() => createLatestTaskQueue(), []);
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState(null);
  const complete = useRef(null);
  const request = useMemo(() => source ? { source, revision, attempt } : null, [source, revision, attempt]);
  const current = state && state.request === request ? state : null;

  useEffect(() => {
    if (!request) {
      complete.current = null;
      setState(null);
      return undefined;
    }
    if (!active || complete.current === request) return undefined;
    complete.current = null;
    setState(null);
    let disposed = false;
    queue.run(request, (signal) => searchSimilarScreenshots(request.source, { signal })).then((results) => {
      if (disposed) return;
      const items = results.map(normalizeVisualSearchResult);
      complete.current = request;
      setState({ request, results: items, thumbnails: null });
    }).catch((error) => {
      if (disposed || error?.name === 'AbortError') return;
      complete.current = request;
      setState({ request, error: error?.message || String(error) });
    });
    return () => {
      disposed = true;
      queue.cancel();
    };
  }, [request, active, queue]);

  useEffect(() => {
    if (!active || !current?.results?.length || current.thumbnails) return undefined;
    const controller = new AbortController();
    const finish = (thumbnails) => {
      if (!controller.signal.aborted) {
        setState((previous) => previous === current ? { ...previous, thumbnails } : previous);
      }
    };
    const ids = current.results.map((item) => item.screenshot_id);
    fetchThumbnailBatch(ids, { signal: controller.signal }).then(finish, () => finish({}));
    return () => controller.abort();
  }, [active, current]);

  const retry = useCallback(() => setAttempt((previous) => previous + 1), []);
  return { current, retry };
}
