import { describe, expect, it } from 'vitest';
import {
  getSnapshotPreviewKey, normalizeSnapshotPreviewItem, readSnapshotPreviewState,
  searchResultToSnapshotEvent, snapshotPreviewRestoreIds, SNAPSHOT_PREVIEW_WINDOW_STATE_KEY,
} from './snapshot_preview';
import { captureDateOf } from './search_grouping';
import fixture from '../tests/fixtures/screenshot_contract_v3.json';

describe('snapshot preview persistence', () => {
  it.each([undefined, 'd766e83ee7354fb0d83f3dbf6d68c504'])('preserves the nested screenshot id through visual preview and persistence when the top-level screenshot id is %s', (screenshotId) => {
    const source = {
      id: 'd766e83ee7354fb0d83f3dbf6d68c504', screenshot_id: screenshotId, similarity: 0.8,
      metadata: { screenshot_id: 42, image_path: 'memory://visual', created_at: fixture.captured_at_utc },
    };
    const preview = normalizeSnapshotPreviewItem(source);
    expect(preview.screenshot_id).toBe(42);
    expect(preview.id).toBe(42);
    expect(getSnapshotPreviewKey(source)).toBe('id:42');
    expect(snapshotPreviewRestoreIds({ tabs: [source], activeKey: 'id:42' })).toEqual({ ids: [42], activeId: 42 });
    expect(searchResultToSnapshotEvent(preview)).toMatchObject({ id: 42, path: 'memory://visual' });
  });

  it('uses the image path when a visual hit has only an index document id', () => {
    const source = { id: 'd766e83ee7354fb0d83f3dbf6d68c504', metadata: { image_path: 'memory://visual' } };
    const preview = normalizeSnapshotPreviewItem(source);
    expect(preview.screenshot_id).toBeNull();
    expect(getSnapshotPreviewKey(preview)).toBe('path:memory://visual');
    expect(snapshotPreviewRestoreIds({ tabs: [preview] })).toEqual({ ids: [], activeId: null });
    expect(searchResultToSnapshotEvent(preview)).toMatchObject({ id: -1, path: 'memory://visual' });
    expect(searchResultToSnapshotEvent({ screenshot_id: source.id })).toBeNull();
  });

  it('keeps the tool capture instant through the live main preview and dock', () => {
    const source = { screenshot_id: fixture.screenshot_id, captured_at_ms: fixture.captured_at_ms, created_at: fixture.ocr_processed_at_utc };
    const event = searchResultToSnapshotEvent(source);
    expect(event.id).toBe(fixture.screenshot_id);
    expect(event.timestamp).toBe(fixture.captured_at_ms);
    const dock = normalizeSnapshotPreviewItem(source);
    expect(dock.created_at).toBe(new Date(fixture.captured_at_ms).toISOString());
    expect(dock.captured_at_ms).toBe(fixture.captured_at_ms);
    expect(captureDateOf(dock).getTime()).toBe(event.timestamp);
    expect(dock.created_at).not.toBe(fixture.ocr_processed_at_utc);
  });

  it('keeps unknown capture times unknown instead of selecting now or OCR completion', () => {
    const source = { screenshot_id: 42, captured_at_ms: null, created_at: fixture.ocr_processed_at_utc };
    expect(searchResultToSnapshotEvent(source).timestamp).toBeNull();
    const dock = normalizeSnapshotPreviewItem(source);
    expect(dock.captured_at_ms).toBeNull();
    expect(dock.created_at).toBeNull();
  });

  it('retains legacy seconds while treating explicitly named milliseconds literally', () => {
    expect(searchResultToSnapshotEvent({ screenshot_id: 42, timestamp: 1000 }).timestamp).toBe(1000000);
    expect(searchResultToSnapshotEvent({ screenshot_id: 42, captured_at_ms: 1000 }).timestamp).toBe(1000);
    expect(searchResultToSnapshotEvent({ screenshot_id: 42, captured_at_ms: 0 }).timestamp).toBe(0);
    expect(searchResultToSnapshotEvent({ ocr_id: 42 })).toBeNull();
  });

  it('replaces all legacy preview metadata with screenshot IDs', () => {
    const state = {
      activeKey: 'id:7',
      tabs: [
        {
          screenshot_id: 7,
          image_path: 'D:/shots/7.jpg',
          process_name: 'chrome.exe',
          window_title: 'Example',
          sourceDetail: 'private search terms',
          thumbnailSrc: 'data:image/jpeg;base64,thumb',
          imageUrl: 'data:image/png;base64,full',
          src: 'data:image/png;base64,other',
          ocr_text: 'large text',
          metadata: {
            screenshot_id: 7,
            image_path: 'D:/shots/7.jpg',
            process_name: 'chrome.exe',
            window_title: 'Example',
          },
        },
      ],
    };
    localStorage.setItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY, JSON.stringify(state));
    expect(readSnapshotPreviewState()).toEqual({ tabs: [{ screenshot_id: 7 }], activeKey: 'id:7' });
    expect(JSON.parse(localStorage.getItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY))).toEqual({ ids: [7], activeId: 7 });
    localStorage.removeItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY);
  });
});
