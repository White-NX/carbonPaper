import React from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { fetchImage, getScreenshotDetails, getTimelineDetails } from '../lib/monitor_api';
import { SNAPSHOT_PREVIEW_WINDOW_STATE_KEY } from '../lib/snapshot_preview';
import SnapshotPreviewStandalone from './SnapshotPreviewStandalone';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key) => key }) }));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
  emitTo: vi.fn(async () => {}),
}));
vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({ close: async () => {} }),
}));
vi.mock('../lib/monitor_api', () => ({
  fetchImage: vi.fn(),
  getScreenshotDetails: vi.fn(),
  getTimelineDetails: vi.fn(),
}));
vi.mock('./InspectorImage', () => ({ InspectorImage: () => <div data-testid="screenshot-image" /> }));
vi.mock('./ThumbnailCard', () => ({ CategoryBadge: () => null }));
vi.mock('./OfficeDocumentEntry', () => ({ default: () => null }));
vi.mock('./SnapshotSourceAction', () => ({ default: () => null }));

const tab = { screenshot_id: 10, window_title: 'Private document' };
const payload = { tabs: [tab], activeKey: 'id:10' };
const details = { record: { id: 10 }, ocr_results: [{ id: 1, text: 'Private OCR' }] };
const image = 'data:image/png;base64,abc';

describe('standalone preview session', () => {
  const listeners = new Map();

  beforeEach(() => {
    listeners.clear();
    listen.mockImplementation(async (name, handler) => {
      listeners.set(name, handler);
      return () => listeners.delete(name);
    });
    localStorage.clear();
    localStorage.setItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY, JSON.stringify(payload));
    invoke.mockReset().mockResolvedValue(true);
    fetchImage.mockReset().mockResolvedValue(image);
    getScreenshotDetails.mockReset().mockResolvedValue(details);
    getTimelineDetails.mockReset().mockResolvedValue([{ id: 10, window_title: tab.window_title }]);
  });

  it('checks the current session before restoring any private preview state', async () => {
    invoke.mockResolvedValue(false);
    render(<SnapshotPreviewStandalone />);

    await waitFor(() => expect(localStorage.getItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY)).toBeNull());
    expect(invoke).toHaveBeenCalledWith('credential_check_session');
    expect(fetchImage).not.toHaveBeenCalled();
    expect(getScreenshotDetails).not.toHaveBeenCalled();
    expect(getTimelineDetails).not.toHaveBeenCalled();
    expect(screen.queryByText(tab.window_title)).not.toBeInTheDocument();
  });

  it('unmounts cached pixels, OCR and copy controls on lock and discards late reads', async () => {
    let completeImage;
    let completeDetails;
    render(<SnapshotPreviewStandalone />);
    expect(await screen.findByTestId('screenshot-image')).toBeInTheDocument();
    expect(getTimelineDetails).toHaveBeenCalledWith([10], expect.anything());
    expect(JSON.parse(localStorage.getItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY))).toEqual({ ids: [10], activeId: 10 });
    expect(screen.getAllByText(tab.window_title).length).toBeGreaterThan(0);
    expect(screen.getByRole('button', { name: 'snapshotPreview.copy' })).toBeInTheDocument();

    fetchImage.mockReturnValueOnce(new Promise((resolve) => { completeImage = resolve; }));
    getScreenshotDetails.mockReturnValueOnce(new Promise((resolve) => { completeDetails = resolve; }));
    act(() => listeners.get('screenshot-edited')({ payload: { screenshot_id: 10 } }));
    await waitFor(() => expect(getScreenshotDetails).toHaveBeenCalledTimes(2));

    act(() => listeners.get('auth-session-changed')({ payload: false }));
    expect(screen.queryByTestId('screenshot-image')).not.toBeInTheDocument();
    expect(screen.queryByText('Private OCR')).not.toBeInTheDocument();
    expect(screen.queryByText(tab.window_title)).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'snapshotPreview.copy' })).not.toBeInTheDocument();
    expect(localStorage.getItem(SNAPSHOT_PREVIEW_WINDOW_STATE_KEY)).toBeNull();

    await act(async () => {
      listeners.get('snapshot-preview-state')({ payload });
      completeImage(image);
      completeDetails(details);
    });
    expect(screen.queryByTestId('screenshot-image')).not.toBeInTheDocument();
    expect(getScreenshotDetails).toHaveBeenCalledTimes(2);
  });

  it('discards a session check that was still running when the app locked', async () => {
    let finishCheck;
    invoke.mockReturnValueOnce(new Promise((resolve) => { finishCheck = resolve; }));
    render(<SnapshotPreviewStandalone />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('credential_check_session'));
    act(() => listeners.get('auth-session-changed')({ payload: false }));
    await act(async () => finishCheck(true));
    expect(fetchImage).not.toHaveBeenCalled();
    expect(screen.queryByText(tab.window_title)).not.toBeInTheDocument();
  });
});
