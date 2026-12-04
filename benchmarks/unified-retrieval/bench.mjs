import { parseArgs } from 'node:util';
import { checkSources, fetchSources } from './workspace.mjs';
import { python } from './python.mjs';
import { sweVerified } from './swe-verified.mjs';

const usage = `node benchmarks/unified-retrieval/bench.mjs COMMAND [options]
  sources                            # fetch pinned reference repos if missing
  fetch-datasets                     # restore pinned RepoQA and CoSQA assets/catalog
  list     [--suite NAME] [--scope NAME] [--id ID] [--take N] [--queries]
  export   [same selection] --out NAME   # separated queries, Gold, corpus descriptors in manifests/NAME
  prepare  [same selection] [--fetch]   # populate missing frozen corpora
  run      [same selection] --engine metis|semble|sgrep|zvec|external --out RUN [--repeat 1..5]
           [--adapter /path/to/program --label engine-version-model] (external)
  report   RUN
  compare  RUN_A RUN_B
  replay   --suite swe-verified        # historical Agent results; no API calls
Retrieval suites: all, semble, sweqa, quarry, beir, duretrieval, repoqa, cosqa.
Agent track: --suite swe-verified (list/export/prepare/replay; no automatic paid run).
New runs are written to data/runs/ (override the data root with UNIFIED_BENCH_DATA).
`;
const str = {type:'string'}, bool = {type:'boolean'};
const {positionals:[cmd,...rest],values:v} = parseArgs({allowPositionals:true,options:{
  suite:str,scope:str,id:str,take:str,queries:bool,fetch:bool,engine:str,out:str,repeat:str,adapter:str,label:str,help:bool,
}});
async function main() {
  if (v.help || !cmd) {console.log(usage);return;}
  if (cmd==='sources' || cmd==='fetch-datasets') {
    if (rest.length || Object.keys(v).length) throw new Error(usage);
    if (cmd==='sources') {
      fetchSources();
      console.log('Pinned sources ready in references/');
    } else {
      checkSources();
      process.stdout.write(python('repoqa_cosqa_data.py', ['--fetch']));
    }
    return;
  }
  if (v.suite==='swe-verified') {
    if (rest.length) throw new Error(usage);
    return sweVerified(cmd,v);
  }
  const arity = { report: 1, compare: 2, list: 0, export: 0, prepare: 0, run: 0 }[cmd];
  if (rest.length !== arity) throw new Error(usage);
  checkSources();
  const { retrieve } = await import('./retrieval.mjs');
  return retrieve(cmd, rest, v);
}

main().catch(err => {
  console.error('benchmark:', err.message);
  process.exitCode = 1;
});
