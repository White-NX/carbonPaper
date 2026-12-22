import { parseArgs } from 'node:util';

export const scenarios = ['idle', 'work', 'browse', 'video', 'danmaku', 'switch', 'mixed'];
export const help = [
  'npm run benchmark:io -- --scenario all --duration 15m --history 100000',
  '  --scenario   all or a comma-separated subset of ' + scenarios.join(', '),
  '  --duration   simulated time per scenario, 2s to 24h (default 15m)',
  '  --history    0 to 500000 synthetic screenshots (default 10000)',
  '  --seed       unsigned 32-bit integer (default 20261222)',
  '  --etw        auto (default), off, required or elevated (UAC for probe only)',
  '  --baseline   previous report.json with matching settings',
  '  --help       show this help',
].join('\n');

export function parse(args) {
  const { values: opts } = parseArgs({ args, options: {
    scenario: { type: 'string', default: 'all' }, duration: { type: 'string', default: '15m' },
    history: { type: 'string', default: '10000' }, seed: { type: 'string', default: '20261222' },
    etw: { type: 'string', default: 'auto' }, baseline: { type: 'string' }, help: { type: 'boolean' },
  } });
  if (opts.help) return { help };
  if (opts.baseline === '') throw new Error('Expected a baseline report path');
  const chosen = opts.scenario === 'all' ? [...scenarios] : opts.scenario.split(',');
  if (chosen.some(s => !scenarios.includes(s)) || new Set(chosen).size !== chosen.length)
    throw new Error('Unknown or duplicate scenario. ' + scenarios.join(', '));
  const duration = /^(\d+)(s|m|h)$/.exec(opts.duration);
  const seconds = duration && Number(duration[1]) * ({ s: 1, m: 60, h: 3600 })[duration[2]];
  if (!seconds || seconds < 2 || seconds > 86400) throw new Error('Expected a duration from 2s to 24h');
  if (!/^\d+$/.test(opts.history) || Number(opts.history) > 500000) throw new Error('Invalid history size');
  if (!/^\d+$/.test(opts.seed) || Number(opts.seed) > 0xffffffff) throw new Error('Invalid seed');
  if (!['off', 'required', 'auto', 'elevated'].includes(opts.etw)) throw new Error('Invalid ETW mode');
  return { plan: { scenarios: chosen, seconds, history: Number(opts.history), seed: Number(opts.seed), etw: opts.etw },
    baseline: opts.baseline };
}
