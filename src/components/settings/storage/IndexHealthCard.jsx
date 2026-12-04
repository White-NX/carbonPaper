import React from 'react';
import { useTranslation } from 'react-i18next';
import { RefreshCw } from 'lucide-react';
import { SettingsGroup, SettingsDisclosure, SettingsErrorBanner, SettingsSection } from '../SettingsPrimitives';
import { SettingsButton } from '../SettingsControls';
import { DiagnosticValues } from '../advanced/InferenceCards';

export default function IndexHealthCard({ indexHealth, indexHealthLoading, indexHealthError, indexBacklog, deleteQueuePending, onRefresh, formatIndexCount }) {
  const { t } = useTranslation();
  const key = 'settings.features.management.indexHealth.';
  return <SettingsSection title={t(key + 'label')}
    actions={<SettingsButton icon={RefreshCw} onClick={onRefresh} loading={indexHealthLoading} aria-label={t(key + 'refresh')} />}>
    <SettingsGroup>
    <div className="grid grid-cols-2 gap-4 text-xs">
      <div><p className="text-ide-muted">{t(key + 'screenshots')}</p><p className="mt-1 text-sm font-medium tabular-nums">{formatIndexCount(indexHealth?.screenshots_count)}</p></div>
      <div><p className="text-ide-muted">{t(key + 'indexBacklog')}</p><p className="mt-1 text-sm font-medium tabular-nums">{formatIndexCount(indexBacklog)}</p></div>
    </div>
    {indexHealthError && <div className="mt-3"><SettingsErrorBanner>{indexHealthError}</SettingsErrorBanner></div>}
    <SettingsDisclosure className="mt-3" title={t('settings.details.diagnostics')}>
      <DiagnosticValues rows={[
        [t(key + 'ocrRows'), formatIndexCount(indexHealth?.ocr_rows_count)],
        [t(key + 'vectorRows'), formatIndexCount(indexHealth?.vector_rows_count)],
        [t(key + 'deleteQueue'), formatIndexCount(deleteQueuePending)],
        [t(key + 'smartPending'), formatIndexCount(indexHealth?.smart_cluster_pending_count)],
      ]} />
    </SettingsDisclosure>
    </SettingsGroup>
  </SettingsSection>;
}
