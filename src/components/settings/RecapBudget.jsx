import React, { useId, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { SettingsButton } from './SettingsControls';
import { SettingsDisclosure, SettingsStatus } from './SettingsPrimitives';
import { useSettingsActivity } from './SettingsActivityContext';

const fields = [
  ['daily', [
    ['daily_input_tokens', 1000, 10000000], ['daily_output_tokens', 1000, 1000000], ['screening_input_tokens', 1000, 20000000],
  ]],
  ['batch', [['batch_input_tokens', 4000, 1000000], ['batch_output_tokens', 1000, 64000]]],
  ['requests', [['request_output_tokens', 1000, 64000], ['answer_tokens', 512, 16000], ['evidence_rounds', 1, 24], ['mainline_reserve_percent', 0, 50]]],
];
const limits = fields.flatMap(([, group]) => group);
const presets = [
  ['economy', 216000, 192000], ['balanced', 432000, 384000], ['ample', 864000, 768000],
];
export const recapSettingsInputClass = 'w-full min-w-0 rounded-lg border border-ide-border bg-ide-panel px-3 py-2 text-sm disabled:opacity-50';

export function invalidBudget(settings) {
  return limits.some(([key, min, max]) => !Number.isInteger(settings[key]) || settings[key] < min || settings[key] > max)
    || settings.daily_input_tokens < settings.batch_input_tokens || settings.daily_output_tokens < settings.batch_output_tokens;
}

function BudgetUsage({ saved, usage, screening, format }) {
  const { t } = useTranslation();
  if (usage === null) return <SettingsStatus>{t('recap.settings.usageUnavailable')}</SettingsStatus>;
  if (!usage || !saved) return null;
  const values = [
    ['input', usage.input_tokens, saved.daily_input_tokens],
    ['output', usage.output_tokens, saved.daily_output_tokens],
    ...(screening ? [['screening', usage.screening_input_tokens, saved.screening_input_tokens]] : []),
  ];
  return <div className="space-y-2 rounded-lg bg-ide-bg p-3">
    <div className="flex items-baseline justify-between gap-2 text-xs">
      <p className="font-semibold">{t('recap.settings.usageTitle')}</p><span className="text-ide-muted">{t('recap.settings.tokens')}</span>
    </div>
    <div className="settings-choices grid gap-x-4 gap-y-2">
      {values.map(([key, used, limit]) => <div key={key} className="min-w-0">
        <p className="flex flex-wrap justify-between gap-x-1 text-xs tabular-nums">
          <span>{t(`recap.settings.usageLabels.${key}`)}</span><span>{format(used)} <span className="text-ide-muted">/ {format(limit)}</span></span>
        </p>
        <meter className="recap-budget-meter mt-1 block h-1.5 w-full" max={limit} value={Math.min(limit, used)}
          aria-label={t(`recap.settings.usageLabels.${key}`)} aria-valuetext={t('recap.settings.capUsage', { used: format(used), limit: format(limit) })} />
      </div>)}
    </div>
    {values.slice(0, 2).some(([, used, limit]) => used >= limit) && <SettingsStatus tone="warning">{t('recap.settings.usageReached')}</SettingsStatus>}
    {usage.unconfirmed_requests > 0 && <SettingsStatus tone="warning">{t('recap.settings.unconfirmedUsage', {
      input: format(usage.unconfirmed_input_tokens), output: format(usage.unconfirmed_output_tokens),
      screening: format(usage.unconfirmed_screening_input_tokens), count: usage.unconfirmed_requests,
    })}</SettingsStatus>}
  </div>;
}

export default function RecapBudget({ draft, saved, usage, busy, disabled, onCommit }) {
  const { t, i18n } = useTranslation();
  const id = useId();
  const [editing, setEditing] = useState(null);
  const [candidate, setCandidate] = useState(null);
  const [sliding, setSliding] = useState(null);
  const [expanded, setExpanded] = useState(false);
  const [problem, setProblem] = useState(null);
  const pointer = useRef(false);
  const presetIndex = presets.findIndex(([, input, output]) => input === saved?.daily_input_tokens && output === saved?.daily_output_tokens);
  const index = sliding ?? (presetIndex === -1 ? candidate : presetIndex);
  const isCustom = presetIndex === -1;
  const fieldsChanged = Boolean(editing && Object.keys(editing).some((key) => editing[key] !== draft[key]));
  const values = editing ? { ...draft, ...editing } : draft;
  const format = (value) => new Intl.NumberFormat(i18n?.language).format(Number(value ?? 0));
  useSettingsActivity('recap-budget', { dirty: fieldsChanged });
  useLayoutEffect(() => {
    if (expanded && problem?.field) document.getElementById(id + problem.field)?.focus();
  }, [expanded, id, problem]);

  const applyPreset = (next) => {
    setSliding(null);
    if (busy || disabled) return;
    if (fieldsChanged) {
      setExpanded(true);
      setProblem({ message: 'recap.settings.pendingBudgetEdit' });
      return;
    }
    const [, input, output] = presets[next];
    if (input === draft.daily_input_tokens && output === draft.daily_output_tokens) return;
    const field = input < draft.batch_input_tokens ? 'batch_input_tokens'
      : output < draft.batch_output_tokens ? 'batch_output_tokens' : null;
    if (field) {
      setExpanded(true);
      setProblem({ field, message: 'recap.settings.presetConflict' });
      return;
    }
    setProblem(null);
    setCandidate(null);
    onCommit({ daily_input_tokens: input, daily_output_tokens: output });
  };
  const choose = (next) => {
    setSliding(null);
    if (isCustom) setCandidate(next);
    else applyPreset(next);
  };
  const submit = (event) => {
    event.preventDefault();
    if (!fieldsChanged || busy || disabled) return;
    if (invalidBudget(values)) {
      const field = limits.find(([key, min, max]) => !Number.isInteger(values[key]) || values[key] < min || values[key] > max)?.[0]
        ?? (values.daily_input_tokens < values.batch_input_tokens ? 'daily_input_tokens' : 'daily_output_tokens');
      setProblem({ field, message: 'recap.errors.RECAP_INVALID_SETTINGS' });
      return;
    }
    onCommit(editing);
    setEditing(null);
    setProblem(null);
  };
  const focusedPreset = index === null ? null : presets[index];
  return <div className="space-y-3">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <p id={id + '-label'} className="font-medium">{t('recap.settings.dailyBudget')}</p>
      {isCustom && <div className="flex items-center gap-2 text-xs">
        <span className="font-medium text-ide-accent">{t('recap.settings.customBudget')}</span>
        {candidate === null && <SettingsButton size="xs" variant="ghost" disabled={busy || disabled}
          onClick={() => setCandidate(1)}>{t('recap.settings.choosePreset')}</SettingsButton>}
      </div>}
    </div>
    {focusedPreset && <div className="space-y-1">
      <input type="range" min="0" max="2" step="1" value={index} disabled={busy || disabled}
        className="recap-budget-slider h-6 w-full cursor-pointer accent-ide-accent disabled:cursor-default"
        style={{ '--recap-budget-position': index * 50 + '%' }}
        aria-labelledby={id + '-label'} aria-describedby={id + '-tier'}
        aria-valuetext={t(`recap.settings.presets.${focusedPreset[0]}.name`)}
        onPointerDown={() => { pointer.current = true; }}
        onChange={(event) => {
          const next = Number(event.currentTarget.value);
          if (pointer.current) setSliding(next);
          else choose(next);
        }}
        onPointerUp={(event) => { pointer.current = false; choose(Number(event.currentTarget.value)); }}
        onPointerCancel={() => { pointer.current = false; setSliding(null); }} />
      <div className="grid grid-cols-3 text-xs">
        {presets.map(([key], step) => <button key={key} type="button" tabIndex={-1} aria-pressed={index === step}
          disabled={busy || disabled} className={['justify-self-start', 'justify-self-center', 'justify-self-end'][step] +
            (index === step ? ' rounded px-1 font-semibold text-ide-accent' : ' rounded px-1 text-ide-muted hover:bg-ide-hover')}
          onClick={() => choose(step)}>{t(`recap.settings.presets.${key}.name`)}</button>)}
      </div>
      <p id={id + '-tier'} className="text-center text-[13px] text-ide-muted">{t(`recap.settings.presets.${focusedPreset[0]}.description`)}</p>
      {isCustom && <div className="space-y-2 text-right">
        <p className="text-xs text-ide-muted">{t('recap.settings.presetPreview', { input: format(focusedPreset[1]), output: format(focusedPreset[2]) })}</p>
        <div className="flex justify-end gap-2">
          <SettingsButton disabled={disabled || busy} onClick={() => { setCandidate(null); setProblem(null); }}>{t('common.cancel')}</SettingsButton>
          <SettingsButton variant="primary" disabled={disabled || busy} onClick={() => applyPreset(candidate)}>{t('recap.settings.applyPreset')}</SettingsButton>
        </div>
      </div>}
    </div>}
    <BudgetUsage saved={saved} usage={usage} screening={draft.screening.enabled} format={format} />
    {problem && <SettingsStatus tone="error">{t(problem.message)}</SettingsStatus>}
    <SettingsDisclosure title={t('recap.settings.advancedBudget')} open={expanded} onOpenChange={setExpanded}>
      <form onSubmit={submit} noValidate className="space-y-3">
        {fields.map(([group, items]) => <fieldset className="min-w-0" key={group} disabled={disabled}>
          <legend className="mb-1 text-xs font-semibold">{t(`recap.settings.budgetGroups.${group}`)}</legend>
          <div className="settings-choices grid gap-3">
            {items.map(([key, min, max]) => <label key={key} className="block min-w-0 space-y-1 text-xs">
              <span>{t(`recap.settings.${key}`)}</span>
              <input className={recapSettingsInputClass} id={id + key} type="number" min={min} max={max} step={1} required
                value={values[key]} aria-invalid={problem?.field === key || undefined}
                onChange={(event) => {
                  const value = event.target.value === '' ? '' : Number(event.target.value);
                  setEditing((current) => ({ ...current, [key]: value }));
                  setProblem(null);
                }} />
            </label>)}
          </div>
        </fieldset>)}
        <p className="text-xs text-ide-muted">{t('recap.settings.budgetRules')}</p>
        <div className="flex flex-wrap justify-end gap-2">
          <SettingsButton disabled={!fieldsChanged || busy || disabled} onClick={() => { setEditing(null); setProblem(null); }}>{t('common.cancel')}</SettingsButton>
          <SettingsButton type="submit" variant="primary" disabled={!fieldsChanged || busy || disabled}>{t('recap.settings.saveBudget')}</SettingsButton>
        </div>
      </form>
    </SettingsDisclosure>
  </div>;
}
