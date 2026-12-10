import React from 'react';
import { useTranslation } from 'react-i18next';
import { RefreshCw } from 'lucide-react';
import { Banner } from '../../ui/Banner';
import { SettingsButton, SettingsSwitch } from '../SettingsControls';
import { SettingsDivider, SettingsGroup, SettingsRow } from '../SettingsPrimitives';
import AccessTokenRow from './AccessTokenRow';
import AgentSetupRow from './AgentSetupRow';
import ConnectionInfoRow from './ConnectionInfoRow';
import McpSmokeTestRow from './McpSmokeTestRow';

export default function McpServiceCard({
  enabled,
  port,
  running,
  mode,
  restoreLoading,
  error,
  privacyFilterAvailable,
  onRetryPrivacyDictionaries,
  tokenCopied,
  agentPromptCopied,
  diagnosticsCopied,
  agentVariant,
  agentSkill,
  smokeTestLoading,
  smokeTestReport,
  mcpOperationLoading,
  shouldShowStartButton,
  statusBadge,
  statusMessage,
  onStartService,
  onToggle,
  onRequestResetToken,
  onCopyCurrentToken,
  onAgentVariantChange,
  onCopyAgentSetupPrompt,
  onCopyAgentDiagnostics,
  onRunSmokeTest,
}) {
  const { t } = useTranslation();

  return (
    <SettingsGroup className="space-y-3">
      <SettingsRow label={t('settings.ai_embedding.enable_label')} description={statusMessage}
        control={<SettingsSwitch checked={enabled} onChange={onToggle} disabled={mcpOperationLoading} />}>
        {(enabled || shouldShowStartButton) && <div className="flex flex-wrap items-center gap-2">
          {enabled && <span className={'text-xs ' + statusBadge.className}>{statusBadge.label}</span>}
          {shouldShowStartButton && <SettingsButton icon={RefreshCw} loading={restoreLoading}
            disabled={mcpOperationLoading} onClick={() => onStartService({ auto: false })}>{t('settings.ai_embedding.start_button')}</SettingsButton>}
        </div>}
      </SettingsRow>

      {error && <Banner tone="error">{error}</Banner>}
      {privacyFilterAvailable === false && (
        <Banner tone="error" action={<SettingsButton icon={RefreshCw} disabled={mcpOperationLoading}
          onClick={onRetryPrivacyDictionaries}>{t('settings.ai_embedding.content_filter.retry')}</SettingsButton>}>
          {t('settings.ai_embedding.content_filter.unavailable')}
        </Banner>
      )}

      {enabled && mode === 'interactive' && (
        <>
          <SettingsDivider />
          <AccessTokenRow
            tokenCopied={tokenCopied}
            actionLoading={mcpOperationLoading}
            onCopyCurrentToken={onCopyCurrentToken}
            onRequestResetToken={onRequestResetToken}
          />
        </>
      )}

      {enabled && mode === 'interactive' && (
        <>
          <SettingsDivider />
          <McpSmokeTestRow
            loading={smokeTestLoading}
            disabled={mcpOperationLoading}
            report={smokeTestReport}
            onRun={onRunSmokeTest}
          />
        </>
      )}

      {enabled && (
        <>
          <SettingsDivider />
          <AgentSetupRow
            port={port}
            mode={mode}
            agentSkill={agentSkill}
            agentVariant={agentVariant}
            agentPromptCopied={agentPromptCopied}
            diagnosticsCopied={diagnosticsCopied}
            onAgentVariantChange={onAgentVariantChange}
            onCopyAgentSetupPrompt={onCopyAgentSetupPrompt}
            onCopyDiagnostics={onCopyAgentDiagnostics}
          />
        </>
      )}

      {enabled && running && (
        <>
          <SettingsDivider />
          <ConnectionInfoRow port={port} mode={mode} />
        </>
      )}

    </SettingsGroup>
  );
}
