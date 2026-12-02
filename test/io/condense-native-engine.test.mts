import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { ToolCallIndexer } from "../../src/condense/indexer.ts";
import {
  closeCondenseSession,
  dedupCondenseBatch,
  lookupCondenseSummaries,
  planCondenseRewrite,
  syncCondenseJsonl,
} from "../../src/condense/native-engine.ts";
import {
  CUSTOM_TYPE_CHAIN,
  CUSTOM_TYPE_INDEX,
  CUSTOM_TYPE_SUMMARY,
} from "../../src/condense/types.ts";
import { resolveHelperBinary } from "../../src/native-helper/client.ts";

const helperBin = resolveHelperBinary();

class FakeSessionManager {
  readonly #jsonlPath: string;
  readonly #leafId: string;
  readonly #branch: any[];
  readonly #byId: Map<string, any>;

  constructor(jsonlPath: string, entries: any[], leafId: string) {
    this.#jsonlPath = jsonlPath;
    this.#leafId = leafId;
    this.#byId = new Map(entries.map((e) => [e.id, e]));
    this.#branch = [];
    let cur: string | null = leafId;
    while (cur) {
      const entry = this.#byId.get(cur);
      if (!entry) break;
      this.#branch.push(entry);
      cur = entry.parentId ?? null;
    }
    this.#branch.reverse();
  }

  getSessionFile() { return this.#jsonlPath; }
  getLeafId() { return this.#leafId; }
  getBranch() { return this.#branch; }
  getBranchMetadata() {
    return this.#branch.map((e) => ({
      id: e.id,
      parentId: e.parentId,
      type: e.type,
      customType: e.customType,
    }));
  }
  getEntry(id: string) { return this.#byId.get(id); }
  getEntryForScan(id: string) { return this.#byId.get(id); }
  getEntryMetadata(id: string) {
    const e = this.#byId.get(id);
    return e ? { id: e.id, parentId: e.parentId, type: e.type, customType: e.customType } : undefined;
  }
}

function buildFakeSessionManager(jsonlPath: string, entries: any[], leafId: string) {
  return new FakeSessionManager(jsonlPath, entries, leafId);
}

test(
  "condense_engine incremental JSONL sync matches JS ToolCallIndexer reconstruction identically",
  { skip: !helperBin },
  async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "metis-condense-eng-io-"));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const jsonlPath = path.join(dir, "session.jsonl");
    t.after(async () => { await closeCondenseSession(jsonlPath); });

    const bodyA = "Summary for read A";
    const bodyB = "Summary for grep B";
    const combined = `${bodyA}\n\n${bodyB}`;

    const entries = [
      {
        id: "e1",
        parentId: null,
        type: "message",
        message: { role: "user", content: "Inspect codebase", timestamp: 100 },
      },
      {
        id: "e2",
        parentId: "e1",
        type: "custom",
        customType: CUSTOM_TYPE_INDEX,
        data: {
          toolCalls: [
            {
              toolCallId: "tc-a",
              resultTimestamp: 1001,
              toolName: "read",
              args: { path: "/repo/a.ts", limit: 200 },
              resultText: "contents of file A",
              isError: false,
              turnIndex: 1,
              timestamp: 1000,
            },
            {
              toolCallId: "tc-b",
              resultTimestamp: 1002,
              toolName: "grep",
              args: { pattern: "needle" },
              resultText: "match in b.ts:12",
              isError: false,
              turnIndex: 1,
              timestamp: 1000,
            },
          ],
        },
      },
      {
        id: "e3",
        parentId: "e2",
        type: "custom_message",
        customType: CUSTOM_TYPE_SUMMARY,
        content: combined,
        details: {
          toolCallRefs: [
            { shortId: "t1", toolCallId: "tc-a", resultTimestamp: 1001 },
            { shortId: "t2", toolCallId: "tc-b", resultTimestamp: 1002 },
          ],
          members: [
            {
              bodyStart: 0,
              bodyEnd: bodyA.length,
              toolCallRefs: [{ shortId: "t1", toolCallId: "tc-a", resultTimestamp: 1001 }],
            },
            {
              bodyStart: bodyA.length + 2,
              bodyEnd: combined.length,
              toolCallRefs: [{ shortId: "t2", toolCallId: "tc-b", resultTimestamp: 1002 }],
            },
          ],
        },
      },
      {
        id: "e4",
        parentId: "e3",
        type: "custom",
        customType: CUSTOM_TYPE_CHAIN,
        data: {
          blockId: "b1",
          startUserTimestamp: 100,
          finalAssistantTimestamp: 2000,
          droppedToolCallIds: ["tc-a", "tc-b"],
          droppedOccurrenceKeys: ["tc-a@1001", "tc-b@1002"],
        },
      },
    ];
    fs.writeFileSync(jsonlPath, `${entries.map((e) => JSON.stringify(e)).join("\n")}\n`);

    const ctx = { sessionManager: buildFakeSessionManager(jsonlPath, entries, "e4") } as any;
    const jsIndexer = new ToolCallIndexer();
    jsIndexer.reconstructFromSession(ctx);

    const nativeIndexer = new ToolCallIndexer();
    await nativeIndexer.reconstructFromSessionAsync(ctx, () => {});
    t.after(() => nativeIndexer.releaseNativeState());

    const normalizeDir = (items: ReturnType<ToolCallIndexer["directory"]>) =>
      [...items].map(({ argsPreview, ...rest }) => ({ ...rest, args: JSON.parse(argsPreview) }));
    assert.deepEqual(normalizeDir(nativeIndexer.directory()), normalizeDir(jsIndexer.directory()));
    assert.equal(nativeIndexer.getShortRefForToolCallId("tc-a@1001"), "t1");
    assert.equal(nativeIndexer.getShortRefForToolCallId("tc-b@1002"), "t2");
    assert.equal(nativeIndexer.lookupByContent("read", "contents of file A"), "tc-a@1001");
    assert.deepEqual(
      nativeIndexer.getPerBatchSummariesForToolCallIds(["tc-a@1001"]),
      jsIndexer.getPerBatchSummariesForToolCallIds(["tc-a@1001"]),
    );
    assert.equal(
      nativeIndexer.getOwnedSummaryText(["tc-b@1002"]),
      jsIndexer.getOwnedSummaryText(["tc-b@1002"]),
    );
    assert.deepEqual(nativeIndexer.getChainEntries(), jsIndexer.getChainEntries());

    // Incremental sync with no changes reads 0 bytes from disk
    const resync = await syncCondenseJsonl({
      sessionKey: jsonlPath,
      jsonlPath,
      leafId: "e4",
      includeSnapshot: false,
    });
    assert.equal(resync?.bytesRead, 0);
    assert.equal(resync?.entriesTailed, 0);

    // Direct Rust RPC lookups against cached session state
    const rustSummary = await lookupCondenseSummaries({
      sessionKey: jsonlPath,
      mode: "text",
      toolCallIds: ["tc-a@1001"],
    });
    assert.equal(rustSummary, bodyA);

    const dedup = await dedupCondenseBatch(jsonlPath, [
      { toolName: "read", resultText: "contents of file A" },
      { toolName: "read", resultText: "unseen content" },
    ]);
    assert.equal(dedup?.[0]?.originalKey, "tc-a@1001");
    assert.equal(dedup?.[1]?.originalKey, undefined);

    // Appending a new entry tails only the appended bytes
    const e5 = {
      id: "e5",
      parentId: "e4",
      type: "custom",
      customType: CUSTOM_TYPE_INDEX,
      data: {
        toolCalls: [{
          toolCallId: "tc-c",
          resultTimestamp: 1003,
          toolName: "bash",
          args: { cmd: "ls" },
          resultText: "a.ts\nb.ts",
          isError: false,
        }],
      },
    };
    const line5 = `${JSON.stringify(e5)}\n`;
    fs.appendFileSync(jsonlPath, line5);
    const tailed = await syncCondenseJsonl({
      sessionKey: jsonlPath,
      jsonlPath,
      leafId: "e5",
      includeSnapshot: true,
    });
    assert.equal(tailed?.bytesRead, Buffer.byteLength(line5));
    assert.equal(tailed?.entriesTailed, 1);
    assert.equal(tailed?.records?.length, 3);
  },
);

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

test(
  "reconstructFromSessionAsync falls back to JS when native JSONL sync skips an unpaired UTF-16 surrogate line",
  { skip: !helperBin },
  async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "metis-condense-surrogate-"));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const jsonlPath = path.join(dir, "session.jsonl");
    t.after(() => closeCondenseSession(jsonlPath));

    const e1 = {
      id: "e1",
      parentId: null,
      type: "custom",
      customType: CUSTOM_TYPE_INDEX,
      data: {
        toolCalls: [{
          toolCallId: "tc-keep",
          resultTimestamp: 1001,
          toolName: "read",
          args: { path: "keep.ts" },
          resultText: "archived payload",
          isError: false,
        }],
      },
    };
    const e2 = {
      id: "e2",
      parentId: "e1",
      type: "message",
      message: { role: "user", content: "unpaired \uD800 surrogate" },
    };
    const e3 = {
      id: "e3",
      parentId: "e2",
      type: "message",
      message: { role: "assistant", content: "leaf" },
    };
    const entries = [e1, e2, e3];
    fs.writeFileSync(jsonlPath, entries.map((e) => JSON.stringify(e)).join("\n") + "\n", "utf8");

    const snap = await syncCondenseJsonl({
      sessionKey: jsonlPath,
      jsonlPath,
      leafId: "e3",
      reset: true,
      includeSnapshot: true,
    });
    assert.ok(snap);
    assert.equal(snap.skippedLines, 1);
    assert.equal(snap.branchComplete, false);

    const ctx = { sessionManager: buildFakeSessionManager(jsonlPath, entries, "e3") } as any;
    const indexer = new ToolCallIndexer();
    await indexer.reconstructFromSessionAsync(ctx, () => {});
    t.after(() => indexer.releaseNativeState());

    assert.equal([...indexer.directory()].length, 1);
    assert.equal(indexer.lookupByContent("read", "archived payload"), "tc-keep@1001");
  },
);
