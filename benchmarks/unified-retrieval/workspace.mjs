import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, renameSync, rmSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const CODE = dirname(fileURLToPath(import.meta.url));
export const PROJECT = resolve(CODE, '../..');
export const DATA = resolve(process.env.UNIFIED_BENCH_DATA || join(CODE, 'data'));
const references = join(PROJECT, 'references');
const sources = JSON.parse(readFileSync(join(CODE, 'sources.json')));
export const PINS = Object.fromEntries(Object.entries(sources).map(([name, source]) => [name, source.revision]));

function git(cwd, ...args) {
  return execFileSync('git', args, {
    cwd, encoding: 'utf8', timeout: 240_000,
    env: { ...process.env, GIT_TERMINAL_PROMPT: '0' },
  }).trim();
}

export function checkSources() {
  for (const [name, revision] of Object.entries(PINS)) {
    const cwd = join(references, name);
    if (!existsSync(join(cwd, '.git'))) throw new Error(`Missing references/${name}; run bench.mjs sources`);
    if (git(cwd, 'rev-parse', 'HEAD') !== revision || git(cwd, 'status', '--porcelain', '-uno')) {
      throw new Error(`references/${name} must be clean at ${revision}; existing files were not changed`);
    }
  }
}

export function fetchSources() {
  mkdirSync(references, { recursive: true });
  for (const [name, { url, revision }] of Object.entries(sources)) {
    const target = join(references, name);
    if (existsSync(target)) continue;
    const scratch = mkdtempSync(join(references, '.unified-'));
    try {
      git(scratch, 'init', '--quiet', '--template=');
      git(scratch, 'remote', 'add', 'origin', url);
      git(scratch, 'fetch', '--quiet', '--no-tags', '--depth=1', 'origin', revision);
      git(scratch, 'checkout', '--quiet', '--detach', revision);
      if (existsSync(target)) throw new Error(`references/${name} appeared while fetching`);
      renameSync(scratch, target);
    } finally {
      rmSync(scratch, { recursive: true, force: true });
    }
  }
  checkSources();
}
