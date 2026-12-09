import { useCallback, useEffect, useRef, useState } from 'react';
import { getAiSettings } from '../lib/ai_api';
import { useTauriEventListener } from './useTauriEventListener';

export function configuredAiProvider(settings, providerId) {
  const providers = settings?.providers ?? [];
  if (providerId) return providers.find(({ id }) => id === providerId);
  return providers.find(({ id }) => id === settings?.default_provider_id) ?? providers[0];
}

export function useAiModelSettings({ active, enabled = true }) {
  const [settings, setSettings] = useState(null);
  const [settingsError, setSettingsError] = useState(null);
  const revision = useRef(0);
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;

  const reloadSettings = useCallback(async () => {
    if (!enabledRef.current) return;
    const token = ++revision.current;
    try {
      const next = await getAiSettings();
      if (token === revision.current && enabledRef.current) {
        setSettings(next);
        setSettingsError(null);
      }
    } catch (error) {
      if (token === revision.current && enabledRef.current) {
        setSettings(null);
        setSettingsError(error);
      }
    }
  }, []);

  useEffect(() => {
    if (!enabled) {
      setSettings(null);
      setSettingsError(null);
    } else if (active) reloadSettings();
    return () => { revision.current += 1; };
  }, [active, enabled, reloadSettings]);
  useTauriEventListener('settings-preferences-changed', ({ payload }) => {
    if (!payload?.includes('models')) return;
    setSettings(null);
    setSettingsError(null);
    if (active) reloadSettings();
  }, [], enabled);
  return { settings: enabled ? settings : null, settingsError, reloadSettings, setSettings };
}
