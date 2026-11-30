// Independent reference: per-query native Semble metrics already recorded by the official Python scorer.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { load, COUNTS } from './catalog.mjs';
import { score } from './scoring.mjs';
import { validateHits } from './protocol.mjs';
import { checkSources } from './workspace.mjs';

checkSources();
const tasks=await load();
assert.equal(tasks.length,Object.values(COUNTS).reduce((a,b)=>a+b));
const tiny={suite:'semble',targets:['a.c',{path:'b.c',start_line:10,end_line:12}]};
const ranked=[{path:'b.c',start:1,end:9},{path:'b.c',start:12,end:15},{path:'a.c',start:1,end:1}];
assert.equal(score(tiny,ranked).file.hit1,1);
assert.equal(score(tiny,ranked).native.hit1,0);
assert.equal(score(tiny,[{path:'b.c'}]).native,null);
assert.throws(()=>validateHits([{path:'../source.c'}]));
assert.throws(()=>validateHits([{path:'a.c',startByte:42,endByte:41}]));
assert.throws(()=>validateHits(Array(11).fill({path:'a.c'})));
const indexed=new Map(tasks.filter(t=>t.suite==='semble').map(t=>[t.id,t]));
console.log('Native line overlap, missing coordinates and adapter bounds verified.');
for(const arm of process.argv[2] ? ['lateon','blink'] : []) {
  const from=resolve(process.argv[2]);
  const seen=new Set(), dir=join(from,'full-'+arm);
  for(const file of readdirSync(dir).filter(f=>/^shard\d+\.jsonl$/.test(f))) {
    for(const l of readFileSync(join(dir,file),'utf8').trim().split('\n')) {
      const r=JSON.parse(l), id=r.repo+'/'+r.i;
      assert.ok(!seen.has(id));seen.add(id);
      if(r.error) assert.ok(id==='flask/19'&&r.error.includes('query has no searchable words'));
      const got=score(indexed.get(id),r.hits??[]).native;
      assert.ok(Math.abs(got.ndcg10-(r.ndcg10??0))<1e-12,id);
      assert.ok(Math.abs(got.recall10-(r.recall10??0))<1e-12,id);
    }
  }
  assert.equal(seen.size,1251);
  console.log(arm+': all 1251 native scores match the archived official scorer');
}
