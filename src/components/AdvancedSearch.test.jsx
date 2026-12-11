import React from 'react';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key, options) => {
      if (options?.returnObjects) {
        return ['hint-a', 'hint-b'];
      }
      if (key === 'advancedSearch.recapRelevance') return key + ':' + options.score;
      if (key === 'advancedSearch.stats.total') return `共 ${options.count} 个结果`;
      if (key === 'advancedSearch.stats.summary') return `${options.results}，用时 ${options.seconds} 秒`;
      return key;
    },
  }),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock('./ThumbnailCard', () => ({
  ThumbnailCard: ({ item, onSelect, imageKind = 'thumbnail' }) => (
    <button data-image-kind={imageKind} onClick={() => onSelect(item)}>{item.id || item.screenshot_id || 'thumb'}</button>
  ),
  CategoryBadge: () => <span>badge</span>,
}));

vi.mock('../lib/monitor_api', () => ({
  searchScreenshots: vi.fn(async () => []),
  searchSimilarScreenshots: vi.fn(async () => []),
  fetchImageFileFromUrl: vi.fn(async () => new File([new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10])], 'remote.png', { type: 'image/png' })),
  MAX_IMAGE_SEARCH_BYTES: 32 * 1024 * 1024,
  fetchImage: vi.fn(async () => null),
  fetchSearchImage: vi.fn(async () => null),
  fetchThumbnail: vi.fn(async () => null),
  fetchThumbnailBatch: vi.fn(async () => ({})),
  listProcesses: vi.fn(async () => [{ process_name: 'code.exe', count: 2 }]),
  listRecentScreenshots: vi.fn(async () => []),
  getCategoriesFromDb: vi.fn(async () => ['编程开发']),
  batchGetCategories: vi.fn(async () => ({})),
}));

import { AdvancedSearch } from './AdvancedSearch';
import { searchSnapshotsAndRecaps } from '../lib/search_api';
import { stageLegacyRecentSearches } from '../lib/recent_searches';
vi.mock('../lib/search_api', () => ({ searchSnapshotsAndRecaps: vi.fn() }));
vi.mock('../lib/ai_api', async (importOriginal) => ({
  ...await importOriginal(), getAiSettings: vi.fn(), runAiSearch: vi.fn(),
  cancelAiSearch: vi.fn(async () => true), grantAiRemoteConsent: vi.fn(),
}));
import { getAiSettings, runAiSearch, cancelAiSearch } from '../lib/ai_api';
const response = (snapshots, offset = 0) => ({
  items: snapshots.map((snapshot) => ({ kind: 'snapshot', snapshot })),
  total: snapshots.length, snapshot_count: snapshots.length, recap_count: 0,
  next_offset: snapshots.length === 40 ? offset + 40 : null,
  semantic_status: 'disabled',
});
import {
  searchScreenshots,
  searchSimilarScreenshots,
  fetchImageFileFromUrl,
  fetchImage,
  fetchThumbnail,
  listProcesses,
  listRecentScreenshots,
  getCategoriesFromDb,
  fetchThumbnailBatch,
} from '../lib/monitor_api';

const makeOcrResult = (id) => ({
  screenshot_id: id,
  process_name: 'code.exe',
  text: `text-${id}`,
  window_title: `window-${id}`,
  timestamp: 1_754_900_000 - id,
});
const recapHit = {
  date: '2026-10-09', activity_id: 'activity', task_id: 'task', task_title: 'Recall the design decision',
  text: 'We compared two indexing strategies.', details: [{ text: 'Keep local search fast', evidence_ids: [99] }],
  start_ms: 1791504000000, end_ms: 1791507600000,
  sources: [{ id: 99, timestamp_ms: 1791504000000, process_name: 'code.exe', window_title: 'Design notes' }],
};
const mixedResponse = (semanticStatus = 'disabled') => ({
  ...response([makeOcrResult(1)]),
  items: [{ kind: 'snapshot', snapshot: makeOcrResult(1) }, { kind: 'recap', recap: recapHit }],
  total: 2, snapshot_count: 1, recap_count: 1, semantic_status: semanticStatus,
});

describe('AdvancedSearch', () => {
  let observerCallback;

  beforeEach(() => {
    observerCallback = null;
    searchSimilarScreenshots.mockReset().mockResolvedValue([]);
    fetchImageFileFromUrl.mockReset().mockResolvedValue(new File([new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10])], 'remote.png', { type: 'image/png' }));
    fetchImage.mockReset().mockResolvedValue(null);
    fetchThumbnail.mockReset().mockResolvedValue(null);
    searchSnapshotsAndRecaps.mockReset().mockResolvedValue(response([]));
    getAiSettings.mockReset().mockResolvedValue({ providers: [{ id: 'p', name: 'Local AI' }], default_provider_id: 'p' });
    runAiSearch.mockReset().mockResolvedValue({ answer: 'AI answer', snapshots: [] });
    cancelAiSearch.mockClear();
    globalThis.IntersectionObserver = class {
      constructor(callback) {
        observerCallback = callback;
      }

      observe() {}

      unobserve() {}

      disconnect() {}
    };

    invoke.mockImplementation((command) => {
      if (command === 'storage_check_hmac_migration_status') {
        return Promise.resolve({ needs_migration: false, is_running: false });
      }
      return Promise.resolve(null);
    });
  });

  afterEach(() => vi.unstubAllGlobals());

  it('opens image search inside the unified search page without a standalone tab and retains results across navigation', async () => {
    fetchThumbnail.mockResolvedValue('data:image/png;base64,thumb42');
    const searchParams = { imageScreenshotId: 42, refreshKey: 1 };
    const item = { id: 'screenshot-hash', image_path: 'memory://result', similarity: 0.87,
      metadata: { screenshot_id: 43, window_title: 'Match from history', process_name: 'code.exe' } };
    searchSimilarScreenshots.mockResolvedValue([item]);
    const onSelectResult = vi.fn();
    const { rerender } = render(<AdvancedSearch active searchParams={searchParams} onSelectResult={onSelectResult} />);
    expect(screen.getByRole('tab', { name: 'advancedSearch.modes.unified' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.queryByRole('tab', { name: 'advancedSearch.modes.image' })).not.toBeInTheDocument();
    expect(screen.getByTestId('search-image-thumbnail')).toBeVisible();
    expect(searchSimilarScreenshots).toHaveBeenCalledWith({ kind: 'screenshot', screenshotId: 42 }, { signal: expect.any(AbortSignal) });
    expect(await screen.findByText('Match from history')).toBeVisible();
    await waitFor(() => expect(fetchThumbnailBatch).toHaveBeenCalledWith([43], { signal: expect.any(AbortSignal) }));
    fireEvent.click(screen.getByRole('button', { name: '43' }));
    expect(onSelectResult).toHaveBeenCalledWith(expect.objectContaining({ id: 43, screenshot_id: 43 }));
    await act(async () => rerender(<AdvancedSearch active={false} searchParams={searchParams} />));
    await act(async () => rerender(<AdvancedSearch active searchParams={searchParams} />));
    expect(screen.getByText('Match from history')).toBeVisible();
    expect(searchSimilarScreenshots).toHaveBeenCalledTimes(1);
    searchSimilarScreenshots.mockResolvedValue([]);
    await act(async () => rerender(<AdvancedSearch active searchParams={searchParams} historyRevision={1} />));
    expect(screen.getByText('advancedSearch.image.noMatches')).toBeVisible();
    expect(searchSimilarScreenshots).toHaveBeenCalledTimes(2);
    await act(async () => rerender(<AdvancedSearch active searchParams={searchParams} historyRevision={1} isAuthenticated={false} />));
    await act(async () => rerender(<AdvancedSearch active searchParams={searchParams} historyRevision={1} isAuthenticated />));
    expect(screen.queryByText('Match from history')).not.toBeInTheDocument();
    expect(screen.queryByTestId('search-image-thumbnail')).not.toBeInTheDocument();
    expect(searchSimilarScreenshots).toHaveBeenCalledTimes(2);
  });

  it('places the image search button left of AI mode, opens an inline popover on click, and retains it on result pages', async () => {
    searchSnapshotsAndRecaps.mockResolvedValue(response([makeOcrResult(1)]));
    render(<AdvancedSearch active searchParams={{ query: '' }} />);
    const imageBtn = screen.getByRole('button', { name: 'advancedSearch.modes.image' });
    const aiBtn = screen.getByRole('button', { name: 'advancedSearch.modes.ai' });
    expect(imageBtn.compareDocumentPosition(aiBtn) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    fireEvent.click(imageBtn);
    const popover = screen.getByTestId('image-search-popover');
    expect(popover).toBeVisible();
    expect(within(popover).getByRole('button', { name: 'advancedSearch.image.uploadFile' })).toBeVisible();
    expect(within(popover).getByPlaceholderText('advancedSearch.image.pasteLinkPlaceholder')).toBeVisible();
    expect(screen.queryByRole('tab', { name: 'advancedSearch.modes.image' })).not.toBeInTheDocument();

    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByTestId('image-search-popover')).not.toBeInTheDocument();

    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: 'moon' } });
    await screen.findByText('text-1');
    expect(screen.getByRole('button', { name: 'advancedSearch.modes.image' })).toBeVisible();
  });

  it('opens the image popover on page drag and immediately searches when an image is dropped onto the search box', async () => {
    const createObjectURL = vi.fn((file) => `blob:${file.name}`);
    const revokeObjectURL = vi.fn();
    vi.stubGlobal('URL', Object.assign(class extends URL {}, { createObjectURL, revokeObjectURL }));
    const droppedFile = new File(['img'], 'dragged.png', { type: 'image/png' });
    const { container } = render(<AdvancedSearch active searchParams={{ query: '' }} />);
    const pageRoot = container.firstElementChild;
    const dragPayload = {
      items: [{ kind: 'file', type: 'image/png' }],
      files: [droppedFile],
      types: ['Files'],
      dropEffect: 'none',
    };

    fireEvent.dragEnter(pageRoot, { dataTransfer: dragPayload });
    expect(screen.getByTestId('image-search-popover')).toBeVisible();

    fireEvent.dragLeave(pageRoot, { relatedTarget: null });
    expect(screen.queryByTestId('image-search-popover')).not.toBeInTheDocument();

    fireEvent.dragEnter(pageRoot, { dataTransfer: dragPayload });
    const popover = screen.getByTestId('image-search-popover');
    fireEvent.drop(popover, { dataTransfer: dragPayload });
    expect(screen.queryByTestId('image-search-popover')).not.toBeInTheDocument();
    expect(screen.getByTestId('search-image-thumbnail')).toBeVisible();
    expect(searchSimilarScreenshots).toHaveBeenCalledWith({ kind: 'file', file: droppedFile }, { signal: expect.any(AbortSignal) });
  });

  it('pastes an image, submits an image link, and aborts stale requests on replacement or double-Backspace cancel', async () => {
    const createObjectURL = vi.fn((file) => `blob:${file.name}`);
    const revokeObjectURL = vi.fn();
    vi.stubGlobal('URL', Object.assign(class extends URL {}, { createObjectURL, revokeObjectURL }));
    const original = new File(['a'], 'first.png', { type: 'image/png' });
    const replacement = new File(['b'], 'second.png', { type: 'image/png' });
    let finishOriginal;
    searchSimilarScreenshots.mockImplementationOnce(() => new Promise((resolve) => { finishOriginal = resolve; }));
    const { container } = render(<AdvancedSearch active searchParams={{ query: '' }} />);
    const textbox = screen.getByRole('textbox');
    fireEvent.paste(textbox, { clipboardData: { files: [original] } });
    expect(screen.getByTestId('search-image-thumbnail').querySelector('img')).toHaveAttribute('src', 'blob:first.png');
    const signal = searchSimilarScreenshots.mock.calls[0][1].signal;

    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.image' }));
    fireEvent.change(container.querySelector('input[type=file]'), { target: { files: [replacement] } });
    expect(signal.aborted).toBe(true);
    expect(revokeObjectURL).toHaveBeenCalledWith('blob:first.png');
    await act(async () => finishOriginal([{ metadata: { screenshot_id: 8, window_title: 'Old match' } }]));
    expect(searchSimilarScreenshots).toHaveBeenLastCalledWith({ kind: 'file', file: replacement }, { signal: expect.any(AbortSignal) });
    expect(screen.queryByText('Old match')).not.toBeInTheDocument();
    expect(screen.getByTestId('search-image-thumbnail').querySelector('img')).toHaveAttribute('src', 'blob:second.png');

    // URL submission through the Fig 1 popover
    const remoteFile = new File(['r'], 'remote.png', { type: 'image/png' });
    fetchImageFileFromUrl.mockResolvedValueOnce(remoteFile);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.image' }));
    const linkInput = screen.getByPlaceholderText('advancedSearch.image.pasteLinkPlaceholder');
    fireEvent.change(linkInput, { target: { value: 'https://example.com/pic.png' } });
    await act(async () => {
      fireEvent.click(within(screen.getByTestId('image-search-popover')).getByRole('button', { name: 'advancedSearch.search.go' }));
    });
    expect(fetchImageFileFromUrl).toHaveBeenCalledWith('https://example.com/pic.png', { signal: expect.any(AbortSignal) });
    expect(searchSimilarScreenshots).toHaveBeenLastCalledWith({ kind: 'file', file: remoteFile }, { signal: expect.any(AbortSignal) });

    // Double Backspace arms X on thumbnail first, then cancels image search on second press
    const activeInput = screen.getByPlaceholderText('advancedSearch.image.inputPlaceholder');
    expect(screen.queryByTestId('image-remove-armed')).not.toBeInTheDocument();
    fireEvent.keyDown(activeInput, { key: 'Backspace' });
    expect(screen.getByTestId('image-remove-armed')).toBeInTheDocument();
    expect(screen.getByTestId('search-image-thumbnail')).toBeInTheDocument();

    fireEvent.keyDown(activeInput, { key: 'Backspace' });
    expect(revokeObjectURL).toHaveBeenCalledWith('blob:remote.png');
    expect(screen.queryByTestId('search-image-thumbnail')).not.toBeInTheDocument();
  });

  it('expands the search box on thumbnail click to crop the search region, reset it, or cancel image search', async () => {
    const createObjectURL = vi.fn((file) => `blob:${file.name}`);
    const revokeObjectURL = vi.fn();
    vi.stubGlobal('URL', Object.assign(class extends URL {}, { createObjectURL, revokeObjectURL }));
    class FakeImage {
      set src(_value) {
        this.naturalWidth = 200;
        this.naturalHeight = 100;
        queueMicrotask(() => this.onload?.());
      }
    }
    vi.stubGlobal('Image', FakeImage);
    vi.stubGlobal('PointerEvent', class extends MouseEvent {
      constructor(type, options = {}) { super(type, options); this.pointerId = options.pointerId || 1; }
    });
    const drawImage = vi.fn();
    const getContextSpy = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({ drawImage });
    const toBlobSpy = vi.spyOn(HTMLCanvasElement.prototype, 'toBlob').mockImplementation((cb) => {
      cb(new Blob(['cropped'], { type: 'image/png' }));
    });

    try {
      const sourceFile = new File(['orig'], 'orig.png', { type: 'image/png' });
      render(<AdvancedSearch active searchParams={{ query: '' }} />);
      fireEvent.paste(screen.getByRole('textbox'), { clipboardData: { files: [sourceFile] } });
      expect(searchSimilarScreenshots).toHaveBeenCalledTimes(1);

      fireEvent.click(screen.getByTestId('search-image-thumbnail'));
      expect(screen.getByTestId('image-scope-popover')).toBeVisible();
      const stage = screen.getByTestId('image-crop-stage');
      vi.spyOn(stage, 'getBoundingClientRect').mockReturnValue({ left: 0, top: 0, width: 200, height: 100, right: 200, bottom: 100 });

      const seHandle = stage.querySelector('[data-crop-handle="se"]');
      fireEvent.pointerDown(seHandle, { button: 0, clientX: 200, clientY: 100 });
      fireEvent.pointerMove(window, { clientX: 100, clientY: 50 });
      await act(async () => {
        fireEvent.pointerUp(window, { clientX: 100, clientY: 50 });
      });

      await waitFor(() => expect(searchSimilarScreenshots).toHaveBeenCalledTimes(2));
      expect(drawImage).toHaveBeenCalledWith(expect.any(FakeImage), 0, 0, 100, 50, 0, 0, 100, 50);
      expect(searchSimilarScreenshots.mock.calls[1][0].file.name).toBe('cropped-query.png');

      fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.image.resetCrop' }));
      await waitFor(() => expect(searchSimilarScreenshots).toHaveBeenCalledTimes(3));
      expect(searchSimilarScreenshots).toHaveBeenLastCalledWith({ kind: 'file', file: sourceFile }, { signal: expect.any(AbortSignal) });

      fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.image.cancelSearch' }));
      expect(screen.queryByTestId('image-scope-popover')).not.toBeInTheDocument();
      expect(screen.queryByTestId('search-image-thumbnail')).not.toBeInTheDocument();
    } finally {
      getContextSpy.mockRestore();
      toBlobSpy.mockRestore();
    }
  });

  it('defaults to mixed semantic search when vectors are ready', async () => {
    searchSnapshotsAndRecaps.mockResolvedValue(mixedResponse('ready'));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    expect(screen.getByRole('switch', { name: 'advancedSearch.recapSemantic' })).toHaveAttribute('aria-checked', 'true');
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({ target: 'mixed', includeSemantic: true })));
  });

  it('changes search targets and hides snapshot-only filters from recaps', async () => {
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => Promise.resolve(options.target === 'recaps'
      ? { ...mixedResponse(), items: [{ kind: 'recap', recap: recapHit }], snapshot_count: 0, total: 1 }
      : response([makeOcrResult(1)])));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.targets.mixed' }));
    fireEvent.click(screen.getByRole('radio', { name: 'advancedSearch.targets.snapshots' }));
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({ target: 'snapshots', includeSemantic: false })));
    expect(screen.queryByRole('switch', { name: 'advancedSearch.recapSemantic' })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.targets.snapshots' }));
    fireEvent.click(screen.getByRole('radio', { name: 'advancedSearch.targets.recaps' }));
    await screen.findByRole('button', { name: /Recall the design decision/ });
    expect(screen.queryByText('text-1')).not.toBeInTheDocument();
    expect(screen.queryByText('advancedSearch.categories.all')).not.toBeInTheDocument();
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({ target: 'recaps', categories: [], includeSemantic: false }));
  });

  it('shows relevance only for recap vector matches and drops late results after disabling vectors', async () => {
    let resolveSemantic;
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => options.includeSemantic
      ? new Promise((resolve) => { resolveSemantic = resolve; }) : Promise.resolve(mixedResponse('ready')));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    const toggle = screen.getByRole('switch', { name: 'advancedSearch.recapSemantic' });
    await screen.findByText('advancedSearch.semanticUpdating');
    const vectorResponse = { ...mixedResponse('ready'), items: [{ kind: 'recap', recap: { ...recapHit, semantic_score: 0.83 } }] };
    await act(async () => resolveSemantic(vectorResponse));
    expect(await screen.findByText('advancedSearch.recapRelevance:0.83')).toBeInTheDocument();
    fireEvent.click(toggle);
    await screen.findByText('text-1');
    expect(screen.queryByText('advancedSearch.recapRelevance:0.83')).not.toBeInTheDocument();
    fireEvent.click(toggle);
    await screen.findByText('advancedSearch.semanticUpdating');
    fireEvent.click(toggle);
    await screen.findByText('text-1');
    await act(async () => resolveSemantic(vectorResponse));
    expect(screen.queryByText('advancedSearch.recapRelevance:0.83')).not.toBeInTheDocument();
  });

  it('keeps the selected target and vector mode while loading another page', async () => {
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => Promise.resolve({
      ...response([]), items: [{ kind: 'recap', recap: { ...recapHit, activity_id: `activity-${options.offset || 0}`, semantic_score: options.includeSemantic ? 0.76 : null } }],
      next_offset: options.offset ? null : 40, total: 41, recap_count: 41, semantic_status: 'ready', ranking_revision: 'a'.repeat(64),
    }));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    await screen.findByRole('button', { name: /Recall the design decision/ });
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.targets.mixed' }));
    fireEvent.click(screen.getByRole('radio', { name: 'advancedSearch.targets.recaps' }));
    await screen.findByText('advancedSearch.recapRelevance:0.76');
    await act(async () => { observerCallback?.([{ isIntersecting: true }]); });
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({
      target: 'recaps', includeSemantic: true, offset: 40, rankingRevision: 'a'.repeat(64),
    })));
    expect(screen.getAllByRole('button', { name: /Recall the design decision/ })).toHaveLength(2);
  });

  it('discards a late page on sort changes and restarts both channels with the selected order', async () => {
    let finishOldPage;
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => {
      if (options.offset && options.sortOrder === 'relevance') return new Promise((resolve) => { finishOldPage = resolve; });
      const start = options.sortOrder === 'newest' ? 101 : 1;
      const snapshots = options.offset ? [makeOcrResult(141)] : Array.from({ length: 40 }, (_, index) => makeOcrResult(start + index));
      return Promise.resolve({ ...response(snapshots, options.offset || 0), offset: options.offset || 0, ranking_revision: 'b'.repeat(64) });
    });
    render(<AdvancedSearch active searchParams={{ query: 'design' }} />);
    await screen.findByText('text-1');
    await act(async () => observerCallback?.([{ isIntersecting: true }]));
    await waitFor(() => expect(finishOldPage).toEqual(expect.any(Function)));
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.sort.relevance' }));
    fireEvent.click(screen.getByRole('radio', { name: 'advancedSearch.sort.newest' }));
    expect(screen.queryByText('text-1')).not.toBeInTheDocument();
    await act(async () => finishOldPage(response([makeOcrResult(41)], 40)));
    await screen.findByText('text-101');
    expect(screen.queryByText('text-41')).not.toBeInTheDocument();
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({ sortOrder: 'newest' }));
    expect(searchSnapshotsAndRecaps.mock.calls.at(-1)[1].offset).toBeUndefined();
    await waitFor(() => expect(searchScreenshots).toHaveBeenCalledWith('design', 'nl', expect.objectContaining({ sortOrder: 'newest', offset: 0 })));
    await act(async () => observerCallback?.([{ isIntersecting: true }]));
    await screen.findByText('text-141');
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({
      sortOrder: 'newest', offset: 40, rankingRevision: 'b'.repeat(64),
    }));
  });

  it('loads filter options when active', async () => {
    render(
      <AdvancedSearch
        active
        searchParams={{ query: '', mode: 'ocr' }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(listProcesses).toHaveBeenCalledTimes(1);
      expect(getCategoriesFromDb).toHaveBeenCalledTimes(1);
    });
  });

  it('shows mixed results, activity details, source screenshots and the daily recap route', async () => {
    searchSnapshotsAndRecaps.mockResolvedValueOnce(mixedResponse());
    const onOpenRecapDay = vi.fn();
    const onSelectResult = vi.fn();
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} onSelectResult={onSelectResult} onOpenRecapDay={onOpenRecapDay} />);
    expect(await screen.findByText('text-1')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Recall the design decision/ })).toBeInTheDocument();
    fireEvent.click(screen.getByText('advancedSearch.viewSource'));
    expect(onSelectResult).toHaveBeenCalledWith(expect.objectContaining({ screenshot_id: 99 }));
    fireEvent.click(screen.getByRole('button', { name: /Recall the design decision/ }));
    expect(await screen.findByRole('dialog')).toHaveTextContent('Keep local search fast');
    fireEvent.click(within(screen.getByRole('dialog')).getByText('recap.search.openDay'));
    expect(onOpenRecapDay).toHaveBeenCalledWith('2026-10-09');
  });

  it('explains keyword-only, approximate and combined recap matches', async () => {
    const recaps = [
      { ...recapHit, activity_id: 'literal', task_title: 'CarbonPaper settings', keyword_rank: 1, semantic_score: null, match_evidence: { match_type: 'literal' } },
      { ...recapHit, activity_id: 'approximate', task_title: 'CarbonPapr release', keyword_rank: 2, semantic_score: null, match_evidence: { match_type: 'approximate' } },
      { ...recapHit, activity_id: 'both', task_title: 'CarbonPaper history', keyword_rank: 3, semantic_score: 0.83, match_evidence: { match_type: 'literal' } },
      { ...recapHit, activity_id: 'semantic', task_title: 'Review desktop capture choices', keyword_rank: null, semantic_score: 0.65 },
    ];
    searchSnapshotsAndRecaps.mockResolvedValue({
      ...response([]), items: recaps.map((recap) => ({ kind: 'recap', recap })),
      total: 4, recap_count: 4, semantic_status: 'ready',
    });
    render(<AdvancedSearch active searchParams={{ query: 'carbonpaper', mode: 'ocr' }} />);
    const literal = within((await screen.findByRole('button', { name: /CarbonPaper settings/ })).closest('article'));
    expect(literal.getByText('advancedSearch.recapKeywordMatch')).toBeInTheDocument();
    expect(literal.queryByText(/advancedSearch.recapRelevance:/)).not.toBeInTheDocument();
    const approximate = within(screen.getByRole('button', { name: /CarbonPapr release/ }).closest('article'));
    expect(approximate.getByText('advancedSearch.recapApproximateKeywordMatch')).toBeInTheDocument();
    const both = within(screen.getByRole('button', { name: /CarbonPaper history/ }).closest('article'));
    expect(both.getByText('advancedSearch.recapKeywordMatch')).toBeInTheDocument();
    expect(both.getByText('advancedSearch.recapRelevance:0.83')).toBeInTheDocument();
    const semantic = within(screen.getByRole('button', { name: /Review desktop capture choices/ }).closest('article'));
    expect(semantic.getByText('advancedSearch.recapRelevance:0.65')).toBeInTheDocument();
    expect(semantic.queryByText('advancedSearch.recapKeywordMatch')).not.toBeInTheDocument();
  });

  it('renders keywords while semantics load and replaces the first page when ready', async () => {
    let resolveSemantic;
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => options.includeSemantic
      ? new Promise((resolve) => { resolveSemantic = resolve; })
      : Promise.resolve({ ...response([makeOcrResult(1)]), semantic_status: 'ready' }));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    expect(await screen.findByText('text-1')).toBeInTheDocument();
    await screen.findByText('advancedSearch.semanticUpdating');
    await act(async () => resolveSemantic(mixedResponse('ready')));
    expect(screen.getByRole('button', { name: /Recall the design decision/ })).toBeInTheDocument();
    expect(screen.queryByText('advancedSearch.semanticUpdating')).not.toBeInTheDocument();
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('design', expect.objectContaining({ includeSemantic: true }));
  });

  it('ignores late semantic responses after the user changes the query', async () => {
    let resolveSemantic;
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => options.includeSemantic
      ? new Promise((resolve) => { resolveSemantic = resolve; })
      : Promise.resolve({ ...response([makeOcrResult(1)]), semantic_status: 'ready' }));
    render(<AdvancedSearch active searchParams={{ query: 'old', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    await screen.findByText('advancedSearch.semanticUpdating');
    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: 'new' } });
    await act(async () => resolveSemantic(mixedResponse('ready')));
    expect(screen.queryByRole('button', { name: /Recall the design decision/ })).not.toBeInTheDocument();
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('new', expect.anything()));
  });

  it('keeps an open activity detail when semantic ranking replaces the same activity', async () => {
    let resolveSemantic;
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => options.includeSemantic
      ? new Promise((resolve) => { resolveSemantic = resolve; })
      : Promise.resolve(mixedResponse('ready')));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    await screen.findByRole('button', { name: /Recall the design decision/ });
    await screen.findByText('advancedSearch.semanticUpdating');
    fireEvent.click(await screen.findByRole('button', { name: /Recall the design decision/ }));
    expect(await screen.findByRole('dialog')).toHaveTextContent('Keep local search fast');
    await act(async () => resolveSemantic(structuredClone(mixedResponse('ready'))));
    expect(screen.getByRole('dialog')).toHaveTextContent('Keep local search fast');
  });

  it('keeps old pages when a later page fails to load', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
    searchSnapshotsAndRecaps.mockResolvedValueOnce(response(Array.from({ length: 40 }, (_, i) => makeOcrResult(i + 1))))
      .mockRejectedValueOnce(new Error('Database busy'));
    render(<AdvancedSearch active searchParams={{ query: 'page', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    await act(async () => { observerCallback?.([{ isIntersecting: true }]); });
    await screen.findByText('advancedSearch.search.error');
    expect(screen.getByText('text-1')).toBeInTheDocument();
    consoleError.mockRestore();
  });

  it('keeps keyword results when semantic inference is unavailable', async () => {
    searchSnapshotsAndRecaps.mockImplementation((_query, options) => options.includeSemantic
      ? Promise.reject(new Error('RECAP_SEARCH_MODEL_UNAVAILABLE'))
      : Promise.resolve({ ...response([makeOcrResult(1)]), semantic_status: 'ready' }));
    render(<AdvancedSearch active searchParams={{ query: 'design', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    await screen.findByText('advancedSearch.semanticFallback');
    expect(screen.getByText('text-1')).toBeInTheDocument();
  });

  it('clears activity content and ignores pending responses after locking', async () => {
    searchSnapshotsAndRecaps.mockResolvedValueOnce(mixedResponse());
    const { rerender } = render(<AdvancedSearch active isAuthenticated searchParams={{ query: 'design', mode: 'ocr' }} />);
    fireEvent.click(await screen.findByRole('button', { name: /Recall the design decision/ }));
    await screen.findByRole('dialog');
    rerender(<AdvancedSearch active isAuthenticated={false} searchParams={{ query: 'design', mode: 'ocr' }} />);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Recall the design decision/ })).not.toBeInTheDocument();
  });

  it.each(['ocr', 'nl'])('keeps the %s landing grid on recent-capture thumbnails', async (mode) => {
    // 空查询会落进搜索的 OCR 回退路径，那条路径数的是文本块而不是截图。
    listRecentScreenshots.mockResolvedValueOnce([
      { screenshot_id: 91, process_name: 'terminal.exe', created_at: 1_754_900_000 },
      { screenshot_id: 92, process_name: 'terminal.exe', created_at: 1_754_899_970 },
      { screenshot_id: 93, process_name: 'msedge.exe', created_at: 1_754_899_940 },
    ]);

    render(
      <AdvancedSearch
        active
        searchParams={{ query: '', mode }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(fetchThumbnailBatch).toHaveBeenCalledWith([91, 92, 93]);
    });
    expect(searchScreenshots).not.toHaveBeenCalledWith('', mode, expect.anything());
  });


  it('hides result modes and filters before searching while keeping an AI entry', async () => {
    render(<AdvancedSearch active searchParams={{ query: '' }} />);
    expect(screen.queryByRole('tablist')).not.toBeInTheDocument();
    expect(screen.queryByRole('switch', { name: 'advancedSearch.recapSemantic' })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'advancedSearch.modes.ai' })).toBeInTheDocument();
    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: 'moon' } });
    expect(screen.getByRole('tab', { name: 'advancedSearch.modes.unified' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.queryByRole('tab', { name: 'advancedSearch.modes.nl' })).not.toBeInTheDocument();
    await waitFor(() => expect(searchScreenshots).toHaveBeenCalledWith('moon', 'nl', expect.anything()));
    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: '' } });
    expect(screen.queryByRole('tablist')).not.toBeInTheDocument();
    expect(screen.queryByRole('switch', { name: 'advancedSearch.recapSemantic' })).not.toBeInTheDocument();
  });

  it('opens the recap guide while retaining the outgoing landing thumbnails for its transition', async () => {
    listRecentScreenshots.mockResolvedValueOnce([{ screenshot_id: 91, process_name: 'terminal.exe', created_at: 1_754_900_000 }]);
    fetchThumbnailBatch.mockResolvedValueOnce({ 91: 'data:image/png;base64,landing' });
    const { container } = render(<AdvancedSearch active searchParams={{ query: '' }} />);
    await waitFor(() => expect(container.querySelector('.search-landing img')).toHaveAttribute('src', 'data:image/png;base64,landing'));
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    expect(screen.getByRole('button', { name: 'advancedSearch.modes.ai' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' })).toHaveFocus();
    expect(container.querySelector('.search-landing-stage')).toHaveAttribute('data-mode', 'ai');
    expect(container.querySelector('.search-landing').parentElement).toHaveAttribute('inert');
    expect(container.querySelector('.search-landing img')).toHaveAttribute('src', 'data:image/png;base64,landing');
    expect(screen.getByRole('button', { name: 'aiSearch.landing.cards.day.question' })).toBeInTheDocument();
  });

  it('fills a question before sending it and returns to the guide for a new conversation', async () => {
    render(<AdvancedSearch active searchParams={{ query: '' }} />);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    await waitFor(() => expect(screen.queryByText('aiSearch.landing.preparing')).not.toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'aiSearch.landing.cards.day.question' }));
    const input = screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' });
    expect(input).toHaveValue('aiSearch.landing.cards.day.question');
    expect(runAiSearch).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Enter', isComposing: true });
    fireEvent.keyDown(input, { key: 'Enter', shiftKey: true });
    expect(runAiSearch).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'aiSearch.send' }));
    expect(await screen.findByText('AI answer')).toBeInTheDocument();
    expect(runAiSearch).toHaveBeenCalledWith(expect.objectContaining({ question: 'aiSearch.landing.cards.day.question', providerId: 'p' }));
    fireEvent.click(screen.getByRole('button', { name: 'aiSearch.newConversation' }));
    expect(screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' })).toHaveValue('');
    expect(screen.getByRole('button', { name: 'advancedSearch.modes.ai' })).toHaveAttribute('aria-pressed', 'true');
  });

  it('preserves the AI draft across mode changes without searching the unified view', async () => {
    render(<AdvancedSearch active searchParams={{ query: '' }} />);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    fireEvent.change(screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' }), { target: { value: 'Remember my notes' } });
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    expect(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified')).toHaveValue('');
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    expect(screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' })).toHaveValue('Remember my notes');
    expect(runAiSearch).not.toHaveBeenCalled();
    expect(searchSnapshotsAndRecaps).not.toHaveBeenCalled();
  });

  it('cancels an AI request when returning to unified search', async () => {
    runAiSearch.mockImplementationOnce(() => new Promise(() => {}));
    render(<AdvancedSearch active searchParams={{ query: '' }} />);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    await waitFor(() => expect(screen.queryByText('aiSearch.landing.preparing')).not.toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'aiSearch.landing.cards.day.question' }));
    fireEvent.click(screen.getByRole('button', { name: 'aiSearch.send' }));
    fireEvent.click(await screen.findByRole('tab', { name: 'advancedSearch.modes.unified' }));
    expect(cancelAiSearch).toHaveBeenCalledWith(runAiSearch.mock.calls[0][0].requestId);
    expect(screen.getByRole('button', { name: 'advancedSearch.modes.ai' })).toHaveAttribute('aria-pressed', 'false');
  });

  it('clears an AI draft and ignores a pending answer across a lock boundary', async () => {
    let finishAi;
    runAiSearch.mockImplementationOnce(() => new Promise((resolve) => { finishAi = resolve; }));
    const props = { active: true, searchParams: { query: '' } };
    const { rerender } = render(<AdvancedSearch {...props} isAuthenticated />);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    await waitFor(() => expect(screen.queryByText('aiSearch.landing.preparing')).not.toBeInTheDocument());
    fireEvent.change(screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' }), { target: { value: 'Private question' } });
    fireEvent.click(screen.getByRole('button', { name: 'aiSearch.send' }));
    await screen.findByRole('heading', { name: 'Private question', level: 1 });
    rerender(<AdvancedSearch {...props} isAuthenticated={false} />);
    expect(screen.queryByText('Private question')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox')).toHaveValue('');
    await act(async () => finishAi({ answer: 'Private late answer', snapshots: [] }));
    rerender(<AdvancedSearch {...props} isAuthenticated />);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.modes.ai' }));
    expect(screen.getByRole('textbox', { name: 'aiSearch.landing.placeholder' })).toHaveValue('');
    expect(screen.queryByText('Private late answer')).not.toBeInTheDocument();
  });

  it('pages fifty gallery pictures and returns to the ten-picture summary with its scroll position', async () => {
    const pictures = Array.from({ length: 120 }, (_, index) => makeOcrResult(101 + index));
    searchScreenshots.mockImplementation(async (_query, _mode, options) => pictures.slice(options.offset, options.offset + options.limit));
    searchSnapshotsAndRecaps.mockResolvedValue(response([makeOcrResult(1)]));
    const onTimelineSearchChange = vi.fn();
    render(<AdvancedSearch active searchParams={{ query: 'moon' }} onTimelineSearchChange={onTimelineSearchChange} />);
    await screen.findByRole('button', { name: '101' });
    expect(within(screen.getByRole('region', { name: 'advancedSearch.visual.results' })).getAllByRole('button')).toHaveLength(11);
    const scroll = document.querySelector('.search-overview').parentElement;
    scroll.scrollTop = 127;
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.open' }));
    expect(scroll.scrollTop).toBe(0);
    expect(screen.getByText('text-1')).not.toBeVisible();
    expect(onTimelineSearchChange).toHaveBeenLastCalledWith(null);
    await screen.findByRole('button', { name: '150' });
    expect(within(screen.getByRole('region', { name: 'advancedSearch.visual.results' })).getAllByRole('button')).toHaveLength(51);
    await act(async () => { observerCallback?.([{ isIntersecting: true }]); });
    await screen.findByRole('button', { name: '200' });
    scroll.scrollTop = 400;
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.back' }));
    expect(scroll.scrollTop).toBe(127);
    expect(screen.getByText('text-1')).toBeVisible();
    const region = screen.getByRole('region', { name: 'advancedSearch.visual.results' });
    expect(within(region).getAllByRole('button')).toHaveLength(11);
    expect(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified')).toHaveValue('moon');
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.more' }));
    expect(within(region).getAllByRole('button')).toHaveLength(21);
    expect(searchScreenshots).toHaveBeenCalledTimes(3);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.view_more' }));
    expect(screen.getByRole('button', { name: 'advancedSearch.visual.back' })).toHaveFocus();
    expect(scroll.scrollTop).toBe(400);
    expect(screen.getByText('text-1')).not.toBeVisible();
    expect(within(screen.getByRole('region', { name: 'advancedSearch.visual.results' })).getAllByRole('button')).toHaveLength(101);
    expect(searchScreenshots).toHaveBeenCalledTimes(3);
    expect(searchScreenshots.mock.calls.map(([, , options]) => [options.offset, options.limit])).toEqual([[0, 10], [0, 50], [50, 50]]);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.back' }));
    expect(within(region).getAllByRole('button')).toHaveLength(21);
    expect(screen.getByRole('button', { name: 'advancedSearch.visual.view_more' })).toBeVisible();
  });

  it.each([0, 5, 10])('keeps the gallery action after expanding a second page containing %s pictures', async (extraCount) => {
    const pictures = Array.from({ length: 10 + extraCount }, (_, index) => makeOcrResult(101 + index));
    searchScreenshots.mockImplementation(async (_query, _mode, options) => pictures.slice(options.offset, options.offset + options.limit));
    searchSnapshotsAndRecaps.mockResolvedValue(response([makeOcrResult(1)]));
    render(<AdvancedSearch active searchParams={{ query: 'moon' }} />);
    await screen.findByRole('button', { name: '101' });
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.more' }));
    const viewMore = await screen.findByRole('button', { name: 'advancedSearch.visual.view_more' });
    await waitFor(() => expect(viewMore).toBeEnabled());
    expect(within(screen.getByRole('region', { name: 'advancedSearch.visual.results' })).getAllByRole('button')).toHaveLength(pictures.length + 1);
    expect(searchScreenshots.mock.calls.map(([, , options]) => [options.offset, options.limit])).toEqual([[0, 10], [10, 10]]);
    fireEvent.click(viewMore);
    expect(screen.getByRole('button', { name: 'advancedSearch.visual.back' })).toHaveFocus();
    expect(screen.getByText('text-1')).not.toBeVisible();
    await waitFor(() => expect(screen.getByRole('region', { name: 'advancedSearch.visual.results' })).toHaveAttribute('aria-busy', 'false'));
    expect(searchScreenshots.mock.calls.map(([, , options]) => [options.offset, options.limit])).toEqual(
      extraCount === 10 ? [[0, 10], [10, 10], [0, 50]] : [[0, 10], [10, 10]]);
  });

  it('keeps visual pictures and displays the paging error until the failed page is retried', async () => {
    const pictures = Array.from({ length: 20 }, (_, index) => makeOcrResult(101 + index));
    searchScreenshots.mockResolvedValueOnce(pictures.slice(0, 10)).mockRejectedValueOnce('temporary failure')
      .mockResolvedValueOnce(pictures.slice(10));
    searchSnapshotsAndRecaps.mockResolvedValue(response([makeOcrResult(1)]));
    render(<AdvancedSearch active searchParams={{ query: 'moon' }} />);
    await screen.findByRole('button', { name: '101' });
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.more' }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('advancedSearch.visual.page_error');
    expect(alert).toHaveTextContent('temporary failure');
    const region = screen.getByRole('region', { name: 'advancedSearch.visual.results' });
    expect(within(region).getAllByRole('button')).toHaveLength(11);
    expect(screen.getByText('text-1')).toBeVisible();
    expect(searchScreenshots).toHaveBeenCalledTimes(2);
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.retry' }));
    await screen.findByRole('button', { name: '120' });
    expect(within(region).getAllByRole('button')).toHaveLength(21);
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'advancedSearch.visual.view_more' })).toBeEnabled();
    expect(searchScreenshots.mock.calls.map(([, , options]) => [options.offset, options.limit])).toEqual([[0, 10], [10, 10], [10, 10]]);
  });

  it('places the compact result summary before visual results', async () => {
    searchSnapshotsAndRecaps.mockResolvedValue(response([makeOcrResult(1), makeOcrResult(2), makeOcrResult(3)]));
    searchScreenshots.mockResolvedValue([{ ...makeOcrResult(101), similarity: 0.8 }]);
    const { container } = render(<AdvancedSearch active searchParams={{ query: 'moon' }} />);
    await screen.findByText('text-1');
    const summary = container.querySelector('.search-overview').firstElementChild;
    expect(summary).toHaveTextContent(/共 3 个结果，用时 \d+\.\d{2} 秒/);
    expect(summary).toHaveClass('search-stats');
    expect(summary.nextElementSibling).toHaveClass('visual-search-section');
  });

  it('runs OCR search with debounced query from searchParams', async () => {
    searchSnapshotsAndRecaps.mockResolvedValueOnce(response([{ screenshot_id: 1, text: 'hello world' }]));

    render(
      <AdvancedSearch
        active
        searchParams={{ query: 'hello', mode: 'ocr' }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(searchSnapshotsAndRecaps).toHaveBeenCalledWith('hello', expect.objectContaining({
        limit: 40,
        processNames: [],
      }));
    });
  });

  it('starts one unified request per query, filter, or explicit refresh', async () => {
    searchSnapshotsAndRecaps.mockResolvedValue(response([]));
    const props = {
      active: true,
      searchParams: { query: 'hello', mode: 'ocr', refreshKey: 1 },
      onSelectResult: vi.fn(),
    };
    const { rerender } = render(<AdvancedSearch {...props} />);
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(1));

    const next = { ...props, searchParams: { ...props.searchParams, query: 'world' } };
    rerender(<AdvancedSearch {...next} />);
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith(
      'world', expect.objectContaining({ limit: 40 })
    ));
    expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(2);

    fireEvent.click(screen.getByText('advancedSearch.processes.all'));
    const checkbox = within(screen.getByTestId('filter-panel'))
      .getByText('code.exe').closest('label').querySelector('input[type="checkbox"]');
    fireEvent.click(checkbox);
    fireEvent.mouseDown(document.body);
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(3));
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith(
      'world', expect.objectContaining({ processNames: ['code.exe'] })
    );

    rerender(<AdvancedSearch {...next} searchParams={{ ...next.searchParams, refreshKey: 2 }} />);
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(4));
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith(
      'world', expect.objectContaining({ processNames: ['code.exe'] })
    );
  });

  it('opens unified search when the top bar resubmits a query from the AI tab', async () => {
    const props = { active: true, searchParams: { query: 'moon', refreshKey: 1 } };
    const { rerender } = render(<AdvancedSearch {...props} />);
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole('tab', { name: 'advancedSearch.modes.ai' }));
    expect(screen.getByRole('button', { name: 'advancedSearch.modes.ai' })).toHaveAttribute('aria-pressed', 'true');
    searchSnapshotsAndRecaps.mockClear();
    searchScreenshots.mockClear();

    rerender(<AdvancedSearch {...props} searchParams={{ query: 'moon', refreshKey: 2 }} />);
    expect(screen.getByRole('tab', { name: 'advancedSearch.modes.unified' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified')).toHaveValue('moon');
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(1));
    expect(searchScreenshots).toHaveBeenCalledTimes(1);
  });

  it('restores a repeated top-bar query after editing the advanced search input', async () => {
    const props = { active: true, searchParams: { query: 'invoice', refreshKey: 1 } };
    const { rerender } = render(<AdvancedSearch {...props} />);
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(1));
    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: 'moon' } });
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('moon', expect.anything()));
    searchSnapshotsAndRecaps.mockClear();
    searchScreenshots.mockClear();

    rerender(<AdvancedSearch {...props} searchParams={{ query: 'invoice', refreshKey: 2 }} />);
    expect(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified')).toHaveValue('invoice');
    await waitFor(() => expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('invoice', expect.anything()));
    expect(searchSnapshotsAndRecaps).toHaveBeenCalledTimes(1);
    expect(searchScreenshots).toHaveBeenCalledTimes(1);
  });

  it('opens legacy visual queries in unified search without a mode switch', async () => {
    render(
      <AdvancedSearch
        active
        searchParams={{ query: 'q', mode: 'nl' }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => expect(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified')).toBeInTheDocument());
    expect(screen.getByRole('tab', { name: 'advancedSearch.modes.unified' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.queryByRole('tab', { name: 'advancedSearch.modes.nl' })).not.toBeInTheDocument();
    await waitFor(() => expect(searchScreenshots).toHaveBeenCalledWith('q', 'nl', expect.anything()));
  });

  it('shows inline visual results and preloads preview thumbnails', async () => {
    searchScreenshots.mockResolvedValueOnce([{ ...makeOcrResult(22), similarity: 0.8 }]);
    render(<AdvancedSearch active searchParams={{ query: 'moon', mode: 'nl' }} onSelectResult={vi.fn()} />);
    await waitFor(() => expect(fetchThumbnailBatch).toHaveBeenCalledWith([22], { signal: expect.any(AbortSignal) }));
    expect(screen.getByRole('button', { name: '22' })).toHaveAttribute('data-image-kind', 'original');
    expect(await screen.findByRole('button', { name: '22' })).toHaveAttribute('data-image-kind', 'original');
  });

  it('clears picture cards when leaving the search page', async () => {
    searchScreenshots.mockResolvedValueOnce([{ ...makeOcrResult(23), similarity: 0.8 }]);
    const props = { searchParams: { query: 'moon', mode: 'nl' }, onSelectResult: vi.fn() };
    const { rerender } = render(<AdvancedSearch active {...props} />);
    await waitFor(() => expect(searchScreenshots).toHaveBeenCalled());
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.open' }));
    await screen.findByRole('button', { name: '23' });
    rerender(<AdvancedSearch active={false} {...props} />);
    expect(screen.queryByRole('button', { name: '23' })).not.toBeInTheDocument();
  });

  it('clears picture cards immediately when their query is emptied', async () => {
    searchScreenshots.mockResolvedValueOnce([{ ...makeOcrResult(24), similarity: 0.8 }]);
    render(<AdvancedSearch active searchParams={{ query: 'moon', mode: 'nl' }} onSelectResult={vi.fn()} />);
    await waitFor(() => expect(searchScreenshots).toHaveBeenCalled());
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.open' }));
    await screen.findByRole('button', { name: '24' });
    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: '' } });
    expect(screen.queryByRole('button', { name: '24' })).not.toBeInTheDocument();
  });

  it.each(['leave', 'clear'])('ignores late picture results after %s', async (action) => {
    let finishSearch;
    searchScreenshots.mockImplementationOnce(() => new Promise((resolve) => { finishSearch = resolve; }));
    const props = { searchParams: { query: 'moon', mode: 'nl' }, onSelectResult: vi.fn() };
    const { rerender } = render(<AdvancedSearch active {...props} />);
    await waitFor(() => expect(finishSearch).toEqual(expect.any(Function)));
    if (action === 'leave') {
      rerender(<AdvancedSearch active={false} {...props} />);
    } else {
      fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: '' } });
    }
    await act(async () => finishSearch([{ ...makeOcrResult(25), similarity: 0.8 }]));
    expect(screen.queryByRole('button', { name: '25' })).not.toBeInTheDocument();
  });

  it('shows no-result state when query exists but no matches', async () => {
    searchSnapshotsAndRecaps.mockResolvedValueOnce(response([]));

    render(
      <AdvancedSearch
        active
        searchParams={{ query: 'missing', mode: 'ocr' }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(screen.getByText('advancedSearch.search.no_text_results_for')).toBeInTheDocument();
    });
  });

  it('sends process/category/time filters in OCR search options', async () => {
    searchScreenshots.mockResolvedValue([]);

    render(
      <AdvancedSearch
        active
        searchParams={{ query: '', mode: 'ocr' }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(listProcesses).toHaveBeenCalledTimes(1);
    });

    // 从着陆区按来源开始一次空关键词搜索，再使用搜索后的筛选栏。
    fireEvent.click(screen.getByRole('button', { name: /code\.exe/ }));

    fireEvent.click(screen.getByText('advancedSearch.categories.all'));
    const categoryCheckbox = within(screen.getByTestId('filter-panel'))
      .getByText('编程开发')
      .closest('label')
      ?.querySelector('input[type="checkbox"]');
    expect(categoryCheckbox).not.toBeNull();
    fireEvent.click(categoryCheckbox);
    fireEvent.mouseDown(document.body);

    fireEvent.click(screen.getByText('advancedSearch.range.label'));
    const pickTime = (label, hour, minute) => {
      fireEvent.click(screen.getByRole('button', { name: label }));
      const picker = within(screen.getByRole('dialog', { name: label }));
      fireEvent.change(picker.getByRole('spinbutton', { name: 'dateTimePicker.year' }), { target: { value: '2026' } });
      fireEvent.click(picker.getByRole('button', { name: 'dateTimePicker.month' }));
      fireEvent.click(picker.getByRole('menuitemradio', { name: new Intl.DateTimeFormat(undefined, { month: 'long' }).format(new Date('2026-01-02T12:00')) }));
      fireEvent.click(picker.getByRole('gridcell', { name: new Intl.DateTimeFormat(undefined, { dateStyle: 'full' }).format(new Date('2026-01-02T12:00')) }));
      fireEvent.click(within(picker.getByRole('listbox', { name: 'dateTimePicker.hour' })).getByRole('option', { name: hour }));
      fireEvent.click(within(picker.getByRole('listbox', { name: 'dateTimePicker.minute' })).getByRole('option', { name: minute }));
      fireEvent.click(picker.getByRole('button', { name: 'dateTimePicker.confirm' }));
    };
    pickTime('advancedSearch.range.start', '03', '04');
    pickTime('advancedSearch.range.end', '04', '05');

    await waitFor(() => {
      expect(searchSnapshotsAndRecaps).toHaveBeenCalledWith('', expect.objectContaining({
        processNames: ['code.exe'],
        categories: ['编程开发'],
        startTime: Math.floor(new Date('2026-01-02T03:04').getTime() / 1000),
        endTime: Math.floor(new Date('2026-01-02T04:05').getTime() / 1000),
      }));
    });
  });

  it('loads more results when sentinel intersects', async () => {
    searchSnapshotsAndRecaps
      .mockResolvedValueOnce(response(Array.from({ length: 40 }, (_, i) => makeOcrResult(i + 1))))
      .mockResolvedValueOnce(response([makeOcrResult(41)], 40));

    render(
      <AdvancedSearch
        active
        searchParams={{ query: 'page', mode: 'ocr' }}
        onSelectResult={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(searchSnapshotsAndRecaps).toHaveBeenCalledWith('page', expect.objectContaining({
        limit: 40,
        processNames: [],
      }));
    });

    await act(async () => {
      observerCallback?.([{ isIntersecting: true }]);
    });

    await waitFor(() => {
      expect(searchSnapshotsAndRecaps).toHaveBeenCalledWith('page', expect.objectContaining({
        limit: 40,
        offset: 40,
      }));
    });

    expect(screen.getByText('text-41')).toBeInTheDocument();
  });

  it('replaces the old prefix and continues when a cached search is rebuilt', async () => {
    const firstPage = { ...response([makeOcrResult(1)]), next_offset: 40, ranking_revision: 'a'.repeat(64) };
    searchSnapshotsAndRecaps.mockResolvedValueOnce(firstPage)
      .mockResolvedValueOnce({ ...response([makeOcrResult(2)]), offset: 0, next_offset: 40, ranking_revision: 'b'.repeat(64) })
      .mockResolvedValueOnce({ ...response([makeOcrResult(3)]), offset: 40, next_offset: null, ranking_revision: 'b'.repeat(64) });
    render(<AdvancedSearch active searchParams={{ query: 'page', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    await act(async () => { observerCallback?.([{ isIntersecting: true }]); });
    await screen.findByText('text-2');
    expect(screen.queryByText('text-1')).not.toBeInTheDocument();
    expect(screen.queryByText('advancedSearch.search.error')).not.toBeInTheDocument();
    await act(async () => { observerCallback?.([{ isIntersecting: true }]); });
    await screen.findByText('text-3');
    expect(screen.getByText('text-2')).toBeInTheDocument();
    expect(searchSnapshotsAndRecaps).toHaveBeenLastCalledWith('page', expect.objectContaining({
      offset: 40, rankingRevision: 'b'.repeat(64),
    }));
  });

  it('deduplicates overlapping pages without stopping continuation', async () => {
    searchSnapshotsAndRecaps.mockResolvedValueOnce({ ...response([makeOcrResult(1)]), next_offset: 40 })
      .mockResolvedValueOnce({ ...response([makeOcrResult(1), makeOcrResult(2)]), offset: 40, next_offset: null });
    render(<AdvancedSearch active searchParams={{ query: 'page', mode: 'ocr' }} />);
    await screen.findByText('text-1');
    await act(async () => { observerCallback?.([{ isIntersecting: true }]); });
    await screen.findByText('text-2');
    expect(screen.getAllByText('text-1')).toHaveLength(1);
    expect(screen.queryByText('advancedSearch.search.error')).not.toBeInTheDocument();
  });

  it('publishes loaded OCR markers and highlights a hovered result', async () => {
    searchSnapshotsAndRecaps.mockResolvedValueOnce(response([makeOcrResult(11), makeOcrResult(12)]));
    const onTimelineSearchChange = vi.fn();

    render(
      <AdvancedSearch
        active
        searchParams={{ query: 'page', mode: 'ocr' }}
        onSelectResult={vi.fn()}
        onTimelineSearchChange={onTimelineSearchChange}
      />
    );

    await waitFor(() => {
      expect(onTimelineSearchChange).toHaveBeenCalledWith(expect.objectContaining({
        markers: expect.arrayContaining([
          expect.objectContaining({ id: 'screenshot:11' }),
          expect.objectContaining({ id: 'screenshot:12' }),
        ]),
        hoveredIds: [],
      }));
    });

    fireEvent.mouseEnter(screen.getByText('text-11').closest('.group'));

    await waitFor(() => {
      expect(onTimelineSearchChange).toHaveBeenLastCalledWith(expect.objectContaining({
        hoveredIds: ['screenshot:11'],
      }));
    });

    fireEvent.mouseLeave(screen.getByText('text-11').closest('.group'));
    await waitFor(() => {
      expect(onTimelineSearchChange).toHaveBeenLastCalledWith(expect.objectContaining({
        hoveredIds: [],
      }));
    });
  });

  it('keeps visual card results out of the text result timeline', async () => {
    searchScreenshots.mockResolvedValueOnce([{ ...makeOcrResult(21), similarity: 0.8 }]);
    const onTimelineSearchChange = vi.fn();

    render(
      <AdvancedSearch
        active
        searchParams={{ query: 'page', mode: 'nl' }}
        onSelectResult={vi.fn()}
        onTimelineSearchChange={onTimelineSearchChange}
      />
    );

    await waitFor(() => expect(searchScreenshots).toHaveBeenCalled());
    await waitFor(() => expect(onTimelineSearchChange).toHaveBeenLastCalledWith(null));
  });

  it('returns text results before visual retrieval completes and keeps their states independent', async () => {
    let finishVisual;
    searchScreenshots.mockImplementationOnce(() => new Promise((resolve) => { finishVisual = resolve; }));
    searchSnapshotsAndRecaps.mockResolvedValue(response([makeOcrResult(1)]));
    render(<AdvancedSearch active searchParams={{ query: 'moon' }} onSelectResult={vi.fn()} />);
    await screen.findByText('text-1');
    const visualRegion = screen.getByRole('region', { name: 'advancedSearch.visual.results' });
    expect(visualRegion).toHaveAttribute('aria-busy', 'true');
    expect(visualRegion.querySelectorAll('.animate-pulse')).toHaveLength(10);
    expect(screen.getByText('advancedSearch.visual.loading')).toBeVisible();
    await act(async () => finishVisual([{ ...makeOcrResult(26), similarity: 0.8 }]));
    expect(await screen.findByRole('button', { name: '26' })).toHaveAttribute('data-image-kind', 'original');
    expect(screen.queryByText('advancedSearch.visual.loading')).not.toBeInTheDocument();
    expect(screen.getByText('text-1')).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.open' }));
    expect(screen.getByText('text-1')).not.toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'advancedSearch.visual.back' }));
    expect(screen.getByRole('button', { name: '26' })).toBeVisible();
    expect(screen.getByText('text-1')).toBeVisible();
  });

  it('migrates legacy history and remembers visual-only searches through authenticated storage', async () => {
    const key = 'carbonpaper.recentSearches';
    const legacy = { query: 'before-upgrade', mode: 'ocr', at: 1 };
    localStorage.setItem(key, JSON.stringify([legacy]));
    stageLegacyRecentSearches();
    expect(localStorage.getItem(key)).toBeNull();
    const originalInvoke = invoke.getMockImplementation();
    let stored = [];
    invoke.mockImplementation(async (command, args) => {
      if (command !== 'storage_recent_searches') return originalInvoke(command, args);
      stored = [...stored, ...args.legacy];
      if (args.action.type === 'record') stored = [args.action.entry, ...stored];
      return stored;
    });
    searchSnapshotsAndRecaps.mockResolvedValue(response([]));
    searchScreenshots.mockResolvedValueOnce([{ ...makeOcrResult(27), similarity: 0.8 }]);
    render(<AdvancedSearch active searchParams={{ query: 'visual-only' }} />);
    await waitFor(() => expect(stored).toEqual([expect.objectContaining({ query: 'visual-only' }), legacy]));
    fireEvent.change(screen.getByPlaceholderText('advancedSearch.search.placeholder_unified'), { target: { value: '' } });
    expect(await screen.findByRole('button', { name: 'visual-only' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'before-upgrade' })).toBeInTheDocument();
    expect(localStorage.getItem(key)).toBeNull();
  });

  it('displays search error banner when search fails', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    searchSnapshotsAndRecaps.mockRejectedValueOnce(new Error('Storage is offline'));

    try {
      render(
        <AdvancedSearch
          active
          searchParams={{ query: 'hello', mode: 'ocr' }}
          onSelectResult={vi.fn()}
        />
      );

      await waitFor(() => {
        expect(screen.getByText('advancedSearch.search.error')).toBeInTheDocument();
      });
      expect(consoleErrorSpy).toHaveBeenCalledWith(
        'Advanced search resetAndFetch failed:',
        expect.any(Error)
      );
    } finally {
      consoleErrorSpy.mockRestore();
    }
  });
});
