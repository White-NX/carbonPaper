import React from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { listen } from '@tauri-apps/api/event';
import { getAiSettings } from '../../lib/ai_api';
import { getRecapDay, getRecapSettings, getRecapUsage, saveRecapSettings } from '../../lib/recap_api';
import { openSettingsWindow } from '../../lib/settings_api';
import { SettingsActivityProvider, useSettingsWindowActivity } from './SettingsActivityContext';
import RecapSection from './RecapSection';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key) => key }) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../lib/recap_api', () => ({ getRecapSettings: vi.fn(), getRecapUsage: vi.fn(), getRecapDay: vi.fn(), saveRecapSettings: vi.fn(), recapErrorKey: () => 'error' }));
vi.mock('../../lib/ai_api', () => ({ getAiSettings: vi.fn() }));
vi.mock('../../lib/settings_api', () => ({ openSettingsWindow: vi.fn(async () => {}) }));
let settings;
const models = { providers: [{ id: 'p', name: 'Example model' }], default_provider_id: 'p' };
beforeEach(() => {
  getAiSettings.mockResolvedValue(models);
  settings = { enabled: false, language: 'zh-CN', provider_id: null, request_output_tokens: 32000, answer_tokens: 4000, batch_input_tokens: 36000, batch_output_tokens: 64000,
    daily_input_tokens: 432000, daily_output_tokens: 384000, screening_input_tokens: 2000000,
    evidence_rounds: 12, mainline_reserve_percent: 10,
    screening: { enabled: false, base_url: 'https://example.com/v1', model: 'screen', has_api_key: true } };
  getRecapSettings.mockResolvedValue(settings);
  getRecapUsage.mockResolvedValue({ input_tokens: 1, output_tokens: 2, screening_input_tokens: 3 });
  saveRecapSettings.mockImplementation(async (value) => {
    const screening = { ...value.screening, has_api_key: Boolean(value.screening.api_key || value.screening.has_api_key) };
    delete screening.api_key;
    return { ...value, screening };
  });
});
function Activity() { const { dirty, busy } = useSettingsWindowActivity(); return <><span>{dirty ? 'dirty' : 'clean'}</span><span>{busy ? 'busy' : 'idle'}</span></>; }
function Host({ enabled = true }) { return <SettingsActivityProvider enabled={enabled}><Activity /><RecapSection /></SettingsActivityProvider>; }

async function generationSwitch() {
  const control = await screen.findByRole('switch', { name: 'recap.settings.enabled' });
  await waitFor(() => expect(control).toBeEnabled());
  return control;
}

async function openAdvancedBudget() {
  await generationSwitch();
  fireEvent.click(screen.getByText('recap.settings.advancedBudget'));
  return screen.getByRole('button', { name: 'recap.settings.saveBudget' });
}

function chooseProvider() {
  fireEvent.click(screen.getByRole('combobox', { name: 'recap.settings.provider' }));
  fireEvent.click(screen.getByRole('option', { name: 'Example model' }));
}

async function openScreening() {
  fireEvent.click(await screen.findByText('recap.settings.screeningConfig'));
}

describe('daily recap in the settings window', () => {
  it('saves evidence depth and mainline allocation with their supported bounds', async () => {
    render(<Host />);
    const save = await openAdvancedBudget();
    const depth = screen.getByLabelText('recap.settings.evidence_rounds');
    fireEvent.change(depth, { target: { value: '25' } });
    fireEvent.click(save);
    expect(saveRecapSettings).not.toHaveBeenCalled();
    expect(depth).toHaveAttribute('aria-invalid', 'true');
    fireEvent.change(depth, { target: { value: '24' } });
    const reserve = screen.getByLabelText('recap.settings.mainline_reserve_percent');
    fireEvent.change(reserve, { target: { value: '0' } });
    fireEvent.click(save);
    await screen.findByText('clean');
    expect(saveRecapSettings).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ evidence_rounds: 24, mainline_reserve_percent: 0 }));
  });
  it('shows usage against the allowance and includes unconfirmed reservations', async () => {
    getRecapUsage.mockResolvedValueOnce({ input_tokens: 100, output_tokens: 200, screening_input_tokens: 300,
      unconfirmed_input_tokens: 50, unconfirmed_output_tokens: 60, unconfirmed_screening_input_tokens: 70, unconfirmed_requests: 2 });
    render(<Host />);
    expect(await screen.findByRole('meter', { name: 'recap.settings.usageLabels.input' })).toHaveAttribute('max', '432000');
    expect(screen.getByText('recap.settings.unconfirmedUsage')).toBeInTheDocument();
    expect(getRecapDay).not.toHaveBeenCalled();
  });
  it('defaults semantic search on and saves disabling it without a key detail switch', async () => {
    render(<Host />);
    const control = await screen.findByRole('switch', { name: 'recap.settings.semanticSearch' });
    expect(control).toBeChecked();
    expect(screen.queryByRole('switch', { name: 'recap.settings.keyDetails' })).not.toBeInTheDocument();
    fireEvent.click(control);
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ semantic_search_enabled: false })));
  });
  it('still allows configuration when the usage summary cannot be read', async () => {
    getRecapUsage.mockRejectedValueOnce(new Error('RECAP_STORAGE_UNAVAILABLE'));
    render(<Host />);
    expect(await generationSwitch()).toBeEnabled();
    expect(screen.getByText('recap.settings.usageUnavailable')).toBeVisible();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });
  it('displays and saves settings while usage is pending without loading a recap day', async () => {
    let resolveUsage;
    getRecapUsage.mockImplementationOnce(() => new Promise((done) => { resolveUsage = done; }));
    render(<Host />);
    const control = await generationSwitch();
    expect(getRecapUsage).toHaveBeenCalledTimes(1);
    expect(getRecapDay).not.toHaveBeenCalled();
    expect(screen.queryByText('recap.settings.usageTitle')).not.toBeInTheDocument();
    fireEvent.click(control);
    await screen.findByText('clean');
    expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ enabled: true }));
    await act(async () => resolveUsage({ input_tokens: 1, output_tokens: 2, screening_input_tokens: 3 }));
    expect(screen.getByText('recap.settings.usageTitle')).toBeInTheDocument();
  });
  it('ignores usage from a read started before locking and reloading settings', async () => {
    let resolveUsage;
    getRecapUsage.mockImplementationOnce(() => new Promise((done) => { resolveUsage = done; }));
    getRecapUsage.mockRejectedValueOnce(new Error('RECAP_STORAGE_UNAVAILABLE'));
    const { rerender } = render(<Host />);
    await screen.findByRole('switch', { name: 'recap.settings.enabled' });
    rerender(<Host enabled={false} />);
    rerender(<Host />);
    await screen.findByRole('switch', { name: 'recap.settings.enabled' });
    await act(async () => resolveUsage({ input_tokens: 100, output_tokens: 200, screening_input_tokens: 300 }));
    expect(screen.queryByText('recap.settings.usageTitle')).not.toBeInTheDocument();
    expect(getRecapUsage).toHaveBeenCalledTimes(2);
  });
  it('automatically saves switches without footer actions or a separate language setting', async () => {
    render(<Host />);
    const control = await generationSwitch();
    fireEvent.click(control);
    expect(screen.getByText('dirty')).toBeInTheDocument();
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ enabled: true })));
    await screen.findByText('clean');
    expect(screen.getByRole('button', { name: 'common.cancel' })).not.toBeVisible();
    expect(screen.queryByRole('button', { name: 'recap.save' })).not.toBeInTheDocument();
    expect(screen.queryByRole('combobox', { name: 'recap.settings.language' })).not.toBeInTheDocument();
  });
  it('automatically saves the selected provider', async () => {
    render(<Host />);
    await generationSwitch();
    chooseProvider();
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ provider_id: 'p' })));
    await screen.findByText('clean');
  });
  it('keeps saved keys out of the editor and leaves an untouched key out of saves', async () => {
    render(<Host />);
    await openScreening();
    fireEvent.click(await screen.findByRole('switch', { name: 'recap.settings.screening' }));
    expect(screen.getByLabelText('recap.settings.apiKey')).toHaveValue('');
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ screening: expect.not.objectContaining({ api_key: expect.any(String) }) })));
    await screen.findByText('clean');
  });
  it('uses the existing model settings route', async () => {
    render(<Host />);
    fireEvent.click(await screen.findByRole('button', { name: 'recap.settings.manageModels' }));
    expect(openSettingsWindow).toHaveBeenCalledWith('ai', 'ai-providers');
  });
  it('gates generation when there is no service and reacts to adding or deleting the last model', async () => {
    const empty = { providers: [], default_provider_id: null };
    getAiSettings.mockResolvedValueOnce(empty);
    render(<Host />);
    const setup = await screen.findByRole('button', { name: 'aiSearch.setup.button' });
    fireEvent.click(setup);
    expect(openSettingsWindow).toHaveBeenCalledWith('ai', 'ai-providers');
    const generation = await screen.findByRole('switch', { name: 'recap.settings.enabled' });
    expect(generation).toBeDisabled();
    const localSearch = screen.getByRole('switch', { name: 'recap.settings.semanticSearch' });
    expect(localSearch).toBeEnabled();
    fireEvent.click(localSearch);
    await screen.findByText('clean');
    expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ semantic_search_enabled: false, enabled: false }));

    const changed = listen.mock.calls.find(([event]) => event === 'settings-preferences-changed')[1];
    await act(async () => changed({ payload: ['models'] }));
    expect(generation).toBeEnabled();
    expect(screen.queryByRole('button', { name: 'aiSearch.setup.button' })).not.toBeInTheDocument();

    getAiSettings.mockResolvedValueOnce(empty);
    await act(async () => changed({ payload: ['models'] }));
    expect(generation).toBeDisabled();
    expect(localSearch).toBeEnabled();
    expect(screen.getByRole('button', { name: 'aiSearch.setup.button' })).toBeVisible();
  });
  it('clears drafts on lock and ignores a settings read that returns after locking', async () => {
    let resolve;
    getRecapSettings.mockImplementationOnce(() => new Promise((done) => { resolve = done; }));
    const { rerender } = render(<Host />);
    rerender(<Host enabled={false} />);
    await act(async () => resolve(settings));
    expect(screen.queryByRole('switch')).not.toBeInTheDocument();
    expect(screen.getByText('clean')).toBeInTheDocument();
  });
  it('prevents saving a daily allowance smaller than a batch allowance', async () => {
    render(<Host />);
    const save = await openAdvancedBudget();
    const input = screen.getByLabelText('recap.settings.daily_input_tokens');
    fireEvent.change(input, { target: { value: 4000 } });
    fireEvent.click(save);
    expect(saveRecapSettings).not.toHaveBeenCalled();
    expect(screen.getByText('recap.errors.RECAP_INVALID_SETTINGS')).toBeInTheDocument();
    fireEvent.change(input, { target: { value: 500000 } });
    fireEvent.click(save);
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ daily_input_tokens: 500000 })));
    await screen.findByText('clean');
  });
  it('requires an explicit advanced budget save and does not write unchanged values', async () => {
    render(<Host />);
    const save = await openAdvancedBudget();
    const input = screen.getByLabelText('recap.settings.answer_tokens');
    expect(save).toBeDisabled();
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: '' } });
    fireEvent.click(save);
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: '2048' } });
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.blur(input);
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.click(save);
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ answer_tokens: 2048 })));
    await screen.findByText('clean');
  });
  it('changes only the daily limits when replacing a custom budget with a confirmed tier', async () => {
    settings.daily_input_tokens = 500000;
    settings.daily_output_tokens = 400000;
    render(<Host />);
    await generationSwitch();
    expect(screen.getByText('recap.settings.customBudget')).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'recap.settings.choosePreset' }));
    fireEvent.change(screen.getByRole('slider', { name: 'recap.settings.dailyBudget' }), { target: { value: '2' } });
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'recap.settings.applyPreset' }));
    await screen.findByText('clean');
    expect(saveRecapSettings).toHaveBeenCalledExactlyOnceWith({ ...settings, daily_input_tokens: 864000, daily_output_tokens: 768000 });
  });
  it('saves text on Enter and clears the key editor after saving a new key', async () => {
    settings.screening.enabled = true;
    render(<Host />);
    await openScreening();
    const input = await screen.findByLabelText('recap.settings.apiKey');
    act(() => input.focus());
    fireEvent.change(input, { target: { value: 'new-test-key' } });
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ screening: expect.objectContaining({ api_key: 'new-test-key' }) })));
    await screen.findByText('clean');
    expect(input).toHaveValue('');
    expect(input).toHaveAttribute('placeholder', 'recap.settings.keySaved');
  });
  it('keeps incomplete screening fields local until they are valid', async () => {
    settings.screening.enabled = true;
    render(<Host />);
    await openScreening();
    const endpoint = await screen.findByLabelText('recap.settings.endpoint');
    fireEvent.change(endpoint, { target: { value: 'invalid-url' } });
    fireEvent.blur(endpoint);
    expect(saveRecapSettings).not.toHaveBeenCalled();
    expect(screen.getByText('recap.errors.RECAP_INVALID_SETTINGS')).toBeInTheDocument();
    fireEvent.change(endpoint, { target: { value: 'https://example.org/v1' } });
    const model = screen.getByLabelText('recap.settings.model');
    fireEvent.change(model, { target: { value: ' ' } });
    fireEvent.blur(model);
    expect(saveRecapSettings).not.toHaveBeenCalled();
    fireEvent.change(model, { target: { value: 'new-model' } });
    fireEvent.blur(model);
    await screen.findByText('clean');
    expect(saveRecapSettings).toHaveBeenCalledWith(expect.objectContaining({ screening: expect.objectContaining({ model: 'new-model', base_url: 'https://example.org/v1' }) }));
  });
  it('serializes rapid changes and preserves the latest selection', async () => {
    let resolve;
    saveRecapSettings.mockImplementationOnce((value) => new Promise((done) => { resolve = () => done(value); }));
    render(<Host />);
    const control = await generationSwitch();
    fireEvent.click(control);
    chooseProvider();
    fireEvent.click(control);
    expect(saveRecapSettings).toHaveBeenCalledTimes(1);
    expect(screen.getByText('busy')).toBeInTheDocument();
    await act(async () => resolve());
    expect(saveRecapSettings).toHaveBeenCalledTimes(2);
    expect(saveRecapSettings).toHaveBeenLastCalledWith(expect.objectContaining({ enabled: false, provider_id: 'p' }));
    expect(control).not.toBeChecked();
    expect(screen.getByText('clean')).toBeInTheDocument();
    expect(screen.getByText('idle')).toBeInTheDocument();
  });
  it('preserves unfinished text edits when an earlier save completes', async () => {
    let resolve;
    saveRecapSettings.mockImplementationOnce((value) => new Promise((done) => { resolve = () => done(value); }));
    settings.screening.enabled = true;
    render(<Host />);
    await openScreening();
    fireEvent.click(await generationSwitch());
    const model = screen.getByLabelText('recap.settings.model');
    fireEvent.change(model, { target: { value: 'still-editing' } });
    await act(async () => resolve());
    expect(model).toHaveValue('still-editing');
    expect(screen.getByText('dirty')).toBeInTheDocument();
    expect(saveRecapSettings).toHaveBeenCalledTimes(1);
    fireEvent.blur(model);
    await screen.findByText('clean');
    expect(saveRecapSettings).toHaveBeenLastCalledWith(expect.objectContaining({ enabled: true, screening: expect.objectContaining({ model: 'still-editing' }) }));
  });
  it('retains failed edits and offers retry without a save footer', async () => {
    saveRecapSettings.mockRejectedValueOnce(new Error('RECAP_SAVE_FAILED'));
    render(<Host />);
    const control = await generationSwitch();
    fireEvent.click(control);
    expect(await screen.findByRole('alert')).toHaveTextContent('error');
    expect(control).toBeChecked();
    expect(screen.getByText('dirty')).toBeInTheDocument();
    expect(screen.getByText('idle')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'common.retry' }));
    await screen.findByText('clean');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(saveRecapSettings).toHaveBeenCalledTimes(2);
  });
  it('drops queued edits and ignores a save response after locking', async () => {
    let resolve;
    saveRecapSettings.mockImplementationOnce((value) => new Promise((done) => { resolve = () => done(value); }));
    const { rerender } = render(<Host />);
    fireEvent.click(await generationSwitch());
    chooseProvider();
    rerender(<Host enabled={false} />);
    await act(async () => resolve());
    expect(screen.queryByRole('switch')).not.toBeInTheDocument();
    expect(screen.getByText('clean')).toBeInTheDocument();
    expect(screen.getByText('idle')).toBeInTheDocument();
    expect(saveRecapSettings).toHaveBeenCalledTimes(1);
  });
});
