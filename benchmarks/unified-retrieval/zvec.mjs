import { loadSuite, validateQaGoldSources } from '../../references/zvec-grep/benchmarks/zg-retrieval/core/suite.mjs';
import { scoreFileRetrieval } from '../../references/zvec-grep/benchmarks/zg-retrieval/metrics/files.mjs';
import { scoreNdcg } from '../../references/zvec-grep/benchmarks/zg-retrieval/metrics/ndcg.mjs';
import { scoreQaRetrieval } from '../../references/zvec-grep/benchmarks/zg-retrieval/metrics/entities.mjs';
import { pilotQaTargets, verifyPilotGoldSources } from '../../references/zvec-grep/benchmarks/zg-retrieval/expansion/gold.mjs';
import {
  loadPilot, prepareBeirDataset, prepareDuRetrieval, targetsForTask,
} from '../../references/zvec-grep/benchmarks/zg-retrieval/expansion/datasets.mjs';
import { scoreOneDiagnostic } from './vendor/zg-scorer.mjs';

const git = (url,revision) => ({type:'git',url,revision,subdir:'.'});
const projection = m => m==null?null:{hit1:m.hit_at_1,hit5:m.hit_at_5,hit10:m.hit_at_10,
  recall10:m.recall_at_10,mrr10:m.rr_at_10,ndcg10:m.ndcg_at_10};
const pilots = new Map();
let swe;

export async function loadZvec() {
  swe = await loadSuite({embedding:'local'});
  const {lock,qa_pairs} = swe;
  const tasks=lock.tasks.map(t=>{
    const repo=lock.repositories.find(r=>r.repository===t.repository);
    return {suite:'sweqa',scope:t.repository,id:t.task_id,query:t.query,language:'Python',
      corpus:git(repo.url,repo.commit),gold:qa_pairs[t.task_id]};
  });
  for (const suite of ['quarry','beir','duretrieval']) {
    const p=await loadPilot(suite,{embedding:'local'}); pilots.set(suite,p);
    for (const t of p.lock.tasks) {
      const data=p.lock.datasets?.find(d=>d.id===t.dataset);
      let scope,corpus;
      if (suite==='quarry') {
        scope=t.repository+'@'+t.revision;
        corpus=git('https://github.com/'+t.repository+'.git',t.revision);
      } else {
        scope=t.dataset==='arguana' ? 'arguana-'+(data.tasks.findIndex(a=>a.id===t.source_id)+1) : t.dataset || 'duretrieval';
        corpus={type:'document',dataset:t.dataset || suite,group:scope,
          lock:p.config.lockFile,goldSha256:p.gold.identity.sha256};
      }
      tasks.push({suite,scope,id:t.id,query:t.query,language:t.language,corpus,fileTargets:targetsForTask(p,t),gold:p.gold.tasks[t.id]});
    }
  }
  return tasks;
}

export async function prepareDocuments(t,destination) {
  const p=pilots.get(t.suite);
  const groups=t.suite==='beir'
    ? await prepareBeirDataset(p.lock.datasets.find(d=>d.id===t.corpus.dataset),destination)
    : await prepareDuRetrieval(p,destination);
  const group=groups.find(g=>g.id===t.scope);
  if (!group || !group.tasks.some(q=>q.id===t.id)) throw new Error('Materialized wrong document group: '+t.scope);
  await verifyPilotGoldSources(p.gold,group);
  return group.root;
}

export async function verifyGitLabels(root,tasks) {
  const suite=tasks[0].suite;
  if (suite==='quarry') await verifyPilotGoldSources(pilots.get(suite).gold,{root,tasks});
  if (suite==='sweqa') {
    const ids=new Set(tasks.map(t=>t.id));
    await validateQaGoldSources(root,swe.lock.tasks.filter(t=>ids.has(t.task_id)),swe.qa_pairs);
  }
}

export function scoreZvec(t,hits) {
  const items=hits.map((h,i)=>({rank:i+1,path:h.path,
    range:h.start==null?{kind:'other'}:{kind:'text',start_line:h.start,end_line:h.end},
    source_bytes:h.startByte==null?null:{start_byte:h.startByte,end_byte:h.endByte}}));
  if (t.suite==='sweqa') {
    const v=scoreQaRetrieval(items,t.gold);
    return {file:projection(v.file),entity:projection(v.entity)};
  }
  const file=scoreFileRetrieval(items,t.fileTargets);
  file.ndcg_at_10=scoreNdcg(items,t.fileTargets).ndcg_at_10;
  file.recall_at_10=file.target_ranks.filter(r=>r!==null && r<=10).length/file.n_relevant;
  const pair=pilotQaTargets(t.gold);
  const entity=pair.entity_targets.length?scoreOneDiagnostic(items,pair,
    {status:'diagnostic',formal_eligible:false,reason:'diagnostic_only'},{entityByteRanges:true}).entity:null;
  return {file:projection(file),entity:projection(entity)};
}
