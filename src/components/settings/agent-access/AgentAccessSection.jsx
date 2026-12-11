import React from 'react';
import { useTranslation } from 'react-i18next';
import { useAiEmbeddingController } from '../useAiEmbeddingController';
import AgentAccessDialogs from './AgentAccessDialogs';
import { SettingsDivider, SettingsGroup, SettingsSection, SettingsStatus } from '../SettingsPrimitives';
import McpServiceCard from './McpServiceCard';
import UnattendedCredentialsCard from './UnattendedCredentialsCard';
import ContentFilterSection from './ContentFilterSection';
import FilterModeSection from './FilterModeSection';
import PiiDetectionSection from './PiiDetectionSection';

export default function AgentAccessSection() {
  const { t } = useTranslation();
  const {
    enabled,
    port,
    running,
    mode,
    loading,
    restoreLoading,
    error,
    privacyFilterAvailable,
    handleRetryPrivacyDictionaries,
    showPrivacyDialog,
    setShowPrivacyDialog,
    confirmText,
    setConfirmText,
    tokenCopied,
    agentPromptCopied,
    diagnosticsCopied,
    agentVariant,
    agentSkill,
    smokeTestLoading,
    smokeTestReport,
    mcpOperationLoading,
    showResetConfirm,
    setShowResetConfirm,
    filterEnabled,
    filterCategories,
    filterMode,
    showAdvanced,
    setShowAdvanced,
    piiEnabled,
    piiEntities,
    piiMaskLongNumbers,
    showPiiAdvanced,
    setShowPiiAdvanced,
    CONFIRM_TEXT,
    startMcpService,
    handleToggle,
    handleConfirmEnable,
    handleResetToken,
    requestResetToken,
    filterLevel,
    handleLevelChange,
    handleCategoryToggle,
    handleFilterModeChange,
    handlePiiToggle,
    handlePiiEntityToggle,
    handlePiiMaskLongNumbersToggle,
    handleCopyCurrentToken,
    handleAgentVariantChange,
    handleCopyAgentSetupPrompt,
    handleCopyAgentDiagnostics,
    handleRunMcpSmokeTest,
    shouldShowStartButton,
    statusBadge,
    statusMessage,
  } = useAiEmbeddingController({ t });

  return (
    <div className="space-y-6">
      <SettingsSection id="agent-access" title={t('settings.ai_embedding.connectionSection')}>
        {loading ? <SettingsStatus>{t('settings.features.loading')}</SettingsStatus> : <McpServiceCard
        enabled={enabled}
        port={port}
        running={running}
        mode={mode}
        restoreLoading={restoreLoading}
        error={error}
        privacyFilterAvailable={privacyFilterAvailable}
        onRetryPrivacyDictionaries={handleRetryPrivacyDictionaries}
        tokenCopied={tokenCopied}
        agentPromptCopied={agentPromptCopied}
        diagnosticsCopied={diagnosticsCopied}
        agentVariant={agentVariant}
        agentSkill={agentSkill}
        smokeTestLoading={smokeTestLoading}
        smokeTestReport={smokeTestReport}
        mcpOperationLoading={mcpOperationLoading}
        shouldShowStartButton={shouldShowStartButton}
        statusBadge={statusBadge}
        statusMessage={statusMessage}
        onStartService={startMcpService}
        onToggle={handleToggle}
        onRequestResetToken={requestResetToken}
        onCopyCurrentToken={handleCopyCurrentToken}
        onAgentVariantChange={handleAgentVariantChange}
        onCopyAgentSetupPrompt={handleCopyAgentSetupPrompt}
        onCopyAgentDiagnostics={handleCopyAgentDiagnostics}
        onRunSmokeTest={handleRunMcpSmokeTest}
        />}
      </SettingsSection>

      <UnattendedCredentialsCard />

      {enabled && <SettingsSection id="content-filter" title={t('settings.ai_embedding.content_filter.title')}>
        <SettingsGroup>
          <ContentFilterSection filterLevel={filterLevel} filterEnabled={filterEnabled} filterCategories={filterCategories}
            showAdvanced={showAdvanced} onOpenChange={setShowAdvanced} onLevelChange={handleLevelChange} onCategoryToggle={handleCategoryToggle} />
          {(filterEnabled || piiEnabled) && <><SettingsDivider /><FilterModeSection filterMode={filterMode} onFilterModeChange={handleFilterModeChange} /></>}
          <SettingsDivider />
          <PiiDetectionSection piiEnabled={piiEnabled} piiEntities={piiEntities} piiMaskLongNumbers={piiMaskLongNumbers}
            showPiiAdvanced={showPiiAdvanced} onOpenChange={setShowPiiAdvanced}
            onPiiToggle={handlePiiToggle} onPiiEntityToggle={handlePiiEntityToggle} onPiiMaskLongNumbersToggle={handlePiiMaskLongNumbersToggle} />
        </SettingsGroup>
      </SettingsSection>}

      <AgentAccessDialogs
        showPrivacyDialog={showPrivacyDialog}
        onClosePrivacyDialog={() => setShowPrivacyDialog(false)}
        confirmText={confirmText}
        onConfirmTextChange={setConfirmText}
        confirmTextExpected={CONFIRM_TEXT}
        onConfirmEnable={handleConfirmEnable}
        showResetConfirm={mode === 'interactive' && showResetConfirm}
        onCloseResetConfirm={() => setShowResetConfirm(false)}
        onResetToken={handleResetToken}
      />
    </div>
  );
}
