import React from 'react';
import { useTranslation } from 'react-i18next';
import { SettingsSelect } from '../SettingsControls';
import { SettingsRow } from '../SettingsPrimitives';
import { CONTENT_FILTER_MODES } from './agentAccessConstants';

export default function FilterModeSection({ filterMode, onFilterModeChange }) {
  const { t } = useTranslation();
  const key = 'settings.ai_embedding.content_filter.filter_mode.';
  const options = CONTENT_FILTER_MODES.map((value) => ({ value, label: t(key + value + '.title') }));
  return <SettingsRow label={t(key + 'label')} description={t(key + filterMode + '.description')}
    control={<SettingsSelect value={filterMode} options={options} onChange={onFilterModeChange} />} />;
}
