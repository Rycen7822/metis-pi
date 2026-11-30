import { execFileSync } from 'node:child_process';
import { delimiter, join } from 'node:path';
import { CODE, DATA } from './workspace.mjs';

export const pythonCommand = (file, ...args) => [
  'uv', 'run', '--no-project', '--offline', '--python', process.env.BENCH_PYTHON || '/usr/bin/python3.12',
  'python', '-B', join(CODE, file), ...args,
];

export function python(file, args, input) {
  const [bin, ...argv] = pythonCommand(file, ...args);
  return execFileSync(bin, argv, {
    input: input === undefined ? undefined : JSON.stringify(input),
    encoding: 'utf8', stdio: ['pipe', 'pipe', 'inherit'], maxBuffer: 64 * 1024 * 1024,
    env: {
      ...process.env, UNIFIED_BENCH_DATA: DATA, UV_CACHE_DIR: join(DATA, 'vendor/uv-cache'),
      PYTHONPATH: [join(DATA, 'vendor/scoring-py312'), process.env.PYTHONPATH].filter(Boolean).join(delimiter),
    },
  });
}
