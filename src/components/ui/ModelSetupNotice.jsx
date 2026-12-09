import React, { useState } from 'react';
import { ArrowRight } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { openSettingsWindow } from '../../lib/settings_api';
import { Banner } from './Banner';
import { Button } from './Button';

export default function ModelSetupNotice({ title, children, className }) {
  const { t } = useTranslation();
  const [failed, setFailed] = useState(false);
  const configure = async () => {
    setFailed(false);
    try {
      await openSettingsWindow('ai', 'ai-providers');
    } catch {
      setFailed(true);
    }
  };
  return <Banner className={className} title={title ?? t('settings.modelsRequired.title')}
    action={<Button size="xs" onClick={configure}>{t('aiSearch.setup.button')}<ArrowRight className="h-3.5 w-3.5" aria-hidden="true" /></Button>}>
    {children}
    {failed && <p className="mt-1 text-ide-error" role="alert">{t('settings.modelsRequired.openFailed')}</p>}
  </Banner>;
}
