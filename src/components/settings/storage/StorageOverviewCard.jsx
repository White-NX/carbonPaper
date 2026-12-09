import React from 'react';
import { useTranslation } from 'react-i18next';
import { FileDown, FileUp } from 'lucide-react';
import { formatBytes, formatTimestamp } from '../analysisUtils';
import { SettingsCard } from '../SettingsPrimitives';
import { SettingsButton } from '../SettingsControls';
import StorageRingChart from './StorageRingChart';

export default function StorageOverviewCard({
  storageSegments,
  totalStorage,
  storage,
  loading,
  diskInfo,
  onExportBackup,
  onImportBackup,
}) {
  const { t } = useTranslation();

  return (
    <SettingsCard padding="p-6">
      <div className="settings-storage-overview flex items-center gap-8">
        <div className="flex-shrink-0">
          <StorageRingChart
            totalDiskUsed={diskInfo.usedSize}
            totalDiskSize={diskInfo.totalSize}
            appUsedBytes={totalStorage}
            loading={loading}
          />
        </div>

        <div className="min-w-0 w-full flex-1 space-y-4">
          <div className="space-y-2">
            <div className="flex items-center gap-3">
              <div className="w-3 h-3 rounded-full bg-gradient-to-r from-purple-500 to-purple-400" />
              <span className="text-sm text-ide-muted">{t('settings.storageManagement.overview.disk_used')}</span>
              <span className="text-sm font-medium ml-auto">{formatBytes(diskInfo.usedSize)}</span>
            </div>
            <div className="flex items-center gap-3">
              <div className="w-3 h-3 rounded-full bg-gradient-to-r from-blue-500 to-blue-400" />
              <span className="text-sm text-ide-muted">{t('settings.storageManagement.overview.program_used')}</span>
              <span className="text-sm font-medium ml-auto">{formatBytes(totalStorage)}</span>
            </div>
          </div>

          <div className="grid grid-cols-2 gap-2 pt-2 border-t border-ide-border/50">
            {storageSegments.map((segment) => {
              const Icon = segment.icon;
              return (
                <div key={segment.key} className="flex items-center gap-2 text-xs">
                  <Icon className="w-3.5 h-3.5 text-ide-muted" />
                  <span className="text-ide-muted">{segment.label}</span>
                  <span className="ml-auto font-medium">{formatBytes(segment.bytes)}</span>
                </div>
              );
            })}
          </div>

          <div className="text-[11px] text-ide-muted pt-2">
            {t('settings.storageManagement.last_updated', { time: storage?.cached_at_ms ? formatTimestamp(storage.cached_at_ms) : '--' })}
          </div>

          <div className="flex flex-wrap gap-2 pt-2">
            <SettingsButton icon={FileDown} onClick={onExportBackup}>
              {t('settings.storageManagement.backup.export')}
            </SettingsButton>
            <SettingsButton icon={FileUp} onClick={onImportBackup}>
              {t('settings.storageManagement.backup.import')}
            </SettingsButton>
          </div>
        </div>
      </div>
    </SettingsCard>
  );
}
