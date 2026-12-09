import React from 'react';
import { useTranslation } from 'react-i18next';
import { SettingsSegmentedControl } from '../SettingsControls';
import { SettingsDisclosure, SettingsRow } from '../SettingsPrimitives';
import { CONTENT_FILTER_CATEGORIES, CONTENT_FILTER_LEVELS } from './agentAccessConstants';

const key = 'settings.ai_embedding.content_filter';

export default function ContentFilterSection({ filterLevel, filterEnabled, filterCategories, showAdvanced, onOpenChange, onLevelChange, onCategoryToggle }) {
  const { t } = useTranslation();
  const levels = filterLevel === 'custom' ? [...CONTENT_FILTER_LEVELS, 'custom'] : CONTENT_FILTER_LEVELS;
  return <div className="space-y-2">
    <SettingsRow label={t(key + '.level_label')} description={t(key + '.levels.' + filterLevel + '.description')}
      control={<SettingsSegmentedControl value={filterLevel} columns={levels.length}
        options={levels.map((value) => ({ value, label: t(key + '.levels.' + value + '.title') }))} onChange={onLevelChange} />} />
    <SettingsDisclosure title={t(key + '.advanced_toggle')} open={showAdvanced} onOpenChange={onOpenChange}>
      <div className="settings-choices grid gap-x-4 gap-y-2">
        {CONTENT_FILTER_CATEGORIES.map((category) => <label key={category} className="flex min-w-0 items-start gap-2 text-[13px]">
          <input type="checkbox" checked={filterCategories[category] ?? true} disabled={!filterEnabled}
            onChange={() => onCategoryToggle(category)} className="mt-0.5 h-4 w-4 shrink-0 accent-ide-accent disabled:opacity-50" />
          {t(key + '.categories.' + category)}
        </label>)}
      </div>
    </SettingsDisclosure>
  </div>;
}
