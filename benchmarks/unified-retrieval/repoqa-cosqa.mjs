import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { DATA } from './workspace.mjs';

const catalogSha='7eeaeadfa04da15a2ac78b23074e68c7384362734106be668a83adb5a9e0f5aa';

export function loadRepoQaCoSqa(digest) {
  let raw;
  try {
    raw=readFileSync(join(DATA, 'vendor/sgrep-datasets/catalog.json'));
  } catch (err) {
    if (err.code!=='ENOENT') throw err;
    throw new Error('Missing RepoQA/CoSQA catalog: run bench.mjs fetch-datasets (see REPOQA-COSQA.md)',{cause:err});
  }
  if (digest(raw)!==catalogSha) throw new Error('RepoQA/CoSQA catalog digest mismatch; see REPOQA-COSQA.md');
  return JSON.parse(raw);
}

export const retrievalLimit = suite => suite==='repoqa'?50:suite==='cosqa'?100:10;
export const isRepoQaCoSqa = suite => suite==='repoqa' || suite==='cosqa';

function rankMetrics(target,hits) {
  const distinctPaths=[...new Set(hits.map(h=>h.path))];
  const rank=distinctPaths.indexOf(target)+1 || Infinity;
  return {hit1:Number(rank===1),hit5:Number(rank<=5),hit10:Number(rank<=10),hit100:Number(rank<=100),
    mrr10:rank<=10?1/rank:0};
}

function coverage(target,hits,context) {
  if (!hits.length) return [0,0];
  const {cutoffs,complete}=context??{};
  if (!Array.isArray(cutoffs) || cutoffs.length!==2 || !Array.isArray(complete) ||
      cutoffs.some(n=>n!==null && (!Number.isSafeInteger(n) || n<0))) throw new Error('Invalid RepoQA context receipt');
  const offsets=new Map();
  for (const [rank,line,end] of complete) {
    const hit=hits[rank];
    if (!hit || !Number.isSafeInteger(line) || !Number.isSafeInteger(end) || end<1 ||
        !hit.start || line<hit.start || line>hit.end) throw new Error('Malformed RepoQA context line');
    if (hit.path===target.path && line>=target.start && line<=target.end && !offsets.has(line)) offsets.set(line,end);
  }
  const covered=[...offsets.values()];
  return cutoffs.map(cutoff=>cutoff===null ? null : covered.filter(end=>end<=cutoff).length/(target.end-target.start+1));
}

export function scoreRepoQaCoSqa(t,hits,context) {
  const ranks=rankMetrics(t.gold.path,hits);
  if (t.suite==='cosqa') return {snippet:ranks};
  const [in2k,in8k]=coverage(t.gold,hits,context);
  return {file:ranks,context:{half2000:in2k===null?null:Number(in2k>=0.5),
    half8000:in8k===null?null:Number(in8k>=0.5),full8000:in8k===null?null:Number(in8k===1)}};
}
