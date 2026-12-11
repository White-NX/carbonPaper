import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { webcrypto } from 'node:crypto';
import { TextEncoder } from 'node:util';
import { describe, expect, it, vi } from 'vitest';

function worker() {
  const events = {};
  const event = (name) => ({ addListener: (callback) => { events[name] = callback; } });
  const postMessage = vi.fn();
  const captureVisibleTab = vi.fn(async () => 'data:image/png;base64,abc');
  const state = { window: { id: 1, focused: true, incognito: false }, tab: { id: 3, windowId: 1, active: true, url: 'https://example.com/', title: 'Example' } };
  const context = {
    console: { log: vi.fn(), warn: vi.fn(), error: vi.fn() }, navigator: { userAgent: 'Chrome' },
    crypto: webcrypto, TextEncoder,
    setTimeout: vi.fn(), clearTimeout: vi.fn(), setInterval: vi.fn(), clearInterval: vi.fn(),
    importScripts: vi.fn(),
    CarbonPaperImageTransport: { fitPngPayload: async ({ buildPayload }) => ({ base64: 'abc', payload: buildPayload('abc') }) },
    chrome: {
      runtime: { connectNative: () => ({ postMessage, disconnect: vi.fn(), onMessage: event('native'), onDisconnect: event('disconnect') }), onStartup: event('startup'), onInstalled: event('installed'), onMessage: event('popup') },
      storage: { local: { get: (_keys, callback) => callback({ enabled: true }), set: vi.fn() } },
      windows: { getLastFocused: async () => state.window, WINDOW_ID_NONE: -1, onFocusChanged: event('focus') },
      tabs: { query: async () => [state.tab], captureVisibleTab, sendMessage: async () => ({ url: state.tab.url }),
        onActivated: event('activation'), onUpdated: event('update') },
    },
  };
  vm.createContext(context);
  vm.runInContext(fs.readFileSync(path.resolve('browser-extension/background.js'), 'utf8'), context);
  events.native({ type: 'nmh_ready', usage_metadata: true });
  return { context, events, state, postMessage, captureVisibleTab };
}

describe('lightweight browser usage metadata', () => {
  it('reports focused tab metadata without taking a screenshot and clears it for private or unfocused windows', async () => {
    const { context, state, postMessage, captureVisibleTab } = worker();
    await context.reportUsageMetadata();
    expect(postMessage).toHaveBeenLastCalledWith({ type: 'usage_metadata', focused: true, private: false, title: 'Example', url: 'https://example.com/' });
    expect(captureVisibleTab).not.toHaveBeenCalled();
    state.window.incognito = true;
    await context.reportUsageMetadata();
    expect(postMessage).toHaveBeenLastCalledWith({ type: 'usage_metadata', focused: true, private: true });
    state.window.focused = false;
    await context.reportUsageMetadata();
    expect(postMessage).toHaveBeenLastCalledWith({ type: 'usage_metadata', focused: false });
  });

  it('does not retain a URL when the active tab changes to an internal page', async () => {
    const { context, state, postMessage } = worker();
    await context.reportUsageMetadata();
    state.tab.url = 'chrome://settings';
    await context.reportUsageMetadata();
    expect(postMessage).toHaveBeenLastCalledWith({ type: 'usage_metadata', focused: false });
  });
  it.each([
    ['x'.repeat(512), 'x'.repeat(512)],
    ['x'.repeat(600), 'x'.repeat(512)],
    ['x'.repeat(511) + '😀tail', 'x'.repeat(511)],
    ['x'.repeat(510) + '😀tail', 'x'.repeat(510) + '😀'],
    ['😀'.repeat(300), '😀'.repeat(256)],
  ])('truncates long titles at complete UTF-16 characters', async (title, expected) => {
    const { context, state, postMessage } = worker();
    state.tab.title = title;
    await context.reportUsageMetadata();
    expect(postMessage.mock.lastCall[0].title).toBe(expected);
    expect(postMessage.mock.lastCall[0].title.length).toBeLessThanOrEqual(512);
  });
});

describe('browser capture binding', () => {
  const captureId = 'ab'.repeat(16);
  const request = { type: 'capture_request', capture_id: captureId };
  const bound = { type: 'capture_bound', capture_id: captureId, accepted: true };

  it('captures the approved window by ID and sends the same tab and page with the pixels', async () => {
    const { events, postMessage, captureVisibleTab } = worker();
    await events.native(request);
    const target = { window_id: 1, tab_id: 3, page_url: 'https://example.com/', page_title: 'Example' };
    expect(postMessage).toHaveBeenLastCalledWith({ type: 'bind_capture', capture_id: captureId, target });
    expect(captureVisibleTab).not.toHaveBeenCalled();

    await events.native(bound);
    expect(captureVisibleTab).toHaveBeenCalledExactlyOnceWith(1, { format: 'png' });
    expect(postMessage).toHaveBeenLastCalledWith(expect.objectContaining({
      type: 'save_screenshot', capture_id: captureId, target, image_data: 'abc',
    }));
  });

  it('drops the frame if the active tab switches away and back during capture', async () => {
    const { events, postMessage, captureVisibleTab } = worker();
    captureVisibleTab.mockImplementationOnce(async () => {
      events.activation({ windowId: 1, tabId: 4 });
      events.activation({ windowId: 1, tabId: 3 });
      return 'data:image/png;base64,abc';
    });
    await events.native(request);
    await events.native(bound);
    expect(captureVisibleTab).toHaveBeenCalledOnce();
    expect(postMessage.mock.calls.some(([payload]) => payload.type === 'save_screenshot')).toBe(false);
  });

  it('drops a navigation to another URL before the bound request is confirmed', async () => {
    const { events, state, postMessage, captureVisibleTab } = worker();
    await events.native(request);
    state.tab.url = 'https://example.com/another-page';
    await events.native(bound);
    expect(captureVisibleTab).not.toHaveBeenCalled();
    expect(postMessage.mock.calls.some(([payload]) => payload.type === 'save_screenshot')).toBe(false);
  });
});
