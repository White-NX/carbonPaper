import React from 'react';
import { render } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key) => key }),
}));

import SessionBand from './SessionBand';
import { getProcessColor, withAlpha } from '../../lib/timeline_palette';

/** Milliseconds map to pixels one for one, so widths read straight off the block. */
const timeToX = (time) => time;

const BLOCK = {
  id: 'block-1',
  kind: 'app',
  start: 0,
  end: 400,
  durationMs: 400,
  appName: 'msedge.exe',
  processIcon: 'iVBORw0KGgo=',
  windowCount: 3,
  interruptions: 0,
  segments: [{ key: 's1', start: 0, appName: 'msedge.exe', windowTitle: 'Example' }],
};

function renderBand() {
  const { container } = render(
    <SessionBand blocks={[BLOCK]} timeToX={timeToX} width={500} height={28} />,
  );
  return container;
}

/**
 * The camera moves a band by scaling it horizontally, which is right for a block
 * standing over a stretch of time and wrong for everything drawn inside one. The
 * correction is a class rather than a prop, so nothing fails loudly when a label
 * loses it — hence these.
 */
describe('SessionBand under a scaled camera', () => {
  it('takes the horizontal scale back out of the icon', () => {
    const icon = renderBand().querySelector('img');
    expect(icon.className).toContain('tl-steady');
  });

  it('holds the app name to the left edge it is laid out against', () => {
    const name = renderBand().querySelector('.tl-steady-left');
    expect(name.className).toContain('tl-steady');
    expect(renderBand().textContent).toContain('msedge.exe');
  });

  it('holds the duration to the right edge `ml-auto` puts it on', () => {
    const duration = [...renderBand().querySelectorAll('span')]
      .find((node) => node.textContent === 'timeline.duration.seconds');
    expect(duration.className).toContain('tl-steady');
    expect(duration.className).toContain('tl-steady-right');
  });

  it('leaves the detail text clipped by a box the camera still stretches', () => {
    // The innermost match, because the detail is wrapped and both carry the text.
    const detail = [...renderBand().querySelectorAll('span')]
      .find((node) => node.textContent === 'timeline.session.windows' && node.children.length === 0);

    // The text itself is corrected...
    expect(detail.className).toContain('tl-steady');

    // ...but what cuts it off is not, so the slot it is cut to is the one the
    // block actually has on screen. Corrected, a band drawn wider than it is
    // now would let the detail run out over the duration beside it.
    expect(detail.parentElement.className).toContain('overflow-hidden');
    expect(detail.parentElement.className).not.toContain('tl-steady');
  });
});

it('renders isolated snapshots as marks and keeps a visible gap between blocks of the same app', () => {
  const point = { ...BLOCK, id: 'point', start: 0, end: 0, durationMs: null, segments: [{ ...BLOCK.segments[0], end: 0 }] };
  const next = { ...BLOCK, id: 'next', start: 70, end: 350, durationMs: null };
  const { container } = render(<SessionBand blocks={[point, next]} timeToX={timeToX} width={350} height={44} />);
  expect(container.querySelector('[data-timeline-item="snapshot"]')).toHaveStyle({ left: '0px' });
  expect(container.querySelector('[data-timeline-item="session"]')).toHaveStyle({
    left: '70px', width: '280px', borderTopLeftRadius: '2px',
  });
  expect(container).not.toHaveTextContent('timeline.duration.seconds');
});

it('renders a measured subpixel activity as a narrow mark in a small view', () => {
  const measured = { ...BLOCK, end: 1, durationMs: 1, segments: [{ ...BLOCK.segments[0], end: 1 }] };
  const { container } = render(<SessionBand blocks={[measured]} timeToX={timeToX} width={360} height={44} />);
  expect(container.querySelector('[data-timeline-item="snapshot"]')).toHaveStyle({ width: '2px' });
  expect(container.querySelector('[data-timeline-item="session"]')).toBeNull();
});

it('joins timed blocks across app changes and keeps an adjoining narrow activity in the band', () => {
  const first = { ...BLOCK, end: 100, count: 1 };
  const point = { ...BLOCK, id: 'point', start: 50, end: 50, count: 1, durationMs: null };
  const narrow = { ...BLOCK, id: 'narrow', appName: 'chrome.exe', start: 100, end: 101, count: 0 };
  const adjacent = { ...BLOCK, id: 'adjacent', appName: 'chrome.exe', start: 101, end: 200, count: 1 };
  const separated = { ...BLOCK, id: 'separated', start: 215, end: 350, count: 1 };
  const { container } = render(
    <SessionBand blocks={[first, point, narrow, adjacent, separated]} timeToX={timeToX} width={350} height={44} />,
  );
  const [firstBlock, narrowBlock, adjacentBlock, separatedBlock] = container.querySelectorAll('[data-timeline-item="session"]');
  const chrome = getProcessColor('chrome.exe');
  expect(firstBlock).toHaveStyle({ width: '100px', borderTopRightRadius: '0' });
  expect(narrowBlock).toHaveStyle({
    left: '100px', width: '1px', borderTopLeftRadius: '0', borderTopRightRadius: '0',
    backgroundColor: withAlpha(chrome, 0.15),
  });
  expect(adjacentBlock).toHaveStyle({
    left: '101px', width: '99px', borderTopLeftRadius: '0', borderTopRightRadius: '2px',
    backgroundColor: withAlpha(chrome, 0.32),
  });
  expect(separatedBlock).toHaveStyle({ left: '215px', borderTopLeftRadius: '2px' });
  expect(container.querySelectorAll('[data-timeline-item="snapshot"]')).toHaveLength(1);
});
