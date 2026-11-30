import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { load } from './catalog.mjs';
import { checkSources, CODE, PROJECT } from './workspace.mjs';
import { scoreZvec } from './zvec.mjs';

checkSources();

// Ensure we use the pinned native single-call scorer, not an independently drifting fork.
const suffix='references/zvec-grep/benchmarks/zg-retrieval/';
const upstream=readFileSync(PROJECT+'/'+suffix+'metrics/entities.mjs','utf8').trimEnd();
const vendored=readFileSync(CODE+'/vendor/zg-scorer.mjs','utf8').split('\n').slice(2).join('\n')
  .replace(/\nexport \{ scoreRetrieval as scoreOneDiagnostic \};\s*$/,'')
  .replace('../../../'+suffix+'core/response.mjs','../core/response.mjs')
  .replace('../../../'+suffix+'metrics/ndcg.mjs','./ndcg.mjs').trimEnd();
assert.equal(vendored,upstream);

const tasks=await load();
const swe=tasks.filter(t=>t.suite==='sweqa');
assert.equal(swe.filter(t=>scoreZvec(t,[]).entity!==null).length,17);
const beir=tasks.filter(t=>t.suite==='beir');
assert.equal(beir.filter(t=>scoreZvec(t,[]).file!==null).length,20);
assert.equal(beir.filter(t=>scoreZvec(t,[]).entity!==null).length,14);
const task=beir.find(t=>t.id==='scifact/1274');
const gold=task.gold.targets[0];
const hit=s=>({path:gold.path,start:s.start_line,end:s.end_line,startByte:s.start_byte,endByte:s.end_byte});
const [[x,y],[z]]=gold.evidence_sets.map(set=>set.spans.map(hit));
assert.equal(scoreZvec(task,[x]).entity.hit10,0);
assert.equal(scoreZvec(task,[x,y]).entity.mrr10,0.5);
assert.equal(scoreZvec(task,[z]).entity.hit1,1);
const quarry=tasks.find(t=>t.suite==='quarry' && t.gold.targets.length===1);
const f=quarry.gold.targets[0], whole={path:f.path,start:f.start_line,end:f.end_line,startByte:f.start_byte,endByte:f.end_byte};
assert.equal(scoreZvec(quarry,[whole]).entity.ndcg10,1);
assert.equal(scoreZvec(quarry,[{...whole,startByte:f.start_byte+1}]).entity.hit10,0);
assert.equal(scoreZvec(quarry,[{path:f.path,start:f.start_line,end:f.end_line}]).entity.hit10,null);
const du=tasks.find(t=>t.suite==='duretrieval');
assert.equal(scoreZvec(du,[{path:du.fileTargets[0].path}]).file.hit1,1);
console.log('Pinned scorer identity, 17/20 SWE-QA and 14/20 BEIR Entity eligibility, grouped evidence,');
console.log('Quarry UTF-8 containment/unknown versus miss, and DuRetrieval file qrels passed.');
