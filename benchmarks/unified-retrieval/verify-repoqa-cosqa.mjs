// Scope: native score semantics not exercised by the archived aggregate-only receipts.
import assert from 'node:assert/strict';
import { load } from './catalog.mjs';
import { validateHits } from './protocol.mjs';
import { retrievalLimit } from './repoqa-cosqa.mjs';
import { score, summarize } from './scoring.mjs';
import { checkSources } from './workspace.mjs';

checkSources();
const tasks=await load();
const repo=tasks.filter(t=>t.suite==='repoqa'), co=tasks.filter(t=>t.suite==='cosqa');
assert.equal(repo.length,600);
assert.equal(new Set(repo.map(t=>t.scope)).size,60);
assert.equal(co.length,500);
const hit=(path,start,end=start)=>({path,start,end});
const cand={suite:'repoqa',gold:{path:'gold.py',start:5,end:6}};
const ranked=[hit('irrelevant.py',1),hit('irrelevant.py',1),hit('gold.py',5),hit('gold.py',6)];
const context={cutoffs:[6900,22000],complete:[[0,1,6895],[2,5,6900],[3,6,22000]]};
const correct=score(cand,ranked,context);
assert.equal(correct.file.mrr10,0.5); // duplicate chunks must not occupy another file rank.
assert.deepEqual(correct.context,{half2000:1,half8000:1,full8000:1});
assert.equal(score(cand,ranked,{...context,cutoffs:[6900,21999]}).context.full8000,0);
assert.equal(score(cand,ranked,{...context,complete:context.complete.slice(0,2)}).context.full8000,0);
const withUnknown=score(cand,ranked,{...context,cutoffs:[6900,null]});
assert.equal(withUnknown.context.full8000,null);
assert.equal(score(cand,[]).context.full8000,0);
const subset=[{suite:'repoqa',metrics:correct},{suite:'repoqa',metrics:withUnknown}];
const summary=summarize(subset).repoqa.levels;
assert.deepEqual(summary.context.full8000,{value:1,scored:1});
assert.equal(summary.file.hit10.scored,2);

const query=co[0];
const snippets=Array.from({length:100},(_,i)=>({path:'distractor-'+i+'.py'}));
snippets[76]={path:query.gold.path};
validateHits(snippets,undefined,retrievalLimit('cosqa'));
assert.throws(()=>validateHits(snippets,undefined,retrievalLimit('repoqa')));
const {snippet}=score(query,snippets);
assert.deepEqual(snippet,{hit1:0,hit5:0,hit10:0,hit100:1,mrr10:0});
console.log('RepoQA unique file rank, full-line boundary and unknown denominators; CoSQA snippet beyond rank 10 verified.');
