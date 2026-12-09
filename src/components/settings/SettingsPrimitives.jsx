import React, { useId } from 'react';
import { ArrowRight, ChevronDown } from 'lucide-react';
import { SettingsControlDescriptionContext, SettingsControlLabelContext } from './SettingsControls';
import { cn } from '../../lib/utils';
import { Banner } from '../ui/Banner';

const cx = cn;

export function SettingsCard({
  children,
  className = '',
  padding = 'p-5',
}) {
  return (
    <div className={cx('bg-ide-panel border border-ide-border rounded-xl', padding, className)}>
      {children}
    </div>
  );
}

export function SettingsErrorBanner({ children, className = '' }) {
  return (
    <Banner tone="error" className={cx('shrink-0', className)}>
      {children}
    </Banner>
  );
}

export function SettingsWarningBanner({ title, children, className = '' }) {
  return (
    <Banner tone="warning" title={title} className={className}>{children}</Banner>
  );
}

export function SettingsSection({ title, description, children, id, actions }) {
  const titleId = useId();
  return (
    <section id={id} aria-labelledby={titleId} className="settings-section space-y-2 scroll-mt-6">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 px-px">
        <div className="min-w-0 flex-1">
          <h2 id={titleId} tabIndex={-1} className="text-base font-semibold text-ide-text">{title}</h2>
          {description && <p className="mt-1 text-[13px] leading-relaxed text-ide-muted">{description}</p>}
        </div>
        {actions && <div className="shrink-0">{actions}</div>}
      </div>
      {children}
    </section>
  );
}

export function SettingsGroup({ children, className = '', padding = 'p-4', ...props }) {
  return <div className={cx('rounded-xl border border-ide-border bg-ide-panel text-sm text-ide-text', padding, className)} {...props}>{children}</div>;
}

export function SettingsRow({ label, description, related, control, children, className = '' }) {
  const labelId = useId();
  const descriptionId = description ? labelId + '-description' : undefined;
  return (
    <div className={cx('settings-row space-y-2.5', className)}>
      <div className="flex flex-wrap items-center justify-between gap-x-5 gap-y-3">
        <div className="min-w-0 flex-1 basis-48">
          <div id={labelId} className="font-medium text-ide-text">{label}</div>
          {description && <p id={descriptionId} className="mt-1 text-[13px] leading-relaxed text-ide-muted">{description}</p>}
          {related && <div className="mt-0.5">{related}</div>}
        </div>
        {control && <SettingsControlLabelContext.Provider value={labelId}>
          <SettingsControlDescriptionContext.Provider value={descriptionId}><div className="max-w-full shrink-0">{control}</div></SettingsControlDescriptionContext.Provider>
        </SettingsControlLabelContext.Provider>}
      </div>
      <SettingsControlLabelContext.Provider value={labelId}>{children}</SettingsControlLabelContext.Provider>
    </div>
  );
}

export function SettingsLink({ children, onClick }) {
  return <button type="button" onClick={onClick} className="inline-flex min-h-7 items-center gap-1.5 rounded text-left text-[13px] font-medium text-ide-accent underline-offset-4 hover:underline">
    {children}<ArrowRight className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
  </button>;
}

export function SettingsDivider() {
  return <div className="my-4 h-px bg-ide-border/50" role="separator" />;
}

export function SettingsDisclosure({ title, children, defaultOpen = false, open, onOpenChange, className = '' }) {
  return (
    <details className={cx('settings-disclosure', className)} open={open ?? (defaultOpen || undefined)}
      onToggle={onOpenChange ? (event) => onOpenChange(event.currentTarget.open) : undefined}>
      <summary className="flex cursor-pointer list-none items-center justify-between gap-3 rounded-lg py-2 text-xs font-medium text-ide-muted hover:text-ide-text">
        {title}<ChevronDown className="settings-disclosure-chevron h-4 w-4 shrink-0 transition-transform" />
      </summary>
      <div className="space-y-3 pt-2">{children}</div>
    </details>
  );
}

export function SettingsStatus({ children, tone = 'neutral' }) {
  const color = { neutral: 'text-ide-muted', success: 'text-ide-info-success', warning: 'text-ide-warning', error: 'text-ide-error' }[tone];
  return <p role={tone === 'error' ? 'alert' : 'status'} className={cx('text-xs leading-relaxed', color)}>{children}</p>;
}
