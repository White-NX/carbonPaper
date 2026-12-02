import React, { useMemo, useState, useEffect, useRef, useCallback, useId } from 'react';
import { Monitor, Clock, Globe, ExternalLink, Tag, Info, Copy, Check } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { computeLinkScores, updateScreenshotCategory } from '../lib/monitor_api';
import { openUrl } from '@tauri-apps/plugin-opener';
import { CATEGORY_LIST, CATEGORY_COLORS } from '../lib/categories';
import { useCopiedKey } from '../hooks/useCopiedKey';
import OfficeDocumentEntry from './OfficeDocumentEntry';
import SnapshotRecap from './recap/SnapshotRecap';

function getHostname(url) {
  try {
    return new URL(url).hostname;
  } catch {
    return url;
  }
}

function CopyLinkButton({ url, copyKey, copiedKey, onCopy, label, copiedLabel }) {
  const isCopied = copiedKey === copyKey;
  const buttonLabel = isCopied ? copiedLabel : label;
  return (
    <button
      type="button"
      onClick={() => onCopy(url, copyKey)}
      title={buttonLabel}
      aria-label={buttonLabel}
      className={`mr-1 shrink-0 rounded p-1.5 transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60 ${
        isCopied
          ? 'text-ide-success opacity-100'
          : 'text-ide-muted opacity-70 hover:bg-ide-active hover:text-ide-text group-hover:opacity-100 focus-visible:opacity-100'
      }`}
    >
      {isCopied ? <Check size={13} aria-hidden="true" /> : <Copy size={13} aria-hidden="true" />}
    </button>
  );
}

export default function DetailCard({ selectedEvent, selectedDetails, onCategoryChange, active = true, isAuthenticated = false, onOpenRecap }) {
  const { t } = useTranslation();
  const [scoredLinks, setScoredLinks] = useState([]);
  const [editingCategory, setEditingCategory] = useState(false);
  const [localCategory, setLocalCategory] = useState(null);

  // Card visibility state
  const [isVisible, setIsVisible] = useState(false);
  const [isHoveringCard, setIsHoveringCard] = useState(false);
  const [hasCardFocus, setHasCardFocus] = useState(false);
  const [isRecapExpanded, setIsRecapExpanded] = useState(false);
  const timerRef = useRef(null);
  const cardRef = useRef(null);
  const cardId = useId();
  const selectedId = selectedEvent?.id;
  const hasSelection = Boolean(selectedEvent);

  const iconSrc = useMemo(() => {
    const raw = selectedDetails?.record?.process_icon || selectedEvent?.processIcon || selectedDetails?.record?.page_icon;
    if (!raw) return null;
    if (raw.startsWith('data:') || raw.startsWith('http://') || raw.startsWith('https://')) return raw;
    return `data:image/png;base64,${raw}`;
  }, [selectedDetails?.record?.process_icon, selectedEvent?.processIcon, selectedDetails?.record?.page_icon]);

  // Score visible_links
  useEffect(() => {
    const links = selectedDetails?.record?.visible_links;
    if (!links || links.length === 0) {
      setScoredLinks([]);
      return;
    }
    let cancelled = false;
    computeLinkScores(links)
      .then((results) => {
        if (!cancelled) setScoredLinks(results || []);
      })
      .catch((err) => {
        console.error('Failed to compute link scores:', err);
        if (!cancelled) setScoredLinks([]);
      });
    return () => { cancelled = true; };
  }, [selectedDetails?.record?.visible_links]);

  const pageUrl = selectedDetails?.record?.page_url;
  const documentRef = selectedDetails?.document_ref || null;
  const screenshotId = selectedEvent?.id ?? selectedDetails?.record?.id;
  const { copiedKey: copiedLinkKey, copy: copyLink } = useCopiedKey(selectedId);
  // Category state
  const currentCategory = localCategory ?? selectedDetails?.record?.category ?? selectedEvent?.category ?? null;

  useEffect(() => {
    setLocalCategory(null);
    setEditingCategory(false);
  }, [selectedEvent?.id]);

  // --- Auto show/hide logic ---
  const clearTimer = useCallback(() => {
    if (timerRef.current) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  const startHideTimer = useCallback(() => {
    clearTimer();
    timerRef.current = setTimeout(() => {
      setIsVisible(false);
    }, 5000);
  }, [clearTimer]);

  // Show the selected frame, then let the interaction effect own its timer.
  useEffect(() => {
    setIsVisible(active && hasSelection);
    setHasCardFocus(Boolean(cardRef.current?.contains(document.activeElement)));
    return clearTimer;
  }, [selectedId, active, hasSelection, clearTimer]);

  // Reading an expanded recap or using the keyboard must not dismiss the card.
  useEffect(() => {
    if (!active || !isVisible || isHoveringCard || hasCardFocus || isRecapExpanded || editingCategory) {
      clearTimer();
    } else {
      startHideTimer();
    }
    return clearTimer;
  }, [selectedId, active, isVisible, isHoveringCard, hasCardFocus, isRecapExpanded, editingCategory, clearTimer, startHideTimer]);

  const handleMouseEnterCard = () => setIsHoveringCard(true);
  const handleMouseLeaveCard = () => setIsHoveringCard(false);

  // Called from parent when user hovers the edge zone
  const handleEdgeHover = useCallback(() => {
    if (!hasSelection) return;
    setIsVisible(true);
  }, [hasSelection]);

  const handleCategoryChange = async (newCategory) => {
    if (!selectedEvent?.id) return;
    setLocalCategory(newCategory);
    setEditingCategory(false);
    try {
      await updateScreenshotCategory(selectedEvent.id, newCategory);
      if (onCategoryChange) onCategoryChange(selectedEvent.id, newCategory);
    } catch (err) {
      console.error('Failed to update category:', err);
    }
  };

  const handleOpenUrl = (url) => {
    openUrl(url).catch((err) => console.error('Failed to open URL:', err));
  };

  // Dismiss on outside press without intercepting the underlying image drag.
  useEffect(() => {
    if (!isVisible) return undefined;

    const handleOutsidePointerDown = (event) => {
      const cardEl = cardRef.current;
      if (cardEl?.contains(event.target)) return;

      clearTimer();
      setIsHoveringCard(false);
      setHasCardFocus(false);
      setIsVisible(false);
    };

    document.addEventListener('pointerdown', handleOutsidePointerDown, true);
    return () => {
      document.removeEventListener('pointerdown', handleOutsidePointerDown, true);
    };
  }, [isVisible, clearTimer]);

  if (!selectedEvent) return null;

  return (
    <>
      {/* Collapsed indicator pill — hover to re-open */}
      <button
        type="button"
        aria-label={t('sidebar.details.title')}
        aria-controls={cardId}
        aria-expanded={isVisible}
        aria-hidden={isVisible}
        className={`absolute top-4 left-4 z-20 flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg bg-ide-panel shadow cursor-pointer select-none transition-all duration-300 ${
          !isVisible
            ? 'visible opacity-100 translate-x-0 pointer-events-auto'
            : 'invisible opacity-0 -translate-x-2 pointer-events-none'
        }`}
        onMouseEnter={handleEdgeHover}
        onClick={handleEdgeHover}
      >
        <Info size={14} className="text-ide-accent shrink-0" />
        <span className="text-xs text-ide-muted whitespace-nowrap">{selectedDetails?.record?.process_name || selectedEvent.appName}</span>
      </button>

      {/* Invisible left-edge hover zone to re-trigger card */}
      {!isVisible && (
        <div
          className="absolute left-0 top-0 bottom-0 w-8 z-10"
          onMouseEnter={handleEdgeHover}
        />
      )}

      {/* Detail card */}
      <div
        ref={cardRef}
        id={cardId}
        role="region"
        aria-label={t('sidebar.details.title')}
        aria-hidden={!isVisible}
        className={`absolute top-4 left-4 w-80 max-h-[calc(100%-2rem)] overflow-y-auto z-20 rounded-xl border border-ide-border bg-ide-panel shadow-lg transition-all duration-300 ${
          isVisible
            ? 'visible opacity-100 translate-x-0 pointer-events-auto'
            : 'invisible opacity-0 -translate-x-4 pointer-events-none'
        }`}
        onMouseEnter={handleMouseEnterCard}
        onMouseLeave={handleMouseLeaveCard}
        onFocusCapture={() => setHasCardFocus(true)}
        onBlurCapture={(event) => { if (!event.currentTarget.contains(event.relatedTarget)) setHasCardFocus(false); }}
      >
        <div className="p-[18px] text-sm text-ide-muted space-y-4">
          {/* Process info */}
          <div>
            <label className="text-xs font-medium text-ide-muted">{t('sidebar.labels.process')}</label>
            <div className="flex items-center gap-2 mt-1">
              <div className="w-8 h-8 rounded shrink-0 flex items-center justify-center overflow-hidden">
                {iconSrc ? (
                  <img src={iconSrc} alt={selectedDetails?.record?.process_name || selectedEvent.appName || 'app'} className="w-6 h-6 object-cover" />
                ) : (
                  <div className="w-7 h-7 bg-blue-500/20 text-blue-500 flex items-center justify-center rounded">
                    <Monitor size={16} />
                  </div>
                )}
              </div>
              <div className="overflow-hidden">
                <div className="font-medium truncate text-ide-text" title={selectedDetails?.record?.process_name || selectedEvent.appName}>
                  {selectedDetails?.record?.process_name || selectedEvent.appName}
                </div>
              </div>
            </div>
          </div>

          {/* Window title */}
          <div>
            <label className="text-xs font-medium text-ide-muted">{t('sidebar.labels.window')}</label>
            <div className="mt-1 text-sm break-words opacity-80 line-clamp-2 select-text" title={selectedDetails?.record?.window_title || selectedEvent.windowTitle}>
              {selectedDetails?.record?.window_title || selectedEvent.windowTitle}
            </div>
          </div>

          {/* Timestamp */}
          {Number.isFinite(selectedEvent.timestamp) && <div>
            <label className="text-xs font-medium text-ide-muted">{t('sidebar.labels.time')}</label>
            <div className="flex items-center gap-2 mt-1 text-sm opacity-80">
              <Clock size={14} />
              {new Date(selectedEvent.timestamp).toLocaleString()}
            </div>
          </div>}

          {/* Category */}
          <div>
            <label className="text-xs font-medium text-ide-muted">{t('sidebar.labels.category')}</label>
            <div className="mt-1">
              {editingCategory ? (
                <div className="space-y-1 max-h-32 overflow-y-auto">
                  {CATEGORY_LIST.map((cat) => (
                    <button
                      key={cat}
                      className={`w-full text-left px-2 py-1 rounded text-xs hover:bg-ide-hover flex items-center gap-2 ${
                        currentCategory === cat ? 'bg-ide-active' : ''
                      }`}
                      onClick={() => handleCategoryChange(cat)}
                    >
                      <span
                        className="w-2 h-2 rounded-full shrink-0"
                        style={{ backgroundColor: CATEGORY_COLORS[cat] || '#6b7280' }}
                      />
                      {cat}
                    </button>
                  ))}
                </div>
              ) : (
                <button
                  className="flex items-center gap-2 text-sm opacity-80 hover:opacity-100 cursor-pointer"
                  onClick={() => setEditingCategory(true)}
                >
                  <Tag size={14} />
                  {currentCategory && currentCategory !== '未分类' ? (
                    <span className="px-1.5 py-0.5 rounded text-xs text-white" style={{ backgroundColor: CATEGORY_COLORS[currentCategory] || '#6b7280' }}>
                      {currentCategory}
                    </span>
                  ) : (
                    <span className="text-ide-muted">{t('sidebar.labels.uncategorized')}</span>
                  )}
                </button>
              )}
            </div>
          </div>

          <SnapshotRecap screenshotId={screenshotId} active={active} isAuthenticated={isAuthenticated}
            onOpenRecap={onOpenRecap} onExpandedChange={setIsRecapExpanded} />

          {/* Links */}
          {(pageUrl || scoredLinks.length > 0) && (
            <div className="border-t border-ide-border pt-3">
              <label className="text-xs font-medium text-ide-muted">{t('sidebar.links.title')}</label>
              <div className="mt-1 space-y-1">
                {pageUrl && (
                  <div className="hover:bg-ide-hover/60 rounded text-xs flex items-center gap-1 group">
                    <button
                      type="button"
                      className="flex items-start gap-2 flex-1 min-w-0 p-2 text-left cursor-pointer rounded focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60"
                      onClick={() => handleOpenUrl(pageUrl)}
                      title={pageUrl}
                    >
                      <Globe size={14} className="shrink-0 mt-0.5 text-blue-400" aria-hidden="true" />
                      <span className="overflow-hidden flex-1 min-w-0">
                        <span className="block font-medium text-blue-400 truncate">{t('sidebar.links.currentPage')}</span>
                        <span className="block truncate opacity-60">{getHostname(pageUrl)}</span>
                      </span>
                      <ExternalLink size={12} className="shrink-0 mt-0.5 opacity-0 group-hover:opacity-60 group-focus-within:opacity-60 transition-opacity" aria-hidden="true" />
                    </button>
                    <CopyLinkButton
                      url={pageUrl}
                      copyKey="current-page"
                      copiedKey={copiedLinkKey}
                      onCopy={copyLink}
                      label={t('sidebar.links.copyLink')}
                      copiedLabel={t('sidebar.links.copied')}
                    />
                  </div>
                )}
                {scoredLinks.map((link, idx) => (
                  <div
                    key={idx}
                    className="hover:bg-ide-hover/60 rounded text-xs flex items-center gap-1 group"
                  >
                    <button
                      type="button"
                      className="flex items-start gap-2 flex-1 min-w-0 p-2 text-left cursor-pointer rounded focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60"
                      onClick={() => handleOpenUrl(link.url)}
                      title={link.text || link.url}
                    >
                      <ExternalLink size={14} className="shrink-0 mt-0.5 opacity-60" aria-hidden="true" />
                      <span className="overflow-hidden flex-1 min-w-0">
                        <span className="block truncate">{link.text || link.url}</span>
                        <span className="block truncate opacity-60">{getHostname(link.url)}</span>
                      </span>
                    </button>
                    {link.url && (
                      <CopyLinkButton
                        url={link.url}
                        copyKey={`link-${idx}`}
                        copiedKey={copiedLinkKey}
                        onCopy={copyLink}
                        label={t('sidebar.links.copyLink')}
                        copiedLabel={t('sidebar.links.copied')}
                      />
                    )}
                  </div>
                ))}
              </div>
            </div>
          )}

          {documentRef && (
            <div>
              <label className="text-xs font-medium text-ide-muted">
                {t('documentSource.title')}
              </label>
              <div className="mt-1">
                <OfficeDocumentEntry
                  documentRef={documentRef}
                  screenshotId={screenshotId}
                />
              </div>
            </div>
          )}
        </div>
      </div>
    </>
  );
}
