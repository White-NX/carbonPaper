import React from 'react';
import { act, render, renderHook, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { withAuth } from '../../lib/auth_api';
import { notifySettingsChanged } from '../../lib/settings_api';
import SecuritySection from './SecuritySection';
import { useSecurityLevel } from './security/useSecurityLevel';

const { events } = vi.hoisted(() => ({ events: new Map() }));
vi.mock('react-i18next', async () => {
  const { createInstance } = await import('i18next');
  const { default: translation } = await import('../../i18n/locales/zh-CN.json');
  const i18n = createInstance();
  await i18n.init({ lng: 'zh-CN', resources: { 'zh-CN': { translation } } });
  const t = i18n.getFixedT('zh-CN');
  return { useTranslation: () => ({ t, i18n }) };
});
vi.mock('../../lib/auth_api', () => ({ withAuth: vi.fn((operation) => operation()) }));
vi.mock('../../lib/settings_api', () => ({ notifySettingsChanged: vi.fn(async () => {}), openSettingsWindow: vi.fn(async () => {}) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async (name, handler) => {
  events.set(name, handler);
  return () => { if (events.get(name) === handler) events.delete(name); };
}) }));

const initial = { level: 'strict', session_timeout: 900, unattended_enabled: false, available: true, phase: 'ready', preparation: {}, intro_seen: true };
let policy;
beforeEach(() => {
  events.clear(); localStorage.clear(); policy = { ...initial };
  invoke.mockReset().mockImplementation(async (command) => {
    if (command === 'security_get_policy') return policy;
  });
});

describe('session lock settings', () => {
  it('saves the timeout through the authenticated session command and refreshes other windows', async () => {
    const onTimeout = vi.fn();
    render(<SecuritySection isSessionValid sessionTimeout={900} onSessionTimeoutChange={onTimeout} />);
    await userEvent.click(screen.getByRole('combobox', { name: '自动锁定' }));
    await userEvent.click(screen.getByRole('option', { name: '1 小时' }));
    await waitFor(() => expect(onTimeout).toHaveBeenCalledWith(3600));
    expect(invoke).toHaveBeenCalledExactlyOnceWith('credential_set_session_timeout', { timeout: 3600 });
    expect(withAuth).toHaveBeenLastCalledWith(expect.any(Function), { promptMode: 'action' });
    expect(notifySettingsChanged).toHaveBeenCalledWith(['session']);
  });

  it('keeps the current timeout when saving fails', async () => {
    invoke.mockRejectedValueOnce(new Error('AUTH_CANCELLED'));
    const onTimeout = vi.fn();
    render(<SecuritySection isSessionValid sessionTimeout={900} onSessionTimeoutChange={onTimeout} />);
    const trigger = screen.getByRole('combobox', { name: '自动锁定' });
    await userEvent.click(trigger);
    await userEvent.click(screen.getByRole('option', { name: '1 小时' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('已取消，保留当前设置');
    expect(trigger).toHaveValue('900');
    expect(onTimeout).not.toHaveBeenCalled();
    expect(notifySettingsChanged).not.toHaveBeenCalled();
  });
});

describe('security onboarding policy', () => {
  it('retries an initial policy read failure', async () => {
    invoke.mockRejectedValue(new Error('unavailable'));
    const { result } = renderHook(useSecurityLevel);
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.policy).toBeNull();
    invoke.mockResolvedValue(policy);
    await act(async () => result.current.refresh());
    expect(result.current.policy).toEqual(initial);
  });

  it('queues a fresh cross-window policy read when a change arrives during a slow read', async () => {
    let resolveRead;
    invoke.mockImplementationOnce(() => new Promise((resolve) => { resolveRead = resolve; }));
    const { result } = renderHook(() => useSecurityLevel());
    await waitFor(() => expect(events.has('settings-preferences-changed')).toBe(true));
    policy = { ...initial, level: 'custom', session_timeout: -1 };
    act(() => events.get('settings-preferences-changed')({ payload: ['security'] }));
    expect(invoke.mock.calls.filter(([command]) => command === 'security_get_policy')).toHaveLength(1);
    await act(async () => resolveRead(initial));
    await waitFor(() => expect(result.current.policy).toEqual(policy));
    expect(result.current.loading).toBe(false);
  });
});
