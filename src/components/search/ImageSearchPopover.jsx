import React, { useEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { ACCEPTED_IMAGE_ACCEPT } from '../../lib/image_crop';
import { imageFromClipboard } from '../../hooks/useImageSearch';
import { Button } from '../ui/Button';

/** Inline Google-Lens-style image drop, upload, and URL popover anchored over the search box. */
export function ImageSearchPopover({
  open,
  autoFocusInput = false,
  dragOverBox = false,
  disabled = false,
  fetchingUrl = false,
  error = null,
  onClearError,
  onClose,
  onSelectFile,
  onSubmitUrl,
  onDragEnterBox,
  onDragOverBox,
  onDragLeaveBox,
  onDropBox,
}) {
  const { t } = useTranslation();
  const fileInputRef = useRef(null);
  const linkInputRef = useRef(null);
  const [urlInput, setUrlInput] = useState('');

  useEffect(() => {
    if (!open) {
      setUrlInput('');
      return;
    }
    if (autoFocusInput) {
      linkInputRef.current?.focus({ preventScroll: true });
    }
  }, [open, autoFocusInput]);

  if (!open) return null;

  const busy = disabled || fetchingUrl;

  const submitLink = () => {
    if (busy || !urlInput.trim()) return;
    onSubmitUrl?.(urlInput.trim());
  };

  return (
    <div
      role="dialog"
      aria-label={t('advancedSearch.modes.image')}
      data-testid="image-search-popover"
      onDragEnter={onDragEnterBox}
      onDragOver={onDragOverBox}
      onDragLeave={onDragLeaveBox}
      onDrop={onDropBox}
      className={`image-search-popover absolute left-0 right-0 top-0 z-40 rounded-xl border border-dashed p-5 shadow-2xl transition-colors ${
        dragOverBox
          ? 'border-ide-accent bg-ide-panel ring-2 ring-ide-accent/25'
          : 'border-ide-border bg-ide-panel'
      }`}
    >
      <input
        ref={fileInputRef}
        type="file"
        accept={ACCEPTED_IMAGE_ACCEPT}
        className="hidden"
        tabIndex={-1}
        aria-label={t('advancedSearch.image.uploadFile')}
        onChange={(event) => {
          const file = event.target.files?.[0];
          event.target.value = '';
          if (file && !busy) {
            onSelectFile?.(file);
          }
        }}
      />

      <button
        type="button"
        onClick={onClose}
        aria-label={t('common.close')}
        title={t('common.close')}
        className="absolute right-3 top-3 rounded-md p-1 text-ide-muted transition-colors hover:bg-ide-hover hover:text-ide-text focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60"
      >
        <X className="h-4 w-4" aria-hidden="true" />
      </button>

      <div className="flex flex-col items-center justify-center gap-3 py-7 text-center">
        <div className="flex flex-wrap items-center justify-center gap-3 text-sm text-ide-text">
          <svg
            viewBox="0 0 44 36"
            className="h-9 w-11 shrink-0"
            aria-hidden="true"
          >
            <path
              d="M2 10V4a2 2 0 0 1 2-2h6M34 2h6a2 2 0 0 1 2 2v6M2 26v6a2 2 0 0 0 2 2h6M34 34h6a2 2 0 0 0 2-2v-6"
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              className="text-ide-muted"
            />
            <rect
              x="9"
              y="7"
              width="26"
              height="22"
              rx="3"
              className="fill-ide-accent/20 stroke-ide-accent"
              strokeWidth="1.5"
            />
            <circle cx="17" cy="14" r="2.2" className="fill-ide-accent" />
            <path
              d="M12 25l6.5-6.5a1.5 1.5 0 0 1 2.1 0l3.4 3.4 2.5-2.5a1.5 1.5 0 0 1 2.1 0L32 23v3H12z"
              className="fill-ide-accent"
            />
          </svg>
          <span className="text-sm text-ide-text">
            {t('advancedSearch.image.dropHerePrefix')}
            <button
              type="button"
              disabled={busy}
              onClick={() => fileInputRef.current?.click()}
              className="ml-0.5 font-medium text-ide-accent underline underline-offset-2 transition-opacity hover:opacity-80 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60 disabled:cursor-not-allowed disabled:opacity-50"
            >
              {t('advancedSearch.image.uploadFile')}
            </button>
          </span>
        </div>
      </div>

      <div className="flex items-center gap-3 py-1 text-xs text-ide-muted">
        <span className="h-px flex-1 bg-ide-border" aria-hidden="true" />
        <span>{t('advancedSearch.image.or')}</span>
        <span className="h-px flex-1 bg-ide-border" aria-hidden="true" />
      </div>

      <div className="mt-4 flex items-center gap-2">
        <input
          ref={linkInputRef}
          type="text"
          value={urlInput}
          disabled={busy}
          aria-label={t('advancedSearch.image.pasteLinkPlaceholder')}
          placeholder={t('advancedSearch.image.pasteLinkPlaceholder')}
          onChange={(event) => {
            setUrlInput(event.target.value);
            if (error) onClearError?.();
          }}
          onPaste={(event) => {
            const file = imageFromClipboard(event.clipboardData);
            if (!file) return;
            event.preventDefault();
            event.stopPropagation();
            if (!busy) onSelectFile?.(file);
          }}
          onKeyDown={(event) => {
            if (event.key === 'Enter' && !event.nativeEvent?.isComposing && event.keyCode !== 229) {
              event.preventDefault();
              event.stopPropagation();
              submitLink();
            } else if (event.key === 'Escape') {
              event.preventDefault();
              event.stopPropagation();
              onClose?.();
            }
          }}
          className="h-9 min-w-0 flex-1 rounded-full border border-ide-border bg-ide-bg px-4 text-sm text-ide-text outline-none transition-colors placeholder:text-ide-muted focus:border-ide-accent focus:ring-2 focus:ring-ide-accent/20 disabled:opacity-50"
        />
        <Button
          type="button"
          size="sm"
          variant="secondary"
          loading={fetchingUrl}
          disabled={disabled || !urlInput.trim()}
          onClick={submitLink}
          className="h-9 rounded-full px-5 text-sm font-medium text-ide-accent"
        >
          {t('advancedSearch.search.go')}
        </Button>
      </div>

      {error && (
        <p role="alert" className="mt-2.5 text-center text-xs text-ide-error">
          {error}
        </p>
      )}
    </div>
  );
}
