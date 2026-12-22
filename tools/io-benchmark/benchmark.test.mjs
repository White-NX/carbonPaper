import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { parse, scenarios } from './plan.mjs';
import { checkBaseline, save, schema, summarize } from './report.mjs';
import { workspace } from './workspace.mjs';

function scratch(t) {
  const dir = mkdtempSync(path.resolve('.io-benchmark-test-'));
  t.after(() => rmSync(dir, { recursive: true, maxRetries: 3 }));
  return dir;
}

test('the default suite accepts the target plan, rejecting ambiguous or unsafe inputs', () => {
  const { plan } = parse(['--scenario', 'all', '--duration', '15m', '--history', '100000']);
  assert.deepEqual(plan, { seconds: 900, scenarios, seed: 20261222, history: 100000, etw: 'auto' });
  for (const pair of [
    ['--scenario', 'work,work'], ['--scenario', 'all,video'], ['--scenario', '../test'],
    ['--duration', '0s'], ['--duration', '25h'], ['--history', '-1'], ['--seed', '4294967296'],
    ['--etw', 'yes'], ['--db', 'screenshots.db'],
  ]) assert.throws(() => parse(pair));
});

function fixture() {
  function phase(name, bytes, second) {
    return {
      files: { [name]: { bytes, writes: 1, syncs: 1, errors: 0, truncates: 0 } },
      by_operation: { work: bytes }, by_second: { [second]: bytes },
    };
  }
  return {
    scenario: 'work', shots: 2, ocr_rows: 40, switches: 3, duplicates: 2, unstable: 1, restore_vfs_bytes: 40960,
    active: phase('archive.db-wal', 1000, 0), drain: phase('archive.db-wal', 300, 100), close: phase('archive.db', 500, 100),
    process: { total: { disk: null, all_io_write_bytes: 100000 } },
    window_end: { ocr: true, completed: { clip: 1 } }, tasks: { completed: { clip: 2, recap: 2 } },
  };
}

test('rates use active seconds including zeros, totals include tail once and exclude process and setup writes', () => {
  const { summary: s, breakdown } = summarize(fixture(), 100, { active_bytes: 1500, total_bytes: 2000 });
  assert.equal(s.total_bytes, 1800);
  assert.equal(s.active_bytes_per_s, 10);
  assert.deepEqual([s.p50_bytes, s.p95_bytes, s.p99_bytes, s.peak_bytes], [0, 0, 0, 1000]);
  assert.equal(s.wal_bytes, 1300);
  assert.equal(breakdown['archive.db-wal'].writes, 2);
  assert.equal(s.syncs, 3);
  assert.equal(s.disk_bytes, null);
  assert.equal(s.delta_total_pct, -10);
  assert.equal(s.pending_consumer_jobs, 1);
  assert.equal(s.bytes_per_1000_ocr, 45000);
  assert.throws(() => summarize(fixture(), 0), /time bin/);
  const broken = fixture();
  broken.active.by_operation.work++;
  assert.throws(() => summarize(broken, 100), /Inconsistent/);
});

test('reports round trip for comparable runs and reject incompatible baselines', t => {
  const dir = path.join(scratch(t), 'result');
  const { plan } = parse(['--scenario', 'work', '--duration', '100s']);
  save({ schema, plan, etw: { status: 'disabled' }, results: [summarize(fixture(), 100)],
    setup: { engine: {}, vfs_bytes: 123, template_bytes: 90, copy_bytes: 0 } }, dir);
  const baseline = JSON.parse(readFileSync(path.join(dir, 'report.json'), 'utf8'));
  assert.match(readFileSync(path.join(dir, 'summary.csv'), 'utf8'), /work,100,/);
  assert.match(readFileSync(path.join(dir, 'report.md'), 'utf8'), /ETW/);
  checkBaseline(baseline, plan);
  for (const change of [{ seconds: 101 }, { history: 12 }, { seed: 0 }, { scenarios: ['idle'] }]) {
    assert.throws(() => checkBaseline(baseline, { ...plan, ...change }));
  }
  assert.throws(() => checkBaseline({ ...baseline, schema: 0 }, plan));
});

test('cleanup preserves another live worker and unowned folders and reclaims abandoned fixtures', t => {
  const root = scratch(t);
  const first = workspace(root);
  const runs = path.dirname(first.dir);
  const unrelated = path.join(runs, 'a'.repeat(32));
  mkdirSync(unrelated);
  const stale = workspace(root);
  writeFileSync(path.join(stale.dir, '.pids'), '2147483647');
  writeFileSync(path.join(stale.dir, 'screenshots.db'), 'fixture');
  const current = workspace(root);
  assert.ok(existsSync(first.dir));
  assert.ok(existsSync(unrelated));
  assert.ok(!existsSync(stale.dir));
  writeFileSync(path.join(first.dir, '.owner'), 'unowned');
  assert.throws(first.clean, /unowned/);
  assert.ok(existsSync(first.dir));
  current.clean();
  assert.ok(!existsSync(current.dir));
});
