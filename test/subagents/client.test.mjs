import assert from 'node:assert/strict';
import test from 'node:test';
import childProcess from 'node:child_process';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { syncBuiltinESMExports } from 'node:module';
import { EventEmitter, once } from 'node:events';
import { PassThrough } from 'node:stream';
import { SubagentClient } from '../../src/subagents/host/client.ts';

const root = process.cwd();
const frame = (request, result) => Buffer.from(JSON.stringify({ id: request.id, ok: true, result }) + '\n');

function fixture(t, maxFrame = 1024, initialize) {
  const child = new EventEmitter(), requests = [], initializations = [];
  child.exitCode = child.signalCode = null;
  for (const pipe of ['stdin', 'stdout', 'stderr']) child[pipe] = new PassThrough();
  const exit = () => {
    if (child.exitCode !== null) return;
    child.exitCode = 0;
    child.emit('exit', 0, null);
  };
  child.stdin.on('data', chunk => {
    const request = JSON.parse(chunk.toString('utf8'));
    if (request.operation === 'initialize') {
      initializations.push(request);
      const result = initialize?.() ?? { scope: 'offline-scope', boot_timeout: 1 };
      const reply = result.error ? Buffer.from(JSON.stringify({ id: request.id, ok: false, ...result }) + '\n')
        : frame(request, result);
      queueMicrotask(() => child.stdout.emit('data', reply));
    } else {
      requests.push(request);
      child.emit('request');
    }
  });
  child.stdin.on('finish', exit).on('close', exit);
  const spawn = t.mock.method(childProcess, 'spawn', () => child);
  syncBuiltinESMExports();
  const client = new SubagentClient({ root, tools: [], scopeEnvKeys: [], maxFrame }, {
    cwd: root, isProjectTrusted: () => false,
    sessionManager: { getSessionId: () => 'offline-session', getSessionFile: () => undefined },
  }, root, undefined, scope => assert.equal(scope, 'offline-scope'));
  t.after(async () => {
    try { await client.close(); }
    finally {
      spawn.mock.restore();
      syncBuiltinESMExports();
      for (const pipe of [child.stdin, child.stdout, child.stderr]) pipe.destroy().removeAllListeners();
      child.removeAllListeners();
    }
    assert.equal(child.exitCode, 0, 'mock bridge exited and request timers were cleaned');
  });
  return { client, child, requests, initializations, async next() {
    if (!requests.length) await once(child, 'request');
    return requests.shift();
  } };
}

test('initial version rejection can reconnect without reload or losing the original bind rights', async t => {
  let first = true;
  const f = fixture(t, 1024, () => {
    if (!first) return undefined;
    first = false;
    return { error: { code: 'version_mismatch', message: 'not admitted' } };
  });
  await assert.rejects(f.client.call('work', {}), /not admitted/);
  f.child.on('request', () => f.child.stdout.emit('data', frame(f.requests.at(-1), { resumed: true })));
  assert.deepEqual(await f.client.call('work', {}), { resumed: true });
  assert.equal(f.initializations.length, 2);
  assert.deepEqual(f.initializations.map(request => request.reconnect), [false, false]);
});

test('uncertain initialization is not automatically retried as a new bind', async t => {
  const f = fixture(t, 1024, () => ({ error: { code: 'connection_lost', message: 'bind may have committed' } }));
  await assert.rejects(f.client.call('work', {}), /bind may have committed/);
  await assert.rejects(f.client.call('work', {}), /bind may have committed/);
  assert.equal(f.initializations.length, 1);
});

test('RPC responses preserve UTF8 across fragmented/chained frames and concurrent out-of-order replies', async t => {
  const f = fixture(t);
  const promises = ['first', 'second', 'third'].map(operation => f.client.call(operation, {}));
  const requests = [await f.next(), await f.next(), await f.next()];
  const expected = [
    { text: 'é中👩🏽‍💻\n\u2028\u2029\u0000', _pi_delivery: { receipts: ['known', 'unknown'], digest: 'exact-proof' } },
    { text: 'x'.repeat(500), values: [null, false, { exact: 'e\u0301' }] },
    { text: 'y'.repeat(500) },
  ];
  const first = frame(requests[0], expected[0]);
  const split = first.indexOf(Buffer.from('👩')) + 1;
  const chained = Buffer.concat([frame(requests[2], expected[2]), frame(requests[1], expected[1])]);
  assert.ok(chained.length > 1024, 'limit is per frame, not per stdout chunk');
  f.child.stdout.emit('data', first.subarray(0, split));
  f.child.stdout.emit('data', Buffer.concat([first.subarray(split), chained.subarray(0, -7)]));
  f.child.stdout.emit('data', chained.subarray(-7));
  assert.deepEqual(await Promise.all(promises), expected);
  assert.deepEqual(f.requests, [], 'claimed delivery must not be released');
});

test('the response byte limit includes LF and rejects an unfinished oversized frame for every pending RPC', async t => {
  const f = fixture(t), limit = 1024;
  const allowed = f.client.call('allowed', {}), request = await f.next();
  const expected = { text: '中🙂' };
  expected.text += 'x'.repeat(limit - frame(request, expected).length);
  const legal = frame(request, expected);
  assert.equal(legal.length, limit);
  f.child.stdout.emit('data', legal.subarray(0, -1));
  f.child.stdout.emit('data', legal.subarray(-1));
  assert.deepEqual(await allowed, expected);

  const oversized = f.client.call('oversized', {}), other = f.client.call('other', {});
  const largeRequest = await f.next(); await f.next();
  const rejected = [oversized, other].map(promise => assert.rejects(promise, /Subagent response exceeds frame limit/));
  const result = { text: '' };
  result.text = 'x'.repeat(limit + 1 - frame(largeRequest, result).length);
  const large = frame(largeRequest, result);
  f.child.stdout.emit('data', large.subarray(0, 256));
  f.child.stdout.emit('data', large.subarray(256, -1));
  await Promise.all(rejected);
  f.child.stdout.emit('data', large.subarray(-1));
  await assert.rejects(f.client.call('after-failure', {}), /frontend closed/);
});

test('linux x64 resolves METIS_SUBAGENT_BRIDGE_BIN, bundled bridge, and explicit Python fallback', async t => {
  if (process.platform !== 'linux' || process.arch !== 'x64') return;
  const dir = mkdtempSync(join(tmpdir(), 'metis-bridge-client-'));
  const fakeBin = join(dir, 'metis_subagent_bridge');
  writeFileSync(fakeBin, '#!/bin/sh\nexit 0\n');
  chmodSync(fakeBin, 0o755);
  const previous = process.env.METIS_SUBAGENT_BRIDGE_BIN;
  t.after(() => {
    if (previous === undefined) delete process.env.METIS_SUBAGENT_BRIDGE_BIN;
    else process.env.METIS_SUBAGENT_BRIDGE_BIN = previous;
    rmSync(dir, { recursive: true, force: true });
  });

  const calls = [];
  const makeChild = () => {
    const child = new EventEmitter();
    child.exitCode = child.signalCode = null;
    for (const pipe of ['stdin', 'stdout', 'stderr']) child[pipe] = new PassThrough();
    const exit = () => { if (child.exitCode === null) { child.exitCode = 0; child.emit('exit', 0, null); } };
    child.stdin.on('data', chunk => {
      const request = JSON.parse(chunk.toString('utf8'));
      const res = request.operation === 'initialize' ? { scope: 'offline-scope', boot_timeout: 1 } : { ok: true };
      queueMicrotask(() => child.stdout.emit('data', frame(request, res)));
    });
    child.stdin.on('finish', exit).on('close', exit);
    return child;
  };
  const spawn = t.mock.method(childProcess, 'spawn', (cmd, args) => {
    calls.push({ cmd, args });
    return makeChild();
  });
  syncBuiltinESMExports();
  t.after(() => { spawn.mock.restore(); syncBuiltinESMExports(); });

  const ctx = {
    cwd: root, isProjectTrusted: () => false,
    sessionManager: { getSessionId: () => 's1', getSessionFile: () => undefined },
  };

  process.env.METIS_SUBAGENT_BRIDGE_BIN = fakeBin;
  const rustClient = new SubagentClient({ root, tools: [], scopeEnvKeys: [], maxFrame: 1024 }, ctx, root, undefined, () => {});
  await rustClient.call('work', {});
  await rustClient.close();
  assert.equal(calls[0].cmd, fakeBin);
  assert.deepEqual(calls[0].args, [
    '--home', join(root, 'metis', 'subagent'),
    '--python', 'python3',
    '--backend-main', join(root, 'main.py'),
    'pi-host',
  ]);

  delete process.env.METIS_SUBAGENT_BRIDGE_BIN;
  const bundledClient = new SubagentClient({ root, tools: [], scopeEnvKeys: [], maxFrame: 1024 }, ctx, root, undefined, () => {});
  await bundledClient.call('work', {});
  await bundledClient.close();
  assert.ok(calls[1].cmd.endsWith('/assets/native-tools/subagent/linux-x64/metis_subagent_bridge'));

  process.env.METIS_SUBAGENT_BRIDGE_BIN = '';
  const pyClient = new SubagentClient({ root, tools: [], scopeEnvKeys: [], maxFrame: 1024 }, ctx, root, undefined, () => {});
  await pyClient.call('work', {});
  await pyClient.close();
  assert.equal(calls[2].cmd, 'python3');
  assert.deepEqual(calls[2].args, [join(root, 'main.py'), '--home', join(root, 'metis', 'subagent'), 'pi-host']);
});
