import { randomBytes } from 'node:crypto';
import { existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';

function directory(parent, name) {
  const dir = path.join(parent, name);
  if (!existsSync(dir)) mkdirSync(dir);
  const info = lstatSync(dir);
  if (info.isSymbolicLink() || !info.isDirectory() || path.relative(dir, realpathSync.native(dir))) {
    throw new Error('Refusing redirected benchmark directory ' + dir);
  }
  return dir;
}

function live(pid) {
  if (!Number.isSafeInteger(pid) || pid <= 0) return true;
  try { process.kill(pid, 0); return true; }
  catch (error) { return error.code !== 'ESRCH'; }
}

export function workspace(root) {
  root = realpathSync.native(root);
  const base = directory(root, '.io-benchmark.local');
  const runs = directory(base, 'runs');
  const reports = directory(base, 'reports');

  function clean(id) {
    if (!/^[a-f0-9]{32}$/.test(id)) throw new Error('Invalid run ID');
    const dir = path.join(runs, id);
    if (!existsSync(dir)) return;
    if (directory(root, '.io-benchmark.local') !== base || directory(base, 'runs') !== runs ||
        directory(runs, id) !== dir || readFileSync(path.join(dir, '.owner'), 'utf8') !== id) {
      throw new Error('Refusing to remove an unowned run');
    }
    try {
      rmSync(dir, { recursive: true, maxRetries: 4, retryDelay: 250 });
    } catch (error) {
      if (!['EPERM', 'EACCES'].includes(error.code)) throw error;
      const dest = path.join(directory(root, '.rubbish'), 'io-benchmark-' + id);
      renameSync(dir, dest);
      console.warn('Cleanup denied. Moved remaining test files to ' + dest);
    }
  }

  // An interrupted launcher can leave a worker running. Reclaim only marked
  // directories whose recorded owners have all exited. Never sweep by age.
  for (const entry of readdirSync(runs, { withFileTypes: true })) {
    if (!entry.isDirectory() || !/^[a-f0-9]{32}$/.test(entry.name)) continue;
    const dir = directory(runs, entry.name);
    const owner = path.join(dir, '.pids');
    const marker = path.join(dir, '.owner');
    if (!existsSync(owner) || !existsSync(marker) || readFileSync(marker, 'utf8') !== entry.name) continue;
    const pids = readFileSync(owner, 'utf8').split(',').map(Number);
    if (!pids.some(live)) clean(entry.name);
  }
  const id = randomBytes(16).toString('hex');
  const dir = path.join(runs, id);
  mkdirSync(dir);
  writeFileSync(path.join(dir, '.owner'), id, { flag: 'wx' });
  const track = child => writeFileSync(path.join(dir, '.pids'), [process.pid, child].filter(Boolean).join(','));
  track();
  return { id, dir, reports, track, clean: () => clean(id) };
}
