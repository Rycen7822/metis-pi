import test from "node:test";
import assert from "node:assert/strict";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { ToolCallIndexer } from "../../src/condense/indexer.ts";
import { planCondenseRewrite } from "../../src/condense/native-engine.ts";
import { NativeHelperClient, resolveHelperBinary } from "../../src/native-helper/client.ts";
import { record, directoryRows } from "../helpers/condense-query.mjs";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";

const helperBin = resolveHelperBinary();

test("the native journal serves a JS surrogate branch, incremental archives and branch-local results", async t => {
  const dir = temporaryDirectory(t, "condense-native-index-");
  const manager = SessionManager.create(dir, dir);
  const indexer = new ToolCallIndexer();
  t.after(() => indexer.releaseNativeState());
  const root = manager.appendMessage({ role: "user", content: "Inspect source", timestamp: 1 });
  const exact = "kept original \uD800";
  const args = { path: "odd\uD800.ts", nested: { value: "\uDC00" } };
  manager.appendCustomEntry("context-prune-index", { toolCalls: [record("original", exact, 3, { args })] });
  const stem = manager.appendMessage({ role: "user", content: "JS can parse this lone surrogate: \uD800", timestamp: 4 });
  const ctx = { sessionManager: manager };
  const hostReads = t.mock.method(manager, "getEntryForScan");

  await indexer.reconstructFromSessionAsync(ctx, () => {});
  assert.deepEqual((await directoryRows(indexer)).map((row: { occurrence: string }) => row.occurrence), ["original@3"]);
  manager.appendCustomEntry("context-prune-index", { toolCalls: [record("first", "first branch body", 5)] });
  const branch = manager.getLeafId();
  assert.equal(await indexer.lookupByContent("read", "first branch body"), "first@5");
  const original = await indexer.getRecord("original@3");
  assert.equal(original?.resultText, exact);
  assert.deepEqual(original?.args, args);
  assert.equal((await indexer.getProjectionEvidence("original@3"))?.argumentPath, args.path);

  manager.branch(stem);
  manager.appendCustomEntry("context-prune-index", { toolCalls: [record("second", "second branch body", 6)] });
  assert.equal(await indexer.getRecord("first@5"), undefined);
  const names = (await directoryRows(indexer)).map((row: { occurrence: string }) => row.occurrence);
  assert.deepEqual(names, ["original@3", "second@6"]);
  manager.branch(branch!);
  assert.equal(await indexer.getRecord("second@6"), undefined);
  assert.equal((await indexer.getRecord("first@5"))?.resultText, "first branch body");
  manager.branch(root);
  assert.deepEqual(await directoryRows(indexer), []);
  assert.equal(hostReads.mock.callCount(), 0, "the file-backed index and recall stay outside of Pi's history reader");
});

test("explicit recall returns a large stored argument without truncation", async t => {
  const dir = temporaryDirectory(t, "condense-native-large-");
  const manager = SessionManager.create(dir, dir);
  const indexer = new ToolCallIndexer();
  t.after(() => indexer.releaseNativeState());
  manager.appendMessage({ role: "user", content: "Recall the archived write", timestamp: 1 });
  const args = { content: "0🙂".repeat(1_000_000) + "\uD800", path: "large.ts" };
  manager.appendCustomEntry("context-prune-index", { toolCalls: [record("write", "done", 2, { args })] });
  indexer.bindSession(manager);
  assert.deepEqual((await indexer.getRecord("write@2"))?.args, args);
});

test("the native RPC opens with an acknowledgment and serves exact bounded directory windows", async t => {
  assert.ok(helperBin, "bundled metis_helper is required");
  const dir = temporaryDirectory(t, "condense-native-directory-");
  const manager = SessionManager.create(dir, dir);
  manager.appendMessage({ role: "user", content: "a", timestamp: 1 });
  manager.appendCustomEntry("context-prune-index", { toolCalls: Array.from({ length: 1000 },
    (_, i) => record(`file-${i}`, "archived body", i + 2, { args: { path: `file-${i}.ts` } })) });
  const client = new NativeHelperClient({ binaryPath: helperBin, args: ["--condense-index"] });
  t.after(() => client.dispose());
  const ack = await client.request<{ missing: boolean }>("condense_index_sync", {
    path: manager.getSessionFile(), leafId: manager.getLeafId(),
  });
  assert.equal(ack.missing, false);
  assert.ok(Buffer.byteLength(JSON.stringify(ack)) < 256);
  const window = (offset: number, bytes: number) =>
    client.request<{ data: string; total: number; version: string }>("condense_index_query", { kind: "directory", offset, bytes });
  const first = await window(0, 128);
  const next = await window(128, 128);
  assert.ok(first.total > 10_000);
  assert.equal(next.version, first.version);
  assert.equal(Buffer.from(next.data, "base64").length, 128);
  const both = await window(0, 256);
  assert.deepEqual(Buffer.concat([Buffer.from(first.data, "base64"), Buffer.from(next.data, "base64")]), Buffer.from(both.data, "base64"));

  // An unverified leaf cannot serve the previously selected directory.
  const missing = await client.request<{ missing: boolean }>("condense_index_sync", {
    path: manager.getSessionFile(), leafId: "nonexistent",
  });
  assert.equal(missing.missing, true);
  await assert.rejects(window(0, 128), /not been verified/);
});

test(
  "condense_plan_rewrite evaluates in-place o200k BPE token delta and payback economics",
  { skip: !helperBin },
  async () => {
    const big = "Repeated verbose build log line with diagnostic symbols and paths. ".repeat(400);
    const small = "[Captured exec_command output retained, ref `t1`.]";
    const plans = await planCondenseRewrite({
      candidates: [
        { id: "big-win", beforeTexts: [big], afterTexts: [small], piBefore: 5000, piAfter: 20 },
        { id: "tiny-noop", beforeTexts: ["hello"], afterTexts: ["hello"], piBefore: 10, piAfter: 10 },
      ],
      currentTokens: 80_000,
      prefixTokens: 60_000,
      prices: { input: 3.0, cacheRead: 0.3, cacheWrite: 3.75 },
      forecastRequests: 8,
      minGainTokens: 500,
      minGainFraction: 0.01,
    });
    assert.ok(plans && plans.length === 2);
    assert.equal(plans[0]!.id, "big-win");
    assert.ok(plans[0]!.proxyBefore > 2_000);
    assert.ok(plans[0]!.proxyAfter < 50);
    assert.ok(plans[0]!.proxyDelta > 2_000);
    assert.equal(plans[1]!.id, "tiny-noop");
    assert.equal(plans[1]!.proxyDelta, 0);
    assert.equal(plans[1]!.admitted, false);
  },
);
