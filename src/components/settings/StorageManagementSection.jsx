import React from 'react';
import { useTranslation } from 'react-i18next';
import { RefreshCw } from 'lucide-react';
import { SettingsButton } from './SettingsControls';
import { SettingsErrorBanner, SettingsSection, SettingsWarningBanner } from './SettingsPrimitives';
import ProcessDetailView from './storage/ProcessDetailView';
import ProcessStorageCard from './storage/ProcessStorageCard';
import StorageDialogs from './storage/StorageDialogs';
import StorageOverviewCard from './storage/StorageOverviewCard';
import StoragePolicyGrid from './storage/StoragePolicyGrid';
import { useStorageManagementController } from './useStorageManagementController';

export default function StorageManagementSection({
  storageSegments,
  totalStorage,
  storage,
  loading,
  refreshing,
  error,
  onRefresh,
  cleanup,
}) {
  const { t } = useTranslation();
  const {
    storageLimit,
    setStorageLimit,
    retentionPeriod,
    setRetentionPeriod,
    isMigrating,
    migrationProgress,
    migrationError,
    migrationCancellation,
    handleCancelMigration,
    isUpdatingStoragePath,
    isMigrationChoiceDialogOpen,
    pendingTargetPath,
    panelView,
    setPanelView,
    processStats,
    processStatsLoading,
    processStatsError,
    selectedProcess,
    processPage,
    processMonthData,
    processMonthLoading,
    processMonthError,
    processThumbMap,
    selectedScreenshotIds,
    deletingTarget,
    pendingDeleteIntent,
    isBackupDialogOpen,
    setIsBackupDialogOpen,
    backupMode,
    setBackupMode,
    deleteQueueStatus,
    groupedMonthItems,
    selectedCountByMonth,
    storageLimitOptions,
    retentionOptions,
    diskInfo,
    currentStoragePath,
    handleRefresh,
    openProcessDetail,
    toggleScreenshotSelection,
    requestSoftDelete,
    handleConfirmSoftDelete,
    handleCancelSoftDelete,
    loadProcessMonthPage,
    handleChangeStoragePath,
    handleCancelMigrationChoice,
    handleApplyStoragePath,
  } = useStorageManagementController({ storage, onRefresh, t });

  const openBackupDialog = (mode) => {
    setBackupMode(mode);
    setIsBackupDialogOpen(true);
  };

  return (
    <div className="flex flex-col gap-6">
      {error && <SettingsErrorBanner>{error}</SettingsErrorBanner>}

      {panelView === 'overview' && (
        <>
          <SettingsSection id="storage-overview" title={t('settings.storageManagement.overview.title')}
            actions={<SettingsButton icon={RefreshCw} loading={refreshing} onClick={handleRefresh}>
              {t('settings.storageManagement.refresh')}
            </SettingsButton>}>
            <StorageOverviewCard storageSegments={storageSegments} totalStorage={totalStorage}
              storage={storage} loading={loading} diskInfo={diskInfo}
              onExportBackup={() => openBackupDialog('export')} onImportBackup={() => openBackupDialog('import')} />
          </SettingsSection>

          <StoragePolicyGrid
            currentStoragePath={currentStoragePath}
            migrationError={migrationError}
            isUpdatingStoragePath={isUpdatingStoragePath}
            isMigrating={isMigrating}
            storageLimit={storageLimit}
            setStorageLimit={setStorageLimit}
            storageLimitOptions={storageLimitOptions}
            retentionPeriod={retentionPeriod}
            setRetentionPeriod={setRetentionPeriod}
            retentionOptions={retentionOptions}
            onChangeStoragePath={handleChangeStoragePath}
          />

          {cleanup}

          <ProcessStorageCard
            deleteQueueStatus={deleteQueueStatus}
            processStats={processStats}
            processStatsLoading={processStatsLoading}
            processStatsError={processStatsError}
            onOpenProcessDetail={openProcessDetail}
          />

          {storageLimit === 'unlimited' && retentionPeriod === 'permanent' && (
            <SettingsWarningBanner title={t('settings.storageManagement.warning.title')}>
              <p>{t('settings.storageManagement.warning.message')}</p>
            </SettingsWarningBanner>
          )}
        </>
      )}

      {panelView === 'process-detail' && (
        <ProcessDetailView
          selectedProcess={selectedProcess}
          processPage={processPage}
          processMonthData={processMonthData}
          processMonthLoading={processMonthLoading}
          processMonthError={processMonthError}
          processThumbMap={processThumbMap}
          selectedScreenshotIds={selectedScreenshotIds}
          deletingTarget={deletingTarget}
          groupedMonthItems={groupedMonthItems}
          selectedCountByMonth={selectedCountByMonth}
          onBack={() => setPanelView('overview')}
          onRequestSoftDelete={requestSoftDelete}
          onToggleScreenshotSelection={toggleScreenshotSelection}
          onLoadProcessMonthPage={loadProcessMonthPage}
        />
      )}

      <StorageDialogs
        pendingDeleteIntent={pendingDeleteIntent}
        deletingTarget={deletingTarget}
        onCancelSoftDelete={handleCancelSoftDelete}
        onConfirmSoftDelete={handleConfirmSoftDelete}
        isMigrating={isMigrating}
        migrationProgress={migrationProgress}
        migrationError={migrationError}
        migrationCancellation={migrationCancellation}
        onCancelMigration={handleCancelMigration}
        isMigrationChoiceDialogOpen={isMigrationChoiceDialogOpen}
        pendingTargetPath={pendingTargetPath}
        onCancelMigrationChoice={handleCancelMigrationChoice}
        onApplyStoragePath={handleApplyStoragePath}
        isBackupDialogOpen={isBackupDialogOpen}
        onCloseBackupDialog={() => setIsBackupDialogOpen(false)}
        backupMode={backupMode}
      />
    </div>
  );
}
