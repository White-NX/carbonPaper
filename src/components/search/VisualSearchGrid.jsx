import React, { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { captureDateOf } from '../../lib/search_grouping';
import { ThumbnailCard } from '../ThumbnailCard';

export function VisualSearchGrid({ items, className, onSelectResult, onOpenFloatingPreview, thumbnails, showRelevance = true }) {
  const { t, i18n } = useTranslation();
  const language = i18n?.language;
  const dateFormatter = useMemo(() => new Intl.DateTimeFormat(language, {
    month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
  }), [language]);
  const timeFormatter = useMemo(() => new Intl.DateTimeFormat(language, {
    hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
  }), [language]);
  const today = new Date();
  const resultTime = (item) => {
    const date = captureDateOf(item);
    if (!date || !Number.isFinite(date.getTime())) return null;
    const short = date.toDateString() === today.toDateString() ? timeFormatter.format(date)
      : date.getFullYear() === today.getFullYear() ? dateFormatter.format(date)
        : date.toLocaleString(language, { year: 'numeric', month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
    return { short, full: date.toLocaleString(language), iso: date.toISOString() };
  };

  return (
    <div className={className}>
      {items.map((item) => {
        const time = resultTime(item);
        const name = item.process_name || t('advancedSearch.unknown');
        const title = item.window_title || name;
        const relevance = showRelevance && Number.isFinite(item.similarity)
          ? t('advancedSearch.visual.relevance', { score: item.similarity.toFixed(2) }) : null;
        return <div key={item.screenshot_id} className="min-w-0">
          <ThumbnailCard item={item} sourceType="search" imageKind={thumbnails === undefined ? 'original' : 'preloaded'} showFooter={false}
            preloadedSrc={thumbnails ? thumbnails[item.screenshot_id] ?? null : undefined}
            ariaLabel={[title, time?.full, relevance].filter(Boolean).join(', ')}
            onSelect={onSelectResult} onOpenFloatingPreview={onOpenFloatingPreview} />
          <div className="mt-1.5 flex items-baseline gap-2 text-xs">
            <p className="min-w-0 flex-1 truncate text-ide-text" title={title}>{title}</p>
            {relevance && <span className="shrink-0 text-[11px] tabular-nums text-ide-accent" title={t('advancedSearch.visual.relevanceHint')}>
              {relevance}
            </span>}
          </div>
          <div className="flex items-baseline justify-between gap-2 pt-1 text-[11px] text-ide-muted">
            <span className="min-w-0 truncate" title={name}>{name}</span>
            {time && <time dateTime={time.iso} title={time.full} className="shrink-0 tabular-nums">{time.short}</time>}
          </div>
        </div>;
      })}
    </div>
  );
}
