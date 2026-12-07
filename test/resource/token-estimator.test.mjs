import assert from "node:assert/strict";
import test from "node:test";
import { Worker } from "node:worker_threads";
import { estimateTokens } from "@earendil-works/pi-coding-agent";
import { buildSyntheticChainMessage } from "../../src/condense/chain-range-prune.ts";
import { TokenEstimator, unchangedPrefixTokens } from "../../src/condense/token-estimator.ts";
import { NativeHelperClient, resolveServeIpcBinary } from "../../src/native-helper/client.ts";

const messages = content => [{ role: "user", content, timestamp: 1 }];

function fixture(t) {
  const prevDisableAddon = process.env.METIS_DISABLE_NATIVE_ADDON;
  process.env.METIS_DISABLE_NATIVE_ADDON = "1";
  const estimator = new TokenEstimator();
  const useHelper = resolveServeIpcBinary() !== undefined;
  const workers = new Set();
  const helpers = new Set();
  const retirements = new Map();

  const postMessage = Worker.prototype.postMessage;
  const terminate = Worker.prototype.terminate;
  t.mock.method(Worker.prototype, "postMessage", function (...args) {
    if (Array.isArray(args[0]?.before) && Array.isArray(args[0]?.after)) workers.add(this);
    return Reflect.apply(postMessage, this, args);
  });
  t.mock.method(Worker.prototype, "terminate", function (...args) {
    const retired = Reflect.apply(terminate, this, args);
    retirements.set(this, retired);
    return retired;
  });

  const request = NativeHelperClient.prototype.request;
  const retire = NativeHelperClient.prototype.retire;
  t.mock.method(NativeHelperClient.prototype, "request", function (...args) {
    if (args[0] === "token_compare") helpers.add(this);
    return Reflect.apply(request, this, args);
  });
  t.mock.method(NativeHelperClient.prototype, "retire", function (...args) {
    const retired = Reflect.apply(retire, this, args);
    retirements.set(this, retired);
    return retired;
  });

  const encoders = useHelper ? helpers : workers;
  const isExited = encoder => (useHelper ? !encoder.isRunning : encoder.threadId === -1);

  t.after(async () => {
    try {
      estimator.clear();
      await Promise.all(retirements.values());
      if (useHelper) assert.equal(workers.size, 0, "native helper mode must not spawn worker_threads");
      assert.ok([...encoders].every(isExited), "all owned encoders must exit");
    } finally {
      if (prevDisableAddon === undefined) delete process.env.METIS_DISABLE_NATIVE_ADDON;
      else process.env.METIS_DISABLE_NATIVE_ADDON = prevDisableAddon;
    }
  });
  return { estimator, encoders, workers, retirements, isExited, useHelper };
}

test("rebuilt chain messages preserve the cached prefix until model-facing content changes", () => {
  const head = messages("Stable request")[0];
  const entry = { blockId: "b1", toolRefs: ["t1"], compressedAt: 2 };
  const old = buildSyntheticChainMessage(entry, "Saved evidence");
  const rebuilt = buildSyntheticChainMessage(entry, "Saved evidence");
  const end = messages("Original tail")[0];
  const before = [head, old, end];
  assert.equal(unchangedPrefixTokens(before, [head, rebuilt, ...messages("Changed tail")]),
    estimateTokens(head) + estimateTokens(old));
  assert.equal(unchangedPrefixTokens(before, [head, rebuilt, end]), before.reduce((sum, m) => sum + estimateTokens(m), 0));
  assert.equal(unchangedPrefixTokens(before, [head, buildSyntheticChainMessage(entry, "Changed evidence"), end]), estimateTokens(head));
  const call = { role: "assistant", timestamp: 3, content: [{ type: "toolCall", id: "c1", name: "read", arguments: { path: "a" } }] };
  const changed = structuredClone(call);
  changed.content[0].arguments.path = "b";
  assert.equal(unchangedPrefixTokens([head, call], [head, changed]), estimateTokens(head));
});

test("idle encoder retires without discarding counts or being kept alive by cache lookups", { timeout: 15_000 }, async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { estimator, encoders, retirements, isExited } = fixture(t);
  const input = messages("Stable evidence for an exact token count.");
  const first = await estimator.measure(input, []);
  assert.ok(first && first.before > 0);
  assert.equal(encoders.size, 1);
  const [encoder] = encoders;

  t.mock.timers.tick(50_000);
  assert.deepEqual(await estimator.measure(input, []), first);
  assert.equal(retirements.size, 0, "short idle pauses keep the encoder warm");
  t.mock.timers.tick(10_000);
  assert.ok(retirements.has(encoder), "one minute without actual encoding must retire the encoder");
  await retirements.get(encoder);
  assert.ok(isExited(encoder));

  assert.deepEqual(await estimator.measure(input, []), first);
  assert.equal(encoders.size, 1, "cached counts do not restart an idle encoder");
  const next = await estimator.measure(messages("Different evidence starts the encoder again."), []);
  assert.ok(next && next.before > 0);
  assert.equal(encoders.size, 2);
  estimator.clear();
  assert.deepEqual(await estimator.measure(input, []), first, "clear permits a clean encoder generation");
});

test("queued token comparisons retain request-time contents and FIFO completion", { timeout: 15_000 }, async t => {
  const { estimator } = fixture(t);
  const queued = messages("Original queued evidence.");
  const expectedInput = structuredClone(queued);
  const completion = [];
  const first = estimator.measure(messages("Keep the initial encoder busy."), []).then(value => {
    completion.push("first");
    return value;
  });
  const second = estimator.measure(queued, []).then(value => {
    completion.push("second");
    return value;
  });
  queued[0].content = "Changed after enqueue. ".repeat(500);
  const [one, two] = await Promise.all([first, second]);
  assert.ok(one && two);
  assert.deepEqual(completion, ["first", "second"]);
  estimator.clear();
  assert.deepEqual(two, await estimator.measure(expectedInput, []), "queueing snapshots before caller mutation");
});

test("abort settles queued jobs and a retiring encoder cannot clear the replacement", { timeout: 15_000 }, async t => {
  const { estimator, encoders, retirements, isExited } = fixture(t);
  const controller = new AbortController();
  const first = estimator.measure(messages("Cancelled work."), [], controller.signal);
  const queued = estimator.measure(messages("Queued cancellation."), []);
  controller.abort();
  assert.deepEqual(await Promise.all([first, queued]), [null, null]);
  const replacement = messages("New generation survives the previous encoder's exit.");
  const expected = structuredClone(replacement);
  const next = estimator.measure(replacement, []);
  replacement[0].content = "Changed while the previous encoder terminates.";
  const result = await next;
  assert.ok(result && result.before > 0);
  estimator.clear();
  assert.deepEqual(result, await estimator.measure(expected, []));
  await Promise.all(retirements.values());
  assert.equal([...encoders].filter(encoder => !isExited(encoder)).length, 1);
});
