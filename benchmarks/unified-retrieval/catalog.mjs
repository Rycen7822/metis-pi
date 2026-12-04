import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createHash } from 'node:crypto';
import { loadZvec } from './zvec.mjs';
import { loadRepoQaCoSqa } from './repoqa-cosqa.mjs';
import { PROJECT } from './workspace.mjs';
export const COUNTS = {semble: 1251, sweqa: 20, quarry: 20, beir: 20, duretrieval: 10, repoqa: 600, cosqa: 500};
export const digest = value => createHash('sha256').update(value).digest('hex');
export const key = task => JSON.stringify([task.suite, task.id]);
export const scopeKey = task => JSON.stringify([task.suite, task.scope]);
export const json = path => JSON.parse(readFileSync(path, 'utf8'));

function semble() {
  const root = join(PROJECT, 'references/semble/benchmarks');
  return json(join(root, 'repos.json')).flatMap(repo =>
    json(join(root, 'annotations', repo.name + '.json')).map((q, i) => ({
      suite: 'semble', id: repo.name + '/' + i, scope: repo.name, query: q.query,
      corpus: {type:'git', url:repo.url, revision:repo.revision, subdir:repo.benchmark_root || '.'},
      language: repo.language, category: q.category, targets: [...q.relevant, ...(q.secondary || [])],
    })));
}

export async function load() {
  const tasks = [...semble(), ...await loadZvec(), ...loadRepoQaCoSqa(digest)];
  const seen = new Set();
  const scopes = new Map();
  for (const t of tasks) {
    if (!(t.suite in COUNTS) || !t.id || !t.query?.trim() || !t.scope || !t.corpus || seen.has(key(t))) {
      throw new Error('Invalid or duplicate task ' + key(t));
    }
    const id = scopeKey(t), desc = JSON.stringify(t.corpus);
    if (scopes.has(id) && scopes.get(id) !== desc) throw new Error('Conflicting corpus in ' + id);
    scopes.set(id, desc);
    seen.add(key(t));
  }
  for (const [name, n] of Object.entries(COUNTS)) {
    if (tasks.filter(t => t.suite === name).length !== n) throw new Error('Wrong task count: ' + name);
  }
  return tasks;
}

export function select(tasks, {suite='all', scope, id, take}) {
  if (suite !== 'all' && !Object.hasOwn(COUNTS, suite)) throw new Error('Unknown suite ' + suite);
  let rows = tasks.filter(t => (suite === 'all' || t.suite === suite) && (!scope || scope === t.scope) && (!id || id === t.id));
  if (take !== undefined) {
    if (!/^[1-9]\d*$/.test(take)) throw new Error('--take must be a positive count');
    rows = rows.slice(0, Number(take));
  }
  if (!rows.length) throw new Error('Empty selection');
  return rows;
}

export function groups(rows, by) {
  const result = new Map();
  for (const row of rows) {
    const k = by(row);
    if (!result.has(k)) result.set(k, []);
    result.get(k).push(row);
  }
  return result;
}
