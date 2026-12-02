import { useCallback, useEffect, useRef, useState } from 'react';

/**
 * Write text to the system clipboard and keep a temporary copied key for UI feedback.
 */
export function useCopiedKey(resetKey, durationMs = 1500) {
  const [copiedKey, setCopiedKey] = useState(null);
  const timerRef = useRef(null);
  const versionRef = useRef(0);

  const clearFeedback = useCallback(() => {
    if (timerRef.current) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  useEffect(() => {
    versionRef.current += 1;
    clearFeedback();
    setCopiedKey(null);
    return () => {
      versionRef.current += 1;
      clearFeedback();
    };
  }, [resetKey, clearFeedback]);

  const copy = useCallback(async (text, key = text) => {
    if (!text) return false;
    const version = versionRef.current;
    try {
      if (!navigator?.clipboard?.writeText) {
        throw new Error('Clipboard API is unavailable');
      }
      await navigator.clipboard.writeText(text);
      if (versionRef.current !== version) return false;
      setCopiedKey(key);
      clearFeedback();
      timerRef.current = setTimeout(() => {
        if (versionRef.current === version) {
          setCopiedKey(null);
        }
      }, durationMs);
      return true;
    } catch (err) {
      console.error('Failed to copy text:', err);
      return false;
    }
  }, [clearFeedback, durationMs]);

  return { copiedKey, copy };
}
