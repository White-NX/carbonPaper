/** One small batch at a time; cancellation retains the slot until IPC settles. */
export function createTimelineBatchQueue(load, {
  batchSize,
  isLoaded,
  onResult,
  onError,
  onSettled,
  retryMs = 5000,
}) {
  let ids = [];
  let priority = null;
  let desired = new Set();
  let active = null;
  let paused = true;
  let generation = 0;
  const completed = new Set();
  const retryAt = new Map();
  const needsLoad = (id) => !completed.has(id) && !isLoaded(id) && (retryAt.get(id) || 0) <= Date.now();
  const isWanted = (id) => id === priority || desired.has(id);

  const run = async () => {
    if (paused || active) return;
    const limit = typeof batchSize === 'function' ? batchSize() : batchSize;
    const batch = priority != null && needsLoad(priority) ? [priority] : [];
    for (let i = 0; i < ids.length && batch.length < limit; i += 1) {
      const id = ids[i];
      if (id !== priority && needsLoad(id)) batch.push(id);
    }
    if (batch.length === 0) return;
    const request = { ids: batch, controller: new AbortController(), generation };
    active = request;
    try {
      const result = await load(batch, { signal: request.controller.signal });
      if (request.generation === generation && !request.controller.signal.aborted) {
        const accepted = new Set(onResult(result, batch));
        for (const id of batch) {
          if (!isWanted(id)) continue;
          if (accepted.has(id)) {
            completed.add(id);
            retryAt.delete(id);
          }
          else retryAt.set(id, Date.now() + retryMs);
        }
      }
    } catch (error) {
      if (request.generation === generation && !request.controller.signal.aborted) {
        for (const id of batch) if (isWanted(id)) retryAt.set(id, Date.now() + retryMs);
        onError?.(error);
      }
    } finally {
      active = null;
      void run();
      onSettled?.();
    }
  };

  return {
    setIds(nextIds, { paused: nextPaused = paused } = {}) {
      // Apply priority and viewport together before admitting another batch.
      paused = nextPaused;
      desired = new Set(nextIds.filter((id) => Number.isInteger(id) && id > 0));
      ids = [...desired];
      for (const id of completed) if (!isWanted(id)) completed.delete(id);
      for (const id of retryAt.keys()) if (!isWanted(id)) retryAt.delete(id);
      if (active && (paused || !active.ids.some(isWanted))) active.controller.abort();
      void run();
    },
    setPriority(id) {
      const previous = priority;
      priority = id;
      if (previous != null && !isWanted(previous)) {
        completed.delete(previous);
        retryAt.delete(previous);
      }
      void run();
    },
    setPaused(value) {
      paused = value;
      if (paused) active?.controller.abort();
      else void run();
    },
    isBusy(nextIds) {
      return active !== null || (nextIds ? nextIds.some(needsLoad)
        : (priority != null && needsLoad(priority)) || ids.some(needsLoad));
    },
    invalidate(id) {
      // A bounded image cache can evict an accepted result. Allow reloading it
      // without discarding the cooldown for genuinely missing/corrupt images.
      completed.delete(id);
    },
    reset() {
      generation += 1;
      ids = [];
      desired.clear();
      priority = null;
      completed.clear();
      retryAt.clear();
      active?.controller.abort();
    },
  };
}
