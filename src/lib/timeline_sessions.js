/** Generate activity key from app name and window title. */
export function getActivityKey(appName, windowTitle) {
  return `${appName || ''}::${windowTitle || ''}`;
}

/** Unique deduplication key for an event. */
export function getEventKey(event) {
  if (!event) return null;
  if (event.id !== null && event.id !== undefined) return event.id;
  if (event.imagePath) return event.imagePath;
  return `${event.timestamp ?? 0}-${event.appName || ''}-${event.windowTitle || ''}`;
}

/** Index of first event with timestamp >= target. */
function lowerBound(events, target) {
  let low = 0;
  let high = events.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if (events[mid].timestamp < target) low = mid + 1;
    else high = mid;
  }
  return low;
}

/** Index of first event with timestamp > target. */
function upperBound(events, target) {
  let low = 0;
  let high = events.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if (events[mid].timestamp <= target) low = mid + 1;
    else high = mid;
  }
  return low;
}

export const SNAPSHOT_GROUP_GAP_MS = 30_000;
export const SESSION_APP_ICON_PX = 26;
export const SESSION_APP_NAME_PX = 84;

export function sessionIconSlots(width) {
  return Math.min(3, Math.max(1, Math.floor((width - SESSION_APP_ICON_PX) / 11) + 1));
}

function activityFromEvent(event, start, end) {
  return {
    key: getActivityKey(event.appName, event.windowTitle),
    appName: event.appName,
    windowTitle: event.windowTitle,
    processIcon: event.processIcon,
    category: event.category,
    start,
    end,
    observed: false,
    count: 1,
    firstEvent: event,
  };
}

function processKey(name) {
  return name?.toLowerCase().replace(/\.exe$/, '') || '';
}

/** Draw sampled application colors within occupied buckets at overview zooms. */
export function buildOverviewSessions(events, bucketMs, now = Date.now()) {
  if (!bucketMs) return [];
  const sessions = [];
  for (const event of events) {
    if (!event.appName) continue;
    const start = Math.floor(event.timestamp / bucketMs) * bucketMs;
    const end = Math.min(start + bucketMs, Math.max(now, event.timestamp));
    const previous = sessions[sessions.length - 1];
    if (previous?.end === start && previous.appName === event.appName) {
      previous.end = end;
      previous.count += 1;
      if (!previous.processIcon) previous.processIcon = event.processIcon;
    } else {
      sessions.push(activityFromEvent({ ...event, windowTitle: null }, start, end));
    }
  }
  return sessions;
}

function groupSnapshots(events) {
  const groups = [];
  for (const { timestamp } of events) {
    const previous = groups[groups.length - 1];
    if (previous && timestamp - previous.end <= SNAPSHOT_GROUP_GAP_MS) previous.end = timestamp;
    else groups.push({ start: timestamp, end: timestamp });
  }
  return groups;
}

/** Join adjacent observations of one app when either side has no capture to label it. */
function mergeUsageOnlySessions(observed) {
  const sessions = [];
  for (const activity of observed) {
    const previous = sessions[sessions.length - 1];
    if (previous?.end === activity.start && (!previous.count || !activity.count)
      && processKey(previous.appName) === processKey(activity.appName)) {
      if (previous.count) {
        previous.end = activity.end;
      } else {
        activity.start = previous.start;
        sessions[sessions.length - 1] = activity;
      }
    } else {
      sessions.push(activity);
    }
  }
  return sessions;
}

/** Attach screenshots to measured activity and fill uncovered runs from captures. */
export function buildSessions(events, { snapshotGroups, usage = null } = {}) {
  const screenshots = events || [];
  const groups = snapshotGroups?.length ? snapshotGroups : groupSnapshots(screenshots);
  const active = usage?.active || [];
  const covered = usage?.covered ?? active;
  const processNames = usage?.processes || [];
  const processKeys = processNames.map(processKey);
  const observed = active.map(([start, end, process]) => {
    const appName = processNames[process];
    return {
      key: getActivityKey(appName, null),
      appName,
      windowTitle: null,
      processIcon: null,
      category: null,
      start,
      end,
      observed: true,
      count: 0,
      firstEvent: null,
    };
  });
  const unobserved = [];
  let groupIndex = 0;
  let usageIndex = 0;
  let coverageIndex = 0;
  let snapshotGroup = null;
  let snapshotActivity = null;
  for (const event of screenshots) {
    const { timestamp } = event;
    while (active[usageIndex]?.[1] <= timestamp) usageIndex += 1;
    // Screenshot timestamps are stored at second resolution. Match the
    // application against observations that overlap that second.
    const app = processKey(event.appName);
    let activity;
    for (let i = usageIndex; app && active[i]?.[0] < timestamp + 1000; i += 1) {
      if (processKeys[active[i][2]] === app) {
        activity = observed[i];
        break;
      }
    }
    if (activity) {
      if (activity.count === 0) {
        activity.key = getActivityKey(activity.appName, event.windowTitle);
        activity.windowTitle = event.windowTitle;
        activity.processIcon = event.processIcon;
        activity.category = event.category;
        activity.firstEvent = event;
      } else if (activity.windowTitle !== event.windowTitle) {
        activity.windowTitle = null;
      }
      activity.count += 1;
      snapshotActivity = null;
      continue;
    }

    while (groups[groupIndex]?.end < timestamp) groupIndex += 1;
    while (covered[coverageIndex]?.[1] <= timestamp) coverageIndex += 1;
    const group = groups[groupIndex];
    const nextCoverage = covered[coverageIndex]?.[0] ?? Infinity;
    if (app && timestamp < nextCoverage && group?.start <= timestamp) {
      if (snapshotActivity && group === snapshotGroup && snapshotActivity.end >= timestamp) {
        if (snapshotActivity.key === getActivityKey(event.appName, event.windowTitle)) {
          snapshotActivity.count += 1;
          continue;
        }
        snapshotActivity.end = timestamp;
      }
      snapshotGroup = group;
      snapshotActivity = activityFromEvent(event, timestamp, Math.min(group.end, nextCoverage));
      unobserved.push(snapshotActivity);
      continue;
    }

    if (snapshotActivity && snapshotGroup === group) snapshotActivity.end = Math.min(snapshotActivity.end, timestamp);
    snapshotActivity = null;
    unobserved.push(activityFromEvent(event, timestamp, timestamp));
  }
  return mergeUsageOnlySessions(observed).concat(unobserved)
    .sort((left, right) => left.start - right.start || right.end - left.end);
}

/**
 * Identify a display block by where it starts rather than by what it holds.
 *
 * A folded block always starts where its first child starts, so the same id
 * survives folding and unfolding. React then keeps the element across zoom
 * levels instead of tearing it down and building a new one, which is both what
 * stops icons from flashing and what makes an expand transition possible at all.
 */
function blockId(start) {
  return `blk-${start}`;
}

/** Default ratio for an app to dominate a run of short activities. */
const DEFAULT_DOMINANT_RATIO = 0.65;

/** Max app slices in a mixed block. */
const MIXED_APP_SLICES = 6;

/** Recalculate block metrics. */
function refreshAppBlockStats(block) {
  const titles = new Set();
  const apps = new Set();
  let interruptions = 0;

  for (const segment of block.segments) {
    apps.add(segment.appName || '');
    if (segment.appName === block.appName) titles.add(segment.windowTitle || '');
    else interruptions += 1;
  }

  block.windowCount = titles.size;
  block.appCount = apps.size;
  block.interruptions = interruptions;
  block.switches = Math.max(0, block.segments.length - 1);
}

/** Convert a wide activity to an activity block. */
function toActivityBlock(activity) {
  return {
    kind: 'activity',
    id: blockId(activity.start),
    appName: activity.appName,
    windowTitle: activity.windowTitle,
    processIcon: activity.processIcon,
    category: activity.category,
    start: activity.start,
    end: activity.end,
    durationMs: activity.observed ? activity.end - activity.start : null,
    count: activity.count,
    firstEvent: activity.firstEvent,
    segments: [activity],
    windowCount: 1,
    switches: 0,
    interruptions: 0,
    apps: null,
    appCount: 1,
  };
}

function measuredDuration(segments) {
  let duration = 0;
  for (const segment of segments) {
    const span = segment.end - segment.start;
    if (span > 0 && !segment.observed) return null;
    duration += span;
  }
  return duration || null;
}

/** Fold a run of short activities into an app or mixed block. */
function foldRun(items, end, dominantRatio) {
  const totals = new Map();
  let totalMs = 0;
  let count = 0;

  for (const item of items) {
    const ms = Math.max(0, item.end - item.start);
    totalMs += ms;
    count += item.count;
    const name = item.appName || '';
    let entry = totals.get(name);
    if (!entry) {
      entry = { appName: item.appName, ms: 0, processIcon: null };
      totals.set(name, entry);
    }
    entry.ms += ms;
    if (!entry.processIcon) entry.processIcon = item.processIcon;
  }

  const ranked = Array.from(totals.values()).sort(
    (a, b) => b.ms - a.ms || String(a.appName || '').localeCompare(String(b.appName || '')),
  );
  const leader = ranked[0];
  // Avoid division by zero when total duration is zero
  const ratioOf = (entry) => (totalMs > 0 ? entry.ms / totalMs : 1 / ranked.length);

  const start = items[0].start;
  const firstSnapshot = items.find((item) => item.firstEvent);
  const base = {
    start,
    end,
    count,
    firstEvent: firstSnapshot?.firstEvent ?? null,
    category: firstSnapshot?.category,
    segments: items,
    switches: items.length - 1,
    appCount: ranked.length,
  };

  if (ranked.length === 1 || ratioOf(leader) >= dominantRatio) {
    return {
      ...base,
      kind: 'app',
      id: blockId(start),
      appName: leader.appName,
      windowTitle: null,
      processIcon: leader.processIcon,
      apps: null,
    };
  }

  return {
    ...base,
    kind: 'mixed',
    id: blockId(start),
    appName: null,
    windowTitle: null,
    processIcon: null,
    windowCount: 0,
    interruptions: 0,
    apps: ranked.slice(0, MIXED_APP_SLICES).map((entry) => ({
      appName: entry.appName,
      processIcon: entry.processIcon,
      ratio: ratioOf(entry),
    })),
  };
}

/** Check if adjacent blocks of the same app should merge. */
function canAbsorb(left, right) {
  if (!left.appName || left.appName !== right.appName) return false;
  if ((left.count === 0) !== (right.count === 0)) return false;
  return left.kind === 'app' || right.kind === 'app';
}

/**
 * Collapse session activities into display blocks suitable for current zoom level.
 *
 * @param {Array} activities Output from buildSessions
 * @param {{minBlockMs?: number, maxGapMs?: number, dominantRatio?: number}} options
 */
export function collapseSessions(
  activities,
  { minBlockMs = 0, maxGapMs = 0, dominantRatio = DEFAULT_DOMINANT_RATIO } = {},
) {
  if (!activities || activities.length === 0) return [];

  // A screenshot without matching usage stays a point, even inside another app's activity.
  const intervalRuns = [];
  const pointRuns = [];
  for (const activity of activities) {
    const runs = activity.start === activity.end ? pointRuns : intervalRuns;
    const isShort = activity.end - activity.start < minBlockMs;
    const last = runs[runs.length - 1];
    if (isShort && last?.short && activity.start - last.end <= maxGapMs) {
      last.items.push(activity);
      last.end = Math.max(last.end, activity.end);
    } else {
      runs.push({ short: isShort, items: [activity], end: activity.end });
    }
  }

  const toBlock = (run) => (
    run.items.length > 1 ? foldRun(run.items, run.end, dominantRatio) : toActivityBlock(run.items[0])
  );

  // Merge adjacent blocks of the same app
  const merged = [];
  for (const run of intervalRuns) {
    const block = toBlock(run);
    const last = merged[merged.length - 1];
    if (last && block.start - last.end <= maxGapMs && canAbsorb(last, block)) {
      last.kind = 'app';
      last.end = Math.max(last.end, block.end);
      last.count += block.count;
      for (const segment of block.segments) last.segments.push(segment);
      last.windowTitle = null;
      if (!last.processIcon) last.processIcon = block.processIcon;
    } else {
      merged.push(block);
    }
  }
  for (const run of pointRuns) merged.push(toBlock(run));
  if (pointRuns.length) merged.sort((left, right) => left.start - right.start || right.end - left.end);

  // Two events sharing a timestamp can leave two blocks claiming the same start.
  // A duplicate React key would make one of them disappear, so break ties here
  // rather than weakening the identity every other block relies on.
  const usedIds = new Set();
  for (const block of merged) {
    if (block.kind !== 'activity') block.durationMs = measuredDuration(block.segments);
    if (block.kind === 'app') refreshAppBlockStats(block);
    const base = block.id;
    let candidate = base;
    let suffix = 1;
    while (usedIds.has(candidate)) {
      candidate = `${base}#${suffix}`;
      suffix += 1;
    }
    usedIds.add(candidate);
    block.id = candidate;
  }

  return merged;
}

/** Keep isolated usage visible only when its app can be identified at this zoom. */
export function visibleSessionBlocks(blocks, zoom) {
  const starts = new Set();
  const ends = new Set();
  for (const block of blocks) {
    if (block.start < block.end) {
      starts.add(block.start);
      ends.add(block.end);
    }
  }
  return blocks.filter((block) => {
    if (block.count !== 0) return true;
    if (block.start < block.end && (ends.has(block.start) || starts.has(block.end))) return true;
    const width = (block.end - block.start) * zoom;
    if (block.kind === 'mixed') {
      return width >= SESSION_APP_ICON_PX
        && block.apps.slice(0, sessionIconSlots(width)).some((app) => app.processIcon);
    }
    return (width >= SESSION_APP_ICON_PX && block.processIcon)
      || (width >= SESSION_APP_NAME_PX && block.appName?.trim());
  });
}

/** Prune events outside specified start/end window. */
export function pruneEvents(events, keepStart, keepEnd) {
  if (!events || events.length === 0) return events;
  if (events[0].timestamp >= keepStart && events[events.length - 1].timestamp <= keepEnd) {
    return events;
  }
  return events.slice(lowerBound(events, keepStart), upperBound(events, keepEnd));
}

/** Merge two sorted event arrays and remove duplicates. */
export function mergeSortedEvents(existing, incoming) {
  const left = existing || [];
  const right = incoming || [];
  if (left.length === 0) return right.slice();
  if (right.length === 0) return left.slice();

  const merged = [];
  const seen = new Set();
  let i = 0;
  let j = 0;

  const push = (event) => {
    const key = getEventKey(event);
    if (seen.has(key)) return;
    seen.add(key);
    merged.push(event);
  };

  while (i < left.length && j < right.length) {
    if (left[i].timestamp <= right[j].timestamp) push(left[i++]);
    else push(right[j++]);
  }
  while (i < left.length) push(left[i++]);
  while (j < right.length) push(right[j++]);

  return merged;
}

/**
 * Aggregate app distribution ratio per time bucket.
 *
 * @param {Array} events Sampled events
 * @param {Array} buckets Density buckets ({timestamp, count, bucketMs})
 * @param {number} maxSlices Max slices per bucket
 */
export function aggregateAppDistribution(events, buckets, maxSlices = 4) {
  if (!buckets || buckets.length === 0) return [];

  const bucketMs = buckets[0].bucketMs;
  if (!bucketMs || bucketMs <= 0) return [];

  // Group sampled events into buckets and count app occurrences
  const tally = new Map();
  for (const event of events || []) {
    const bucketStart = Math.floor(event.timestamp / bucketMs) * bucketMs;
    let apps = tally.get(bucketStart);
    if (!apps) {
      apps = new Map();
      tally.set(bucketStart, apps);
    }
    const name = event.appName || '';
    apps.set(name, (apps.get(name) || 0) + 1);
  }

  return buckets.map((bucket) => {
    const bucketStart = Math.floor(bucket.timestamp / bucketMs) * bucketMs;
    const apps = tally.get(bucketStart);
    if (!apps || apps.size === 0) {
      return { ...bucket, slices: [] };
    }

    const sampleTotal = Array.from(apps.values()).reduce((sum, n) => sum + n, 0);
    const ranked = Array.from(apps.entries())
      .map(([appName, samples]) => ({ appName, samples }))
      .sort((a, b) => b.samples - a.samples || a.appName.localeCompare(b.appName));

    const top = ranked.slice(0, maxSlices);
    const restSamples = ranked.slice(maxSlices).reduce((sum, item) => sum + item.samples, 0);

    const slices = top.map((item) => ({
      appName: item.appName,
      ratio: item.samples / sampleTotal,
      count: Math.round((item.samples / sampleTotal) * bucket.count),
    }));

    if (restSamples > 0) {
      slices.push({
        appName: null,
        ratio: restSamples / sampleTotal,
        count: Math.round((restSamples / sampleTotal) * bucket.count),
      });
    }

    return { ...bucket, slices };
  });
}
