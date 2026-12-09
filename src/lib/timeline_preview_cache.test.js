import { expect, it } from 'vitest';
import { createTimelinePreviewCache } from './timeline_preview_cache';

it('evicts the least recently used image and releases entries outside the viewport', () => {
  const cache = createTimelinePreviewCache({ maxItems: 2, maxBytes: 100 });
  cache.set(1, 'one');
  cache.set(2, 'two');
  expect(cache.get(1)).toBe('one');
  cache.set(3, 'three');
  expect(cache.has(2)).toBe(false);
  expect(cache.size).toBe(2);
  expect(cache.bytes).toBe(16);
  cache.retain([3]);
  expect(cache.get(1)).toBeNull();
  expect(cache.bytes).toBe(10);
  cache.clear();
  expect(cache.size).toBe(0);
  expect(cache.bytes).toBe(0);
});

it('bounds string storage independently of item count and rejects oversized images', () => {
  const cache = createTimelinePreviewCache({ maxItems: 100, maxBytes: 16 });
  cache.set(1, 'aa');
  cache.set(2, 'bbbb');
  cache.set(3, 'ccc');
  expect(cache.has(1)).toBe(false);
  expect(cache.bytes).toBe(14);
  expect(cache.set(4, 'x'.repeat(9))).toBe(false);
  cache.set(3, 'c');
  expect(cache.bytes).toBe(10);
  for (let id = 4; id < 1000; id += 1) {
    cache.set(id, 'xxx');
    expect(cache.bytes).toBeLessThanOrEqual(16);
  }
});
