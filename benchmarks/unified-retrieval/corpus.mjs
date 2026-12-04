import { existsSync, mkdirSync, mkdtempSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join, sep } from 'node:path';
import { digest, json, scopeKey } from './catalog.mjs';
import { DATA, PINS } from './workspace.mjs';
import { python } from './python.mjs';
import { prepareDocuments } from './zvec.mjs';
import { isRepoQaCoSqa } from './repoqa-cosqa.mjs';
import { PILOT_SUITES } from '../../references/zvec-grep/benchmarks/zg-retrieval/expansion/config.mjs';

const helper = (op,path,data) => python('snapshot.py',[op,path],data);
export function observeRepoQa(path,batch) {
  const successful=batch.filter(r=>r.hits?.length);
  if (!successful.length) return;
  const receipt=JSON.parse(python('repoqa_context.py',[path],successful.map(r=>r.hits)));
  if (receipt.length!==successful.length) throw new Error('Incomplete RepoQA excerpt observations');
  for (const [i,row] of successful.entries()) row.context=receipt[i];
}

const corpusDir = t => join(DATA, 'corpora', t.suite, digest(scopeKey(t)).slice(0,24));
export const fingerprint = path => JSON.parse(helper('hash', path));
function expected(t) {
  const source=t.suite==='semble'?'semble':isRepoQaCoSqa(t.suite)?'sgrep':'zvec-grep';
  return {suite:t.suite,scope:t.scope,corpus:t.corpus,sourceVersion:PINS[source],policy:1};
}

export function openCorpus(t) {
  const dir = corpusDir(t), path = join(dir,'source');
  if (!existsSync(path)) throw new Error('Missing prepared scope '+scopeKey(t)+'; run prepare first');
  const manifest = json(join(dir,'manifest.json'));
  if (JSON.stringify(expected(t)) !== JSON.stringify(manifest.input)) throw new Error('Prepared scope protocol mismatch: '+dir);
  if (fingerprint(path).sha256 !== manifest.sha256) throw new Error('Prepared corpus changed: '+path);
  return {path,...manifest};
}

export async function prepare(t, fetch) {
  const target = corpusDir(t);
  if (existsSync(target)) return openCorpus(t);
  const base = join(DATA, 'corpora', t.suite);
  mkdirSync(base, {recursive:true});
  const tmp = mkdtempSync(join(base,'.preparing-'));
  const source = join(tmp,'source');
  try {
    if (t.corpus.type === 'git') {
      const extension = t.suite==='quarry'? PILOT_SUITES.quarry.fileExtensions[t.language] : undefined;
      helper('export',source,{suite:t.suite,corpus:t.corpus,fetch,extension});
    } else if (t.corpus.type === 'sgrep-snapshot') {
      helper('repoqa-cosqa',source,{suite:t.suite,scope:t.scope,corpus:t.corpus,fetch});
    } else {
      if (!fetch) throw new Error('Document materialization needs --fetch for '+scopeKey(t));
      const staging = join(tmp,'download');
      mkdirSync(staging);
      const corpus = realpathSync(await prepareDocuments(t, staging));
      if (!corpus.startsWith(realpathSync(staging)+sep) && corpus !== realpathSync(staging)) {
        throw new Error('Materializer returned a path outside staging');
      }
      renameSync(corpus,source);
      rmSync(staging,{recursive:true,force:true});
    }
    const manifest = {input:expected(t),...fingerprint(source)};
    writeFileSync(join(tmp,'manifest.json'),JSON.stringify(manifest,null,2)+'\n');
    renameSync(tmp,target);
    return {path:join(target,'source'),...manifest};
  } finally {
    rmSync(tmp,{recursive:true,force:true});
  }
}
