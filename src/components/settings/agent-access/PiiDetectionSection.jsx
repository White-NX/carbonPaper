import React from 'react';
import { useTranslation } from 'react-i18next';
import { SettingsSwitch } from '../SettingsControls';
import { SettingsDisclosure, SettingsRow } from '../SettingsPrimitives';
import { PII_ENTITY_TYPES } from './agentAccessConstants';

export default function PiiDetectionSection({
  piiEnabled, piiEntities, piiMaskLongNumbers, showPiiAdvanced, onPiiToggle, onOpenChange, onPiiEntityToggle, onPiiMaskLongNumbersToggle,
}) {
  const { t } = useTranslation();
  const key = 'settings.ai_embedding.content_filter.pii.';
  return <div className="space-y-2">
    <SettingsRow label={t(key + 'title')} description={t(key + 'description')}
      control={<SettingsSwitch checked={piiEnabled} onChange={onPiiToggle} />} />
    {piiEnabled && <SettingsDisclosure title={t(key + 'entity_types_label')} open={showPiiAdvanced} onOpenChange={onOpenChange}>
      <div className="settings-choices grid gap-x-4 gap-y-2">
        {PII_ENTITY_TYPES.map((type) => <label key={type} className="flex min-w-0 items-start gap-2 text-[13px]">
          <input type="checkbox" checked={Boolean(piiEntities[type])} onChange={() => onPiiEntityToggle(type)}
            className="mt-0.5 h-4 w-4 shrink-0 accent-ide-accent" />
          {t(key + 'entity_types.' + type)}
        </label>)}
      </div>
      <SettingsRow label={t(key + 'long_numbers.title')} description={t(key + 'long_numbers.description')}
        control={<SettingsSwitch checked={piiMaskLongNumbers} onChange={onPiiMaskLongNumbersToggle} />} />
    </SettingsDisclosure>}
  </div>;
}
