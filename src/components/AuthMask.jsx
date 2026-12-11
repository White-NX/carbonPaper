import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Lock } from 'lucide-react';
import { requestAuth } from '../lib/auth_api';
import { formatError } from '../lib/errors';
import { OverlayShell, useOverlaySlot } from './overlay';
import { Banner } from './ui/Banner';

function MiniCarbonMark() {
  return (
    <svg className="h-5 w-5 overflow-visible" viewBox="-3 -5 38 40" fill="none" aria-hidden="true">
      <path
        className="auth-lock-mini-layer"
        fill="var(--auth-mark-bot)"
        d="m2 24 3.2-2.3c3 1.5 6.7 3.2 10 4.3 1.4.5 2.6.5 4-.4 3.3-2 6.3-4.3 8.8-6.6l2 1.1q.7.4 0 1L18 30q-1.1.8-2.4 0Z"
      />
      <path
        className="auth-lock-mini-layer auth-lock-mini-mid"
        fill="var(--auth-mark-mid)"
        d="m2 19 3.1-2.3c5.1 2.2 9.6 4.1 13.8 2.5 3.4-1.3 6.5-3.4 9-5.5L30 15C27.5 18 22.4 22 18 24.5q-1 .7-2.4.2C10.7 23 5.4 20.9 2 19Z"
      />
      <path
        className="auth-lock-mini-layer auth-lock-mini-top"
        fill="var(--auth-mark-top)"
        d="M2 14 18 2 30 8C28.5 11 23 15.5 18 17.5C14.5 19.5 8.5 17 2 14Z"
      />
    </svg>
  );
}

function CircularLoader() {
  return (
    <svg className="h-5 w-5" viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <circle cx="12" cy="12" r="8.5" stroke="currentColor" strokeOpacity="0.2" strokeWidth="2.2" />
      <circle
        className="auth-lock-spinner-arc"
        cx="12"
        cy="12"
        r="8.5"
        stroke="currentColor"
        strokeWidth="2.2"
        strokeLinecap="round"
        strokeDasharray="24 54"
      />
    </svg>
  );
}

function shouldAnimateStartupHandoff() {
  if (typeof document === 'undefined' || !document.documentElement.dataset.startup) {
    return false;
  }
  return !(
    typeof window !== 'undefined'
    && typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches
  );
}

/**
 * Windows Hello 认证遮罩组件
 * 当用户未认证或会话失效时显示
 */
export default function AuthMask({
  isVisible,
  onAuthSuccess,
  authError,
  setAuthError,
}) {
  const { t } = useTranslation();
  const [isAuthenticating, setIsAuthenticating] = useState(false);
  const islandRef = useRef(null);
  const wasAuthenticatingRef = useRef(false);

  const visible = useOverlaySlot('auth', Boolean(isVisible));
  const [startupHandoff, setStartupHandoff] = useState(() => visible && shouldAnimateStartupHandoff());

  useLayoutEffect(() => {
    setStartupHandoff(visible && shouldAnimateStartupHandoff());
  }, [visible]);

  useEffect(() => {
    const finished = wasAuthenticatingRef.current && !isAuthenticating;
    wasAuthenticatingRef.current = isAuthenticating;
    if (!finished || !visible) return;
    const button = islandRef.current;
    const dialog = button?.closest('[role="dialog"]');
    const active = document.activeElement;
    if (button && (!active || active === document.body || dialog?.contains(active))) {
      button.focus();
    }
  }, [isAuthenticating, visible]);

  const handleUnlock = async () => {
    setIsAuthenticating(true);
    setAuthError(null);

    try {
      const result = await requestAuth({ mode: 'unlock' });

      if (result) {
        onAuthSuccess?.();
      } else {
        setAuthError(t('authMask.errors.verify_failed'));
      }
    } catch (err) {
      console.error('Authentication error:', err);
      const message = formatError(err);

      if (message.includes('AUTH_CANCELLED')) {
        setAuthError(t('authMask.errors.cancelled'));
      } else if (message.includes('AUTH_NOT_AVAILABLE')) {
        setAuthError(t('authMask.errors.not_available'));
      } else {
        setAuthError(t('authMask.errors.generic_failed', { error: message }));
      }
    } finally {
      setIsAuthenticating(false);
    }
  };

  return (
    <OverlayShell
      open={visible}
      layer="gate"
      variant="surface"
      ariaLabel={t('authMask.title')}
      className="auth-lock-surface"
    >
      <div
        className="auth-lock-paper"
        aria-hidden="true"
        data-startup-handoff={startupHandoff ? 'true' : undefined}
        onTransitionEnd={(event) => {
          if (event.target === event.currentTarget && event.propertyName === 'width') {
            setStartupHandoff(false);
          }
        }}
      />

      <div className="auth-lock-left">
        <div className="mb-3 inline-flex items-center gap-1.5 text-xs font-medium text-[var(--auth-muted)] select-none">
          <Lock className="h-3.5 w-3.5" aria-hidden="true" />
          <span>{t('authMask.locked_status')}</span>
        </div>

        <h2 className="auth-lock-wordmark">CarbonPaper</h2>

        <div className="mt-6">
          <button
            ref={islandRef}
            type="button"
            disabled={isAuthenticating}
            aria-busy={isAuthenticating || undefined}
            aria-label={isAuthenticating ? t('authMask.authenticating') : undefined}
            data-authenticating={isAuthenticating ? 'true' : 'false'}
            onClick={handleUnlock}
            className="auth-lock-island"
          >
            <span className="auth-lock-island-icon" aria-hidden="true">
              <span className="auth-lock-island-mark">
                <MiniCarbonMark />
              </span>
              <span className="auth-lock-island-spinner">
                <CircularLoader />
              </span>
            </span>
            <span className="auth-lock-island-label" aria-hidden={isAuthenticating || undefined}>
              <span className="auth-lock-island-text">{t('authMask.unlock_button')}</span>
            </span>
          </button>
        </div>

        {authError && (
          <Banner tone="error" className="mt-4 w-full max-w-sm text-left">
            {authError}
          </Banner>
        )}
      </div>
    </OverlayShell>
  );
}
