import { act, renderHook, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { getIndexHealth } from '../../../lib/monitor_api';
import { useIndexHealthStatus } from './useIndexHealthStatus';

vi.mock('../../../lib/monitor_api', () => ({ getIndexHealth: vi.fn() }));

it('loads and refreshes Rust-owned index diagnostics without monitor-dependent options', async () => {
  getIndexHealth.mockResolvedValueOnce({ screenshots_count: 12, ocr_rows_count: 34 });
  getIndexHealth.mockResolvedValueOnce({ screenshots_count: 15, ocr_rows_count: 50 });
  const { result } = renderHook(useIndexHealthStatus);
  await waitFor(() => expect(result.current.indexHealth).toMatchObject({ screenshots_count: 12, ocr_rows_count: 34 }));
  await act(async () => result.current.loadIndexHealth());
  expect(result.current.indexHealth).toMatchObject({ screenshots_count: 15, ocr_rows_count: 50 });
  expect(getIndexHealth.mock.calls).toEqual([[], []]);
});
