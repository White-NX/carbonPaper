const ACCEPTED_MIME_TYPES = new Set([
  'image/png',
  'image/jpeg',
  'image/jpg',
  'image/webp',
  'image/bmp',
  'image/x-ms-bmp',
  'image/x-windows-bmp',
]);

export const ACCEPTED_IMAGE_ACCEPT = '.png,.jpg,.jpeg,.webp,.bmp,image/png,image/jpeg,image/webp,image/bmp';
export const FULL_CROP_RECT = Object.freeze({ x: 0, y: 0, width: 1, height: 1 });
export const MIN_CROP_SPAN = 0.06;

/** Check whether a File is a supported raster image by MIME type or extension. */
export function isSupportedImageFile(file) {
  if (!file || typeof file !== 'object') return false;
  const mime = String(file.type || '').toLowerCase();
  if (mime) return ACCEPTED_MIME_TYPES.has(mime);
  return /\.(png|jpe?g|webp|bmp)$/i.test(String(file.name || ''));
}

/** Detect whether an in-flight drag operation carries a potential image payload. */
export function hasImageDragPayload(dataTransfer) {
  if (!dataTransfer) return false;
  const items = Array.from(dataTransfer.items || []);
  if (items.some((item) => item.kind === 'file' && (!item.type || item.type.startsWith('image/')))) {
    return true;
  }
  const files = Array.from(dataTransfer.files || []);
  if (files.some((file) => isSupportedImageFile(file) || String(file.type || '').startsWith('image/'))) {
    return true;
  }
  const types = Array.from(dataTransfer.types || []);
  return types.includes('Files') || types.includes('text/uri-list');
}

function extractUrlFromHtml(html) {
  if (!html) return null;
  const match = /<img[^>]+src=["']([^"']+)["']/i.exec(html);
  return match?.[1]?.trim() || null;
}

function isSupportedImageUrl(value) {
  if (!value) return false;
  const lower = value.toLowerCase();
  return lower.startsWith('http://') || lower.startsWith('https://') || lower.startsWith('data:image/');
}

/** Extract a dropped File or image URL from a DataTransfer payload. */
export function extractImageFromDataTransfer(dataTransfer) {
  if (!dataTransfer) return null;
  const files = Array.from(dataTransfer.files || []);
  if (files.length > 0) {
    const preferred = files.find(isSupportedImageFile) || files[0];
    return { kind: 'file', file: preferred };
  }
  for (const item of dataTransfer.items || []) {
    if (item.kind === 'file') {
      const file = item.getAsFile?.();
      if (file) return { kind: 'file', file };
    }
  }
  const uriList = dataTransfer.getData?.('text/uri-list') || '';
  const firstUri = uriList
    .split(/\r?\n/)
    .map((line) => line.trim())
    .find((line) => line && !line.startsWith('#'));
  if (isSupportedImageUrl(firstUri)) {
    return { kind: 'url', url: firstUri };
  }
  const htmlUrl = extractUrlFromHtml(dataTransfer.getData?.('text/html') || '');
  if (isSupportedImageUrl(htmlUrl)) {
    return { kind: 'url', url: htmlUrl };
  }
  return null;
}

/** Return true when a normalized crop rectangle covers essentially the full image. */
export function isFullCropRect(rect) {
  if (!rect) return true;
  return rect.x <= 0.002 && rect.y <= 0.002 && rect.width >= 0.996 && rect.height >= 0.996;
}

/** Clamp a normalized [0..1] crop rectangle and enforce a minimum span. */
export function clampCropRect(rect, minSpan = MIN_CROP_SPAN) {
  const safeMin = Math.min(Math.max(minSpan, 0.01), 0.5);
  const rawX = Number.isFinite(rect?.x) ? rect.x : 0;
  const rawY = Number.isFinite(rect?.y) ? rect.y : 0;
  const rawW = Number.isFinite(rect?.width) ? rect.width : 1;
  const rawH = Number.isFinite(rect?.height) ? rect.height : 1;

  const x = Math.min(Math.max(rawX, 0), 1 - safeMin);
  const y = Math.min(Math.max(rawY, 0), 1 - safeMin);
  const width = Math.min(Math.max(rawW, safeMin), 1 - x);
  const height = Math.min(Math.max(rawH, safeMin), 1 - y);
  return { x, y, width, height };
}

function loadImageElement(src, signal) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(new DOMException('Crop aborted', 'AbortError'));
      return;
    }
    const image = new Image();
    const cleanup = () => {
      image.onload = null;
      image.onerror = null;
      signal?.removeEventListener('abort', onAbort);
    };
    const onAbort = () => {
      cleanup();
      reject(new DOMException('Crop aborted', 'AbortError'));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
    image.onload = () => {
      cleanup();
      resolve(image);
    };
    image.onerror = () => {
      cleanup();
      reject(new Error('image_query_invalid'));
    };
    image.src = src;
  });
}

/** Crop a loaded image URL to a PNG File covering the normalized rectangle. */
export async function cropImageToFile(imageSrc, cropRect, filename = 'cropped-query.png', { signal } = {}) {
  const image = await loadImageElement(imageSrc, signal);
  const naturalWidth = image.naturalWidth || image.width;
  const naturalHeight = image.naturalHeight || image.height;
  if (!naturalWidth || !naturalHeight) throw new Error('image_query_invalid');

  const clamped = clampCropRect(cropRect);
  const sx = Math.max(0, Math.min(naturalWidth - 1, Math.round(clamped.x * naturalWidth)));
  const sy = Math.max(0, Math.min(naturalHeight - 1, Math.round(clamped.y * naturalHeight)));
  const sw = Math.max(1, Math.min(naturalWidth - sx, Math.round(clamped.width * naturalWidth)));
  const sh = Math.max(1, Math.min(naturalHeight - sy, Math.round(clamped.height * naturalHeight)));

  const canvas = document.createElement('canvas');
  canvas.width = sw;
  canvas.height = sh;
  const context = canvas.getContext('2d');
  if (!context) throw new Error('image_query_invalid');
  context.drawImage(image, sx, sy, sw, sh, 0, 0, sw, sh);

  const blob = await new Promise((resolve, reject) => {
    canvas.toBlob((result) => {
      if (result) resolve(result);
      else reject(new Error('image_query_invalid'));
    }, 'image/png');
  });
  if (signal?.aborted) throw new DOMException('Crop aborted', 'AbortError');
  return new File([blob], filename, { type: blob.type || 'image/png' });
}
