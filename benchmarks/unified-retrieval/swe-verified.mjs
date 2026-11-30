import { python } from './python.mjs';

export const SWE_VERIFIED_COUNT = 50;

export function sweVerified(command, options) {
  const allowed = {
    list:['id','take','queries'], export:['id','take','out'], prepare:['out'], replay:[],
  }[command];
  if (!Array.isArray(allowed)) {
    throw new Error('SWE-bench Verified uses the separate Agent harness; use list, export, prepare or offline replay (see SWE-VERIFIED.md)');
  }
  for (const k of Object.keys(options)) {
    if (k!=='suite' && !allowed.includes(k)) throw new Error('--'+k+' is unsupported for swe-verified '+command);
  }
  process.stdout.write(python('swe_verified.py', [command], options));
}
