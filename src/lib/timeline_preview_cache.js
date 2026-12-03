export const TIMELINE_PREVIEW_THUMBNAIL_ITEMS = 2048;
export const TIMELINE_PREVIEW_THUMBNAIL_BYTES = 32 * 1024 * 1024;

/** Cache compressed data URLs only; the preview decodes the displayed image. */
export function createTimelinePreviewCache({ maxItems, maxBytes }) {
  const entries = new Map();
  let bytes = 0;
  const remove = (id) => {
    const entry = entries.get(id);
    if (!entry) return;
    bytes -= entry.length * 2;
    entries.delete(id);
  };
  return {
    has: (id) => entries.has(id),
    peek: (id) => entries.get(id) || null,
    get(id) {
      const entry = entries.get(id);
      if (!entry) return null;
      entries.delete(id);
      entries.set(id, entry);
      return entry;
    },
    set(id, src) {
      if (!src || typeof src !== 'string' || src.length * 2 > maxBytes || maxItems < 1) return false;
      remove(id);
      entries.set(id, src);
      bytes += src.length * 2;
      while (entries.size > maxItems || bytes > maxBytes) remove(entries.keys().next().value);
      return entries.has(id);
    },
    delete: remove,
    retain(ids) {
      const wanted = new Set(ids);
      for (const id of entries.keys()) if (!wanted.has(id)) remove(id);
    },
    clear() { entries.clear(); bytes = 0; },
    get size() { return entries.size; },
    get bytes() { return bytes; },
  };
}
