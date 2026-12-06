import React, { useId } from 'react';
import { Loader2, RefreshCw } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { imageSearchFailure } from '../../hooks/useImageSearch';
import { Button } from '../ui/Button';
import { VisualSearchGrid } from './VisualSearchGrid';

/** Inline image-to-image results section rendered inside the unified search results view. */
export function ImageSearchResults({ current, retry, onSelectResult, onOpenSnapshotPreview }) {
  const { t } = useTranslation();
  const headingId = useId();
  const failure = current?.error ? imageSearchFailure(current.error, t) : null;

  const openResult = onOpenSnapshotPreview
    ? (item) => onOpenSnapshotPreview(item, {
      thumbnailSrc: current?.thumbnails?.[item.screenshot_id] || null,
      sourceLabel: t('advancedSearch.title'),
      sourceDetail: t('advancedSearch.modes.image'),
      sourceType: 'advanced-search',
    })
    : undefined;

  return (
    <section aria-labelledby={headingId} aria-busy={!current} className="mx-6 mt-4 mb-5">
      <div className="mb-3 flex items-baseline justify-between gap-3">
        <h2 id={headingId} className="text-[13px] font-medium text-ide-text">
          {t('advancedSearch.image.results')}
        </h2>
        {current && !failure && current.results.length > 0 && (
          <span className="text-xs tabular-nums text-ide-muted">
            {t('advancedSearch.visual.count', { count: current.results.length })}
          </span>
        )}
      </div>

      {!current ? (
        <p role="status" className="flex items-center gap-2 border-t border-ide-border py-4 text-xs text-ide-muted">
          <Loader2 aria-hidden="true" className="h-4 w-4 animate-spin text-ide-accent motion-reduce:animate-none" />
          {t('advancedSearch.image.searching')}
        </p>
      ) : failure ? (
        <div className="flex flex-wrap items-center gap-3 border-t border-ide-border py-4">
          <p role="alert" className="text-xs leading-relaxed text-ide-muted">{failure.message}</p>
          {failure.retry && (
            <Button size="xs" icon={RefreshCw} onClick={retry}>
              {t('advancedSearch.visual.retry')}
            </Button>
          )}
        </div>
      ) : current.results.length > 0 ? (
        <VisualSearchGrid
          className="image-search-grid grid gap-x-3 gap-y-4"
          items={current.results}
          thumbnails={current.thumbnails}
          showRelevance={false}
          onSelectResult={onSelectResult}
          onOpenFloatingPreview={openResult}
        />
      ) : (
        <p role="status" className="border-t border-ide-border py-4 text-xs leading-relaxed text-ide-muted">
          {t('advancedSearch.image.noMatches')}
        </p>
      )}
    </section>
  );
}
