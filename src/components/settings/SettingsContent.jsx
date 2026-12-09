import React, { useCallback, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Settings, Shield, Activity, Image as ImageIcon, Database, HardDrive, Wrench, ScanLine, Sparkles, SlidersHorizontal, Info, Bot } from 'lucide-react';
import MonitorServiceSection from './MonitorServiceSection';
import GeneralOptionsSection from './GeneralOptionsSection';
import CaptureFiltersSection from './CaptureFiltersSection';
import QuickDeleteSection from './QuickDeleteSection';
import SecuritySection from './SecuritySection';
import StorageManagementSection from './StorageManagementSection';
import AboutSection from './AboutSection';
import AdvancedSection from './AdvancedSection';
import FeaturesSection from './FeaturesSection';
import RecapSection from './RecapSection';
import LanguageSection from './LanguageSection';
import BrowserExtensionSection from './BrowserExtensionSection';
import AgentAccessSection from './agent-access/AgentAccessSection';
import AiProvidersSection from './ai/AiProvidersSection';
import ProtectedProcessingCard from './advanced/ProtectedProcessingCard';
import { SettingsButton, SettingsSelect, SettingsSwitch } from './SettingsControls';
import { SettingsGroup, SettingsRow, SettingsSection, SettingsErrorBanner, SettingsWarningBanner } from './SettingsPrimitives';
import { SettingsPageContext, useSettingsActivity } from './SettingsActivityContext';
import IndexMaintenanceSection from './IndexMaintenanceSection';
import { useSettingsDialogController } from './useSettingsDialogController';
import { useAdvancedSectionController } from './useAdvancedSectionController';
import { useTauriEventListener } from '../../hooks/useTauriEventListener';

const TAB_GROUPS = [
  ['application', [['general', Settings], ['capture', ScanLine], ['organize', Sparkles]]],
  ['connections', [['privacy', Shield], ['ai', Bot], ['agent', Activity]]],
  ['data', [['storage', HardDrive], ['maintenance', Wrench], ['advanced', SlidersHorizontal], ['about', Info]]],
];
const TABS = TAB_GROUPS.flatMap(([, tabs]) => tabs);

function navigationTarget(tab, section) {
  if (tab === 'privacy' && section === 'background-access') tab = 'organize';
  if (tab === 'maintenance' && ['clear-records', 'storage-overview', 'process-storage'].includes(section)) tab = 'storage';
  if (tab === 'ai' && ['agent-access', 'credentials', 'content-filter'].includes(section)) tab = 'agent';
  return { tab: TABS.some(([id]) => id === tab) ? tab : 'general', section };
}

function initialTarget() {
  const query = new URLSearchParams(window.location.search);
  return navigationTarget(query.get('tab'), query.get('section'));
}

// Window-independent content; native lifecycle belongs to SettingsWindow.
export default function SettingsContent({
  isOpen = true, autoStartMonitor, onAutoStartMonitorChange, onRecordsDeleted,
  sessionTimeout, onSessionTimeoutChange, isSessionValid, onLockSession,
  powerSavingSuppressed, powerSavingMode, onPowerSavingModeChange, preferenceError,
}) {
  const { t } = useTranslation();
  const [target, setTarget] = useState(initialTarget);
  const activeTab = target.tab;
  const [visited, setVisited] = useState(() => new Set([activeTab]));
  const [restarting, setRestarting] = useState(false);
  const navigationRef = useRef(null);
  const activePanel = useRef(null);
  const c = useSettingsDialogController({ isOpen, activeTab, onRecordsDeleted, t });
  const preferencesActive = isOpen && ['privacy', 'advanced'].includes(activeTab);
  const schedulerActive = isOpen && ['organize', 'privacy', 'advanced'].includes(activeTab);
  const runtime = useAdvancedSectionController({
    monitorStatus: c.monitorStatus, t, active: preferencesActive, schedulerActive,
    indexesActive: isOpen && ['maintenance', 'advanced'].includes(activeTab),
    diagnosticsActive: isOpen && activeTab === 'advanced',
    maintenanceActive: isOpen && activeTab === 'maintenance',
  });
  useSettingsActivity('monitor-control', { busy: restarting || ['loading', 'waiting'].includes(c.monitorStatus) });
  useSettingsActivity('update', { busy: c.downloading });
  const navigate = useCallback((tab, section) => {
    const next = navigationTarget(tab, section);
    setVisited((current) => current.has(next.tab) ? current : new Set([...current, next.tab]));
    setTarget(next);
    localStorage.setItem('settings.lastTab', next.tab);
  }, []);
  useTauriEventListener('settings-navigate', ({ payload }) => {
    if (typeof payload?.tab === 'string') navigate(payload.tab, typeof payload.section === 'string' ? payload.section : undefined);
  });
  useLayoutEffect(() => {
    if (!isOpen || !/^[a-z0-9-]+$/i.test(target.section || '')) return;
    const section = activePanel.current?.querySelector('[id="' + target.section + '"]');
    if (!section) return;
    const heading = section.querySelector('h2, h3') || section;
    heading.tabIndex = -1;
    section.scrollIntoView?.({ block: 'start' });
    heading.focus({ preventScroll: true });
  }, [isOpen, target]);

  const segments = useMemo(() => [
    ['models', Activity, 'bg-indigo-500/70'], ['images', ImageIcon, 'bg-sky-500/70'],
    ['database', Database, 'bg-emerald-500/70'], ['other', HardDrive, 'bg-amber-500/70'],
  ].map(([key, icon, color]) => ({ key, icon, color, label: t(`settings.storage.${key}`), bytes: c.storage?.[key + '_bytes'] })), [c.storage, t]);

  const restart = async () => {
    setRestarting(true);
    try {
      if (await c.handleRestartMonitor()) { runtime.preferences.clearCpuChanged(); runtime.preferences.clearDmlChanged(); }
    } finally { setRestarting(false); }
  };
  const page = (tab) => {
    switch (tab) {
      case 'general': return <>
        <MonitorServiceSection monitorStatus={c.monitorStatus} onStart={async () => {
          if (await c.handleStartMonitor()) { runtime.preferences.clearCpuChanged(); runtime.preferences.clearDmlChanged(); }
        }} onStop={c.handleStopMonitor}
          onPause={c.handlePauseMonitor} onResume={c.handleResumeMonitor} onRestart={restart}
          autoStartMonitor={autoStartMonitor} onAutoStartMonitorChange={onAutoStartMonitorChange}
          autoLaunchEnabled={c.autoLaunchEnabled} autoLaunchLoading={c.autoLaunchLoading} autoLaunchMessage={c.autoLaunchMessage}
          onToggleAutoLaunch={c.handleToggleAutoLaunch} powerSavingSuppressed={powerSavingSuppressed} />
        <GeneralOptionsSection powerSavingMode={powerSavingMode} onTogglePowerSaving={onPowerSavingModeChange} />
        <LanguageSection />
      </>;
      case 'capture': return <>
        <CaptureFiltersSection filterSettings={c.filterSettings} processInput={c.processInput} titleInput={c.titleInput}
          onProcessInputChange={c.setProcessInput} onTitleInputChange={c.setTitleInput}
          onAddProcess={c.addProcessTags} onAddTitle={c.addTitleTags} onRemoveProcess={c.removeProcessTag} onRemoveTitle={c.removeTitleTag}
          onToggleProtected={c.handleToggleProtected} onSave={c.handleSaveFilters} filtersDirty={c.filtersDirty}
          pendingApply={c.pendingApply} savingFilters={c.savingFilters} saveFiltersMessage={c.saveFiltersMessage} />
        <BrowserExtensionSection />
      </>;
      case 'organize': return <><RecapSection /><FeaturesSection scheduler={runtime.scheduler} /></>;
      case 'privacy': return <>
        <SecuritySection sessionTimeout={sessionTimeout} onSessionTimeoutChange={onSessionTimeoutChange}
          isSessionValid={isSessionValid} onLockSession={onLockSession} />
        <ProtectedProcessingCard backgroundEnabled={runtime.scheduler.enabled} />
        <SettingsSection title={t('settings.advanced.network.title')}>
          <SettingsGroup><SettingsRow label={t('settings.advanced.network.label')} description={t('settings.advanced.network.description')}
            control={<SettingsSwitch checked={runtime.preferences.config?.network_enabled === true} disabled={!runtime.preferences.config || runtime.preferences.configSaving}
              onChange={() => runtime.preferences.handleToggle('network_enabled')} />} /></SettingsGroup>
        </SettingsSection>
      </>;
      case 'ai': return <AiProvidersSection />;
      case 'agent': return <AgentAccessSection />;
      case 'storage': return <StorageManagementSection storageSegments={segments} totalStorage={c.storage?.total_bytes || 0}
        storage={c.storage} loading={c.analysisLoading} refreshing={c.analysisRefreshing} error={c.analysisError} onRefresh={c.handleRefreshAnalysis}
        cleanup={<QuickDeleteSection onDelete={c.handleQuickDelete} isDeleting={c.isDeleting} deleteMessage={c.deleteMessage} deleteMessageType={c.deleteMessageType} />} />;
      case 'maintenance': return <IndexMaintenanceSection indexes={runtime.indexes} thumbnails={runtime.thumbnails} vacuum={runtime.vacuum} />;
      case 'advanced': return <AdvancedSection preferences={runtime.preferences} ocr={runtime.ocr} indexes={runtime.indexes} scheduler={runtime.scheduler} />;
      case 'about': return <AboutSection checking={c.checkingUpdate} upToDate={c.upToDate} onCheckUpdate={c.handleCheckUpdate}
        updateInfo={c.updateInfo} updateError={c.updateError} downloading={c.downloading} downloadProgress={c.downloadProgress} onDownloadUpdate={c.handleDownloadUpdate} onOpenDownloads={c.handleOpenDownloads} />;
      default: return null;
    }
  };
  return (
    <div className="flex h-full min-h-0 overflow-hidden bg-ide-bg max-[680px]:flex-col">
      <nav ref={navigationRef} aria-label={t('settings.title')} className="settings-navigation w-[184px] shrink-0 space-y-4 overflow-y-auto border-r border-ide-border bg-ide-panel/60 px-2.5 py-4 max-[680px]:hidden">
        {TAB_GROUPS.map(([group, tabs]) => <div key={group} role="group" aria-labelledby={'settings-nav-' + group} className="space-y-0.5">
          <p id={'settings-nav-' + group} className="mb-1 px-2.5 text-xs text-ide-muted">{t(`settings.navigation.${group}`)}</p>
          {tabs.map(([id, Icon]) => <button key={id} type="button" aria-current={activeTab === id ? 'page' : undefined} aria-controls={visited.has(id) ? 'settings-page-' + id : undefined}
          onClick={() => navigate(id)} onKeyDown={(event) => {
            const index = TABS.findIndex(([tab]) => tab === id);
            const next = event.key === 'ArrowDown' ? (index + 1) % TABS.length : event.key === 'ArrowUp' ? (index + TABS.length - 1) % TABS.length : event.key === 'Home' ? 0 : event.key === 'End' ? TABS.length - 1 : null;
            if (next !== null) { event.preventDefault(); navigate(TABS[next][0]); navigationRef.current?.querySelectorAll('button')[next]?.focus(); }
          }}
          className={'relative flex min-h-9 w-full items-center gap-2.5 rounded-lg px-2.5 py-1.5 text-left text-sm transition-colors ' + (activeTab === id ? 'bg-ide-accent/10 font-medium text-ide-accent before:absolute before:inset-y-2 before:left-0 before:w-0.5 before:rounded-full before:bg-current' : 'text-ide-muted hover:bg-ide-hover hover:text-ide-text')}>
          <Icon className="h-4 w-4 shrink-0" aria-hidden="true" /><span className="min-w-0 leading-snug">{t(`settings.tabs.${id}`)}</span>
          </button>)}
        </div>)}
      </nav>
      <div className="hidden shrink-0 items-center justify-between gap-3 border-b border-ide-border bg-ide-panel px-4 py-2 max-[680px]:flex">
        <span className="text-xs text-ide-muted">{t('settings.navigation.pages')}</span>
        <SettingsSelect label={t('settings.navigation.pages')} value={activeTab} onChange={(value) => navigate(value)}
          options={TABS.map(([value]) => ({ value, label: t(`settings.tabs.${value}`) }))} />
      </div>
      <div className="flex min-w-0 flex-1 flex-col overflow-hidden">
        {TABS.filter(([id]) => visited.has(id)).map(([id]) => <main key={id} id={'settings-page-' + id} hidden={activeTab !== id}
          aria-labelledby={'settings-title-' + id} ref={activeTab === id ? activePanel : null}
          className={(activeTab === id ? 'block' : 'hidden') + ' settings-surface relative min-h-0 flex-1 overflow-y-auto overscroll-contain px-8 py-6 max-[820px]:px-5 max-[680px]:px-4'}>
          <SettingsPageContext.Provider value={isOpen && activeTab === id}>
            <div className="mx-auto max-w-[720px] space-y-6">
              <header>
                <h1 id={'settings-title-' + id} className="text-[26px] font-semibold leading-snug">{t(`settings.tabs.${id}`)}</h1>
                {id === 'ai' && <p className="mt-1 text-[13px] leading-relaxed text-ide-muted">{t('settings.pages.ai')}</p>}
              </header>
              {page(id)}
            </div>
          </SettingsPageContext.Provider>
        </main>)}
        {(preferenceError || c.monitorError || (preferencesActive && runtime.preferences.configError) || (schedulerActive && runtime.error)) && <div className="shrink-0 px-6 py-3"><SettingsErrorBanner>
          {preferenceError || c.monitorError || runtime.preferences.configError || runtime.error}
          {runtime.preferences.configError && !runtime.preferences.config && <SettingsButton onClick={runtime.preferences.loadConfig}>{t('common.retry')}</SettingsButton>}
        </SettingsErrorBanner></div>}
        {(runtime.preferences.cpuChanged || runtime.preferences.dmlChanged) && <div className="shrink-0 border-t border-ide-border px-6 py-3">
          <SettingsWarningBanner><div className="flex flex-wrap items-center justify-between gap-3">
            <span>{t('settings.feedback.savedPendingRestart')}</span>
            <SettingsButton disabled={restarting || c.monitorStatus !== 'running'} onClick={restart}>{t('settings.advanced.quick_restart')}</SettingsButton>
          </div></SettingsWarningBanner>
        </div>}
      </div>
    </div>
  );
}
