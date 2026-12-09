import React from 'react';
import { useTranslation } from 'react-i18next';
import FeatureModeCard from './organize/FeatureModeCard';
import { FEATURE_MODE_OPTIONS, getFeatureMode } from './organize/featureModes';
import { SettingsErrorBanner, SettingsSection, SettingsStatus } from './SettingsPrimitives';
import SmartClusterCard from './organize/SmartClusterCard';
import BackgroundSchedulingCard from './organize/BackgroundSchedulingCard';
import { useFeaturesController } from './useFeaturesController';
import { BackgroundSchedulerCard } from './advanced/InferenceCards';

export default function FeaturesSection({ scheduler }) {
  const { t } = useTranslation();
  const {
    config,
    loading,
    featureSaving,
    featureError,
    customControlsOpen,
    setCustomControlsOpen,
    scModelAvailable,
    scStatus,
    scDownloading,
    scDownloadLog,
    scDownloadError,
    handleFeatureModeChange,
    handleCustomFeatureToggle,
    handleBackgroundTimingChange,
    backgroundTimingSaving,
    backgroundTimingError,
    handleDownloadReranker,
    handleDrainNow,
    handleRescanAll,
    featureMode,
    featureModeOptions,
    selectedFeatureMode,
  } = useFeaturesController({
    t,
    featureModeDefinitions: FEATURE_MODE_OPTIONS,
    getFeatureMode,
  });

  return (
    <div className="space-y-6">
      {featureError && <SettingsErrorBanner>{featureError}</SettingsErrorBanner>}
      <SettingsSection id="background-access" title={t('settings.advanced.background_processing.title')}>
        {config && <BackgroundSchedulingCard value={config.background_scheduling_mode || 'auto'} saving={backgroundTimingSaving}
          error={backgroundTimingError} onChange={handleBackgroundTimingChange} />}
        <BackgroundSchedulerCard enabled={scheduler.enabled} saving={scheduler.saving}
          status={scheduler.status} onChange={scheduler.setEnabled} onRefresh={scheduler.refresh} />
      </SettingsSection>
      {loading && <SettingsStatus>{t('settings.features.loading')}</SettingsStatus>}
      {config && <SettingsSection title={t('settings.features.management.title')}>
        <div className="space-y-3">
          <FeatureModeCard
            disabled={featureSaving}
            config={config}
            featureMode={featureMode}
            featureModeOptions={featureModeOptions}
            selectedFeatureMode={selectedFeatureMode}
            customControlsOpen={customControlsOpen}
            scModelAvailable={scModelAvailable}
            onFeatureModeChange={handleFeatureModeChange}
            onCustomFeatureToggle={handleCustomFeatureToggle}
            onToggleCustomControls={() => setCustomControlsOpen((open) => !open)}
          />

          <SmartClusterCard
            config={config}
            scModelAvailable={scModelAvailable}
            scStatus={scStatus}
            scDownloading={scDownloading}
            scDownloadLog={scDownloadLog}
            scDownloadError={scDownloadError}
            onDownloadReranker={handleDownloadReranker}
            onDrainNow={handleDrainNow}
            onRescanAll={handleRescanAll}
          />
        </div>
      </SettingsSection>}
    </div>
  );
}
