import React from 'react';
import { Search, X, Loader2, RefreshCw, ScanSearch, ImageIcon } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { SearchModeTabs } from './search/SearchModeTabs';
import { TimeRangeChip, ProcessChip, CategoryChip, SearchTargetChip, RecapSemanticToggle, SearchSortChip } from './search/SearchFilters';
import { SearchStatsBar } from './search/SearchStatsBar';
import { SearchResultRow } from './search/SearchResultRow';
import { SearchLanding, SearchNoResults } from './search/SearchLanding';
import { AiSearchPanel } from './search/AiSearchPanel';
import { useAiSearch } from '../hooks/useAiSearch';
import { PageHeader } from './PageHeader';
import { useAdvancedSearchController } from '../hooks/useAdvancedSearchController';
import { useHmacMigrationStatus } from '../hooks/useHmacMigrationStatus';
import { buildSearchTimelineMarkers, searchResultMarkerId } from '../lib/timeline_search';
import { RecapSearchResultDetails, RecapSearchResultRow } from './search/RecapSearchResult';
import { useRecapSourceAction } from './recap/RecapSources';
import { VisualSearchCard } from './search/VisualSearchCard';
import { useVisualSearchController } from '../hooks/useVisualSearchController';
import { AiModeButton } from './search/AiModeButton';
import { AiSearchLanding } from './search/AiSearchLanding';
import { ImageSearchPopover } from './search/ImageSearchPopover';
import { ImageScopePopover } from './search/ImageScopePopover';
import { ImageSearchResults } from './search/ImageSearchResults';
import { imageFromClipboard, imageSearchFailure, useImageSearch, useReferencePreview } from '../hooks/useImageSearch';
import { fetchImageFileFromUrl, MAX_IMAGE_SEARCH_BYTES } from '../lib/monitor_api';
import {
  cropImageToFile,
  extractImageFromDataTransfer,
  FULL_CROP_RECT,
  hasImageDragPayload,
  isFullCropRect,
  isSupportedImageFile,
} from '../lib/image_crop';
import { Button } from './ui/Button';
import './search/image-search.css';

export function AdvancedSearch({
  active,
  searchParams,
  historyRevision = 0,
  onSelectResult,
  onOpenSnapshotPreview,
  onTimelineSearchChange,
  onOpenRecapDay,
  isAuthenticated = true,
}) {
  const { t } = useTranslation();
  const imageScreenshotId = searchParams?.imageScreenshotId;
  const route = React.useMemo(() => ({
    baseImageSource: imageScreenshotId ? { kind: 'screenshot', screenshotId: imageScreenshotId } : null,
  }), [imageScreenshotId, searchParams?.query, searchParams?.refreshKey]);
  const [selection, setSelection] = React.useState(() => ({
    route,
    mode: 'unified',
    baseImageSource: route.baseImageSource,
    cropRect: FULL_CROP_RECT,
    croppedSource: null,
  }));
  const activeSelection = selection.route === route
    ? selection
    : {
      route,
      mode: 'unified',
      baseImageSource: route.baseImageSource,
      cropRect: FULL_CROP_RECT,
      croppedSource: null,
    };
  const mode = activeSelection.mode;
  const baseImageSource = isAuthenticated ? activeSelection.baseImageSource : null;
  const cropRect = activeSelection.cropRect;
  const croppedImageSource = isAuthenticated ? activeSelection.croppedSource : null;
  const activeImageSource = croppedImageSource || baseImageSource;

  const [aiDraft, setAiDraft] = React.useState('');
  const inputRef = React.useRef(null);
  const searchBoxContainerRef = React.useRef(null);
  const thumbnailButtonRef = React.useRef(null);
  const [landingSnapshot, setLandingSnapshot] = React.useState(null);
  const previousAiMode = React.useRef(false);
  const aiMode = mode === 'ai' && isAuthenticated;

  const [imageBoxOpen, setImageBoxOpen] = React.useState(false);
  const [imageScopeOpen, setImageScopeOpen] = React.useState(false);
  const [imageRemoveArmed, setImageRemoveArmed] = React.useState(false);
  const [dragOverPage, setDragOverPage] = React.useState(false);
  const [dragOverBox, setDragOverBox] = React.useState(false);

  const [fetchingUrl, setFetchingUrl] = React.useState(false);
  const [imagePopoverError, setImagePopoverError] = React.useState(null);
  const [applyingCrop, setApplyingCrop] = React.useState(false);
  const [cropError, setCropError] = React.useState(null);
  const urlFetchAbortRef = React.useRef(null);
  const cropAbortRef = React.useRef(null);

  const abortPendingImageWork = React.useCallback(() => {
    if (urlFetchAbortRef.current) {
      urlFetchAbortRef.current.abort();
      urlFetchAbortRef.current = null;
    }
    if (cropAbortRef.current) {
      cropAbortRef.current.abort();
      cropAbortRef.current = null;
    }
    setFetchingUrl(false);
    setApplyingCrop(false);
  }, []);

  const resetDragState = React.useCallback(() => {
    setDragOverPage(false);
    setDragOverBox(false);
  }, []);

  const applyImageBaseSource = React.useCallback((source) => {
    abortPendingImageWork();
    resetDragState();
    setImageBoxOpen(false);
    setImageScopeOpen(false);
    setImageRemoveArmed(false);
    setImagePopoverError(null);
    setCropError(null);
    setSelection({
      route,
      mode: 'unified',
      baseImageSource: source,
      cropRect: FULL_CROP_RECT,
      croppedSource: null,
    });
  }, [abortPendingImageWork, resetDragState, route]);

  const clearImageSearch = React.useCallback(() => {
    abortPendingImageWork();
    setImageBoxOpen(false);
    setImageScopeOpen(false);
    setImageRemoveArmed(false);
    setImagePopoverError(null);
    setCropError(null);
    setSelection((current) => ({
      ...(current.route === route ? current : { route, mode: 'unified' }),
      route,
      baseImageSource: null,
      cropRect: FULL_CROP_RECT,
      croppedSource: null,
    }));
  }, [abortPendingImageWork, route]);

  React.useEffect(() => {
    abortPendingImageWork();
    resetDragState();
    setImageBoxOpen(false);
    setImageScopeOpen(false);
    setImageRemoveArmed(false);
    setImagePopoverError(null);
    setCropError(null);
    setSelection({
      route,
      mode: 'unified',
      baseImageSource: route.baseImageSource,
      cropRect: FULL_CROP_RECT,
      croppedSource: null,
    });
    setAiDraft('');
    setLandingSnapshot(null);
  }, [route, abortPendingImageWork, resetDragState]);

  React.useEffect(() => {
    if (!active || !isAuthenticated) {
      abortPendingImageWork();
      resetDragState();
      setImageBoxOpen(false);
      setImageScopeOpen(false);
      setImageRemoveArmed(false);
      setImagePopoverError(null);
      setCropError(null);
      setSelection((current) => {
        if (!isAuthenticated) {
          return {
            route,
            mode: 'unified',
            baseImageSource: null,
            cropRect: FULL_CROP_RECT,
            croppedSource: null,
          };
        }
        return current.mode === 'ai' ? { ...current, mode: 'unified' } : current;
      });
      if (!isAuthenticated || mode === 'ai') setAiDraft('');
      setLandingSnapshot(null);
    }
  }, [active, isAuthenticated, route, mode, abortPendingImageWork, resetDragState]);

  React.useEffect(() => () => abortPendingImageWork(), [abortPendingImageWork]);

  const {
    query,
    setQuery,
    debouncedQuery,
    results,
    groupedResults,
    thumbnailCache,
    loading,
    loadingMore,
    hasMore,
    error,
    elapsedMs,
    hasFilters,
    isLanding,
    selectedProcesses,
    setSelectedProcesses,
    processOptions,
    selectedCategories,
    setSelectedCategories,
    categoryOptions,
    startDate,
    endDate,
    rangePreset,
    setTimeRange,
    recentQueries,
    applyRecentQuery,
    applyProcessFilter,
    clearRecentQueries,
    rememberVisualQuery,
    landingCaptures,
    sentinelRef,
    queryTokens,
    rotatingMessage,
    handleSubmit,
    clearFilters,
    searchSourceDetail,
    resultSetKey,
    totals,
    unified,
    semanticUpdating,
    semanticStatus,
    searchTarget,
    setSearchTarget,
    sortOrder,
    setSortOrder,
    recapSemantic,
    setRecapSemantic,
    useRecapSemantic,
    visualStartTime,
    visualEndTime,
    refreshKey,
    editRevision,
  } = useAdvancedSearchController({
    active: active && isAuthenticated && !aiMode,
    searchParams,
    t,
  });

  const isMigrating = useHmacMigrationStatus();
  const hasActiveImage = Boolean(activeImageSource) && !aiMode;
  const showImagePopover = !aiMode && (imageBoxOpen || dragOverPage);
  const showImageScope = hasActiveImage && imageScopeOpen && !showImagePopover;

  const imageSearchRevision = `${historyRevision}:${editRevision}`;
  const imageSearch = useImageSearch(
    activeImageSource,
    active && isAuthenticated && !aiMode && !isMigrating,
    imageSearchRevision,
  );
  const basePreviewUrl = useReferencePreview(
    isMigrating ? null : baseImageSource,
    baseImageSource?.kind === 'screenshot' ? imageSearchRevision : null,
    { fullResolution: showImageScope },
  );
  const croppedPreviewUrl = useReferencePreview(
    isMigrating ? null : croppedImageSource,
    null,
  );
  const activeThumbnailUrl = croppedImageSource ? croppedPreviewUrl : basePreviewUrl;

  const ai = useAiSearch({ active: active && isAuthenticated && aiMode, isAuthenticated });
  const aiConversation = aiMode && ai.status !== 'idle';
  const canAskAi = Boolean(ai.settings && ai.provider);
  const showTextFilters = Boolean(query.trim()) || hasFilters || searchTarget === 'recaps';
  const showVisual = isAuthenticated && !hasActiveImage && Boolean(query.trim()) && searchTarget !== 'recaps' && !isMigrating;
  const visual = useVisualSearchController({
    active: active && isAuthenticated && !aiMode && showVisual,
    query, debouncedQuery, processNames: selectedProcesses, categories: selectedCategories,
    startTime: visualStartTime, endTime: visualEndTime, refreshKey, sortOrder,
    sharedThumbnails: thumbnailCache,
  });
  const [gallerySearchKey, setGallerySearchKey] = React.useState(null);
  const visualGallery = showVisual && gallerySearchKey === visual.searchKey;
  const showSearchControls = !aiMode && (showTextFilters || hasActiveImage);
  const showLandingStage = isAuthenticated && (aiMode || (isLanding && !hasActiveImage));
  const landingThumbnails = React.useMemo(() => active && isAuthenticated
    ? { ...landingSnapshot?.thumbnailCache, ...thumbnailCache } : {}, [active, isAuthenticated, landingSnapshot, thumbnailCache]);

  React.useLayoutEffect(() => {
    if (active && isAuthenticated && !aiConversation && (aiMode || previousAiMode.current)) {
      inputRef.current?.focus({ preventScroll: true });
    }
    previousAiMode.current = aiMode;
  }, [active, isAuthenticated, aiMode, aiConversation]);

  const scrollRef = React.useRef(null);
  const scrollPositions = React.useRef({ key: null, summary: 0, gallery: 0, wasGallery: false });
  React.useEffect(() => {
    setGallerySearchKey(null);
  }, [active, isAuthenticated, showVisual, visual.searchKey]);
  React.useLayoutEffect(() => {
    const previous = scrollPositions.current;
    if (previous.key !== visual.searchKey) {
      scrollPositions.current = { key: visual.searchKey, summary: 0, gallery: 0, wasGallery: false };
    }
    const scroll = scrollRef.current;
    if (scroll) {
      scroll.scrollTop = scrollPositions.current[visualGallery ? 'gallery' : 'summary'];
      if (visualGallery) scroll.querySelector('.visual-search-back')?.focus({ preventScroll: true });
      else if (previous.wasGallery && previous.key === visual.searchKey) {
        scroll.querySelector('.visual-search-open')?.focus({ preventScroll: true });
      }
    }
    scrollPositions.current.wasGallery = visualGallery;
  }, [visualGallery, visual.searchKey]);

  const openVisualGallery = () => {
    scrollPositions.current.summary = scrollRef.current?.scrollTop || 0;
    setGallerySearchKey(visual.searchKey);
  };
  const closeVisualGallery = () => {
    scrollPositions.current.gallery = scrollRef.current?.scrollTop || 0;
    setGallerySearchKey(null);
  };
  const hasVisualResults = visual.results.length > 0;
  React.useEffect(() => {
    if (visual.phase === 'ready' && hasVisualResults) rememberVisualQuery(debouncedQuery.trim());
  }, [visual.phase, visual.key, hasVisualResults, debouncedQuery, rememberVisualQuery]);

  const closeImageBox = React.useCallback(() => {
    if (urlFetchAbortRef.current) {
      urlFetchAbortRef.current.abort();
      urlFetchAbortRef.current = null;
      setFetchingUrl(false);
    }
    setImageBoxOpen(false);
    setImagePopoverError(null);
  }, []);

  const handleChooseImageFile = React.useCallback((file) => {
    if (!active || !isAuthenticated || aiMode || isMigrating || !file) return;
    if (!isSupportedImageFile(file)) {
      setImagePopoverError(t('advancedSearch.image.formats'));
      setImageBoxOpen(true);
      return;
    }
    if (!file.size || file.size > MAX_IMAGE_SEARCH_BYTES) {
      setImagePopoverError(t('advancedSearch.image.tooLarge'));
      setImageBoxOpen(true);
      return;
    }
    applyImageBaseSource({ kind: 'file', file });
  }, [active, isAuthenticated, aiMode, isMigrating, applyImageBaseSource, t]);

  const handleFetchImageUrl = React.useCallback(async (rawUrl, { openPopoverOnError = true } = {}) => {
    if (!active || !isAuthenticated || aiMode || isMigrating) return;
    if (urlFetchAbortRef.current) {
      urlFetchAbortRef.current.abort();
    }
    const controller = new AbortController();
    urlFetchAbortRef.current = controller;
    setFetchingUrl(true);
    setImagePopoverError(null);
    try {
      const file = await fetchImageFileFromUrl(rawUrl, { signal: controller.signal });
      if (controller.signal.aborted) return;
      applyImageBaseSource({ kind: 'file', file });
    } catch (fetchError) {
      if (controller.signal.aborted || fetchError?.name === 'AbortError') return;
      setImagePopoverError(imageSearchFailure(fetchError, t).message);
      if (openPopoverOnError) setImageBoxOpen(true);
    } finally {
      if (urlFetchAbortRef.current === controller) {
        urlFetchAbortRef.current = null;
        setFetchingUrl(false);
      }
    }
  }, [active, isAuthenticated, aiMode, isMigrating, applyImageBaseSource, t]);

  const handleApplyCrop = React.useCallback(async (nextRect) => {
    if (!baseImageSource || !basePreviewUrl) return;
    if (isFullCropRect(nextRect)) {
      if (cropAbortRef.current) {
        cropAbortRef.current.abort();
        cropAbortRef.current = null;
      }
      setApplyingCrop(false);
      setCropError(null);
      setSelection((current) => ({
        ...(current.route === route ? current : { route, mode: 'unified', baseImageSource }),
        cropRect: FULL_CROP_RECT,
        croppedSource: null,
      }));
      return;
    }
    if (cropAbortRef.current) {
      cropAbortRef.current.abort();
    }
    const controller = new AbortController();
    cropAbortRef.current = controller;
    setApplyingCrop(true);
    setCropError(null);
    try {
      const croppedFile = await cropImageToFile(basePreviewUrl, nextRect, 'cropped-query.png', {
        signal: controller.signal,
      });
      if (controller.signal.aborted) return;
      setSelection((current) => ({
        ...(current.route === route ? current : { route, mode: 'unified', baseImageSource }),
        cropRect: nextRect,
        croppedSource: { kind: 'file', file: croppedFile },
      }));
    } catch (err) {
      if (controller.signal.aborted || err?.name === 'AbortError') return;
      setCropError(imageSearchFailure(err, t).message);
    } finally {
      if (cropAbortRef.current === controller) {
        cropAbortRef.current = null;
        setApplyingCrop(false);
      }
    }
  }, [baseImageSource, basePreviewUrl, route, t]);

  const handleResetCrop = React.useCallback(() => {
    if (cropAbortRef.current) {
      cropAbortRef.current.abort();
      cropAbortRef.current = null;
    }
    setApplyingCrop(false);
    setCropError(null);
    setSelection((current) => ({
      ...(current.route === route ? current : { route, mode: 'unified', baseImageSource }),
      cropRect: FULL_CROP_RECT,
      croppedSource: null,
    }));
  }, [baseImageSource, route]);

  React.useEffect(() => {
    if (!dragOverPage && !dragOverBox) return undefined;
    window.addEventListener('dragend', resetDragState);
    window.addEventListener('blur', resetDragState);
    return () => {
      window.removeEventListener('dragend', resetDragState);
      window.removeEventListener('blur', resetDragState);
    };
  }, [dragOverPage, dragOverBox, resetDragState]);

  React.useEffect(() => {
    if (!imageBoxOpen && !imageScopeOpen) return undefined;
    const handlePointerDown = (event) => {
      if (searchBoxContainerRef.current && !searchBoxContainerRef.current.contains(event.target)) {
        if (imageBoxOpen) closeImageBox();
        setImageScopeOpen(false);
      }
    };
    const handleKeyDown = (event) => {
      if (event.key !== 'Escape') return;
      if (imageBoxOpen) closeImageBox();
      setImageScopeOpen(false);
    };
    document.addEventListener('mousedown', handlePointerDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [imageBoxOpen, imageScopeOpen, closeImageBox]);

  React.useEffect(() => {
    if (!active || !isAuthenticated || aiMode || isMigrating) return undefined;
    const handleDocumentPaste = (event) => {
      if (event.defaultPrevented || event.target?.closest?.('input,textarea,[contenteditable="true"]')) return;
      const file = imageFromClipboard(event.clipboardData);
      if (!file) return;
      event.preventDefault();
      handleChooseImageFile(file);
    };
    document.addEventListener('paste', handleDocumentPaste);
    return () => document.removeEventListener('paste', handleDocumentPaste);
  }, [active, isAuthenticated, aiMode, isMigrating, handleChooseImageFile]);

  const handleTabChange = (next) => {
    if (!active || !isAuthenticated) return;
    if (next === 'ai' && !aiMode) {
      // Hold the outgoing thumbnails while their retrieval controller pauses.
      setLandingSnapshot(isLanding && !hasActiveImage ? { recentQueries, processOptions, landingCaptures, thumbnailCache, rotatingMessage } : null);
      if (!aiDraft.trim()) setAiDraft(query.trim());
      closeImageBox();
      setImageScopeOpen(false);
    }
    setGallerySearchKey(null);
    setSelection((current) => ({
      ...(current.route === route ? current : { route, baseImageSource: route.baseImageSource, cropRect: FULL_CROP_RECT, croppedSource: null }),
      route,
      mode: next,
    }));
  };

  const tabs = <SearchModeTabs mode={isAuthenticated ? mode : 'unified'} onChange={handleTabChange} />;

  const handleImagePaste = (event) => {
    if (!active || !isAuthenticated || aiMode || isMigrating) return;
    const file = imageFromClipboard(event.clipboardData);
    if (!file) return;
    event.preventDefault();
    handleChooseImageFile(file);
  };

  const handlePageDragEnter = (event) => {
    if (!active || !isAuthenticated || aiMode || isMigrating || !hasImageDragPayload(event.dataTransfer)) return;
    event.preventDefault();
    setDragOverPage(true);
    setImageScopeOpen(false);
  };

  const handlePageDragOver = (event) => {
    if (!active || !isAuthenticated || aiMode || isMigrating || !hasImageDragPayload(event.dataTransfer)) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy';
    if (!dragOverPage) setDragOverPage(true);
  };

  const handlePageDragLeave = (event) => {
    if (event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget)) return;
    setDragOverPage(false);
    setDragOverBox(false);
  };

  const handlePageDrop = (event) => {
    event.preventDefault();
    resetDragState();
  };

  const handleBoxDragEnter = (event) => {
    if (!active || !isAuthenticated || aiMode || isMigrating || !hasImageDragPayload(event.dataTransfer)) return;
    event.preventDefault();
    setDragOverBox(true);
  };

  const handleBoxDragOver = (event) => {
    if (!active || !isAuthenticated || aiMode || isMigrating || !hasImageDragPayload(event.dataTransfer)) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy';
    if (!dragOverBox) setDragOverBox(true);
  };

  const handleBoxDragLeave = (event) => {
    if (event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget)) return;
    setDragOverBox(false);
  };

  const handleBoxDrop = (event) => {
    event.preventDefault();
    event.stopPropagation();
    resetDragState();
    if (!active || !isAuthenticated || aiMode || isMigrating) return;
    const dropped = extractImageFromDataTransfer(event.dataTransfer);
    if (!dropped) return;
    if (dropped.kind === 'file') {
      handleChooseImageFile(dropped.file);
    } else if (dropped.kind === 'url') {
      void handleFetchImageUrl(dropped.url, { openPopoverOnError: true });
    }
  };

  const submitAi = (event) => {
    event.preventDefault();
    if (!active || !isAuthenticated || !canAskAi || ai.status !== 'idle' || !aiDraft.trim()) return;
    void ai.start(aiDraft.trim());
    setAiDraft('');
  };

  const submitSearch = (event) => {
    setImageScopeOpen(false);
    if (aiMode) {
      submitAi(event);
    } else {
      handleSubmit(event);
    }
  };

  const [hoveredMarkerIds, setHoveredMarkerIds] = React.useState([]);
  const [selectedRecap, setSelectedRecap] = React.useState(null);
  const currentRecap = selectedRecap && results.find((item) => item.kind === 'recap'
    && item.recap.date === selectedRecap.date && item.recap.activity_id === selectedRecap.activity_id)?.recap;
  React.useEffect(() => {
    if (selectedRecap && !currentRecap) setSelectedRecap(null);
  }, [selectedRecap, currentRecap]);
  const recapAction = useRecapSourceAction(onSelectResult, onOpenSnapshotPreview);
  const recapTime = React.useCallback((ms) => new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' }).format(new Date(ms)), []);

  const hasResults = results.length > 0;
  const showStats = showTextFilters && hasResults && !loading;
  const summaryStatus = unified && semanticUpdating ? t('advancedSearch.semanticUpdating')
    : unified && useRecapSemantic && ['disabled', 'not_prepared', 'partial', 'unavailable'].includes(semanticStatus)
      ? t('advancedSearch.semanticFallback') : undefined;
  const timelineMarkers = React.useMemo(
    () => (query.trim() ? buildSearchTimelineMarkers(results) : []),
    [query, results],
  );

  React.useEffect(() => {
    setHoveredMarkerIds([]);
  }, [resultSetKey]);

  React.useEffect(() => {
    const shouldShow = active
      && isAuthenticated && !aiMode && !visualGallery
      && Boolean(query.trim())
      && !loading
      && !error
      && timelineMarkers.length > 0;

    onTimelineSearchChange?.(shouldShow ? {
      markers: timelineMarkers,
      hoveredIds: hoveredMarkerIds,
      fitKey: `ocr:${resultSetKey}`,
    } : null);
  }, [active, isAuthenticated, aiMode, visualGallery, query, loading, error, timelineMarkers, hoveredMarkerIds, resultSetKey, onTimelineSearchChange]);

  React.useEffect(() => () => onTimelineSearchChange?.(null), [onTimelineSearchChange]);

  const handleHoverResults = React.useCallback((items) => {
    setHoveredMarkerIds(items ? [...new Set(items.map((item, index) => searchResultMarkerId(item, index)))] : []);
  }, []);

  /** 把结果条目交给主预览区或独立预览窗，两处都要带上来源信息。 */
  const openFloatingPreview = onOpenSnapshotPreview
    ? (payload) => {
      const id = payload.screenshot_id ?? payload.metadata?.screenshot_id;
      onOpenSnapshotPreview(payload, {
        thumbnailSrc: thumbnailCache[id] || null,
        sourceLabel: t('advancedSearch.title'),
        sourceDetail: searchSourceDetail,
        sourceType: 'advanced-search',
      });
    }
    : undefined;

  const openVisualPreview = onOpenSnapshotPreview ? (payload) => {
    const id = payload.screenshot_id ?? payload.metadata?.screenshot_id;
    onOpenSnapshotPreview(payload, {
      thumbnailSrc: visual.thumbnails[id] || null,
      sourceLabel: t('advancedSearch.title'),
      sourceDetail: `${t('advancedSearch.visual.title')} · ${query.trim()}`,
      sourceType: 'advanced-search',
    });
  } : undefined;

  const renderLanding = () => {
    const snapshot = aiMode ? landingSnapshot : null;
    return <SearchLanding
      recentQueries={snapshot?.recentQueries ?? recentQueries}
      onUseQuery={applyRecentQuery}
      onClearRecent={clearRecentQueries}
      processes={snapshot?.processOptions ?? processOptions}
      onUseProcess={applyProcessFilter}
      latest={snapshot?.landingCaptures ?? landingCaptures}
      thumbnailCache={landingThumbnails}
      onSelectLatest={(item) => onSelectResult?.({
        ...item,
        id: item.screenshot_id || item.id,
        path: item.image_path || item.metadata?.image_path || item.path,
      })}
      eggMessage={snapshot?.rotatingMessage ?? rotatingMessage}
    />;
  };

  const renderBody = () => {
    if (!isAuthenticated) return null;
    if (loading) {
      return (
        <div className="flex items-center justify-center gap-2 py-16 text-ide-muted">
          <Loader2 className="h-4 w-4 animate-spin" />
          <span className="text-sm">{t('advancedSearch.search.searching')}</span>
        </div>
      );
    }

    if (!hasResults) {
      return (
        <SearchNoResults
          query={query.trim()}
          hasFilters={hasFilters}
          onClearFilters={clearFilters}
          compact={showVisual || hasActiveImage}
        />
      );
    }

    return (
      <div className="flex flex-col gap-0.5 px-4 py-2">
        {groupedResults.map((group, index) => group.primary.kind === 'recap' ? (
          <RecapSearchResultRow key={`recap:${group.primary.recap.date}:${group.primary.recap.activity_id}`}
            item={group.primary.recap} queryTokens={queryTokens} time={recapTime} action={recapAction}
            onDetails={() => setSelectedRecap(group.primary.recap)} onOpenDay={onOpenRecapDay} />
        ) : (
          <SearchResultRow
            key={`${group.primary.id || group.primary.image_path || index}-${index}`}
            group={group}
            mode="ocr"
            queryTokens={queryTokens}
            thumbnailCache={thumbnailCache}
            onSelect={(payload) => onSelectResult?.(payload)}
            onOpenFloatingPreview={openFloatingPreview}
            onHoverResults={handleHoverResults}
          />
        ))}
      </div>
    );
  };

  const pageClassName = `flex min-h-0 w-full flex-1 flex-col ${active ? 'opacity-100' : 'pointer-events-none opacity-0'} transition-opacity duration-200`;

  if (aiConversation) {
    return (
      <div className={pageClassName}>
        <AiSearchPanel controller={ai} tabs={tabs} onSelectResult={onSelectResult} header={PageHeader} />
      </div>
    );
  }

  return (
    <div
      className={pageClassName}
      onDragEnter={handlePageDragEnter}
      onDragOver={handlePageDragOver}
      onDragLeave={handlePageDragLeave}
      onDrop={handlePageDrop}
    >
      {isMigrating && (
        <div className="flex items-start gap-4 border border-yellow-500/20 bg-yellow-500/10 p-3">
          <div className="shrink-0 rounded-full bg-yellow-500/20 p-2 text-yellow-500">
            <Loader2 className="h-5 w-5 animate-spin" />
          </div>
          <div className="flex flex-col gap-1">
            <h3 className="text-sm font-bold text-yellow-500">
              {t('settings.storageManagement.migration.search_unavailable_title')}
            </h3>
            <p className="max-w-2xl text-xs leading-relaxed text-ide-muted">
              {t('settings.storageManagement.migration.search_unavailable_desc')}
            </p>
          </div>
        </div>
      )}

      <PageHeader
        as="form"
        onSubmit={submitSearch}
        onPaste={handleImagePaste}
        bordered={showSearchControls}
        flushBottom={showSearchControls}
        className={showSearchControls ? '' : '!bg-ide-bg pt-8'}
        secondaryRow={showSearchControls ? (
          <div className="flex w-full flex-wrap items-center gap-x-7 gap-y-2">
            {tabs}

            {showTextFilters && (
              <div className="flex w-full flex-wrap items-center gap-2 lg:w-auto lg:flex-1">
                <>
                  <SearchTargetChip value={searchTarget} onChange={setSearchTarget} />
                  {searchTarget !== 'snapshots' && <RecapSemanticToggle checked={recapSemantic} onChange={setRecapSemantic} />}
                </>
                <TimeRangeChip
                  preset={rangePreset}
                  startDate={startDate}
                  endDate={endDate}
                  onChange={setTimeRange}
                />
                <ProcessChip
                  processes={processOptions}
                  selected={selectedProcesses}
                  onChange={setSelectedProcesses}
                />
                {searchTarget !== 'recaps' && (
                  <CategoryChip
                    categories={categoryOptions}
                    selected={selectedCategories}
                    onChange={setSelectedCategories}
                  />
                )}
                <SearchSortChip value={sortOrder} onChange={setSortOrder} />
                {hasFilters && (
                  <button
                    type="button"
                    onClick={clearFilters}
                    className="ml-auto flex h-[30px] items-center gap-1.5 rounded-full px-3 text-xs text-ide-muted transition-colors hover:bg-ide-hover hover:text-ide-text"
                  >
                    <RefreshCw className="h-3.5 w-3.5" />
                    {t('advancedSearch.filters.reset')}
                  </button>
                )}
              </div>
            )}
          </div>
        ) : undefined}
      >
        <div
          ref={searchBoxContainerRef}
          onDragEnter={handleBoxDragEnter}
          onDragOver={handleBoxDragOver}
          onDragLeave={handleBoxDragLeave}
          onDrop={handleBoxDrop}
          className={`relative w-full max-w-[620px] ${showSearchControls ? '' : 'mx-auto'}`}
        >
          <div
            className={`flex min-h-10 w-full items-center gap-1 border bg-ide-bg pl-3.5 pr-1.5 transition-colors focus-within:border-ide-accent focus-within:ring-2 focus-within:ring-ide-accent/20 ${
              showImageScope
                ? 'rounded-t-xl rounded-b-none border-ide-accent'
                : dragOverBox
                  ? 'rounded-lg border-ide-accent ring-2 ring-ide-accent/25'
                  : 'rounded-lg border-ide-border'
            }`}
          >
            <Search className="mr-1.5 h-4 w-4 shrink-0 text-ide-muted" aria-hidden="true" />
            {hasActiveImage && (
              <button
                ref={thumbnailButtonRef}
                type="button"
                aria-expanded={showImageScope}
                aria-label={t(imageRemoveArmed ? 'advancedSearch.image.pressBackspaceToCancel' : 'advancedSearch.image.adjustScope')}
                title={t(imageRemoveArmed ? 'advancedSearch.image.pressBackspaceToCancel' : 'advancedSearch.image.adjustScopeHint')}
                data-testid="search-image-thumbnail"
                onClick={() => {
                  if (imageRemoveArmed) {
                    clearImageSearch();
                    inputRef.current?.focus({ preventScroll: true });
                    return;
                  }
                  setImageBoxOpen(false);
                  setCropError(null);
                  setImageScopeOpen((prev) => !prev);
                }}
                className={`relative mr-1.5 h-7 w-10 shrink-0 overflow-hidden rounded border bg-ide-panel transition-all focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ide-accent/60 ${
                  imageRemoveArmed
                    ? 'border-ide-error ring-2 ring-ide-error/50'
                    : showImageScope
                      ? 'border-ide-accent ring-1 ring-ide-accent/40'
                      : 'border-ide-border hover:border-ide-accent'
                }`}
              >
                {activeThumbnailUrl ? (
                  <img src={activeThumbnailUrl} alt="" draggable={false} className="h-full w-full object-cover" />
                ) : (
                  <span className="flex h-full w-full items-center justify-center text-ide-muted">
                    <ImageIcon className="h-3.5 w-3.5" aria-hidden="true" />
                  </span>
                )}
                {imageRemoveArmed && (
                  <span
                    data-testid="image-remove-armed"
                    className="absolute inset-0 flex items-center justify-center bg-black/65 text-white"
                  >
                    <X className="h-3.5 w-3.5 stroke-[2.5]" aria-hidden="true" />
                  </span>
                )}
              </button>
            )}
            {aiMode ? <textarea
              ref={inputRef}
              rows={1}
              readOnly={!canAskAi}
              disabled={!canAskAi && Boolean(ai.settings || ai.settingsError)}
              aria-label={t('aiSearch.landing.placeholder')}
              placeholder={t('aiSearch.landing.placeholder')}
              value={active ? aiDraft : ''}
              onChange={(event) => setAiDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing && event.keyCode !== 229) {
                  event.preventDefault();
                  submitAi(event);
                }
              }}
              className="custom-scrollbar block max-h-[108px] min-h-9 min-w-0 flex-1 resize-none overflow-y-auto bg-transparent py-1.5 text-sm leading-6 text-ide-text outline-none placeholder:text-ide-muted [field-sizing:content]"
            /> : <input
              ref={inputRef}
              type="text"
              className="min-w-0 flex-1 bg-transparent text-sm text-ide-text outline-none placeholder:text-ide-muted"
              placeholder={hasActiveImage
                ? t('advancedSearch.image.inputPlaceholder')
                : t(searchTarget === 'mixed' ? 'advancedSearch.search.placeholder_unified' : `advancedSearch.search.placeholder_${searchTarget}`)}
              value={isAuthenticated ? query : ''}
              onChange={(event) => {
                setImageRemoveArmed(false);
                setQuery(event.target.value);
              }}
              onBlur={(event) => {
                if (event.relatedTarget !== thumbnailButtonRef.current) {
                  setImageRemoveArmed(false);
                }
              }}
              onKeyDown={(event) => {
                if (event.key !== 'Backspace' || !hasActiveImage) return;
                if (event.nativeEvent?.isComposing || event.keyCode === 229) return;
                if (event.ctrlKey || event.metaKey || event.altKey) return;
                const start = event.currentTarget.selectionStart;
                const end = event.currentTarget.selectionEnd;
                if (start !== 0 || end !== 0) return;
                event.preventDefault();
                if (imageRemoveArmed) {
                  clearImageSearch();
                } else {
                  setImageScopeOpen(false);
                  setImageRemoveArmed(true);
                }
              }}
            />}
            {!aiMode && <Button
              size="xs"
              variant={showImagePopover ? 'primary' : 'ghost'}
              icon={ScanSearch}
              disabled={!active || !isAuthenticated || isMigrating}
              aria-expanded={showImagePopover}
              aria-label={t('advancedSearch.modes.image')}
              title={t('advancedSearch.modes.image_hint')}
              onClick={() => {
                setImageRemoveArmed(false);
                setImageScopeOpen(false);
                setImagePopoverError(null);
                setImageBoxOpen((prev) => !prev);
              }}
              className="h-[30px]"
            >
              {t('advancedSearch.modes.image')}
            </Button>}
            {!showSearchControls && <AiModeButton active={aiMode} disabled={!active || !isAuthenticated}
              onClick={() => handleTabChange(aiMode ? 'unified' : 'ai')} />}
            {(aiMode ? aiDraft : query) && <Button size="xs" variant="ghost" icon={<X className="h-3.5 w-3.5" aria-hidden="true" />}
              onClick={() => {
                setImageRemoveArmed(false);
                if (aiMode) setAiDraft('');
                else setQuery('');
              }}
              title={t('advancedSearch.processes.clear')}
              aria-label={t('advancedSearch.processes.clear')} className="h-7 w-7 p-0" />}
            <Button type="submit" size="xs" variant="primary" icon={<Search className="h-4 w-4" aria-hidden="true" />}
              title={t(aiMode ? 'aiSearch.send' : 'advancedSearch.search.go')}
              aria-label={t(aiMode ? 'aiSearch.send' : 'advancedSearch.search.go')}
              disabled={!active || !isAuthenticated || (aiMode && (!canAskAi || !aiDraft.trim()))}
              className="h-[30px] w-[30px] p-0" />
          </div>

          <ImageSearchPopover
            open={showImagePopover}
            autoFocusInput={imageBoxOpen && !dragOverPage}
            dragOverBox={dragOverBox}
            disabled={!active || !isAuthenticated || isMigrating}
            fetchingUrl={fetchingUrl}
            error={imagePopoverError}
            onClearError={() => setImagePopoverError(null)}
            onClose={closeImageBox}
            onSelectFile={handleChooseImageFile}
            onSubmitUrl={(url) => void handleFetchImageUrl(url)}
            onDragEnterBox={handleBoxDragEnter}
            onDragOverBox={handleBoxDragOver}
            onDragLeaveBox={handleBoxDragLeave}
            onDropBox={handleBoxDrop}
          />

          <ImageScopePopover
            open={showImageScope}
            imageUrl={basePreviewUrl}
            cropRect={cropRect}
            disabled={!active || !isAuthenticated || isMigrating}
            applying={applyingCrop}
            error={cropError}
            onApplyCrop={(nextRect) => void handleApplyCrop(nextRect)}
            onResetCrop={handleResetCrop}
            onReplaceImage={() => {
              setImageScopeOpen(false);
              setImagePopoverError(null);
              setImageBoxOpen(true);
            }}
            onCancelSearch={() => {
              clearImageSearch();
              inputRef.current?.focus({ preventScroll: true });
            }}
            onClose={() => setImageScopeOpen(false)}
          />
        </div>
      </PageHeader>

      <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto custom-scrollbar">
        {showLandingStage ? <div className="search-landing-stage" data-mode={aiMode ? 'ai' : 'unified'}>
          <div className="search-landing-view" aria-hidden={aiMode} inert={aiMode ? '' : undefined}>
            {renderLanding()}
          </div>
          <div className="search-landing-view" aria-hidden={!aiMode} inert={!aiMode ? '' : undefined}>
            <AiSearchLanding loading={aiMode && !ai.settings} needsSetup={aiMode && Boolean(ai.settings) && !ai.provider}
              settingsError={aiMode && !ai.settings ? ai.settingsError : undefined} onRetry={ai.reloadSettings}
              selectedQuestion={aiDraft} onChooseQuestion={(question) => {
                setAiDraft(question);
                inputRef.current?.focus({ preventScroll: true });
              }} />
          </div>
        </div> : <div className="search-overview" hidden={visualGallery}>
          {hasActiveImage && (
            <ImageSearchResults
              current={imageSearch.current}
              retry={imageSearch.retry}
              onSelectResult={onSelectResult}
              onOpenSnapshotPreview={onOpenSnapshotPreview}
            />
          )}
          {showStats && (
            <SearchStatsBar count={totals?.complete === false ? results.length : totals?.total ?? results.length}
              totalKnown={Boolean(totals) && totals.complete !== false} elapsedMs={elapsedMs}
              updating={unified && semanticUpdating} statusMessage={summaryStatus} />
          )}
          {!showStats && summaryStatus && <p role="status" className="sr-only">{summaryStatus}</p>}
          {showVisual && <VisualSearchCard controller={visual}
            onOpenGallery={openVisualGallery}
            onSelectResult={(payload) => onSelectResult?.(payload)} onOpenFloatingPreview={openVisualPreview} />}
          {showTextFilters && error && (
            <div className="mx-4 mt-3 shrink-0 break-words rounded border border-red-500/20 bg-red-500/10 p-4 text-sm text-red-400">
              {t('advancedSearch.search.error', { message: error })}
            </div>
          )}

          {showTextFilters && renderBody()}

          {showTextFilters && (
            <div ref={sentinelRef} className="flex items-center justify-center py-4 text-xs text-ide-muted">
              {loadingMore && (
                <>
                  <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  {t('advancedSearch.loading_more')}
                </>
              )}
              {!loadingMore && !hasMore && hasResults && <span>{t('advancedSearch.no_more')}</span>}
            </div>
          )}
        </div>}
        {visualGallery && <VisualSearchCard controller={visual} fullPage scrollRef={scrollRef}
          onBack={closeVisualGallery} onSelectResult={(payload) => onSelectResult?.(payload)}
          onOpenFloatingPreview={openVisualPreview} />}
      </div>
      {currentRecap && active && isAuthenticated && <RecapSearchResultDetails item={currentRecap} action={recapAction} time={recapTime}
        onClose={() => setSelectedRecap(null)} onOpenDay={(date) => { setSelectedRecap(null); onOpenRecapDay?.(date); }} />}
    </div>
  );
}
