// CarbonPaper Browser Extension - Background Service Worker
// Captures viewport screenshots on demand from the main app via Native Messaging.
// The main app's capture loop detects focused browser windows and sends capture
// requests through NMH, which forwards them here.

importScripts('image_transport.js');

const {
  fitPngPayload,
} = globalThis.CarbonPaperImageTransport;

const NM_HOST_NAME = 'com.carbonpaper.nmh';
const MAX_FAVICON_BYTES = 256 * 1024;
const FAVICON_FETCH_TIMEOUT_MS = 5000;
const MAX_FAVICON_DATA_URL_CHARS = 128 + 4 * Math.ceil(MAX_FAVICON_BYTES / 3);
// Matches capture.rs's payload limit; the native buffer has one extra NUL slot.
const MAX_WINDOW_TITLE_UNITS = 512;

function usageTitlePrefix(title) {
  const prefix = title.slice(0, MAX_WINDOW_TITLE_UNITS);
  const last = prefix.charCodeAt(prefix.length - 1);
  return last >= 0xd800 && last <= 0xdbff ? prefix.slice(0, -1) : prefix;
}

let nmPort = null;
// Conservative default: do not connect until persisted state is loaded.
let isEnabled = false;
let settingsLoaded = false;
let isConnected = false;
let reconnectTimer = null;
let lastCaptureHash = null;
let captureRevision = 0;
let pendingCapture = null;
let sentCapture = null;
let usageMetadataSupported = false;
let metadataRevision = 0;
let metadataTimer = null;

// Native-port connections keep this MV3 worker alive. A small heartbeat also
// expires stale URLs after focus changes, sleep or a desktop-app restart.
async function reportUsageMetadata() {
  if (!isEnabled || !isConnected || !nmPort || !usageMetadataSupported) return;
  const port = nmPort;
  const revision = ++metadataRevision;
  try {
    const window = await chrome.windows.getLastFocused();
    let payload = { type: 'usage_metadata', focused: false };
    if (window.focused) {
      const [tab] = await chrome.tabs.query({ active: true, windowId: window.id });
      if (window.incognito || tab?.incognito) {
        payload = { type: 'usage_metadata', focused: true, private: true };
      } else if (tab?.url && /^https?:\/\//i.test(tab.url) && tab.title) {
        payload = { type: 'usage_metadata', focused: true, private: false, url: tab.url.slice(0, 8192), title: usageTitlePrefix(tab.title) };
      }
    }
    if (revision === metadataRevision && port === nmPort && isEnabled) port.postMessage(payload);
  } catch {
    if (revision === metadataRevision && port === nmPort && isEnabled) {
      try { port.postMessage({ type: 'usage_metadata', focused: false }); } catch { /* disconnected */ }
    }
  }
}

function clearUsageMetadataTimer() {
  metadataRevision += 1;
  usageMetadataSupported = false;
  if (metadataTimer !== null) clearInterval(metadataTimer);
  metadataTimer = null;
}

function ensureNativeConnection(reason = 'unknown') {
  if (!settingsLoaded || !isEnabled || isConnected) return;
  console.log('[CarbonPaper] Ensuring NMH connection, reason:', reason);
  connectNative();
}

// Native Messaging Connection Management

function scheduleReconnect(delayMs = 5000) {
  if (reconnectTimer !== null) return; // already scheduled
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    ensureNativeConnection('scheduleReconnect');
  }, delayMs);
}

function connectNative() {
  if (!settingsLoaded || !isEnabled) {
    return;
  }

  // Cancel any pending scheduled reconnection — we're connecting now
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }

  if (nmPort) {
    try { nmPort.disconnect(); } catch (e) { /* ignore */ }
  }

  try {
    clearUsageMetadataTimer();
    nmPort = chrome.runtime.connectNative(NM_HOST_NAME);
    isConnected = true;

    nmPort.onMessage.addListener((message) => {
      if (message.type === 'capture_request') {
        return bindCurrentTab(message.capture_id);
      }
      if (message.type === 'capture_bound') {
        const capture = pendingCapture;
        if (capture?.id === message.capture_id) {
          if (message.accepted && !capture.started) {
            capture.started = true;
            return captureBoundTab(capture);
          }
          if (!message.accepted) pendingCapture = null;
        }
        return;
      }
      if (message.type === 'capture_saved' && sentCapture?.id === message.capture_id) {
        if (message.status === 'success') lastCaptureHash = sentCapture.hash;
        sentCapture = null;
      }
      if (message.type === 'nmh_ready') {
        usageMetadataSupported = message.usage_metadata === true;
        if (usageMetadataSupported) {
          reportUsageMetadata();
          metadataTimer = setInterval(reportUsageMetadata, 15000);
        }
        // Startup diagnostic from NMH
        console.log('[CarbonPaper] NMH ready — browser:', message.browser_exe,
          '(pid', message.browser_pid + ')',
          'cmd_pipe:', message.cmd_pipe, 'data_pipe:', message.data_pipe);
      } else if (message.type === 'nmh_registered') {
        reportUsageMetadata();
        // NMH successfully registered its capture session with the main app
        console.log('[CarbonPaper] NMH session registered — browser:',
          message.browser_exe, '(pid', message.browser_pid + ')');
      } else if (message.type === 'nmh_registration_failed') {
        // Capture requests won't reach this browser until this is resolved;
        // screenshot relay (data path) still works.
        console.error('[CarbonPaper] NMH registration failed:', message.error);
      } else if (message.status === 'error') {
        // Suppress expected cold-start errors — the main app hasn't started
        // yet or has restarted with a new auth token.
        const ignorable = message.error && (
          message.error.includes('Authentication failed') ||
          message.error.includes('CarbonPaper not running') ||
          message.error.includes('Cannot connect to CarbonPaper')
        );
        if (ignorable) {
          // Main app not ready yet — reconnect NMH so it re-authenticates
          // once CarbonPaper starts up.
          console.warn('[CarbonPaper] NMH cold-start error, will retry:', message.error);
          if (isEnabled) {
            scheduleReconnect();
          }
        } else {
          console.error('[CarbonPaper] NMH error:', message.error);
        }
      }
    });

    nmPort.onDisconnect.addListener(() => {
      clearUsageMetadataTimer();
      isConnected = false;
      nmPort = null;
      pendingCapture = sentCapture = null;
      const lastError = chrome.runtime.lastError;
      console.warn('[CarbonPaper] NMH disconnected:', lastError?.message || 'unknown');

      // Reconnect after delay
      if (isEnabled) {
        scheduleReconnect();
      }
    });

    console.log('[CarbonPaper] Connected to NMH');
  } catch (e) {
    isConnected = false;
    console.error('[CarbonPaper] Failed to connect to NMH:', e);

    // Retry after delay
    if (isEnabled && isConnected === false) {
      scheduleReconnect();
    }

  }
}

// Screenshot Capture Logic

async function focusedCaptureTarget() {
  const window = await chrome.windows.getLastFocused();
  if (!window?.focused || window.incognito || !Number.isInteger(window.id)) return null;
  const [tab] = await chrome.tabs.query({ active: true, windowId: window.id });
  if (!tab?.active || tab.windowId !== window.id || !Number.isInteger(tab.id)
    || tab.incognito || tab.pendingUrl || tab.status === 'loading' || !tab.url
    || /^(?:chrome:|chrome-untrusted:|edge:|chrome-extension:|about:)/i.test(tab.url)) {
    return null;
  }
  return {
    target: { window_id: window.id, tab_id: tab.id, page_url: tab.url, page_title: tab.title || '' },
    favicon: tab.favIconUrl,
  };
}

function captureIsCurrent(capture) {
  return isEnabled && isConnected && capture.port === nmPort
    && capture === pendingCapture && capture.revision === captureRevision;
}

async function captureTargetStillMatches(capture) {
  if (!captureIsCurrent(capture)) return false;
  const selected = await focusedCaptureTarget();
  return captureIsCurrent(capture) && selected
    && Object.keys(capture.target).every((key) => capture.target[key] === selected.target[key]);
}

async function bindCurrentTab(id) {
  if (!isEnabled || !isConnected || !nmPort || typeof id !== 'string') return;
  const capture = { id, port: nmPort, revision: captureRevision, target: null, started: false };
  pendingCapture = capture;
  try {
    const selected = await focusedCaptureTarget();
    if (captureIsCurrent(capture) && selected) {
      capture.target = selected.target;
      capture.favicon = selected.favicon;
      capture.port.postMessage({ type: 'bind_capture', capture_id: id, target: capture.target });
      return;
    }
  } catch (error) {
    console.warn('[CarbonPaper] Could not bind browser capture:', error.message);
  }
  if (pendingCapture === capture) pendingCapture = null;
}

async function captureBoundTab(capture) {
  try {
    if (!await captureTargetStillMatches(capture)) return;
    const { target } = capture;
    const dataUrl = await chrome.tabs.captureVisibleTab(target.window_id, { format: 'png' });
    if (!dataUrl || !await captureTargetStillMatches(capture)) return;

    // Extract base64 data (remove data:image/png;base64, prefix). OCR must receive
    // lossless pixels; the desktop app performs its own JPEG encoding for storage.
    const base64Data = dataUrl.split(',')[1];
    if (!base64Data) return;

    // Hash the full payload to avoid duplicate captures; a prefix hash would
    // miss changes below a static page header.
    const hash = await computeHash(base64Data);
    if (hash === lastCaptureHash) return;

    // Get page metadata from content script
    let pageData;
    try {
      pageData = await chrome.tabs.sendMessage(target.tab_id, { type: 'getPageData' }, { frameId: 0 });
    } catch { /* Tab identity is sufficient when a content script is unavailable. */ }
    if (pageData && pageData.url !== target.page_url) return;
    if (!captureIsCurrent(capture)) return;

    // Convert favicon URL to base64 data URI (same format as local process icons)
    const faviconBase64 = await fetchAsBase64(pageData?.favicon || capture.favicon);

    const payloadTemplate = (imageData) => ({
      type: 'save_screenshot',
      image_data: imageData,
      // SHA-256 hex is always 64 ASCII bytes; use a fixed-size placeholder
      // while selecting the image scale so the measured JSON size is exact.
      image_hash: '0'.repeat(64),
      capture_id: capture.id,
      target,
      document_title: pageData?.title,
      page_icon: faviconBase64,
      visible_links: pageData?.visibleLinks || [],
    });

    const fitted = await fitPngPayload({
      dataUrl,
      buildPayload: payloadTemplate,
    });
    if (!fitted) {
      console.warn('[CarbonPaper] Screenshot is too large to send over Native Messaging');
      return;
    }

    const imageHash = await computeHash(fitted.base64);
    fitted.payload.image_hash = imageHash;
    if (!await captureTargetStillMatches(capture)) return;
    capture.port.postMessage(fitted.payload);
    sentCapture = { id: capture.id, hash };
  } catch (error) {
    if (!error.message?.includes('No active web contents')) {
      console.warn('[CarbonPaper] Capture failed:', error.message);
    }
  } finally {
    if (pendingCapture === capture) pendingCapture = null;
  }
}

async function computeHash(data) {
  const encoder = new TextEncoder();
  const buffer = encoder.encode(data);
  const hashBuffer = await crypto.subtle.digest('SHA-256', buffer);
  const hashArray = Array.from(new Uint8Array(hashBuffer));
  return hashArray.map(b => b.toString(16).padStart(2, '0')).join('');
}

/**
 * Fetch a URL and return its content as a base64 data URI.
 * Used to convert favicon URLs to the same format as local process icons.
 */
async function fetchAsBase64(url) {
  if (typeof url !== 'string' || !url || url.length > MAX_FAVICON_DATA_URL_CHARS) {
    return null;
  }
  if (url.startsWith('data:')) {
    return url;
  }

  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), FAVICON_FETCH_TIMEOUT_MS);
  let reader;
  try {
    const response = await fetch(url, { signal: controller.signal });
    if (!response.ok || !response.body) return null;
    if (Number(response.headers.get('content-length')) > MAX_FAVICON_BYTES) {
      return null;
    }

    // Bound the decoded response body even when Content-Length is missing,
    // incorrect, or describes compressed bytes. Never buffer an unlimited blob.
    const bytes = new Uint8Array(MAX_FAVICON_BYTES);
    reader = response.body.getReader();
    let size = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value.byteLength > MAX_FAVICON_BYTES - size) return null;
      bytes.set(value, size);
      size += value.byteLength;
    }
    if (size === 0) return null;

    let binary = '';
    for (let offset = 0; offset < size; offset += 0x8000) {
      binary += String.fromCharCode(...bytes.subarray(offset, Math.min(offset + 0x8000, size)));
    }
    const base64 = btoa(binary);
    const mimeType = (response.headers.get('content-type') || 'image/x-icon').split(';')[0].trim();
    return `data:${mimeType};base64,${base64}`;
  } catch (e) {
    return null;
  } finally {
    clearTimeout(timeout);
    controller.abort();
    reader?.releaseLock();
  }
}

// State Persistence and Control

// Load saved state
chrome.storage.local.get(['enabled'], (result) => {
  settingsLoaded = true;
  isEnabled = result.enabled !== false; // Default to true
  if (isEnabled) {
    connectNative();
  } else {
    // Defensive cleanup if a stale worker state ever left a connection open.
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    if (nmPort) {
      try { nmPort.disconnect(); } catch (e) { /* ignore */ }
      nmPort = null;
      isConnected = false;
    }
  }
});

chrome.runtime.onStartup.addListener(() => {
  ensureNativeConnection('runtime.onStartup');
});

chrome.runtime.onInstalled.addListener(() => {
  ensureNativeConnection('runtime.onInstalled');
});

chrome.tabs.onActivated.addListener(({ windowId }) => {
  if (!pendingCapture?.target || pendingCapture.target.window_id === windowId) captureRevision += 1;
  ensureNativeConnection('tabs.onActivated');
  reportUsageMetadata();
});

chrome.tabs.onUpdated.addListener((tabId, change, tab) => {
  const relevant = pendingCapture?.target ? pendingCapture.target.tab_id === tabId : tab.active;
  if (relevant && (change.url !== undefined || change.title !== undefined || change.status !== undefined)) {
    captureRevision += 1;
  }
  if (tab.active && (change.url !== undefined || change.title !== undefined || change.status === 'complete')) reportUsageMetadata();
});

chrome.windows.onFocusChanged.addListener((windowId) => {
  captureRevision += 1;
  if (windowId !== chrome.windows.WINDOW_ID_NONE) {
    ensureNativeConnection('windows.onFocusChanged');
  }
  reportUsageMetadata();
});

// Listen for state changes from popup
chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (message.type === 'setEnabled') {
    settingsLoaded = true;
    isEnabled = message.enabled;
    chrome.storage.local.set({ enabled: isEnabled });

    if (isEnabled) {
      connectNative();
    } else {
      clearUsageMetadataTimer();
      if (reconnectTimer !== null) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      if (nmPort) {
        try { nmPort.disconnect(); } catch (e) { /* ignore */ }
        nmPort = null;
        isConnected = false;
        pendingCapture = sentCapture = null;
      }
    }

    sendResponse({ enabled: isEnabled });
  } else if (message.type === 'getStatus') {
    sendResponse({
      enabled: isEnabled,
      connected: isConnected
    });

    if (settingsLoaded && isEnabled && !isConnected) {
      console.warn('[CarbonPaper] Status requested but main process is not connected. Attempting to reconnect...');
      connectNative();
    }

  }
  return true;
});
