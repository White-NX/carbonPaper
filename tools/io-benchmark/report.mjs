import { mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';

export const schema = 1;
const sum = values => values.reduce((a, b) => a + b, 0);
const rate = (n, d) => d > 0 ? Number((n / d).toFixed(3)) : null;
const mib = bytes => bytes == null ? '—' : (bytes / 1048576).toFixed(2);
const files = phase => Object.values(phase.files);
const volume = phase => sum(files(phase).map(f => f.bytes));

export function checkBaseline(report, plan) {
  if (report?.schema !== schema ||
      !['seconds', 'history', 'seed'].every(k => report.plan?.[k] === plan[k]) ||
      !plan.scenarios.every(name => report.results?.some(r => r.scenario === name))) {
    throw new Error('Baseline must use the same schema, duration, history, seed and include each selected scenario');
  }
  for (const name of plan.scenarios) {
    const row = report.results.find(r => r.scenario === name);
    if (!Number.isSafeInteger(row.summary?.total_bytes) || row.summary.total_bytes <= 0 ||
        !Number.isSafeInteger(row.summary.active_bytes) || row.summary.active_bytes < 0) {
      throw new Error('Invalid baseline for ' + name);
    }
  }
}

export function summarize(row, seconds, previous) {
  const phases = [row.active, row.drain, row.close];
  const breakdown = {};
  for (const phase of phases) {
    if (volume(phase) !== sum(Object.values(phase.by_second)) ||
        volume(phase) !== sum(Object.values(phase.by_operation)) ||
        files(phase).some(f => f.errors !== 0)) throw new Error('Inconsistent VFS counts');
    for (const [name, stats] of Object.entries(phase.files)) {
      const target = breakdown[name] ??= { bytes: 0, writes: 0, syncs: 0, truncates: 0 };
      for (const field of Object.keys(target)) target[field] += stats[field];
    }
  }
  const active = volume(row.active);
  const total = sum(phases.map(volume));
  const bins = Array(seconds).fill(0);
  for (const [second, bytes] of Object.entries(row.active.by_second)) {
    if (!Number.isSafeInteger(+second) || +second < 0 || +second >= seconds) throw new Error('Invalid time bin');
    bins[+second] = bytes;
  }
  bins.sort((a, b) => a - b);
  const percentile = p => bins[Math.ceil(seconds * p) - 1];
  const stats = Object.values(breakdown);
  const wal = sum(Object.entries(breakdown).filter(([name]) => name.endsWith('-wal')).map(([, v]) => v.bytes));
  const summary = {
    active_bytes: active, active_bytes_per_s: rate(active, seconds),
    p50_bytes: percentile(0.5), p95_bytes: percentile(0.95), p99_bytes: percentile(0.99),
    peak_bytes: bins.at(-1), seconds_with_writes: bins.filter(n => n > 0).length,
    drain_bytes: volume(row.drain), close_bytes: volume(row.close), total_bytes: total,
    wal_bytes: wal, writes: sum(stats.map(f => f.writes)), syncs: sum(stats.map(f => f.syncs)),
    truncates: sum(stats.map(f => f.truncates)), bytes_per_shot: rate(total, row.shots),
    bytes_per_1000_ocr: rate(1000 * total, row.ocr_rows),
    disk_bytes: row.process.total.disk?.bytes ?? null, disk_flushes: row.process.total.disk?.flushes ?? null,
    image_bytes: row.image_bytes, thumbnail_bytes: row.thumbnail_bytes,
    pending_ocr: Number(row.window_end.ocr),
    pending_consumer_jobs: sum(Object.entries(row.tasks.completed).map(([name, n]) =>
      n - (row.window_end.completed[name] ?? 0) - Number(row.window_end.ocr))),
    ...Object.fromEntries(Object.entries(breakdown).map(([name, f]) => [name + '_bytes', f.bytes])),
  };
  if (previous) {
    summary.delta_active_bytes = active - previous.active_bytes;
    summary.delta_total_bytes = total - previous.total_bytes;
    summary.delta_total_pct = rate(100 * summary.delta_total_bytes, previous.total_bytes);
  }
  return { ...row, summary, breakdown };
}

function lines(headers, rows) {
  return [headers, headers.map(() => '---'), ...rows].map(items => '| ' + items.join(' | ') + ' |').join('\n');
}

export function render(report) {
  const { plan, results, setup, etw } = report;
  const summary = results.map(r => {
    const s = r.summary;
    return [r.scenario, r.shots, r.ocr_rows, r.switches, mib(s.active_bytes), (s.active_bytes_per_s / 1024).toFixed(2),
      mib(s.drain_bytes), mib(s.close_bytes), mib(s.total_bytes), mib(s.wal_bytes), s.syncs, mib(s.disk_bytes),
      s.delta_total_pct == null ? '—' : s.delta_total_pct + '%'];
  });
  const byFile = [...new Set(results.flatMap(r => Object.keys(r.breakdown)))].sort();
  const operations = [...new Set(results.flatMap(r => Object.keys(r.active.by_operation)))].sort();
  const matrix = (label, names, fn) => lines([label, ...plan.scenarios], names.map(n =>
    [n, ...results.map(r => mib(fn(r, n) ?? 0))]));
  const calibration = etw.status + (etw.reason ? ' (' + etw.reason + ')' : '');
  return [
    '# CarbonPaper 数据库写入基准',
    report.started + ' / ' + report.revision + ' / ' + report.platform,
    '每场景 ' + plan.seconds + ' 个模拟秒，共用 ' + plan.history + ' 条合成历史的独立副本，种子 ' + plan.seed + '。主库 SQLCipher ' +
      setup.engine.sqlcipher + '，SQLite ' + setup.engine.sqlite + '，' + setup.engine.journal_mode + ' / ' + setup.engine.synchronous + '。',
    '## 写入量（MiB）',
    lines(['场景', '截图', 'OCR 行', '切换', '窗口内', 'KiB/s', '清队列', '关闭', '数据库合计', '其中 WAL', '同步次数', '进程磁盘', '合计变化'], summary),
    '窗口内速率按模拟时长计算。数据库合计为 SQLite VFS 成功写入，含尾部任务、关闭和检查点。进程磁盘还受图片、缓存与系统调度影响，和数据库合计不可相加。两者均不能直接推算 SSD 磨损。',
    ...(report.baseline ? ['比较基线为 ' + report.baseline.started + ' / ' + report.baseline.revision + '。'] : []),
    '## 窗口内每秒写入（KiB，含零写入秒）和结束时的积压',
    lines(['场景', '有写入的秒数', 'P50', 'P95', 'P99', '最大值', '待 OCR', '已入队待消费', '跳过重复', '焦点不稳'],
      results.map(r => [r.scenario, r.summary.seconds_with_writes,
        ...['p50_bytes', 'p95_bytes', 'p99_bytes', 'peak_bytes'].map(k => (r.summary[k] / 1024).toFixed(1)),
        r.summary.pending_ocr, r.summary.pending_consumer_jobs, r.duplicates, r.unstable])),
    '## 按数据库文件统计（MiB，含收尾）',
    matrix('文件', byFile, (r, name) => r.breakdown[name]?.bytes),
    '## 按当前执行的操作统计（MiB，仅窗口内）',
    matrix('操作', operations, (r, name) => r.active.by_operation[name]),
    '检查点可能写回其他操作之前修改的页。各阶段原始字节、任务批次和每秒稀疏序列见 report.json。',
    '## 校准与范围',
    '本次 ETW 探针结果为 ' + calibration + '。' + (etw.vfs_bytes ? 'VFS ' + etw.vfs_bytes +
      ' B，ETW ' + etw.etw_bytes + ' B，差额 ' + etw.difference_bytes + ' B。' : '') +
      (report.prior_probe ? ' 参考校准于 ' + report.prior_probe.time + ' 通过，Windows 版本和' +
        (report.prior_probe.same_binary ? '测试程序相同。' : '探针源码相同，二进制文件不同。') : ''),
    '校准只覆盖临时探针数据库。各场景使用同一套 VFS 计数。建库 ' + mib(setup.vfs_bytes) +
      ' MiB，模板 ' + mib(setup.template_bytes) + ' MiB，模板复制 ' + mib(setup.copy_bytes) +
      ' MiB，恢复写入 ' + mib(sum(results.map(r => r.restore_vfs_bytes))) + ' MiB，均排除在场景统计外。',
    '历史使用稀疏 OCR 索引和元数据。新截图、OCR、向量与窗口活动由程序合成，存储和队列提交运行真实代码。未运行桌面采集、模型推理、全量索引重建或服务进程。',
  ].join('\n\n') + '\n';
}

export function save(report, dir) {
  const rows = report.results.map(r => ({
    scenario: r.scenario, seconds: report.plan.seconds, history: report.plan.history, seed: report.plan.seed,
    shots: r.shots, ocr_rows: r.ocr_rows, switches: r.switches, scans: r.scans,
    duplicates: r.duplicates, unstable: r.unstable, wall_ms: r.wall_ms, ...r.summary,
  }));
  const keys = [...new Set(rows.flatMap(Object.keys))];
  const csv = [keys.join(','), ...rows.map(row => keys.map(k => row[k] ?? '').join(','))].join('\r\n');
  mkdirSync(dir);
  writeFileSync(path.join(dir, 'report.md'), render(report));
  writeFileSync(path.join(dir, 'summary.csv'), csv + '\r\n');
  writeFileSync(path.join(dir, 'report.json'), JSON.stringify(report, null, 2) + '\n');
}
