import { groups, COUNTS } from './catalog.mjs';
import { scoreZvec } from './zvec.mjs';
import { isRepoQaCoSqa, scoreRepoQaCoSqa } from './repoqa-cosqa.mjs';

const keys = ['hit1','hit5','hit10','recall10','mrr10','ndcg10'];
const distinct = ['hit1','hit5','hit10','hit100','mrr10'];
export function suiteMetrics(suite) {
  switch (suite) {
    case 'semble': return {native:keys,file:keys};
    case 'repoqa': return {file:distinct,context:['half2000','half8000','full8000']};
    case 'cosqa': return {snippet:distinct};
    default: return {file:keys,entity:keys};
  }
}
const mean = values => values.reduce((a,b) => a+b, 0) / values.length;
const discount = rank => 1 / Math.log2(rank + 1);
const same = (a,b) => a === b || a.endsWith('/'+b) || b.endsWith('/'+a);

// Semble scores the first native rank for each target. One result can cover
// two targets for recall, but still earns only one binary DCG gain at that rank.
function sembleLevel(hits, targets, useLines) {
  const ranks = [];
  for (const target of targets) {
    const path = typeof target === 'string' ? target : target.path;
    const span = useLines && target.start_line != null && target.end_line != null;
    for (const [i,h] of hits.entries()) {
      if (!same(h.path, path)) continue;
      if (span && h.start == null) return null;
      if (!span || (h.end >= target.start_line && h.start <= target.end_line)) {
        ranks.push(i+1);
        break;
      }
    }
  }
  const first = Math.min(...ranks);
  const idcg = Array.from({length:Math.min(10, targets.length)}, (_,i)=>discount(i+1)).reduce((a,b)=>a+b, 0);
  return {hit1:Number(first===1),hit5:Number(first<=5),hit10:Number(first<=10),recall10:ranks.length/targets.length,
    mrr10:ranks.length?1/first:0,ndcg10:[...new Set(ranks)].reduce((a,r)=>a+discount(r),0)/idcg};
}

export function score(task, hits, context) {
  if (isRepoQaCoSqa(task.suite)) return scoreRepoQaCoSqa(task,hits,context);
  if (task.suite !== 'semble') return scoreZvec(task, hits);
  return {
    native:sembleLevel(hits, task.targets, true),
    file:sembleLevel(hits, [...new Set(task.targets.map(t=>typeof t==='string'?t:t.path))], false),
  };
}

export function summarize(rows) {
  const report = {};
  for (const [suite, subset] of groups(rows, r=>r.suite)) {
    const levels = {};
    for (const [level,metricsForLevel] of Object.entries(suiteMetrics(suite))) {
      const scored = subset.filter(r=>r.metrics?.[level] != null);
      const sets = suite === 'semble' ? [...groups(scored,r=>r.scope).values()] : [scored];
      const metrics = {};
      for (const k of metricsForLevel) {
        const means = [];
        let n = 0;
        for (const set of sets) {
          const vs = set.map(r=>r.metrics[level][k]).filter(v=>v != null);
          if (vs.some(v=>typeof v!=='number'||!Number.isFinite(v)||v<0||v>1+1e-12)) throw new Error('Invalid '+level+' '+k);
          if (vs.length) { means.push(mean(vs)); n+=vs.length; }
        }
        metrics[k] = {value:means.length?mean(means):null, scored:n};
      }
      levels[level] = metrics;
    }
    report[suite] = {selected:subset.length, total:COUNTS[suite], rejected:subset.filter(r=>r.rejected).length,
      errors:subset.filter(r=>r.error).length, averaging:suite==='semble'?'repository-macro':'question-macro', levels};
  }
  return report;
}
