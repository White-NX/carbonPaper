import React from 'react';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { openUrl } from '@tauri-apps/plugin-opener';
import { computeLinkScores } from '../lib/monitor_api';
import { getSnapshotRecapContext } from '../lib/recap_api';
import DetailCard from './DetailCard';

vi.mock('react-i18next', () => ({ useTranslation: () => ({
  t: (key, options) => key === 'sidebar.recap.recordedTime' ? `${key}:${options.time}` : key,
  i18n: { language: 'en' },
}) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/plugin-opener', () => ({ openUrl: vi.fn(async () => {}) }));
vi.mock('../lib/monitor_api', () => ({ computeLinkScores: vi.fn(async () => []), updateScreenshotCategory: vi.fn() }));
vi.mock('../lib/recap_api', async (original) => ({ ...await original(), getSnapshotRecapContext: vi.fn() }));
vi.mock('./OfficeDocumentEntry', () => ({ default: () => null }));

const start = Date.UTC(2026, 0, 1, 0, 0);
const item = { date: '2026-01-01', calendar: { time_zone: 'Asia/Tokyo' }, activity_id: 'a1', task_id: 'task',
  task_title: 'Review capture settings', text: 'Compared event association choices.', details: [{ text: 'Keep separate activities in one window.', evidence_ids: [1] }], start_ms: start, end_ms: start + 180000 };
const event = (id) => ({ id, appName: 'Editor', windowTitle: 'Capture settings', timestamp: start + 600000 });
const advance = (ms = 120) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
let writeText;
beforeEach(() => {
  vi.useFakeTimers();
  writeText = vi.fn(async () => {});
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
  openUrl.mockReset().mockResolvedValue();
  computeLinkScores.mockReset().mockResolvedValue([]);
  getSnapshotRecapContext.mockReset().mockResolvedValue({ status: 'ready', items: [item] });
});
afterEach(() => vi.useRealTimers());

describe('snapshot detail recap', () => {
  it('expands in place and links directly to the saved activity', async () => {
    const open = vi.fn();
    render(<DetailCard selectedEvent={event(1)} isAuthenticated onOpenRecap={open} />);
    await advance();
    const row = screen.getByRole('button', { name: item.task_title });
    expect(row).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByRole('button', { name: 'sidebar.recap.openDetails' })).not.toBeInTheDocument();
    expect(screen.getByText('sidebar.recap.recordedTime:09:00–09:03')).toBeInTheDocument();
    fireEvent.click(row);
    expect(row).toHaveAttribute('aria-expanded', 'true');
    const card = screen.getByRole('region', { name: 'sidebar.details.title' });
    expect(within(card).getByText('Capture settings')).toBeInTheDocument();
    expect(within(card).getByText(item.text)).toBeInTheDocument();
    expect(within(card).queryByText(item.details[0].text)).not.toBeInTheDocument();
    expect(screen.queryByRole('menu')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'sidebar.recap.openDetails' }));
    expect(open).toHaveBeenCalledWith({ date: item.date, task_id: item.task_id, activity_id: item.activity_id, screenshot_id: 1 });
  });

  it('preserves expansion within the same event and resets it for another event', async () => {
    getSnapshotRecapContext.mockImplementation(async (id) => ({ status: 'ready', items: [{ ...item, activity_id: `a${id}`, task_id: id === 3 ? 'other' : item.task_id }] }));
    const { rerender } = render(<DetailCard selectedEvent={event(1)} isAuthenticated />);
    await advance();
    fireEvent.click(screen.getByRole('button', { name: item.task_title }));
    rerender(<DetailCard selectedEvent={event(2)} isAuthenticated />);
    expect(screen.queryByText(item.text)).not.toBeInTheDocument();
    await advance();
    expect(screen.getByRole('button', { name: item.task_title })).toHaveAttribute('aria-expanded', 'true');
    rerender(<DetailCard selectedEvent={event(3)} isAuthenticated />);
    await advance();
    expect(screen.getByRole('button', { name: item.task_title })).toHaveAttribute('aria-expanded', 'false');
  });

  it('holds an expanded card open and resumes dismissal after collapse', async () => {
    render(<DetailCard selectedEvent={event(1)} isAuthenticated />);
    await advance();
    const row = screen.getByRole('button', { name: item.task_title });
    fireEvent.click(row);
    await advance(6000);
    expect(screen.getByRole('region', { name: 'sidebar.details.title' })).toBeInTheDocument();
    fireEvent.click(row);
    await advance(5000);
    expect(screen.queryByRole('region', { name: 'sidebar.details.title' })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'sidebar.details.title' }));
    expect(screen.getByRole('region', { name: 'sidebar.details.title' })).toBeInTheDocument();
  });

  it('holds keyboard focus open and clears recap content on lock', async () => {
    const { rerender } = render(<DetailCard selectedEvent={event(1)} isAuthenticated />);
    await advance();
    const row = screen.getByRole('button', { name: item.task_title });
    act(() => row.focus());
    await advance(6000);
    expect(screen.getByRole('region', { name: 'sidebar.details.title' })).toBeInTheDocument();
    rerender(<DetailCard selectedEvent={event(1)} isAuthenticated={false} />);
    expect(screen.queryByText(item.task_title)).not.toBeInTheDocument();
    expect(screen.queryByText(item.text)).not.toBeInTheDocument();
  });

  it('hides pending periods and unmatched records without a navigation button', async () => {
    const open = vi.fn();
    getSnapshotRecapContext.mockResolvedValueOnce({ status: 'pending', items: [] });
    const { rerender } = render(<DetailCard selectedEvent={event(1)} isAuthenticated onOpenRecap={open} />);
    await advance();
    expect(getSnapshotRecapContext).toHaveBeenLastCalledWith(1);
    expect(screen.queryByRole('region', { name: 'sidebar.recap.title' })).not.toBeInTheDocument();
    expect(screen.queryByText('sidebar.recap.pending')).not.toBeInTheDocument();
    getSnapshotRecapContext.mockResolvedValueOnce({ status: 'unmatched', items: [] });
    rerender(<DetailCard selectedEvent={event(2)} isAuthenticated onOpenRecap={open} />);
    await advance();
    expect(getSnapshotRecapContext).toHaveBeenLastCalledWith(2);
    expect(screen.queryByRole('region', { name: 'sidebar.recap.title' })).not.toBeInTheDocument();
    expect(screen.queryByText('sidebar.recap.unmatched')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'sidebar.recap.openDetails' })).not.toBeInTheDocument();
  });
});

describe('snapshot detail links', () => {
  it('copies the current page and visible links without opening them in the browser', async () => {
    const pageUrl = 'https://www.bilibili.com/video/BV1test';
    const visibleUrl = 'https://www.bilibili.com/video/BV2other';
    computeLinkScores.mockResolvedValue([{ text: 'Related video', url: visibleUrl }]);

    render(
      <DetailCard
        selectedEvent={event(1)}
        selectedDetails={{ record: { id: 1, page_url: pageUrl, visible_links: [{ text: 'Related video', url: visibleUrl }] } }}
        isAuthenticated
      />,
    );
    await advance();

    const copyButtons = screen.getAllByRole('button', { name: 'sidebar.links.copyLink' });
    expect(copyButtons).toHaveLength(2);

    await act(async () => {
      fireEvent.click(copyButtons[0]);
    });
    expect(writeText).toHaveBeenCalledWith(pageUrl);
    expect(openUrl).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'sidebar.links.copied' })).toBeInTheDocument();

    await advance(1500);
    expect(screen.queryByRole('button', { name: 'sidebar.links.copied' })).not.toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getAllByRole('button', { name: 'sidebar.links.copyLink' })[1]);
    });
    expect(writeText).toHaveBeenLastCalledWith(visibleUrl);
    expect(openUrl).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole('button', { name: /sidebar\.links\.currentPage/ }));
    expect(openUrl).toHaveBeenCalledWith(pageUrl);
  });

  it('clears copied link feedback on snapshot switch and leaves state clean when clipboard fails', async () => {
    const details = { record: { id: 1, page_url: 'https://example.com/one' } };
    const { rerender } = render(<DetailCard selectedEvent={event(1)} selectedDetails={details} isAuthenticated />);
    await advance();

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'sidebar.links.copyLink' }));
    });
    expect(screen.getByRole('button', { name: 'sidebar.links.copied' })).toBeInTheDocument();

    rerender(
      <DetailCard
        selectedEvent={event(2)}
        selectedDetails={{ record: { id: 2, page_url: 'https://example.com/two' } }}
        isAuthenticated
      />,
    );
    await advance();
    expect(screen.queryByRole('button', { name: 'sidebar.links.copied' })).not.toBeInTheDocument();

    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
    writeText.mockRejectedValueOnce(new Error('Clipboard unavailable'));
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'sidebar.links.copyLink' }));
    });
    expect(screen.queryByRole('button', { name: 'sidebar.links.copied' })).not.toBeInTheDocument();
    consoleError.mockRestore();
  });
});
