import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { withAuth } from '../../lib/auth_api';
import { notifySettingsChanged } from '../../lib/settings_api';
import { SettingsButton, SettingsSelect } from './SettingsControls';
import { SettingsDivider, SettingsGroup, SettingsRow, SettingsSection, SettingsStatus } from './SettingsPrimitives';
import { useSettingsActivity } from './SettingsActivityContext';
import { Banner } from '../ui/Banner';
import { securityErrorMessage } from './security/securityLevels';

export default function SecuritySection({ sessionTimeout, onSessionTimeoutChange, isSessionValid, onLockSession }) {
  const { t } = useTranslation();
  const [locking, setLocking] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const busy = saving || locking;
  useSettingsActivity('session-lock', { busy });
  const options = [300, 900, 3600, 86400, -1].map((value, index) => ({
    value, label: t(`settings.security.session.options.${['5m', '15m', '1h', '1d', 'until_close'][index]}.label`),
  }));
  if (Number.isInteger(sessionTimeout) && !options.some(({ value }) => value === sessionTimeout)) {
    options.push({ value: sessionTimeout, label: t('settings.security.session.currentTimeout', { seconds: sessionTimeout }) });
  }
  const changeTimeout = async (timeout) => {
    if (busy || timeout === sessionTimeout) return;
    setSaving(true); setError('');
    try {
      await withAuth(() => invoke('credential_set_session_timeout', { timeout }), { promptMode: 'action' });
      onSessionTimeoutChange?.(timeout);
      try { localStorage.setItem('sessionTimeout', String(timeout)); } catch { }
      await notifySettingsChanged(['session']);
    } catch (cause) { setError(securityErrorMessage(cause, t)); }
    finally { setSaving(false); }
  };
  const lock = async () => {
    setLocking(true); setError('');
    try { await invoke('credential_lock_session'); onLockSession?.(); }
    catch (cause) { setError(securityErrorMessage(cause, t)); }
    finally { setLocking(false); }
  };
  return (
    <SettingsSection id="security" title={t('settings.security.unlock_label')}>
      <SettingsGroup>
        <SettingsRow label={t('settings.security.session.title')} description={t('settings.security.session.description')}
          control={<SettingsSelect value={sessionTimeout} disabled={busy || !Number.isInteger(sessionTimeout)} options={options} onChange={changeTimeout} />} />
        <SettingsDivider />
        <div className="flex items-center justify-between gap-3">
          <SettingsStatus tone={isSessionValid ? 'success' : 'neutral'}>{t(isSessionValid ? 'settings.security.session.current.unlocked' : 'settings.security.session.current.locked')}</SettingsStatus>
          {isSessionValid && <SettingsButton variant="ghost" onClick={lock} loading={locking} disabled={busy}>{t('settings.security.session.lock_now')}</SettingsButton>}
        </div>
        {error && <Banner tone="error" className="mt-3">{error}</Banner>}
      </SettingsGroup>
    </SettingsSection>
  );
}
