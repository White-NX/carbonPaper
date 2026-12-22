import { spawn, execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream, existsSync, readFileSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { parse } from './plan.mjs';
import { checkBaseline, save, schema, summarize } from './report.mjs';
import { workspace } from './workspace.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));
const readJson = file => JSON.parse(readFileSync(file, 'utf8').replace(/^\uFEFF/, ''));
const argsFor = name => ['--ignored', '--exact', 'storage::io_benchmark::' + name, '--nocapture', '--test-threads=1'];
const platform = 'Windows ' + os.release() + ' ' + os.arch();

function revision() {
  const git = args => execFileSync('git', args, { cwd: root, encoding: 'utf8', windowsHide: true, stdio: ['ignore', 'pipe', 'ignore'] }).trim();
  try {
    return git(['rev-parse', '--short', 'HEAD']) + (git(['status', '--porcelain']) ? ' (dirty)' : '');
  } catch {
    return 'unknown';
  }
}

// Wait for the process to exit and stdout to drain before deleting its files.
// Never terminate a build tree or a worker while its ETW session can be live.
function runner(work) {
  let cancelled = false;
  let interrupt;
  function cancel() {
    cancelled = true;
    interrupt?.();
  }
  process.on('SIGINT', cancel);
  process.on('SIGTERM', cancel);
  return async function run(file, args, env, line) {
    if (cancelled) throw new Error('Interrupted');
    const child = spawn(file, args, {
      cwd: root, windowsHide: true, stdio: ['ignore', 'pipe', 'inherit'],
      env: { ...process.env, TEMP: work.dir, TMP: work.dir, ...env },
    });
    const closed = new Promise(resolve => {
      child.on('error', error => resolve({ error }));
      child.on('close', (code, signal) => resolve({ code, signal }));
    });
    let failed;
    try {
      if (child.pid) {
        work.track(child.pid);
        try { os.setPriority(child.pid, os.constants.priority.PRIORITY_BELOW_NORMAL); }
        catch { /* already exited, or priority adjustment unavailable */ }
      }
      const output = createInterface({ input: child.stdout, crlfDelay: Infinity });
      for await (const message of output) {
        if (message.includes('IO_ETW ')) {
          interrupt = () => child.kill();
          if (cancelled) interrupt();
        }
        if (!failed && line) {
          try { line(message); }
          catch (error) { failed = error; }
        }
      }
    } finally {
      const { error, code, signal } = await closed;
      interrupt = undefined;
      work.track();
      if (cancelled) throw new Error('Interrupted');
      if (error) throw error;
      if (code !== 0) throw new Error(path.basename(file) + ' exited with ' + (code ?? signal));
    }
    if (failed) throw failed;
  };
}

async function build(run) {
  console.log('Building the isolated Rust test worker…');
  let executable;
  await run('cargo', ['test', '--locked', '-j', '2', '--manifest-path', 'src-tauri/Cargo.toml',
    '--lib', '--no-run', '--message-format=json-render-diagnostics'], {}, line => {
    if (!line.startsWith('{')) return;
    const item = JSON.parse(line);
    if (item.reason === 'compiler-artifact' && item.target.name === 'carbonpaper_lib' &&
        item.profile.test && item.executable) executable = item.executable;
  });
  if (!executable) throw new Error('Cargo did not return a test worker');
  return executable;
}

async function fingerprint(files) {
  const hash = createHash('sha256');
  for (const file of files) {
    for await (const chunk of createReadStream(file)) hash.update(chunk);
    if (files.length > 1) hash.update('\0');
  }
  return hash.digest('hex');
}

async function elevate(run, work, exe) {
  console.log('Requesting UAC for the isolated ETW calibration probe…');
  // All arguments to the elevated process are fixed. No shell receives user
  // options, workload inputs, report paths or interpolated filesystem paths.
  const script = [
    "$ErrorActionPreference = 'Stop'",
    "$p = Start-Process -FilePath $env:CP_IO_EXE -WorkingDirectory $env:CP_IO_PROBE -WindowStyle Hidden -Verb RunAs -Wait -PassThru -ArgumentList '" +
      argsFor('calibrate_etw').join(' ') + "'",
    'exit $p.ExitCode',
  ].join('\n');
  const powershell = path.join(process.env.SystemRoot, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe');
  await run(powershell, ['-NoProfile', '-NonInteractive', '-Command', script], { CP_IO_EXE: exe, CP_IO_PROBE: work.dir });
  const result = readJson(path.join(work.dir, 'calibration.json'));
  if (result.status !== 'matched') {
    const dest = path.join(work.reports, 'etw-' + work.id + '.json');
    writeFileSync(dest, JSON.stringify(result, null, 2), { flag: 'wx' });
    throw new Error('ETW calibration ' + result.status + '. Details saved to ' + dest);
  }
  return result;
}

async function main(args) {
  const { help, plan, baseline } = parse(args);
  if (help) return console.log(help);
  if (process.platform !== 'win32') throw new Error('The CarbonPaper storage worker requires Windows');
  const previous = baseline ? readJson(baseline) : undefined;
  if (baseline) checkBaseline(previous, plan);
  const work = workspace(root);
  try {
    const report = {
      schema, plan, started: new Date().toISOString(), platform, node: process.version,
      revision: revision(), results: [],
      baseline: previous && { revision: previous.revision, started: previous.started },
    };
    const run = runner(work);
    const exe = await build(run);
    const workerPlan = { ...plan };
    if (plan.etw === 'elevated') {
      report.etw = await elevate(run, work, exe);
      workerPlan.etw = 'off';
    }
    const proof = path.join(work.reports, 'last-calibration.json');
    if (plan.etw === 'elevated' || (plan.etw === 'auto' && existsSync(proof))) {
      report.worker_sha256 = await fingerprint([exe]);
      // Relinking a Windows test executable can change its hash even when
      // the probe is unchanged. Distinguish source matches from binary matches.
      report.probe_source_sha256 = await fingerprint([
        'Cargo.toml', 'Cargo.lock', 'src/storage/connection.rs', 'src/storage/io_benchmark.rs',
        'src/storage/io_benchmark/etw.rs', 'src/storage/io_benchmark/meter.rs',
      ].map(file => path.join(root, 'src-tauri', file)));
    }
    if (plan.etw === 'elevated') {
      writeFileSync(proof, JSON.stringify({ platform, worker_sha256: report.worker_sha256, probe_source_sha256: report.probe_source_sha256,
        time: new Date().toISOString(), etw: report.etw }, null, 2));
    }
    console.log('Preparing ' + plan.history + ' historical records in the disposable archive…');
    let current;
    await run(exe, argsFor('replay'), {
      CP_IO_RUN: work.id, CP_IO_PLAN: JSON.stringify(workerPlan), CARBONPAPER_WAL_EXPERIMENT: '1',
    }, line => {
      const event = /(?:^| )IO_(ETW|SETUP|START|RESULT) (.+)$/.exec(line);
      if (!event) return;
      const data = JSON.parse(event[2]);
      switch (event[1]) {
        case 'ETW': {
          report.etw ??= data;
          console.log('ETW probe ' + report.etw.status + (report.etw.reason ? ' (' + report.etw.reason + ')' : ''));
          if (plan.etw === 'auto' && data.status === 'unavailable' && report.worker_sha256 && existsSync(proof)) {
            try {
              const prior = readJson(proof);
              if (prior.probe_source_sha256 === report.probe_source_sha256 && prior.platform === platform &&
                  prior.etw?.status === 'matched') {
                const same_binary = prior.worker_sha256 === report.worker_sha256;
                report.prior_probe = { ...prior, same_binary };
                console.log('Prior probe for the same ' + (same_binary ? 'binary' : 'probe sources') + ' and OS at ' + prior.time);
              }
            } catch { console.warn('Could not read prior ETW evidence'); }
          }
          break;
        }
        case 'SETUP':
          report.setup = { ...data, copy_bytes: data.template_bytes * (plan.scenarios.length - 1) };
          break;
        case 'START':
          if (current || plan.scenarios[report.results.length] !== data) throw new Error('Unexpected scenario');
          current = data;
          console.log('[' + (report.results.length + 1) + '/' + plan.scenarios.length + '] ' + data);
          break;
        case 'RESULT': {
          if (!current || current !== data.scenario) throw new Error('Missing scenario or corrupted output');
          const prior = previous?.results.find(r => r.scenario === current);
          const row = summarize(data, plan.seconds, prior?.summary);
          report.results.push(row);
          console.log('  ' + row.shots + ' shots, ' + row.ocr_rows + ' OCR rows, ' +
            (row.summary.active_bytes / 1048576).toFixed(2) + ' MiB active, ' +
            (row.summary.total_bytes / 1048576).toFixed(2) + ' MiB with tail');
          current = undefined;
          break;
        }
      }
    });
    if (!report.etw || !report.setup || report.results.length !== plan.scenarios.length)
      throw new Error('Missing benchmark output');
    const dir = path.join(work.reports, report.started.replaceAll(':', '-') + '-' + work.id.slice(0, 8));
    report.finished = new Date().toISOString();
    save(report, dir);
    console.log('Wrote report.md, summary.csv and report.json to ' + dir);
  } finally {
    work.clean();
  }
}

main(process.argv.slice(2)).catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
