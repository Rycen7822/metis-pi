import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { CODE, DATA, PINS } from './workspace.mjs';
import { COUNTS, digest, groups, json, key, load, scopeKey, select } from './catalog.mjs';
import { fingerprint, observeRepoQa, openCorpus, prepare } from './corpus.mjs';
import { engine, execute, validateHits } from './protocol.mjs';
import { score, summarize } from './scoring.mjs';
import { isRepoQaCoSqa, retrievalLimit } from './repoqa-cosqa.mjs';
import { SWE_VERIFIED_COUNT } from './swe-verified.mjs';
import { verifyGitLabels } from './zvec.mjs';

const writeJson = (p,o) => writeFileSync(p,JSON.stringify(o,null,2)+'\n');
const lines = (p,rows) => appendFileSync(p,rows.map(r=>JSON.stringify(r)+'\n').join(''));
const readable = n => n==null?'N/A':n.toFixed(4);
const PROTOCOL = 2;
const legacy = [1, 2].map(version => json(join(CODE, `legacy-v${version}.json`)));
const namedPath = (category,n)=>{
  if (!n || !/^[a-zA-Z0-9][a-zA-Z0-9._-]{0,90}$/.test(n)) throw new Error('Invalid output name: '+n);
  return join(DATA,category,n);
};
function createOutput(category, name) {
  const path = namedPath(category, name);
  mkdirSync(dirname(path), { recursive: true });
  mkdirSync(path);
  return path;
}

const metricNames={hit1:'Hit@1',hit5:'Hit@5',hit10:'Hit@10',hit100:'Hit@100',recall10:'Recall@10',mrr10:'MRR@10',
  ndcg10:'nDCG@10',half2000:'Half-function@2k',half8000:'Half-function@8k',full8000:'Full-function@8k'};
function display(report) {
  console.log('suite\tlevel\tmetric\tvalue\tscored/selected\tselected/total\terrors');
  for (const [s,r] of Object.entries(report)) {
    for (const [level,metrics] of Object.entries(r.levels)) {
      for (const [k,m] of Object.entries(metrics)) {
        console.log([s,level,metricNames[k],readable(m.value),m.scored+'/'+r.selected,r.selected+'/'+r.total,r.errors].join('\t'));
      }
    }
  }
}

function compute(raw, tasks, repeat) {
  const indexed = groups(raw,key);
  if (indexed.size!==tasks.length) throw new Error('Coverage mismatch: missing or unexpected query results');
  const rows = [];
  for (const t of tasks) {
    const reps = indexed.get(key(t));
    if (!reps || reps.length!==repeat || new Set(reps.map(r=>r.rep)).size!==repeat) throw new Error('Incomplete repetitions: '+key(t));
    const measurements=[];
    for (const r of reps) {
      if (r.scope!==t.scope || !Number.isInteger(r.rep) || r.rep<1 || r.rep>repeat) throw new Error('Scope/repetition mismatch');
      if (['error','rejected','hits'].filter(k=>Object.hasOwn(r,k)).length!==1) throw new Error('Invalid result status');
      if (!r.error) {
        validateHits(r.hits??[],undefined,retrievalLimit(t.suite));
        measurements.push(score(t,r.hits??[],r.context));
      }
    }
    const metrics = {};
    if (measurements.length===repeat) {
      for (const level of Object.keys(measurements[0])) {
        const vs = measurements.map(m=>m[level]);
        metrics[level] = vs.some(m=>m==null) ? null : Object.fromEntries(Object.keys(vs[0]).map(k=>[k,
          vs.some(m=>m[k]==null)?null:vs.reduce((s,m)=>s+m[k],0)/repeat]));
      }
    }
    rows.push({suite:t.suite,scope:t.scope,id:t.id,metrics,rejected:reps.some(r=>r.rejected),error:reps.some(r=>r.error)});
  }
  return {rows,report:summarize(rows)};
}

function replay(name, tasks) {
  const dir = namedPath('runs', name), m = json(join(dir,'manifest.json'));
  const samePins = pins => JSON.stringify(m.pins)===JSON.stringify(pins);
  const versioned = Object.hasOwn(m, 'protocolVersion');
  const version = versioned ? m.protocolVersion
    : legacy.findIndex(record => samePins(record.pins) && JSON.stringify(m.harness) === JSON.stringify(record.harness)) + 1;
  const supported = versioned ? version === PROTOCOL && samePins(PINS) : version > 0;
  if (!supported) throw new Error('Run was recorded with another harness/data version: '+name);
  const picked=select(version===1?tasks.filter(t=>!isRepoQaCoSqa(t.suite)):tasks,m.selection);
  if (digest(JSON.stringify(picked))!==m.taskSha256) throw new Error('Input/Gold digest mismatch');
  const bytes=readFileSync(join(dir,'raw.jsonl'));
  if (digest(bytes)!==m.rawSha256) throw new Error('Raw results incomplete or modified');
  const raw=bytes.toString().trimEnd().split('\n').map(s=>JSON.parse(s));
  return {m,version,...compute(raw,picked,m.repeat)};
}

function compare(left,right) {
  if (left.version !== right.version) throw new Error('Not comparable: protocol version');
  for (const field of ['taskSha256','repeat','corpora','pins']) {
    if (JSON.stringify(left.m[field])!==JSON.stringify(right.m[field])) throw new Error('Not comparable: '+field);
  }
  if (!left.m.complete || !right.m.complete) throw new Error('Not comparable: a run contains errors');
  console.log('suite\tlevel\tmetric\tpaired questions\tA\tB\tdelta B-A');
  for (const [suite, { levels }] of Object.entries(left.report)) {
    for (const [level, metrics] of Object.entries(levels)) {
      for (const [metric, { value: a }] of Object.entries(metrics)) {
        const eligible = run => run.rows.filter(r => r.suite === suite && r.metrics[level]?.[metric] != null).map(key);
        const leftIds = eligible(left), rightIds = eligible(right);
        const same = JSON.stringify(leftIds) === JSON.stringify(rightIds);
        const b = right.report[suite].levels[level][metric].value;
        const delta = same && a != null && b != null ? readable(b - a) : 'N/A';
        console.log([suite, level, metricNames[metric], same ? leftIds.length : 'different eligible sets',
          readable(a), readable(b), delta].join('\t'));
      }
    }
  }
}

export async function retrieve(cmd, args, v) {
  const tasks = await load();
  if (cmd === 'report') return display(replay(args[0], tasks).report);
  if (cmd === 'compare') return compare(...args.map(name => replay(name, tasks)));
  const selection=Object.fromEntries(['suite','scope','id','take'].filter(k=>v[k]!=null).map(k=>[k,v[k]]));
  const picked=select(tasks,selection), scopes=groups(picked,scopeKey);
  if (cmd==='list') {
    for (const [s,ts] of groups(picked,t=>t.suite)) {
      console.log(s+'\t'+ts.length+'/'+COUNTS[s]+' questions\t'+groups(ts,scopeKey).size+' scopes');
    }
    if ((!v.suite || v.suite==='all') && !v.scope && !v.id && !v.take) {
      console.log(`swe-verified\t${SWE_VERIFIED_COUNT}/${SWE_VERIFIED_COUNT} tasks\tAgent E2E (separate track)`);
    }
    if (v.queries) for (const {suite,scope,id,query} of picked) console.log(JSON.stringify({suite,scope,id,query}));
    return;
  }
  if (cmd==='export') {
    const dir=createOutput('manifests', v.out);
    lines(join(dir,'queries.jsonl'),picked.map(({suite,id,scope,query})=>({suite,id,scope,query})));
    lines(join(dir,'gold.jsonl'),picked.map(({scope,query,corpus,...fields})=>fields));
    lines(join(dir,'corpora.jsonl'),[...scopes.values()].map(([{suite,scope,corpus}])=>({suite,scope,corpus})));
    writeJson(join(dir,'lock.json'),{pins:PINS,selection,tasks:picked.length,scopes:scopes.size,taskSha256:digest(JSON.stringify(picked))});
    console.log(dir,picked.length+' queries',scopes.size+' scopes'); return;
  }
  if (cmd==='prepare') {
    for (const [k,ts] of scopes) {
      const c=await prepare(ts[0],Boolean(v.fetch));
      console.log(k,c.files+' files',c.sha256,c.path);
    }
    return;
  }
  const repeat=Number(v.repeat??'1');
  if (!Number.isInteger(repeat)||repeat<1||repeat>5) throw new Error('--repeat must be 1..5');
  const e=engine(v.engine,v.adapter,v.label), dir=createOutput('runs', v.out);
  const m={pins:PINS,protocolVersion:PROTOCOL,engine:e.identity,selection,repeat,
    taskSha256:digest(JSON.stringify(picked)),corpora:{},complete:false};
  writeJson(join(dir,'manifest.json'),m);
  const raw=[];
  for (const [k,ts] of scopes) {
    const c=openCorpus(ts[0]); // fail closed on wrong/missing corpus
    await verifyGitLabels(c.path,ts);
    const scratch=mkdtempSync(join(dir,'.scratch-'));
    let batch;
    try {
      batch=execute(e,c.path,ts,repeat,scratch);
    } catch (err) {
      batch=ts.flatMap(t=>Array.from({length:repeat},(_,i)=>({suite:t.suite,scope:t.scope,id:t.id,rep:i+1,error:String(err.message)})));
    } finally {
      rmSync(scratch,{recursive:true,force:true});
    }
    if (fingerprint(c.path).sha256!==c.sha256) throw new Error('Adapter modified corpus: '+k+'; remove and prepare affected snapshot');
    if (ts[0].suite==='repoqa') observeRepoQa(c.path,batch);
    m.corpora[k]=c.sha256;
    lines(join(dir,'raw.jsonl'),batch);
    raw.push(...batch);
    console.error(k,batch.length+' observations',batch.filter(r=>r.error).length+' errors');
    if (batch[0]?.error) console.error(batch[0].error);
  }
  const {rows,report}=compute(raw,picked,repeat);
  lines(join(dir,'per-query.jsonl'),rows);
  writeJson(join(dir,'summary.json'),report);
  m.complete=!raw.some(r=>r.error);
  m.rawSha256=digest(readFileSync(join(dir,'raw.jsonl')));
  writeJson(join(dir,'manifest.json'),m);
  display(report);
  if (!m.complete) process.exitCode=1;
}
