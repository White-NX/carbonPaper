import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchThumbnailBatch, searchSimilarScreenshots } from '../lib/monitor_api';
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
