import { describe, expect, it } from 'vitest';
import {
  aggregateAppDistribution,
  buildOverviewSessions,
  buildSessions,
  collapseSessions,
  getActivityKey,
  mergeSortedEvents,
  pruneEvents,
  SNAPSHOT_GROUP_GAP_MS,
  visibleSessionBlocks,
} from './timeline_sessions';
import { createTimelineIndex } from './timeline_index';

const event = (id, timestamp, appName, windowTitle = '') => ({
  id,
  timestamp,
  appName,
  windowTitle,
});

describe('getActivityKey', () => {
  it('treats different windows of one app as different activities', () => {
    expect(getActivityKey('msedge', 'GitHub')).not.toBe(getActivityKey('msedge', 'comma.ai'));
  });

  it('tolerates missing fields', () => {
    expect(getActivityKey(undefined, undefined)).toBe('::');
  });
});

it('colors occupied overview buckets, joining adjacent samples of the same app', () => {
  const bucketMs = 600_000;
  const sessions = buildOverviewSessions([
    event(1, 25_000, 'chrome.exe'),
    event(2, bucketMs + 25_000, 'chrome.exe'),
    event(3, 3 * bucketMs + 25_000, 'qq.exe'),
  ], bucketMs, 3 * bucketMs + 90_000);
  expect(collapseSessions(sessions)).toMatchObject([
    { appName: 'chrome.exe', start: 0, end: 2 * bucketMs, durationMs: null },
    { appName: 'qq.exe', start: 3 * bucketMs, end: 3 * bucketMs + 90_000, durationMs: null },
  ]);
});

it('hides isolated usage only when neither its app name nor its icon fits', () => {
  const blocks = [
    { id: 'capture', start: 0, end: 20, count: 1 },
    { id: 'joined', start: 20, end: 22, count: 0 },
    { id: 'narrow', start: 30, end: 54, count: 0, appName: 'Notepad' },
    { id: 'icon', start: 60, end: 86, count: 0, processIcon: 'icon' },
    { id: 'label', start: 90, end: 174, count: 0, appName: 'Explorer' },
    { id: 'unknown', start: 180, end: 300, count: 0 },
    { id: 'point', start: 320, end: 320, count: 1 },
  ];
  expect(visibleSessionBlocks(blocks, 1).map((block) => block.id)).toEqual([
    'capture', 'joined', 'icon', 'label', 'point',
  ]);
  expect(visibleSessionBlocks(blocks, 4).map((block) => block.id)).toContain('narrow');
});

describe('buildSessions', () => {
  it('merges consecutive events of the same activity within an exact snapshot group', () => {
    const sessions = buildSessions([
      event(1, 1000, 'msedge', 'GitHub'),
      event(2, 2000, 'msedge', 'GitHub'),
      event(3, 3000, 'Code', 'Timeline.jsx'),
    ], { snapshotGroups: [{ start: 1000, end: 3000 }] });
    expect(sessions).toHaveLength(2);
    expect(sessions[0].count).toBe(2);
    expect(sessions[1].appName).toBe('Code');
  });

  it('uses unsampled timestamps to group dense old history without inventing a duration', () => {
    const index = createTimelineIndex([[1, 0], [2, 20_000], [3, 40_000], [4, 60_000]], 0, 70_000);
    const events = [event(1, 0, 'Code'), event(3, 40_000, 'Code')];
    const blocks = collapseSessions(buildSessions(events, { snapshotGroups: index.snapshotGroups(SNAPSHOT_GROUP_GAP_MS) }));
    expect(blocks).toMatchObject([{ start: 0, end: 60_000, durationMs: null }]);
  });

  it.each(['shellhost.exe', 'other.exe'])('preserves the 94-minute hole before %s when zoomed out', (app) => {
    const later = 5_657_000;
    const index = createTimelineIndex([[1, 0], [2, later]], 0, later);
    const events = [event(1, 0, 'shellhost.exe', 'Quick Settings'), event(2, later, app, 'Quick Settings')];
    const sessions = buildSessions(events, { snapshotGroups: index.snapshotGroups(SNAPSHOT_GROUP_GAP_MS) });
    expect(collapseSessions(sessions, { minBlockMs: 120_000, maxGapMs: 20_000 })).toMatchObject([
      { start: 0, end: 0, durationMs: null },
      { start: later, end: later, durationMs: null },
    ]);
  });

  it('uses matching observed bounds and keeps unobserved screenshots as points', () => {
    const sessions = buildSessions([
      event(1, 1000, 'ShellHost.exe'),
      event(2, 7000, 'Code'),
      event(3, 36_000, 'Edge.exe'),
      event(4, 12_000_000, 'edge.exe'),
    ], {
      snapshotGroups: [{ start: 1000, end: 36_000 }],
      usage: {
        covered: [[1250, 11_000_000]],
        processes: ['shellhost', 'edge.exe'],
        active: [[1250, 4200, 0], [30_000, 11_000_000, 1]],
      },
    });
    expect(collapseSessions(sessions)).toMatchObject([
      { start: 1250, end: 4200, durationMs: 2950 },
      { start: 7000, end: 7000, durationMs: null },
      { start: 30_000, end: 11_000_000, durationMs: 10_970_000 },
      { start: 12_000_000, end: 12_000_000, durationMs: null },
    ]);
  });

  it('draws adjacent blocks from screenshots between observations and preserves a recorded idle gap', () => {
    const screenshots = [
      event(1, 4000, 'msedge.exe', 'Docs'),
      event(2, 19_000, 'msedge.exe', 'Docs'),
      event(3, 34_000, 'Code.exe', 'Editor'),
      event(4, 49_000, 'Code.exe', 'Editor'),
      event(5, 70_000, 'Code.exe', 'Editor'),
      event(6, 85_000, 'Code.exe', 'Editor'),
      event(7, 160_000, 'qq.exe'),
    ];
    const usage = { covered: [[0, 2000], [52_000, 68_000]], active: [], processes: [] };
    expect(collapseSessions(buildSessions(screenshots, { usage }))).toMatchObject([
      { appName: 'msedge.exe', start: 4000, end: 34_000, count: 2, durationMs: null },
      { appName: 'Code.exe', start: 34_000, end: 52_000, count: 2, durationMs: null },
      { appName: 'Code.exe', start: 70_000, end: 85_000, count: 2, durationMs: null },
      { appName: 'qq.exe', start: 160_000, end: 160_000, count: 1 },
    ]);
  });

  it('fills continuous recorded activity across a missing screenshot and folds only up to the next gap', () => {
    const sessions = buildSessions([
      event(1, 1000, 'Chrome.EXE', 'Docs'),
      event(2, 12_000, 'shellhost.exe'),
      event(3, 17_000, 'qq.exe'),
    ], {
      usage: {
        processes: ['chrome.exe', 'msedge.exe', 'qq.exe'],
        active: [[0, 8000, 0], [8000, 16_000, 1], [16_000, 22_000, 2], [22_500, 30_000, 1]],
      },
    });
    expect(collapseSessions(sessions)).toMatchObject([
      { start: 0, end: 8000, appName: 'chrome.exe', count: 1, firstEvent: { id: 1 } },
      { start: 8000, end: 16_000, appName: 'msedge.exe', count: 0, firstEvent: null },
      { start: 12_000, end: 12_000, appName: 'shellhost.exe', count: 1 },
      { start: 16_000, end: 22_000, appName: 'qq.exe', count: 1 },
      { start: 22_500, end: 30_000, appName: 'msedge.exe', count: 0 },
    ]);
    expect(collapseSessions(sessions, { minBlockMs: 10_000 })).toMatchObject([
      { start: 0, end: 22_000, durationMs: 22_000, count: 2, switches: 2 },
      { start: 12_000, end: 12_000, appName: 'shellhost.exe', count: 1 },
      { start: 22_500, end: 30_000, durationMs: 7500, count: 0 },
    ]);
  });

  it('shows recorded activity even if there are no screenshots in the range', () => {
    const sessions = buildSessions([], {
      usage: { processes: ['qq.exe'], active: [[1000, 9000, 0]] },
    });
    expect(collapseSessions(sessions)).toMatchObject([
      { start: 1000, end: 9000, durationMs: 8000, appName: 'qq.exe', count: 0, firstEvent: null },
    ]);
  });

  it('joins iconless browser intervals to adjacent captures without bridging a gap or another app', () => {
    const sessions = buildSessions([
      { ...event(1, 5000, 'msedge.exe', 'First tab'), processIcon: 'first-icon' },
      { ...event(2, 10_000, 'msedge.exe', 'Second tab'), processIcon: 'second-icon' },
    ], {
      usage: {
        processes: ['msedge.exe', 'MSEdge', 'code.exe'],
        active: [[0, 4000, 1], [4000, 7000, 0], [7000, 9000, 0], [9000, 12_000, 0],
          [12_000, 15_000, 0], [16_000, 20_000, 0], [20_000, 24_000, 2], [24_000, 28_000, 0]],
      },
    });
    expect(collapseSessions(sessions)).toMatchObject([
      { start: 0, end: 9000, count: 1, durationMs: 9000, windowTitle: 'First tab', processIcon: 'first-icon' },
      { start: 9000, end: 15_000, count: 1, durationMs: 6000, windowTitle: 'Second tab', processIcon: 'second-icon' },
      { start: 16_000, end: 20_000, count: 0, appName: 'msedge.exe' },
      { start: 20_000, end: 24_000, count: 0, appName: 'code.exe' },
      { start: 24_000, end: 28_000, count: 0, appName: 'msedge.exe' },
    ]);
  });

  it('returns nothing for an empty input', () => {
    expect(buildSessions([])).toEqual([]);
    expect(buildSessions(null)).toEqual([]);
  });

  it('splits a group when the same app changes window', () => {
    const sessions = buildSessions([
      event(1, 1000, 'msedge', 'GitHub'),
      event(2, 2000, 'msedge', 'comma.ai'),
    ], { snapshotGroups: [{ start: 1000, end: 2000 }] });
    expect(sessions).toHaveLength(2);
  });
});

describe('collapseSessions', () => {
  /** Helper to create contiguous activity segments. */
  const activities = (specs) => {
    let cursor = 0;
    return specs.map(([appName, windowTitle, duration]) => {
      const activity = {
        key: getActivityKey(appName, windowTitle),
        appName,
        windowTitle,
        processIcon: null,
        category: null,
        start: cursor,
        end: cursor + duration,
        count: 1,
        firstEvent: { id: cursor, timestamp: cursor, appName, windowTitle },
      };
      cursor += duration;
      return activity;
    });
  };

  it('leaves wide activities alone', () => {
    const blocks = collapseSessions(
      activities([['Code', 'a.js', 5000], ['msedge', 'GitHub', 5000]]),
      { minBlockMs: 1000 },
    );

    expect(blocks.map((block) => block.kind)).toEqual(['activity', 'activity']);
    expect(blocks[0].windowTitle).toBe('a.js');
  });

  it('folds a run of title flicker into one app block', () => {
    const blocks = collapseSessions(
      activities([
        ['wt', 'claude ~/a', 200],
        ['wt', 'claude ~/b', 300],
        ['wt', 'claude ~/c', 250],
        ['wt', 'claude ~/d', 150],
      ]),
      { minBlockMs: 1000 },
    );

    expect(blocks).toHaveLength(1);
    expect(blocks[0].kind).toBe('app');
    expect(blocks[0].appName).toBe('wt');
    expect(blocks[0].windowCount).toBe(4);
    expect(blocks[0].switches).toBe(3);
    expect(blocks[0].interruptions).toBe(0);
    // Block boundaries remain unchanged
    expect(blocks[0].start).toBe(0);
    expect(blocks[0].end).toBe(900);
  });

  it('keeps a dominant app and counts the rest as interruptions', () => {
    const blocks = collapseSessions(
      activities([
        ['wt', 'claude ~/a', 400],
        ['msedge', 'docs', 100],
        ['wt', 'claude ~/b', 400],
      ]),
      { minBlockMs: 1000 },
    );

    expect(blocks).toHaveLength(1);
    expect(blocks[0].kind).toBe('app');
    expect(blocks[0].appName).toBe('wt');
    expect(blocks[0].interruptions).toBe(1);
    // Interrupted segments are retained
    expect(blocks[0].segments).toHaveLength(3);
  });

  it('calls a run mixed when nobody dominates', () => {
    const blocks = collapseSessions(
      activities([
        ['wt', 'a', 400],
        ['msedge', 'b', 350],
        ['Code', 'c', 300],
      ]),
      { minBlockMs: 1000 },
    );

    expect(blocks).toHaveLength(1);
    expect(blocks[0].kind).toBe('mixed');
    expect(blocks[0].appName).toBeNull();
    expect(blocks[0].appCount).toBe(3);
    expect(blocks[0].switches).toBe(2);
    // Sorted by duration descending
    expect(blocks[0].apps.map((app) => app.appName)).toEqual(['wt', 'msedge', 'Code']);
    expect(blocks[0].apps[0].ratio).toBeCloseTo(400 / 1050);
  });

  it('lists at most six apps but reports the true total', () => {
    const blocks = collapseSessions(
      activities([
        ['a', '', 400], ['b', '', 350], ['c', '', 300], ['d', '', 250],
        ['e', '', 200], ['f', '', 150], ['g', '', 100], ['h', '', 50],
      ]),
      { minBlockMs: 1000 },
    );

    expect(blocks[0].kind).toBe('mixed');
    // Store up to max app slices
    expect(blocks[0].apps).toHaveLength(6);
    expect(blocks[0].appCount).toBe(8);
  });

  it('does not let a patch of flicker split one app into three blocks', () => {
    const blocks = collapseSessions(
      activities([
        ['wt', 'claude ~/a', 5000],
        ['wt', 'claude ~/b', 200],
        ['wt', 'claude ~/c', 200],
        ['wt', 'claude ~/d', 5000],
      ]),
      { minBlockMs: 1000 },
    );

    expect(blocks).toHaveLength(1);
    expect(blocks[0].kind).toBe('app');
    expect(blocks[0].end).toBe(10400);
    expect(blocks[0].windowCount).toBe(4);
  });

  it('preserves a wide usage-only span next to a folded block of the same app with screenshots', () => {
    const spans = activities([['code.exe', 'a.js', 200], ['code.exe', 'b.js', 200], ['code.exe', '', 5000]]);
    Object.assign(spans[2], { observed: true, count: 0, firstEvent: null });
    expect(collapseSessions(spans, { minBlockMs: 1000 })).toMatchObject([
      { start: 0, end: 400, count: 2 },
      { start: 400, end: 5400, durationMs: 5000, count: 0 },
    ]);
  });

  it('keeps two wide activities of one app apart', () => {
    const blocks = collapseSessions(
      activities([['wt', 'claude ~/a', 5000], ['wt', 'claude ~/b', 5000]]),
      { minBlockMs: 1000 },
    );

    // Wide activities remain separate
    expect(blocks).toHaveLength(2);
    expect(blocks.every((block) => block.kind === 'activity')).toBe(true);
  });

  it('leaves an isolated short activity visible', () => {
    const blocks = collapseSessions(
      activities([['Code', 'a.js', 5000], ['msedge', 'docs', 100], ['Code', 'b.js', 5000]]),
      { minBlockMs: 1000 },
    );

    expect(blocks.map((block) => block.appName)).toEqual(['Code', 'msedge', 'Code']);
  });

  it('passes everything through when no threshold is given', () => {
    const input = activities([['wt', 'a', 10], ['wt', 'b', 10]]);
    const blocks = collapseSessions(input);

    expect(blocks).toHaveLength(2);
    expect(blocks.every((block) => block.kind === 'activity')).toBe(true);
  });

  it('survives zero-length activities without dividing by zero', () => {
    const blocks = collapseSessions(
      activities([['a', '', 0], ['b', '', 0], ['c', '', 0]]),
      { minBlockMs: 1000 },
    );

    expect(blocks).toHaveLength(1);
    expect(blocks[0].kind).toBe('mixed');
    expect(blocks[0].apps.every((app) => Number.isFinite(app.ratio))).toBe(true);
  });

  it('folds gaps below the visible threshold without charging them as usage time', () => {
    const spans = activities([['a', 'one', 5000], ['a', 'two', 4000]])
      .map((activity) => ({ ...activity, observed: true }));
    spans[1].start += 650;
    spans[1].end += 650;
    expect(collapseSessions(spans, { minBlockMs: 10_000 })).toHaveLength(2);
    expect(collapseSessions(spans, { minBlockMs: 10_000, maxGapMs: 700 })).toMatchObject([
      { start: 0, end: 9650, durationMs: 9000, count: 2 },
    ]);
  });

  it('gives every block a distinct id', () => {
    const blocks = collapseSessions(
      activities([
        ['Code', 'a.js', 5000],
        ['wt', 'x', 100], ['msedge', 'y', 100], ['Code', 'z', 100],
        ['Code', 'b.js', 5000],
      ]),
      { minBlockMs: 1000 },
    );

    const ids = blocks.map((block) => block.id);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it('gives a folded block the same id as its first child', () => {
    const specs = [['Code', 'a.js', 5000], ['wt', 'x', 100], ['msedge', 'y', 100]];

    const expanded = collapseSessions(activities(specs), { minBlockMs: 1000 });
    const folded = collapseSessions(activities(specs), { minBlockMs: 20000 });

    expect(expanded).toHaveLength(2);
    expect(folded).toHaveLength(1);
    // Identity survives the fold, so zooming does not remount the block
    expect(folded[0].id).toBe(expanded[0].id);
  });

  it('breaks ties when two blocks claim the same start', () => {
    const instant = (appName) => ({
      key: getActivityKey(appName, ''),
      appName,
      windowTitle: '',
      processIcon: null,
      category: null,
      start: 0,
      end: 0,
      count: 1,
      firstEvent: { id: 0, timestamp: 0, appName, windowTitle: '' },
    });

    const blocks = collapseSessions([instant('a'), instant('b')], { minBlockMs: 0 });

    expect(blocks).toHaveLength(2);
    expect(new Set(blocks.map((block) => block.id)).size).toBe(2);
  });

  it('returns nothing for an empty input', () => {
    expect(collapseSessions([])).toEqual([]);
    expect(collapseSessions(null)).toEqual([]);
  });

  it('turns a half-day of real-looking churn into a handful of blocks', () => {
    const MINUTE = 60_000;
    const specs = [];

    // 2 hours terminal with frequent title updates
    for (let i = 0; i < 80; i += 1) specs.push(['wt', `claude step ${i}`, 1.5 * MINUTE]);
    // 20 minutes docs reading
    specs.push(['msedge', 'docs', 20 * MINUTE]);
    // 40 minutes switching between terminal and browser
    for (let i = 0; i < 20; i += 1) {
      specs.push([i % 2 === 0 ? 'wt' : 'msedge', `tab ${i}`, 2 * MINUTE]);
    }
    // 1 hour game
    specs.push(['game', 'Elden Ring', 60 * MINUTE]);

    // 7.5 minutes min block threshold
    const blocks = collapseSessions(activities(specs), { minBlockMs: 7.5 * MINUTE });

    expect(specs).toHaveLength(102);
    expect(blocks.map((block) => [block.kind, block.appName])).toEqual([
      ['app', 'wt'],
      ['activity', 'msedge'],
      ['mixed', null],
      ['activity', 'game'],
    ]);
    // Switches and window counts preserved
    expect(blocks[0].switches).toBe(79);
    expect(blocks[0].windowCount).toBe(80);
    expect(blocks[2].switches).toBe(19);
  });
});

describe('mergeSortedEvents', () => {
  it('merges two sorted runs keeping order', () => {
    const merged = mergeSortedEvents(
      [event(1, 1000, 'a'), event(3, 3000, 'a')],
      [event(2, 2000, 'a'), event(4, 4000, 'a')],
    );

    expect(merged.map((item) => item.timestamp)).toEqual([1000, 2000, 3000, 4000]);
  });

  it('drops duplicates by id', () => {
    const merged = mergeSortedEvents(
      [event(1, 1000, 'a'), event(2, 2000, 'a')],
      [event(2, 2000, 'a'), event(3, 3000, 'a')],
    );

    expect(merged.map((item) => item.id)).toEqual([1, 2, 3]);
  });

  it('handles either side being empty', () => {
    const one = [event(1, 1000, 'a')];
    expect(mergeSortedEvents([], one)).toHaveLength(1);
    expect(mergeSortedEvents(one, [])).toHaveLength(1);
  });
});

describe('pruneEvents', () => {
  const events = [
    event(1, 1000, 'a'),
    event(2, 2000, 'a'),
    event(3, 3000, 'a'),
    event(4, 4000, 'a'),
  ];

  it('keeps only what falls inside the window', () => {
    expect(pruneEvents(events, 2000, 3000).map((item) => item.id)).toEqual([2, 3]);
  });

  it('returns the same array when nothing needs dropping', () => {
    expect(pruneEvents(events, 0, 9000)).toBe(events);
  });

  it('can prune everything away', () => {
    expect(pruneEvents(events, 8000, 9000)).toEqual([]);
  });
});

describe('aggregateAppDistribution', () => {
  const buckets = [
    { timestamp: 0, count: 100, bucketMs: 1000 },
    { timestamp: 1000, count: 40, bucketMs: 1000 },
  ];

  it('splits a bucket by the app mix of its sampled events', () => {
    const result = aggregateAppDistribution(
      [
        event(1, 100, 'msedge'),
        event(2, 200, 'msedge'),
        event(3, 300, 'msedge'),
        event(4, 400, 'Code'),
        event(5, 1100, 'Code'),
      ],
      buckets,
    );

    const [first, second] = result;
    expect(first.slices).toHaveLength(2);
    expect(first.slices[0].appName).toBe('msedge');
    expect(first.slices[0].ratio).toBeCloseTo(0.75);
    // Slices calculated from sampling ratio
    expect(first.slices[0].count).toBe(75);
    expect(second.slices[0].appName).toBe('Code');
  });

  it('folds everything past maxSlices into one unnamed slice', () => {
    const result = aggregateAppDistribution(
      [
        event(1, 10, 'a'), event(2, 20, 'a'),
        event(3, 30, 'b'),
        event(4, 40, 'c'),
        event(5, 50, 'd'),
        event(6, 60, 'e'),
      ],
      [{ timestamp: 0, count: 60, bucketMs: 1000 }],
      2,
    );

    const slices = result[0].slices;
    expect(slices).toHaveLength(3);
    expect(slices[slices.length - 1].appName).toBeNull();
    expect(slices.reduce((sum, slice) => sum + slice.ratio, 0)).toBeCloseTo(1);
  });

  it('leaves buckets with no samples empty rather than guessing', () => {
    const result = aggregateAppDistribution([], buckets);
    expect(result[0].slices).toEqual([]);
  });

  it('returns nothing without buckets', () => {
    expect(aggregateAppDistribution([event(1, 0, 'a')], [])).toEqual([]);
  });
});
