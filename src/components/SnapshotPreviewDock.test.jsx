import React from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { openUrl } from '@tauri-apps/plugin-opener';
import { fetchImage, getScreenshotDetails } from '../lib/monitor_api';
import SnapshotPreviewDock from './SnapshotPreviewDock';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key) => key,
  }),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock('@tauri-apps/plugin-opener', () => ({
  openUrl: vi.fn(async () => {}),
}));

vi.mock('../lib/monitor_api', () => ({
  fetchImage: vi.fn(async () => 'data:image/png;base64,abc'),
  getScreenshotDetails: vi.fn(),
}));

vi.mock('./InspectorImage', () => ({
  InspectorImage: () => <div data-testid="inspector-image" />,
}));

vi.mock('./ThumbnailCard', () => ({
  CategoryBadge: ({ category }) => <span>{category}</span>,
}));

vi.mock('./OfficeDocumentEntry', () => ({
  default: () => null,
}));

vi.mock('./SnapshotSourceAction', () => ({
  default: () => null,
}));

describe('SnapshotPreviewDock links', () => {
  let writeText;

  beforeEach(() => {
    writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    openUrl.mockReset().mockResolvedValue();
    fetchImage.mockReset().mockResolvedValue('data:image/png;base64,abc');
    getScreenshotDetails.mockReset();
  });

  it('copies the page URL without opening it and keeps OCR copy state independent', async () => {
    const pageUrl = 'https://www.bilibili.com/video/BV1test';
    getScreenshotDetails.mockResolvedValue({
      record: {
        id: 10,
        process_name: 'chrome.exe',
        window_title: 'Video',
        page_url: pageUrl,
        created_at: 1762343307,
      },
      ocr_results: [{ id: 1, text: 'Video transcript' }],
    });

    render(
      <SnapshotPreviewDock
        tabs={[{ screenshot_id: 10, window_title: 'Video' }]}
        activeKey="id:10"
        standalone
      />,
    );

    const openLinkButton = await screen.findByRole('button', { name: pageUrl });
    const copyLinkButton = screen.getByRole('button', { name: 'snapshotPreview.copyLink' });

    await act(async () => {
      fireEvent.click(copyLinkButton);
    });

    expect(writeText).toHaveBeenCalledWith(pageUrl);
    expect(openUrl).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'snapshotPreview.copied' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'snapshotPreview.copy' })).toBeInTheDocument();

    fireEvent.click(openLinkButton);
    expect(openUrl).toHaveBeenCalledWith(pageUrl);
  });

  it('copies extracted OCR URLs individually and resets copied state on tab change', async () => {
    getScreenshotDetails.mockImplementation(async (id) => {
      if (id === 1) {
        return {
          record: { id: 1, process_name: 'chrome.exe', window_title: 'First' },
          ocr_results: [
            { id: 1, text: 'Visit https://example.com/first' },
            { id: 2, text: 'Or https://example.com/second' },
          ],
        };
      }
      return {
        record: { id: 2, process_name: 'chrome.exe', window_title: 'Second', page_url: 'https://example.com/tab2' },
        ocr_results: [],
      };
    });

    const { rerender } = render(
      <SnapshotPreviewDock
        tabs={[
          { screenshot_id: 1, window_title: 'First' },
          { screenshot_id: 2, window_title: 'Second' },
        ]}
        activeKey="id:1"
        standalone
      />,
    );

    await screen.findByRole('button', { name: 'https://example.com/second' });
    const copyButtons = screen.getAllByRole('button', { name: 'snapshotPreview.copyLink' });
    expect(copyButtons).toHaveLength(2);

    await act(async () => {
      fireEvent.click(copyButtons[1]);
    });
    expect(writeText).toHaveBeenCalledWith('https://example.com/second');
    expect(screen.getByRole('button', { name: 'snapshotPreview.copied' })).toBeInTheDocument();

    rerender(
      <SnapshotPreviewDock
        tabs={[
          { screenshot_id: 1, window_title: 'First' },
          { screenshot_id: 2, window_title: 'Second' },
        ]}
        activeKey="id:2"
        standalone
      />,
    );

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'https://example.com/tab2' })).toBeInTheDocument();
    });
    expect(screen.queryByRole('button', { name: 'snapshotPreview.copied' })).not.toBeInTheDocument();
  });
});
