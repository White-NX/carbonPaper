import React, { useState } from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { requestAuth } from '../lib/auth_api';
import AuthMask from './AuthMask';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key) => key }) }));
vi.mock('../lib/auth_api', () => ({ requestAuth: vi.fn() }));

function Lock({ onSuccess }) {
  const [error, setError] = useState(null);
  return <AuthMask isVisible authError={error} setAuthError={setError} onAuthSuccess={onSuccess} />;
}

afterEach(() => {
  delete document.documentElement.dataset.startup;
  vi.unstubAllGlobals();
});

describe('lock screen authentication', () => {
  it('waits for the unlock button and retries a cancelled request through the shared API', async () => {
    const user = userEvent.setup();
    const onSuccess = vi.fn();
    requestAuth.mockRejectedValueOnce(new Error('AUTH_CANCELLED')).mockResolvedValueOnce(true);
    render(<Lock onSuccess={onSuccess} />);
    expect(requestAuth).not.toHaveBeenCalled();
    await user.click(screen.getByRole('button', { name: 'authMask.unlock_button' }));
    expect(requestAuth).toHaveBeenCalledWith({ mode: 'unlock' });
    expect(screen.getByRole('alert')).toHaveTextContent('authMask.errors.cancelled');
    expect(onSuccess).not.toHaveBeenCalled();
    await user.click(screen.getByRole('button', { name: 'authMask.unlock_button' }));
    await waitFor(() => expect(onSuccess).toHaveBeenCalledTimes(1));
  });

  it('shows the unavailable-provider error without unlocking', async () => {
    const onSuccess = vi.fn();
    requestAuth.mockRejectedValueOnce(new Error('AUTH_NOT_AVAILABLE'));
    render(<Lock onSuccess={onSuccess} />);
    await userEvent.click(screen.getByRole('button', { name: 'authMask.unlock_button' }));
    expect(screen.getByRole('alert')).toHaveTextContent('authMask.errors.not_available');
    expect(onSuccess).not.toHaveBeenCalled();
  });

  it('switches the floating island into a busy loading state while waiting and restores focus after cancellation', async () => {
    const user = userEvent.setup();
    let rejectAuth;
    requestAuth.mockImplementationOnce(() => new Promise((_, reject) => { rejectAuth = reject; }));
    render(<Lock onSuccess={vi.fn()} />);

    await user.click(screen.getByRole('button', { name: 'authMask.unlock_button' }));

    const loadingButton = screen.getByRole('button', { name: 'authMask.authenticating' });
    expect(loadingButton).toBeDisabled();
    expect(loadingButton).toHaveAttribute('aria-busy', 'true');
    expect(loadingButton).toHaveAttribute('data-authenticating', 'true');

    rejectAuth(new Error('AUTH_CANCELLED'));

    const retryButton = await screen.findByRole('button', { name: 'authMask.unlock_button' });
    expect(retryButton).not.toBeDisabled();
    expect(retryButton).toHaveAttribute('data-authenticating', 'false');
    expect(retryButton).toHaveFocus();
  });

  it('tracks the cold-start handoff only while the startup screen is active and motion is allowed', () => {
    const { container, rerender } = render(<AuthMask isVisible={false} authError={null} setAuthError={vi.fn()} />);

    document.documentElement.dataset.startup = 'handoff';
    rerender(<AuthMask isVisible authError={null} setAuthError={vi.fn()} />);
    const paper = container.querySelector('.auth-lock-paper');
    expect(paper).toHaveAttribute('data-startup-handoff', 'true');

    const opacityEnd = new Event('transitionend', { bubbles: true });
    Object.defineProperty(opacityEnd, 'propertyName', { value: 'opacity' });
    fireEvent(paper, opacityEnd);
    expect(paper).toHaveAttribute('data-startup-handoff', 'true');

    const widthEnd = new Event('transitionend', { bubbles: true });
    Object.defineProperty(widthEnd, 'propertyName', { value: 'width' });
    fireEvent(paper, widthEnd);
    expect(paper).not.toHaveAttribute('data-startup-handoff');

    delete document.documentElement.dataset.startup;
    rerender(<AuthMask isVisible={false} authError={null} setAuthError={vi.fn()} />);
    rerender(<AuthMask isVisible authError={null} setAuthError={vi.fn()} />);
    expect(container.querySelector('.auth-lock-paper')).not.toHaveAttribute('data-startup-handoff');

    vi.stubGlobal('matchMedia', vi.fn(() => ({ matches: true })));
    document.documentElement.dataset.startup = 'handoff';
    rerender(<AuthMask isVisible={false} authError={null} setAuthError={vi.fn()} />);
    rerender(<AuthMask isVisible authError={null} setAuthError={vi.fn()} />);
    expect(container.querySelector('.auth-lock-paper')).not.toHaveAttribute('data-startup-handoff');
  });
});
