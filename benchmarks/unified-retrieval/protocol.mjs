import { spawnSync } from 'node:child_process';
import { readFileSync, existsSync, mkdirSync, statSync } from 'node:fs';
import { join, resolve, isAbsolute, posix } from 'node:path';
import { createHash } from 'node:crypto';
import { CODE, DATA, PINS } from './workspace.mjs';
import { pythonCommand } from './python.mjs';
import { retrievalLimit } from './repoqa-cosqa.mjs';

const fileHash = p => createHash('sha256').update(readFileSync(p)).digest('hex');
export function engine(name, adapter, label) {
  if (name==='external') {
    if (!adapter || !label) throw new Error('external engine needs --adapter EXECUTABLE and --label VERSION-MODEL');
    const path = resolve(adapter);
    return {name,cmd:[path],identity:{name,label,sha256:fileHash(path)}};
  }
  if (adapter) throw new Error('--adapter is only for --engine external');
  if (name==='zvec') {
    const bin=resolve(process.env.ZG_BIN || join(DATA,'vendor/zg/package/bin/zg')), source=join(CODE,'adapters/zvec.mjs');
    if (!existsSync(bin)) throw new Error('Set ZG_BIN to a built Rust zg executable; see README.md');
    const modelCache=resolve(process.env.ZG_MODEL_CACHE || join(DATA,'vendor/zg-models'));
    return {name,cmd:[process.execPath,source],env:{ZG_BIN:bin,ZG_MODEL_CACHE:modelCache},
      identity:{name,sha256:fileHash(bin),adapter:fileHash(source),mode:process.env.ZG_MODE || 'hybrid',label}};
  }
  if (!['metis','semble','sgrep'].includes(name)) throw new Error('Select --engine metis|semble|sgrep|zvec|external');
  const file = name==='sgrep' ? 'adapters/upstream-baseline.py' : 'adapters/local.py';
  const cmd = pythonCommand(file, name);
  const identity = {name,label,adapter:fileHash(join(CODE,file))}, env={};
  if (name==='metis') {
    env.METIS_RUNTIME=resolve(process.env.METIS_RUNTIME || join(DATA,'engines/metis'));
    env.METIS_BIN=resolve(process.env.METIS_BIN || join(env.METIS_RUNTIME,'bin/metis_semantic'));
    if (!existsSync(env.METIS_BIN)) throw new Error('Set METIS_RUNTIME to a prepared local semantic bundle; see README.md');
    identity.binary = fileHash(env.METIS_BIN);
    identity.assets = fileHash(join(env.METIS_RUNTIME,'assets.json'));
  } else if (name==='sgrep') {
    env.BENCH_SGREP_BIN=resolve(process.env.BENCH_SGREP_BIN || join(DATA,'campaign/sgrep/bin/sgrep'));
    env.BENCH_SGREP_ASSETS=resolve(process.env.BENCH_SGREP_ASSETS || join(DATA,'campaign/sgrep/assets/cache'));
    if (!existsSync(env.BENCH_SGREP_BIN) || !existsSync(env.BENCH_SGREP_ASSETS)) {
      throw new Error('Set BENCH_SGREP_BIN and BENCH_SGREP_ASSETS to the upstream binary and its prepared cache; see README.md');
    }
    identity.binary = fileHash(env.BENCH_SGREP_BIN);
  } else {
    identity.source = PINS.semble;
    const model = resolve(process.env.SEMBLE_MODEL_DIR || join(DATA,'engines/semble'));
    env.SEMBLE_MODEL_DIR=model;
    identity.model = Object.fromEntries(['model.safetensors','tokenizer.json','config.json'].map(f=>[f,fileHash(join(model,f))]));
  }
  return {name,cmd,identity,env};
}

export function validateHits(hits,root,limit=10) {
  if (!Array.isArray(hits) || hits.length>limit) throw new Error('hits must be array of <='+limit+' native ranks');
  for (const h of hits) {
    if (!h || typeof h.path!=='string' || !h.path || isAbsolute(h.path) || /[\\\0]/.test(h.path)
        || h.path.split('/').some(p=>!p || p==='.' || p==='..') || posix.normalize(h.path)!==h.path) {
      throw new Error('Expected a canonical corpus-relative result path');
    }
    for (const [a,b,lo,exclusive] of [['start','end',1,false],['startByte','endByte',0,true]]) {
      if (!(a in h) && !(b in h)) continue;
      if (!Number.isSafeInteger(h[a]) || !Number.isSafeInteger(h[b]) || h[a]<lo || h[b]<h[a]+Number(exclusive)) {
        throw new Error('Malformed '+a+'/'+b+' coordinates');
      }
    }
    if (root) {
      const st = statSync(join(root,h.path));
      if (!st.isFile() || ('endByte' in h && h.endByte>st.size)) throw new Error('Out-of-corpus result extent');
    }
  }
}

export function execute(e, root, tasks, repeat, scratch) {
  const requests = tasks.flatMap(task=>Array.from({length:repeat},(_,i)=>({task,rep:i+1})));
  const queries = requests.map(({task},i)=>({id:String(i),query:task.query}));
  for (const dir of ['home','tmp','cache','data','config']) mkdirSync(join(scratch,dir),{recursive:true,mode:0o700});
  const env = {...process.env,...e.env, HOME:join(scratch,'home'),TMPDIR:join(scratch,'tmp'), XDG_CACHE_HOME:join(scratch,'cache'),
    SEMBLE_CACHE_LOCATION:join(scratch,'cache/semble'),HF_HOME:join(scratch,'cache/hf'),
    XDG_CONFIG_HOME:join(scratch,'config'),XDG_DATA_HOME:join(scratch,'data'), UV_CACHE_DIR:join(DATA,'vendor/uv-cache'),
    UNIFIED_BENCH_DATA:DATA,
    PYTHONDONTWRITEBYTECODE:'1',HF_HUB_OFFLINE:'1',OMP_NUM_THREADS:'1',OPENBLAS_NUM_THREADS:'1'};
  delete env.PYTHONPATH;
  const {suite,scope}=tasks[0], limit=retrievalLimit(suite);
  const input = {suite,scope,root,limit,queries};
  const res = spawnSync(e.cmd[0],e.cmd.slice(1),{input:JSON.stringify(input),encoding:'utf8',cwd:scratch,env,
    timeout:Math.min(86400,900+120*queries.length)*1000,maxBuffer:32*1024*1024});
  if (res.error || res.status!==0) {
    throw new Error([res.error?.message,'adapter exit '+res.status,res.stderr?.trim().slice(-2000)].filter(Boolean).join(': '));
  }
  const byId = new Map();
  for (const line of res.stdout.trim().split('\n')) {
    const row = JSON.parse(line);
    if (typeof row.id!=='string' || byId.has(row.id) || !queries[Number(row.id)] || queries[Number(row.id)].id!==row.id) {
      throw new Error('Unrequested or duplicate adapter result: '+row.id);
    }
    if (['hits','rejected','error'].filter(k=>Object.hasOwn(row,k)).length!==1) throw new Error('Ambiguous adapter status');
    if ('hits' in row) validateHits(row.hits,root,limit);
    else if (typeof (row.error??row.rejected)!=='string' || !(row.error??row.rejected).trim()) throw new Error('Missing failure reason');
    byId.set(row.id,row);
  }
  if (byId.size!==queries.length) throw new Error('Incomplete adapter batch: '+byId.size+'/'+queries.length);
  return requests.map(({task,rep},i)=>{
    const rec=byId.get(String(i));
    return {suite:task.suite,id:task.id,scope:task.scope,rep,...('hits' in rec ? {hits:rec.hits} :
      'rejected' in rec ? {rejected:rec.rejected} : {error:rec.error}), ...(!Number.isFinite(rec.ms)?{}:{ms:rec.ms})};
  });
}
