import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import WorkspaceTimelines from './components/WorkspaceTimelines';
import { useSettingsHost } from './hooks/useSettingsHost';
import { useSavedCaptureFilters } from './components/settings/hooks/useSavedCaptureFilters';
import { useTrayNavigation } from './hooks/useTrayNavigation';
import Mask from './components/Mask';
import AuthMask from './components/AuthMask';
import AppBoundUpgradePrompt from './components/AppBoundUpgradePrompt';
import ActivityBar from './components/ActivityBar';
import MainArea from './components/MainArea';
import TopBar from './components/TopBar';
import { NotificationToast, NotificationPanel } from './components/Notifications';
import ErrorWindow from './components/ErrorWindow';
import HmacMigrationDialog from './components/HmacMigrationDialog';
import ClipBackfillDialog from './components/ClipBackfillDialog';
import StorageInitializationOverlay from './components/StorageInitializationOverlay';
import StartupScreenHandoff from './components/StartupScreenHandoff';
import VectorMigrationOverlay from './components/VectorMigrationOverlay';
import OcrModelRepairCard from './components/OcrModelRepairCard';
import { deleteScreenshot, deleteRecordsByTimeRange, warmupThumbnails } from './lib/monitor_api';
import { UpdateModal } from './components/UpdateModal';
import { useAppTheme } from './hooks/useAppTheme';
import { useAppWindowActions, usePowerSavingState, useWindowMaximizedState } from './hooks/useAppWindowState';
import { useAppNotifications } from './hooks/useAppNotifications';
import { useAuthSession } from './hooks/useAuthSession';
import { useStorageInitialization } from './hooks/useStorageInitialization';
import { DialogVisibilityContext } from './hooks/useDialogFocus';
import { useCriticalErrors } from './hooks/useCriticalErrors';
import { useMonitorLifecycle } from './hooks/useMonitorLifecycle';
import { useRequiredModels } from './hooks/useRequiredModels';
import { useSelectedSnapshot, normalizeTimestampToMs } from './hooks/useSelectedSnapshot';
import { searchResultToSnapshotEvent } from './lib/snapshot_preview';
import { useRequiredModelDownload } from './hooks/useRequiredModelDownload';
import { useUpdateManager } from './hooks/useUpdateManager';
import { useTauriEventListener } from './hooks/useTauriEventListener';
import { initAuthListeners } from './lib/auth_api';
import { downloadSizeMb, missingRequiredModels } from './lib/modelSizes';
import OnboardingOverlay from './components/onboarding/OnboardingOverlay';
import SecurityOnboardingOverlay from './components/settings/security/SecurityOnboardingOverlay';
import { useOnboarding } from './components/onboarding/useOnboarding';
import { OverlayCoordinatorProvider, useOverlayCoordinator } from './components/overlay';

function App() {
  const { t } = useTranslation();
  const overlays = useOverlayCoordinator();
  const initialization = useStorageInitialization();

  useEffect(() => initAuthListeners(), []);

  useEffect(() => {
    const handleContextMenu = (e) => {
      if (['INPUT', 'TEXTAREA'].includes(e.target.tagName)) return;
      e.preventDefault();
      return false;
    };
    const preventDropNavigation = (e) => {
      e.preventDefault();
    };
    document.addEventListener('contextmenu', handleContextMenu);
    window.addEventListener('dragover', preventDropNavigation);
    window.addEventListener('drop', preventDropNavigation);
    return () => {
      document.removeEventListener('contextmenu', handleContextMenu);
      window.removeEventListener('dragover', preventDropNavigation);
      window.removeEventListener('drop', preventDropNavigation);
    };
  }, []);

  const [showOcrModelRepair, setShowOcrModelRepair] = useState(false);
  const [activeTab, setActiveTab] = useState('preview');
  const previewNavigationGuardRef = useRef(null);
  const navigate = useCallback((action) => {
    if (previewNavigationGuardRef.current) previewNavigationGuardRef.current(action);
    else action();
  }, []);
  const handleNavigationGuardChange = useCallback((guard) => {
    previewNavigationGuardRef.current = guard;
  }, []);
  const handleTabChange = useCallback((tab) => {
    if (tab !== activeTab) navigate(() => setActiveTab(tab));
  }, [activeTab, navigate]);
  const [sidebarExpanded, setSidebarExpanded] = useState(false);
  const [advancedSearchParams, setAdvancedSearchParams] = useState({ query: '', refreshKey: Date.now() });
  const [timelineSearch, setTimelineSearch] = useState(null);

  const openOcrModelRepair = useCallback(() => {
    setShowOcrModelRepair(true);
    invoke('take_ocr_model_repair_request').catch(() => {});
  }, []);

  useTauriEventListener('show-ocr-model-repair', openOcrModelRepair, [openOcrModelRepair]);

  useEffect(() => {
    invoke('take_ocr_model_repair_request')
      .then((requested) => {
        if (requested) openOcrModelRepair();
      })
      .catch(() => {});
  }, [openOcrModelRepair]);

  const { darkMode, setDarkMode } = useAppTheme();
  const { powerSavingMode, setPowerSavingMode, powerSavingSuppressed, windowFocused } = usePowerSavingState();
  const isMaximized = useWindowMaximizedState();
  const { minimize, toggleMaximize, hideToTray, restartApp, exitApp } = useAppWindowActions();
  const {
    showNotifications,
    setShowNotifications,
    notifications,
    toastNotifications,
    pushNotification,
    dismissNotification,
    handleToastClose,
    clearNotifications,
    formatErrorDetails,
    reportBackendError,
    resetBackendErrorDedupe,
  } = useAppNotifications();
  const {
    isAuthenticated,
    authError,
    setAuthError,
    sessionTimeout,
    setSessionTimeout,
    handleAuthSuccess,
    handleLockSession,
  } = useAuthSession();
  const { criticalErrors, criticalErrorLogPath } = useCriticalErrors();
  const {
    modelsCheckDone,
    modelsNeedDownload,
    missingModels,
    refreshRequiredModels,
    handleModelsDownloadComplete,
  } = useRequiredModels();
  const requiredDownload = useRequiredModelDownload({
    modelsNeedDownload,
    missingModels,
    onModelsDownloadComplete: handleModelsDownloadComplete,
    t,
  });
  const requiredSizeMb = downloadSizeMb(missingRequiredModels(missingModels));
  const onboarding = useOnboarding({
    isAuthenticated: isAuthenticated && initialization.ready,
    requiredModelsReady: modelsCheckDone && !modelsNeedDownload,
    requiredDownload,
    pushNotification,
    t,
  });
  const {
    backendStatus,
    monitorPowerSavingSuppressed,
    monitorPaused,
    handleStartBackend,
    handlePauseMonitor,
    handleResumeMonitor,
  } = useMonitorLifecycle({
    powerSavingSuppressed,
    formatErrorDetails,
    reportBackendError,
    resetBackendErrorDedupe,
    t,
  });

  useEffect(() => {
    if (backendStatus !== 'online' || !isAuthenticated) return;
    warmupThumbnails()
      .catch((err) => console.warn('[Warmup] Thumbnail warmup failed:', err));
  }, [backendStatus, isAuthenticated]);

  const {
    selectedEvent,
    setSelectedEvent,
    selectedDetails,
    selectedImageSrc,
    isLoadingDetails,
    lastError,
    highlightedEventId,
    setHighlightedEventId,
    timelineJump,
    setTimelineJump,
    timelineRefreshKey,
    ocrBoxes,
    clearSelection,
    bumpTimelineRefresh,
    refreshEditedSnapshot,
  } = useSelectedSnapshot();
  const handleTrayNavigation = useCallback((intent) => navigate(() => {
    if (intent.kind === 'search' && typeof intent.query === 'string') {
      setActiveTab('advanced-search');
      setAdvancedSearchParams({ query: intent.query, refreshKey: Date.now() });
    } else if (intent.kind === 'snapshot' && Number.isSafeInteger(intent.id) && Number.isSafeInteger(intent.timestamp_ms)) {
      setSelectedEvent({ id: intent.id, timestamp: intent.timestamp_ms });
      setHighlightedEventId(intent.id);
      setTimelineJump({ time: intent.timestamp_ms, ts: Date.now() });
      setActiveTab('preview');
    } else if (intent.kind === 'timeline') {
      setActiveTab('preview');
    }
  }), [navigate, setSelectedEvent, setHighlightedEventId, setTimelineJump]);
  useTrayNavigation({ enabled: isAuthenticated && initialization.ready, onNavigate: handleTrayNavigation });
  const { showSettings, openSettings } = useSettingsHost({
    onRecordsChanged: bumpTimelineRefresh,
    onClosed: refreshRequiredModels,
    onError: (error) => reportBackendError(t('settings.title'), String(error)),
  });
  useSavedCaptureFilters({ enabled: isAuthenticated && initialization.ready });
  const {
    updateModalVisible,
    updateInfo,
    updateDownloading,
    updateDownloadProgress,
    updateDownloadError,
    setUpdateModalVisible,
    handleDownloadUpdate,
    handleOpenDownloads,
    handleLater,
  } = useUpdateManager();

  const handleCopyText = (text) => {
    navigator.clipboard.writeText(text);
  };

  const handleGlobalClick = useCallback((event) => {
    const target = event.target;
    if (target && target.closest && target.closest('[data-keep-selection]')) {
      return;
    }
    if (highlightedEventId !== null) {
      setHighlightedEventId(null);
    }
  }, [highlightedEventId, setHighlightedEventId]);

  const selectSearchResult = useCallback((res) => navigate(() => {
    const event = searchResultToSnapshotEvent(res);
    if (event) {
      setSelectedEvent(event);
      setHighlightedEventId(event.id);
      if (event.timestamp !== null) {
        setTimelineJump({ time: event.timestamp, ts: Date.now() });
      }
    }
    setActiveTab('preview');
  }), [navigate, setHighlightedEventId, setSelectedEvent, setTimelineJump]);

  const searchSimilarSnapshot = useCallback((id) => {
    if (!isAuthenticated || !Number.isSafeInteger(id) || id <= 0) return;
    navigate(() => {
      setAdvancedSearchParams({ query: '', imageScreenshotId: id, refreshKey: Date.now() });
      setActiveTab('advanced-search');
    });
  }, [isAuthenticated, navigate]);

  const viewUsageSnapshots = useCallback((timestampMs) => navigate(() => {
    if (!Number.isSafeInteger(timestampMs)) return;
    clearSelection();
    setTimelineJump({ time: timestampMs, ts: Date.now() });
    setActiveTab('preview');
  }), [navigate, clearSelection, setTimelineJump]);

  const handleSearchSubmit = ({ query }) => {
    navigate(() => {
      setActiveTab('advanced-search');
      setAdvancedSearchParams({ query, refreshKey: Date.now() });
    });
  };

  return (
    <OverlayCoordinatorProvider value={overlays.value}>
    <DialogVisibilityContext.Provider value={isAuthenticated && initialization.ready}>
    <div
      data-tauri-drag-region
      className="h-screen w-screen text-ide-text overflow-hidden font-sans topbar-acrylic flex flex-col"
      onClickCapture={handleGlobalClick}
    >
      <StartupScreenHandoff ready={overlays.active !== null || (initialization.ready && isAuthenticated)} />
      <TopBar
        darkMode={darkMode}
        setDarkMode={setDarkMode}
        setShowSettings={() => openSettings()}
        showNotifications={showNotifications}
        setShowNotifications={setShowNotifications}
        isMaximized={isMaximized}
        onMinimize={minimize}
        onToggleMaximize={toggleMaximize}
        onHideToTray={hideToTray}
        onSearchSelect={selectSearchResult}
        onSearchSubmit={handleSearchSubmit}
        backendStatus={backendStatus}
        powerSavingSuppressed={monitorPowerSavingSuppressed}
        monitorPaused={monitorPaused}
        handleStartBackend={handleStartBackend}
        handlePauseMonitor={handlePauseMonitor}
        handleResumeMonitor={handleResumeMonitor}
        isAuthenticated={isAuthenticated}
        interfaceLocked={overlays.active !== null || !initialization.ready}
      />

      <div className={`flex-1 min-h-0 flex flex-col overflow-hidden relative ${isMaximized ? '' : 'mx-[3px] mb-[3px] rounded-md'}`}>
        <StorageInitializationOverlay initialization={initialization} />
        <Mask
          modelsNeedDownload={modelsNeedDownload}
          sizeMb={requiredSizeMb}
          download={requiredDownload}
        />

        <AuthMask
          isVisible={initialization.ready && !isAuthenticated}
          onAuthSuccess={handleAuthSuccess}
          authError={authError}
          setAuthError={setAuthError}
        />

        <ErrorWindow
          isVisible={criticalErrors.length > 0}
          errors={criticalErrors}
          logPath={criticalErrorLogPath}
          onRestart={restartApp}
          onExit={exitApp}
        />

        {/* Startup overlays share this content area and the coordinator shows
            one at a time (components/overlay/coordinator.js). The top bar is
            locked while any of them is on screen. */}
        {initialization.ready && <VectorMigrationOverlay />}

        {initialization.ready && isAuthenticated && <HmacMigrationDialog />}
        {initialization.ready && isAuthenticated && <ClipBackfillDialog />}

        <OnboardingOverlay
          onboarding={onboarding}
          required={{
            needDownload: modelsNeedDownload,
            sizeMb: requiredSizeMb,
            progress: requiredDownload.overallProgress,
            error: requiredDownload.modelDownloadError,
            retry: requiredDownload.retryModelDownload,
          }}
        />

        <SecurityOnboardingOverlay enabled={initialization.ready && isAuthenticated} onSessionTimeoutChange={setSessionTimeout} />

        <UpdateModal
          isVisible={updateModalVisible}
          updateInfo={updateInfo}
          downloading={updateDownloading}
          downloadProgress={updateDownloadProgress}
          downloadError={updateDownloadError}
          onDownload={handleDownloadUpdate}
          onOpenDownloads={handleOpenDownloads}
          onLater={handleLater}
          onClose={() => setUpdateModalVisible(false)}
        />

        <AppBoundUpgradePrompt visible={initialization.ready && isAuthenticated && !showSettings} />

        <main className="flex-1 min-h-0 flex flex-col md:flex-row overflow-hidden relative bg-ide-bg">
          <ActivityBar
            activeTab={activeTab}
            setActiveTab={handleTabChange}
            expanded={sidebarExpanded}
            onToggleExpand={() => setSidebarExpanded((prev) => !prev)}
          />

          <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
            {initialization.ready && <>
            <WorkspaceTimelines
              activeTab={activeTab}
              onSelectEvent={(evt) => {
                if (evt?.id === selectedEvent?.id) return;
                navigate(() => {
                  setSelectedEvent(evt);
                  setHighlightedEventId(evt?.id ?? null);
                });
              }}
              onClearHighlight={() => setHighlightedEventId(null)}
              jumpTimestamp={timelineJump}
              highlightedEventId={highlightedEventId}
              refreshKey={timelineRefreshKey}
              sqlPaused={!windowFocused}
              searchState={timelineSearch}
              onSelectSearchResult={selectSearchResult}
            />

            <MainArea
              activeTab={activeTab}
              setActiveTab={handleTabChange}
              selectedImageSrc={selectedImageSrc}
              isLoadingDetails={isLoadingDetails}
              selectedEvent={selectedEvent}
              selectedDetails={selectedDetails}
              lastError={lastError}
              ocrBoxes={ocrBoxes}
              advancedSearchParams={advancedSearchParams}
              historyRevision={timelineRefreshKey}
              isAuthenticated={isAuthenticated}
              onTimelineSearchChange={setTimelineSearch}
              onAdvancedSelect={selectSearchResult}
              onSearchSimilarSnapshot={searchSimilarSnapshot}
              onInspectorBoxClick={(box) => handleCopyText(box.label)}
              onDeleteRecord={async (id) => {
                try {
                  await deleteScreenshot(id);
                  clearSelection();
                  bumpTimelineRefresh();
                } catch (e) {
                  console.error('Failed to delete record', e);
                }
              }}
              onDeleteNearbyRecords={async (timestamp, minutes) => {
                try {
                  const ts = normalizeTimestampToMs(timestamp);
                  if (ts) {
                    await deleteRecordsByTimeRange(minutes, ts);
                  }
                  clearSelection();
                  bumpTimelineRefresh();
                } catch (e) {
                  console.error('Failed to delete nearby records', e);
                }
              }}
              onCopyText={handleCopyText}
              onSnapshotSaved={refreshEditedSnapshot}
              onNavigationGuardChange={handleNavigationGuardChange}
              onViewUsageSnapshots={viewUsageSnapshots}
            />
            </>}
          </div>
        </main>
      </div>

      <NotificationToast
        notifications={toastNotifications}
        onClose={handleToastClose}
      />
      <NotificationPanel
        notifications={notifications}
        onClear={clearNotifications}
        onDismiss={dismissNotification}
        isOpen={showNotifications}
        onClosePanel={() => setShowNotifications(false)}
      />

      <OcrModelRepairCard
        isOpen={showOcrModelRepair}
        onClose={() => setShowOcrModelRepair(false)}
      />
    </div>
    </DialogVisibilityContext.Provider>
    </OverlayCoordinatorProvider>
  );
}

export default App;
