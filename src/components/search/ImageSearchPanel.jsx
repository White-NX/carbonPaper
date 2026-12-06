import React, { useEffect, useId, useRef, useState } from 'react';
import { ImageIcon, ImagePlus, Loader2, RefreshCw, ScanSearch, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { fetchThumbnail, MAX_IMAGE_SEARCH_BYTES } from '../../lib/monitor_api';
import { imageFromClipboard, useImageSearch } from '../../hooks/useImageSearch';
import { Banner } from '../ui/Banner';
import { Button } from '../ui/Button';
import { VisualSearchGrid } from './VisualSearchGrid';
import './image-search.css';

const ACCEPTED_IMAGES = '.png,.jpg,.jpeg,.webp,.bmp,image/png,image/jpeg,image/webp,image/bmp';

function useReferencePreview(source, revision) {
  const [preview, setPreview] = useState(null);
  useEffect(() => {
    setPreview(null);
    if (!source) return undefined;
    if (source.kind === 'file') {
      if (!source.file.size || source.file.size > MAX_IMAGE_SEARCH_BYTES) return undefined;
      const url = URL.createObjectURL(source.file);
      setPreview({ source, url });
      return () => URL.revokeObjectURL(url);
    }
    let disposed = false;
    fetchThumbnail(source.screenshotId).then((url) => {
      if (!disposed && url) setPreview({ source, url });
    }).catch(() => {});
    return () => { disposed = true; };
  }, [source, revision]);
  return preview?.source === source ? preview?.url : null;
}

function searchFailure(error, t) {
  if (error.includes('image_query_size')) return { message: t('advancedSearch.image.tooLarge') };
  if (error.includes('image_query_format')) return { message: t('advancedSearch.image.formats') };
  if (error.includes('image_query_invalid')) return { message: t('advancedSearch.image.unreadable') };
  if (error.includes('image_query_source_missing')) return { message: t('advancedSearch.image.captureMissing') };
  if (error.includes('rust_index_empty')) return { message: t('advancedSearch.image.indexEmpty'), retry: true };
  if (error.includes('model_missing') || error.includes('model_mismatch')) {
    return { message: t('advancedSearch.image.modelMissing'), retry: true };
  }
  return { message: t(error.includes('query_deadline_exceeded')
    ? 'advancedSearch.visual.timeout_hint' : 'advancedSearch.visual.retry_hint'), retry: true };
}

export function ImageSearchPanel({ active, blocked, source, historyRevision, onChangeSource, onSelectResult, onOpenSnapshotPreview }) {
  const { t } = useTranslation();
  const inputRef = useRef(null);
  const resultsHeading = useId();
  const canSearch = active && !blocked;
  const { current, retry } = useImageSearch(source, canSearch, historyRevision);
  const referenceUrl = useReferencePreview(blocked ? null : source, source?.kind === 'screenshot' ? historyRevision : null);
  const [brokenPreview, setBrokenPreview] = useState(null);
  const failure = current?.error ? searchFailure(current.error, t) : null;
  const referenceName = source?.kind === 'file'
    ? source.file.name || t('advancedSearch.image.pastedImage')
    : t('advancedSearch.image.historyImage');

  useEffect(() => {
    if (!canSearch) return undefined;
    const paste = (event) => {
      if (event.defaultPrevented || event.target?.closest?.('input,textarea,[contenteditable="true"]')) return;
      const file = imageFromClipboard(event.clipboardData);
      if (!file) return;
      event.preventDefault();
      onChangeSource({ kind: 'file', file });
    };
    document.addEventListener('paste', paste);
    return () => document.removeEventListener('paste', paste);
  }, [canSearch, onChangeSource]);

  const openResult = onOpenSnapshotPreview ? (item) => onOpenSnapshotPreview(item, {
    thumbnailSrc: current.thumbnails?.[item.screenshot_id] || null,
    sourceLabel: t('advancedSearch.title'),
    sourceDetail: t('advancedSearch.modes.image'),
    sourceType: 'advanced-search',
  }) : undefined;
  const choose = () => inputRef.current?.click();

  if (blocked) return (
    <div className="p-6">
      <Banner><p role="status">{t('settings.storageManagement.migration.search_unavailable_desc')}</p></Banner>
    </div>
  );

  return (
    <div className="image-search-pane custom-scrollbar min-h-0 flex-1 overflow-y-auto">
      <input type="file" ref={inputRef} accept={ACCEPTED_IMAGES} className="hidden" tabIndex={-1}
        aria-label={t('advancedSearch.image.choose')}
        onChange={(event) => {
          const file = event.target.files?.[0];
          event.target.value = '';
          if (file && canSearch) onChangeSource({ kind: 'file', file });
        }} />
      {!source ? (
        <div className="image-search-start mx-auto my-[clamp(1.5rem,6vh,4.5rem)] grid w-[calc(100%-2rem)] max-w-[36rem] items-center gap-5 rounded-xl border border-ide-border bg-ide-panel p-4">
          <div className="image-search-frame flex aspect-[4/3] items-center justify-center rounded-md" aria-hidden="true">
            <ScanSearch className="h-10 w-10 stroke-[1.25] text-ide-accent" />
          </div>
          <div className="px-1 pb-1 text-ide-text">
            <h2 className="text-xl font-semibold">{t('advancedSearch.image.addReference')}</h2>
            <p className="mb-4 mt-1.5 flex flex-wrap items-center gap-2 text-xs text-ide-muted">
              {t('advancedSearch.image.paste')}
              <kbd className="rounded border border-ide-border bg-ide-bg px-1.5 py-0.5 font-mono text-[11px] text-ide-text">Ctrl + V</kbd>
            </p>
            <Button icon={ImagePlus} variant="primary" size="sm" onClick={choose} disabled={!canSearch} autoFocus={canSearch}>
              {t('advancedSearch.image.choose')}
            </Button>
          </div>
        </div>
      ) : (
        <div className="image-search-layout mx-auto grid max-w-[90rem] items-start gap-5 p-4 sm:p-6">
          <aside className="image-search-reference rounded-lg border border-ide-border bg-ide-panel p-3"
            aria-label={t('advancedSearch.image.reference')}>
            <p className="image-search-reference-label text-xs font-semibold text-ide-text">{t('advancedSearch.image.reference')}</p>
            <div className="image-search-reference-art image-search-frame flex aspect-[4/3] min-w-0 items-center justify-center overflow-hidden rounded-md p-2">
              {referenceUrl && brokenPreview !== referenceUrl
                ? <img src={referenceUrl} alt="" draggable={false} className="h-full w-full object-contain"
                    onError={() => setBrokenPreview(referenceUrl)} />
                : <ImageIcon className="h-6 w-6 text-ide-muted" aria-hidden="true" />}
            </div>
            <div className="image-search-reference-actions min-w-0">
              <p className="mb-2 truncate text-xs text-ide-muted" title={referenceName}>{referenceName}</p>
              <div className="flex flex-wrap gap-1.5">
                <Button size="xs" icon={ImagePlus} onClick={choose} disabled={!canSearch}>{t('advancedSearch.image.replace')}</Button>
                <Button size="xs" icon={X} variant="ghost" onClick={() => onChangeSource(null)} disabled={!canSearch}
                  aria-label={t('advancedSearch.image.clear')} title={t('advancedSearch.image.clear')} />
              </div>
            </div>
          </aside>
          <section aria-labelledby={resultsHeading} aria-busy={!current} className="min-w-0">
            <h2 id={resultsHeading} className="mb-3 text-sm font-semibold text-ide-text">{t('advancedSearch.image.results')}</h2>
            {!current ? (
              <p role="status" className="flex items-center gap-2 border-t border-ide-border py-4 text-xs text-ide-muted">
                <Loader2 aria-hidden="true" className="h-4 w-4 animate-spin text-ide-accent motion-reduce:animate-none" />
                {t('advancedSearch.image.searching')}
              </p>
            ) : failure ? (
              <div className="flex flex-wrap items-center gap-3 border-t border-ide-border py-4">
                <p role="alert" className="text-xs leading-relaxed text-ide-muted">{failure.message}</p>
                {failure.retry && <Button size="xs" icon={RefreshCw} onClick={retry}>{t('advancedSearch.visual.retry')}</Button>}
              </div>
            ) : current.results.length ? (
              <VisualSearchGrid className="image-search-grid grid gap-x-3 gap-y-4" items={current.results}
                thumbnails={current.thumbnails} showRelevance={false}
                onSelectResult={onSelectResult} onOpenFloatingPreview={openResult} />
            ) : (
              <p role="status" className="border-t border-ide-border py-4 text-xs leading-relaxed text-ide-muted">
                {t('advancedSearch.image.noMatches')}
              </p>
            )}
          </section>
        </div>
      )}
    </div>
  );
}
