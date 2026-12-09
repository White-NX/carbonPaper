import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { getRecapSettings, getRecapUsage, recapErrorKey, saveRecapSettings } from '../../lib/recap_api';
import { openSettingsWindow } from '../../lib/settings_api';
import { useSettingsActive, useSettingsActivity, useSettingsWindowActivity } from './SettingsActivityContext';
import { SettingsButton, SettingsSwitch } from './SettingsControls';
import { SettingsDisclosure, SettingsDivider, SettingsErrorBanner, SettingsGroup, SettingsLink, SettingsRow, SettingsSection, SettingsStatus } from './SettingsPrimitives';
import { useAiModelSettings } from '../../hooks/useAiModelSettings';
import ModelSetupNotice from '../ui/ModelSetupNotice';
import SearchableSelect from '../ui/SearchableSelect';
import RecapBudget, { invalidBudget, recapSettingsInputClass as inputClass } from './RecapBudget';

const sameSettings = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const invalidScreening = ({ screening }) => {
  if (!screening.enabled) return false;
  try {
    const url = new URL(screening.base_url);
    return !['http:', 'https:'].includes(url.protocol) || !screening.model.trim() || screening.model.length > 200 || screening.base_url.length > 512 || (screening.api_key?.length || 0) > 2048;
  } catch { return true; }
};

// Apply server normalization (including clearing saved keys) without replacing newer edits.
function reconcileSettings(current, submitted, saved) {
  const merge = (current, submitted, saved) => {
    const next = { ...saved };
    for (const key of new Set([...Object.keys(current), ...Object.keys(submitted)])) {
      if (current[key] === submitted[key]) continue;
      if (key in current) next[key] = current[key];
      else delete next[key];
    }
    return next;
  };
  return { ...merge(current, submitted, saved), screening: merge(current.screening, submitted.screening, saved.screening) };
}

export default function RecapSection() {
  const { t } = useTranslation();
  const active = useSettingsActive();
  const { enabled } = useSettingsWindowActivity();
  const models = useAiModelSettings({ active, enabled });
  const [saved, setSaved] = useState(null);
  const [draft, setDraft] = useState(null);
  const [usage, setUsage] = useState(undefined);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const dirty = Boolean(draft && !sameSettings(draft, saved));
  const dirtyRef = useRef(dirty);
  dirtyRef.current = dirty;
  const draftRef = useRef(null);
  const savedRef = useRef(null);
  const savingRef = useRef(false);
  const pendingSave = useRef(null);
  const epoch = useRef(0);
  const readSequence = useRef(0);
  const usageReadSequence = useRef(0);
  const providers = models.settings?.providers ?? [];
  const missingModels = Boolean(models.settings) && providers.length === 0;
  const gated = providers.length === 0;
  useEffect(() => () => { epoch.current += 1; }, []);
  useSettingsActivity('daily-recap', { dirty, busy });
  useEffect(() => {
    if (!enabled) {
      epoch.current += 1;
      draftRef.current = savedRef.current = pendingSave.current = null;
      savingRef.current = dirtyRef.current = false;
      setSaved(null); setDraft(null); setUsage(undefined); setError(''); setBusy(false);
    }
  }, [enabled]);
  const load = useCallback(async () => {
    const token = epoch.current;
    const request = ++readSequence.current;
    const usageRequest = ++usageReadSequence.current;
    // Usage is optional and cannot delay displaying or editing settings.
    getRecapUsage().then((usage) => {
      if (token === epoch.current && usageRequest === usageReadSequence.current) setUsage(usage);
    }).catch(() => {
      if (token === epoch.current && usageRequest === usageReadSequence.current) setUsage(null);
    });
    try {
      const settings = await getRecapSettings();
      if (token !== epoch.current || request !== readSequence.current) return;
      if (!dirtyRef.current && !savingRef.current) { savedRef.current = draftRef.current = settings; setSaved(settings); setDraft(settings); }
      setError('');
    } catch (cause) { if (token === epoch.current && request === readSequence.current) setError(String(cause)); }
  }, []);
  useEffect(() => {
    if (!active) return undefined;
    load();
    return undefined;
  }, [active, load]);
  const save = async (next = draftRef.current) => {
    if (!enabled || !next || !savedRef.current) return;
    // Local recap search can be changed even when generation settings are gated.
    const settings = gated ? { ...savedRef.current, semantic_search_enabled: next.semantic_search_enabled } : next;
    if (invalidBudget(settings) || invalidScreening(settings)) return;
    pendingSave.current = settings;
    if (savingRef.current) return;
    const token = epoch.current;
    savingRef.current = true;
    setBusy(true); setError('');
    try {
      while (pendingSave.current) {
        const submitted = pendingSave.current;
        pendingSave.current = null;
        if (sameSettings(submitted, savedRef.current)) continue;
        readSequence.current += 1;
        const next = await saveRecapSettings(submitted);
        if (token !== epoch.current) return;
        readSequence.current += 1;
        savedRef.current = next;
        draftRef.current = reconcileSettings(draftRef.current, submitted, next);
        if (pendingSave.current) pendingSave.current = reconcileSettings(pendingSave.current, submitted, next);
        dirtyRef.current = !sameSettings(draftRef.current, next);
        setSaved(next); setDraft(draftRef.current);
      }
    } catch (cause) {
      if (token === epoch.current) { pendingSave.current = null; setError(String(cause)); }
    } finally {
      if (token === epoch.current) { savingRef.current = false; setBusy(false); }
    }
  };
  const updatePatch = (patch, commit = true) => {
    const next = { ...draftRef.current, ...patch };
    draftRef.current = next;
    dirtyRef.current = !sameSettings(next, savedRef.current);
    setDraft(next); setError('');
    if (commit) save(next);
  };
  const update = (key, value, commit = true) => updatePatch({ [key]: value }, commit);
  const screen = (key, value, commit = true) => update('screening', { ...draftRef.current.screening, [key]: value }, commit);
  const commitInput = { onBlur: () => save(), onKeyDown: (event) => { if (event.key === 'Enter') event.currentTarget.blur(); } };
  return <SettingsSection id="daily-recap" title={t('recap.title')}>
    {error && <SettingsErrorBanner>{t(recapErrorKey(error))}<SettingsButton disabled={busy} onClick={() => draft ? save() : load()}>{t('common.retry')}</SettingsButton></SettingsErrorBanner>}
    {missingModels && <ModelSetupNotice>{t('recap.settings.modelRequired')}</ModelSetupNotice>}
    {models.settingsError && gated && !missingModels && <SettingsErrorBanner>
      {t('settings.modelsRequired.readFailed')} <SettingsButton onClick={models.reloadSettings}>{t('common.retry')}</SettingsButton>
    </SettingsErrorBanner>}
    {draft && !models.settings && !models.settingsError && <SettingsStatus>{t('settings.modelsRequired.loading')}</SettingsStatus>}
    {!draft ? <SettingsStatus>{t('recap.loading')}</SettingsStatus> : <>
      <SettingsGroup aria-label={t('recap.settings.title')}>
        <fieldset className={gated ? 'min-w-0 opacity-50' : 'min-w-0'} disabled={gated} inert={gated ? '' : undefined} aria-disabled={gated || undefined}>
          <SettingsRow label={t('recap.settings.enabled')} description={t('recap.settings.description')}
            control={<SettingsSwitch checked={draft.enabled} disabled={gated} onChange={(value) => update('enabled', value)} />} />
          <SettingsDivider />
          <SettingsRow label={t('recap.settings.provider')} related={!gated && <SettingsLink onClick={() => openSettingsWindow('ai', 'ai-providers')
            .catch((cause) => setError(String(cause)))}>{t('recap.settings.manageModels')}</SettingsLink>}
            control={<SearchableSelect value={draft.provider_id || ''} label={t('recap.settings.provider')} disabled={gated || !active}
              searchLabel={t('settings.ai.models.search_providers')} emptyLabel={t('settings.ai.models.no_matches')}
              narrowLabel={t('settings.ai.models.narrow_search')} className="max-w-56"
              onChange={(value) => update('provider_id', value || null)} options={[
                { value: '', label: t('recap.settings.defaultProvider') },
                ...providers.map((provider) => ({ value: provider.id, label: provider.name, description: provider.model })),
                ...(draft.provider_id && !providers.some((p) => p.id === draft.provider_id) ? [{ value: draft.provider_id, label: t('recap.settings.missingProvider'), disabled: true }] : []),
              ]} />} />
        {(!gated || models.settings) && <>
        <SettingsDivider />
        <RecapBudget draft={draft} saved={saved} usage={usage} busy={busy} disabled={gated} onCommit={updatePatch} />
        </>}
        {!gated && <>
        <SettingsDivider />
        <SettingsDisclosure title={t('recap.settings.screeningConfig')}>
          <SettingsRow label={t('recap.settings.screening')} description={t('recap.settings.screeningHint')}
            control={<SettingsSwitch checked={draft.screening.enabled} onChange={(value) => screen('enabled', value)} />} />
          {draft.screening.enabled && <div className="space-y-3">
            <label className="block space-y-2 text-xs"><span>{t('recap.settings.endpoint')}</span><input className={inputClass} type="url" required value={draft.screening.base_url} {...commitInput} onChange={(event) => screen('base_url', event.target.value, false)} /></label>
            <label className="block space-y-2 text-xs"><span>{t('recap.settings.model')}</span><input className={inputClass} required value={draft.screening.model} {...commitInput} onChange={(event) => screen('model', event.target.value, false)} /></label>
            <label className="block space-y-2 text-xs"><span>{t('recap.settings.apiKey')}</span><input className={inputClass} type="password" autoComplete="off" value={draft.screening.api_key ?? ''} {...commitInput}
              placeholder={t(draft.screening.has_api_key ? 'recap.settings.keySaved' : 'recap.settings.keyPlaceholder')}
              onChange={(event) => { const screening = { ...draftRef.current.screening }; if (event.target.value) screening.api_key = event.target.value; else delete screening.api_key; update('screening', screening, false); }} /></label>
            {invalidScreening(draft) && <SettingsStatus tone="error">{t('recap.errors.RECAP_INVALID_SETTINGS')}</SettingsStatus>}
          </div>}
        </SettingsDisclosure>
        </>}
        </fieldset>
        {!gated && <>
          <SettingsDivider />
          <SettingsDisclosure title={t('recap.settings.generationTiming')}>
            <p className="text-[13px] text-ide-muted">{t('recap.settings.scheduleHelp')}</p>
            <SettingsLink onClick={() => openSettingsWindow('organize', 'background-access').catch((cause) => setError(String(cause)))}>
              {t('recap.settings.manageBackground')}
            </SettingsLink>
          </SettingsDisclosure>
        </>}
      </SettingsGroup>
      <SettingsGroup><SettingsRow label={t('recap.settings.semanticSearch')} description={t('recap.settings.semanticSearchHint')}
        control={<SettingsSwitch checked={draft.semantic_search_enabled ?? true} onChange={(value) => update('semantic_search_enabled', value)} />} /></SettingsGroup>
    </>}
  </SettingsSection>;
}
