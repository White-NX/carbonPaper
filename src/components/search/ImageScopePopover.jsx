import React, { useEffect, useRef, useState } from 'react';
import { Crop, ImageIcon, ImagePlus, RotateCcw, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { clampCropRect, FULL_CROP_RECT, isFullCropRect, MIN_CROP_SPAN } from '../../lib/image_crop';
import { Button } from '../ui/Button';

const HANDLES = [
  { id: 'nw', cursor: 'nwse-resize', pos: '-left-1.5 -top-1.5' },
  { id: 'ne', cursor: 'nesw-resize', pos: '-right-1.5 -top-1.5' },
  { id: 'sw', cursor: 'nesw-resize', pos: '-bottom-1.5 -left-1.5' },
  { id: 'se', cursor: 'nwse-resize', pos: '-bottom-1.5 -right-1.5' },
];

function computeNextRect(drag, pointerX, pointerY) {
  const { mode, originRect, startX, startY } = drag;
  const dx = pointerX - startX;
  const dy = pointerY - startY;

  if (mode === 'move') {
    const x = Math.min(Math.max(originRect.x + dx, 0), 1 - originRect.width);
    const y = Math.min(Math.max(originRect.y + dy, 0), 1 - originRect.height);
    return { ...originRect, x, y };
  }

  if (mode === 'draw') {
    const left = Math.max(0, Math.min(startX, pointerX));
    const top = Math.max(0, Math.min(startY, pointerY));
    const right = Math.min(1, Math.max(startX, pointerX));
    const bottom = Math.min(1, Math.max(startY, pointerY));
    return clampCropRect({
      x: left,
      y: top,
      width: Math.max(right - left, MIN_CROP_SPAN),
      height: Math.max(bottom - top, MIN_CROP_SPAN),
    });
  }

  let left = originRect.x;
  let top = originRect.y;
  let right = originRect.x + originRect.width;
  let bottom = originRect.y + originRect.height;

  if (mode.includes('w')) left = Math.min(Math.max(0, pointerX), right - MIN_CROP_SPAN);
  if (mode.includes('e')) right = Math.max(Math.min(1, pointerX), left + MIN_CROP_SPAN);
  if (mode.includes('n')) top = Math.min(Math.max(0, pointerY), bottom - MIN_CROP_SPAN);
  if (mode.includes('s')) bottom = Math.max(Math.min(1, pointerY), top + MIN_CROP_SPAN);

  return clampCropRect({ x: left, y: top, width: right - left, height: bottom - top });
}

/** Expanded search-box dropdown for adjusting the image crop region or cancelling image search. */
export function ImageScopePopover({
  open,
  imageUrl,
  cropRect = FULL_CROP_RECT,
  disabled = false,
  applying = false,
  error = null,
  onApplyCrop,
  onResetCrop,
  onReplaceImage,
  onCancelSearch,
  onClose,
}) {
  const { t } = useTranslation();
  const stageRef = useRef(null);
  const dragRef = useRef(null);
  const [draftRect, setDraftRect] = useState(cropRect);

  useEffect(() => {
    if (!dragRef.current) setDraftRect(cropRect);
  }, [cropRect]);

  useEffect(() => {
    if (!open) {
      dragRef.current = null;
      return undefined;
    }
    const pointFromEvent = (event) => {
      const box = stageRef.current?.getBoundingClientRect();
      if (!box || box.width <= 0 || box.height <= 0) return null;
      return {
        x: Math.min(1, Math.max(0, (event.clientX - box.left) / box.width)),
        y: Math.min(1, Math.max(0, (event.clientY - box.top) / box.height)),
      };
    };
    const handlePointerMove = (event) => {
      const drag = dragRef.current;
      if (!drag) return;
      const point = pointFromEvent(event);
      if (!point) return;
      const next = computeNextRect(drag, point.x, point.y);
      drag.moved = drag.moved
        || Math.abs(point.x - drag.startX) >= 0.015
        || Math.abs(point.y - drag.startY) >= 0.015;
      drag.latestRect = next;
      setDraftRect(next);
    };
    const handlePointerUp = () => {
      const drag = dragRef.current;
      if (!drag) return;
      dragRef.current = null;
      if (drag.mode === 'draw' && !drag.moved) {
        setDraftRect(drag.originRect);
        return;
      }
      if (drag.latestRect) {
        onApplyCrop?.(drag.latestRect);
      }
    };
    window.addEventListener('pointermove', handlePointerMove);
    window.addEventListener('pointerup', handlePointerUp);
    window.addEventListener('pointercancel', handlePointerUp);
    return () => {
      window.removeEventListener('pointermove', handlePointerMove);
      window.removeEventListener('pointerup', handlePointerUp);
      window.removeEventListener('pointercancel', handlePointerUp);
    };
  }, [open, onApplyCrop]);

  if (!open) return null;

  const activeRect = draftRect || FULL_CROP_RECT;
  const startInteraction = (event, mode) => {
    if (disabled || !imageUrl || event.button !== 0) return;
    const box = stageRef.current?.getBoundingClientRect();
    if (!box || box.width <= 0 || box.height <= 0) return;
    event.preventDefault();
    event.stopPropagation();
    const startX = Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
    const startY = Math.min(1, Math.max(0, (event.clientY - box.top) / box.height));
    dragRef.current = {
      mode,
      originRect: activeRect,
      startX,
      startY,
      moved: false,
      latestRect: null,
    };
  };

  return (
    <div
      role="region"
      aria-label={t('advancedSearch.image.adjustScope')}
      data-testid="image-scope-popover"
      className="image-scope-popover absolute left-0 right-0 top-full -mt-px z-40 rounded-b-xl border border-ide-accent bg-ide-panel p-4 shadow-2xl"
    >
      <div className="mb-2.5 flex items-center justify-between gap-2 text-xs text-ide-muted">
        <span className="flex items-center gap-1.5">
          <Crop className="h-3.5 w-3.5 text-ide-accent" aria-hidden="true" />
          <span>{t('advancedSearch.image.cropHint')}</span>
        </span>
        <button
          type="button"
          onClick={onClose}
          aria-label={t('common.close')}
          className="rounded p-0.5 text-ide-muted transition-colors hover:bg-ide-hover hover:text-ide-text focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60"
        >
          <X className="h-3.5 w-3.5" aria-hidden="true" />
        </button>
      </div>

      <div className="flex min-h-[160px] items-center justify-center rounded-lg border border-ide-border bg-ide-bg/80 p-3">
        {imageUrl ? (
          <div
            ref={stageRef}
            data-testid="image-crop-stage"
            onPointerDown={(event) => startInteraction(event, 'draw')}
            className="relative inline-block max-w-full cursor-crosshair select-none overflow-hidden rounded touch-none"
          >
            <img
              src={imageUrl}
              alt=""
              draggable={false}
              className="block max-h-[260px] max-w-full w-auto h-auto"
            />
            <div
              data-testid="image-crop-selection"
              onPointerDown={(event) => startInteraction(event, 'move')}
              style={{
                left: `${activeRect.x * 100}%`,
                top: `${activeRect.y * 100}%`,
                width: `${activeRect.width * 100}%`,
                height: `${activeRect.height * 100}%`,
                boxShadow: '0 0 0 9999px rgba(0, 0, 0, 0.48)',
              }}
              className="absolute cursor-move border-2 border-white shadow-[inset_0_0_0_1px_rgba(0,0,0,0.25)]"
            >
              {HANDLES.map(({ id, cursor, pos }) => (
                <button
                  key={id}
                  type="button"
                  data-crop-handle={id}
                  aria-label={t('advancedSearch.image.adjustHandle', { corner: id })}
                  onPointerDown={(event) => startInteraction(event, id)}
                  style={{ cursor }}
                  className={`absolute ${pos} h-3.5 w-3.5 rounded-sm border border-ide-accent bg-white shadow`}
                />
              ))}
            </div>
          </div>
        ) : (
          <div className="flex flex-col items-center gap-2 py-6 text-xs text-ide-muted">
            <ImageIcon className="h-6 w-6 opacity-60" aria-hidden="true" />
            <span>{t('advancedSearch.image.loadingPreview')}</span>
          </div>
        )}
      </div>

      {error && (
        <p role="alert" className="mt-2 text-xs text-ide-error">
          {error}
        </p>
      )}

      <div className="mt-3 flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <Button
            size="xs"
            icon={RotateCcw}
            disabled={disabled || applying || isFullCropRect(activeRect)}
            onClick={onResetCrop}
          >
            {t('advancedSearch.image.resetCrop')}
          </Button>
          <Button
            size="xs"
            icon={ImagePlus}
            disabled={disabled || applying}
            onClick={onReplaceImage}
          >
            {t('advancedSearch.image.replace')}
          </Button>
        </div>

        <div className="flex items-center gap-1.5">
          <Button
            size="xs"
            variant="danger"
            icon={X}
            disabled={disabled}
            onClick={onCancelSearch}
          >
            {t('advancedSearch.image.cancelSearch')}
          </Button>
          <Button
            size="xs"
            variant="primary"
            loading={applying}
            onClick={onClose}
          >
            {t('advancedSearch.image.done')}
          </Button>
        </div>
      </div>
    </div>
  );
}
