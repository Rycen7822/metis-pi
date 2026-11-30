#!/usr/bin/env node
// Rust CLI direct mode. zg owns .zvec-grep under its root, so index only a disposable physical copy.
import { execFileSync } from 'node:child_process';
import { cpSync, mkdirSync, readFileSync } from 'node:fs';
import { join, resolve, isAbsolute } from 'node:path';
import { locateFullEntity } from '../../../references/zvec-grep/benchmarks/zg-retrieval/engines/zg/parse.mjs';

function parse(text, root, limit) {
  if (text.trim()==='No matches.') return [];
  if (text.trim()==='No searchable files.') throw new Error('No searchable files in prepared scope');
  const items=[];
  let continuingMetadata=false;
  for (const raw of text.split('\n')) {
    const line=raw.replace(/\r$/,'');
    if (!line) continue;
    const header=/^#([1-9]\d*) (.+):([1-9]\d*)-([1-9]\d*)$/.exec(line);
    if (header) {
      const [,rank,path,a,b]=header;
      if (Number(rank)!==items.length+1 || Number(rank)>limit || isAbsolute(path) || path.split('/').includes('..')) {
        throw new Error('Invalid zg native result: '+line);
      }
      items.push({path,range:{kind:'text',start_line:Number(a),end_line:Number(b)},source_lines:[]});
      continuingMetadata=false;
      continue;
    }
    const item=items.at(-1), src=/^  ([1-9]\d*): (.*)$/.exec(line);
    if (item && src) {
      item.source_lines.push({line:Number(src[1]),text:src[2]});
      continuingMetadata=false;
      continue;
    }
    if (item && /^(symbol|heading|heading_level|scope): /.test(line)) {
      continuingMetadata=true;
      continue;
    }
    // C++ symbol/scope metadata can span physical lines (including unindented comments)
    // before the first numbered source line. It is never submitted as source evidence.
    if (item && continuingMetadata && !line.startsWith('#')) continue;
    throw new Error('Unexpected zg output: '+line.slice(0,150));
  }
  if (!items.length) throw new Error('Malformed empty zg output');
  return items.map(item=>{
    let offset=0;
    const lines=readFileSync(join(root,item.path),'utf8').split('\n').map(raw=>{
      const value={offset,text:raw.replace(/\r$/,'')};
      offset+=Buffer.byteLength(raw)+1;
      return value;
    });
    const range=locateFullEntity(item,{lines});
    return {path:item.path,start:item.range.start_line,end:item.range.end_line,
      ...(range && range.end_byte>range.start_byte ? {startByte:range.start_byte,endByte:range.end_byte} : {})};
  });
}

const req=JSON.parse(readFileSync(0,'utf8'));
const exe=process.env.ZG_BIN;
const mode=process.env.ZG_MODE || 'hybrid';
if (!['hybrid','fts','vector'].includes(mode)) throw new Error('Invalid ZG_MODE');
const cache=process.env.ZG_MODEL_CACHE;
const root=resolve('zg-source');
cpSync(req.root,root,{recursive:true,force:false,errorOnExist:true});
mkdirSync(cache,{recursive:true});
const env={...process.env,ZVEC_GREP_HOME:join(process.cwd(),'zg-home'),NO_COLOR:'1'};
const common=['--mode','direct','--model-cache',cache,'--device','cpu','--color','never'];
const run=(args,timeout=900000)=>execFileSync(exe,args,{
  cwd:root,env,encoding:'utf8',timeout,maxBuffer:16*1024*1024,stdio:['ignore','pipe','pipe'],
});
const model=['beir','duretrieval'].includes(req.suite)?'local/bekko-256-int8':'local/potion-code-16m-v2';
run(['--index',root,'--embedding',model,...common]);
run(['--status',root,'--check-ready','--mode','direct']);
for (const {id,query} of req.queries) {
  const started=performance.now();
  try {
    const route=mode==='hybrid'?['--',query]:['--'+mode+'='+query];
    const out=run([...common,'--refresh','off','--preview','full','--limit',String(req.limit),...route]);
    console.log(JSON.stringify({id,hits:parse(out,root,req.limit),ms:performance.now()-started}));
  } catch (err) {
    console.log(JSON.stringify({id,error:err.message.slice(-1500)}));
  }
}
