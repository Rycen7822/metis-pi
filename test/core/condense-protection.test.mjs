import test from "node:test";
import assert from "node:assert/strict";
import { record, queryFixture } from "../helpers/condense-query.mjs";
import { pruneMessages } from "../../src/condense/pruner.ts";
import { findSuperseded } from "../../src/condense/supersede.ts";
import { modelNamed } from "../helpers/native-provider.mjs";
import { assistantToolCall, toolResult } from "../helpers/vendor-codex-sessions.mjs";

test("projection-only pruning skips display-size serialization while preserving the same evidence", async (t) => {
  const body = 'raw evidence\\nwith "quotes" and 宽字符 🧪';
  const f = queryFixture([record("measured", body, 3)]);
  const messages = [assistantToolCall(modelNamed("gpt-6-astra"), "measured", "read"),
    toolResult("measured", "read", body)];
  const evidence = await f.indexer.projection([{ toolCallId: "measured", resultTimestamp: 3 }]);
  const stringify = t.mock.method(JSON, "stringify");
  const projected = (await pruneMessages(messages, f.indexer, undefined, undefined, undefined, 0,
    undefined, undefined, undefined, undefined, false, evidence));
  assert.equal(projected.pruned, true);
  assert.equal(projected.beforeChars, 0);
  assert.equal(projected.afterChars, 0);
  assert.equal(stringify.mock.callCount(), 0, "projection does not serialize payloads merely for size accounting");
  stringify.mock.restore();

  const measured = (await pruneMessages(messages, f.indexer));
  assert.deepEqual(projected.messages, measured.messages);
  assert.equal(measured.beforeChars, JSON.stringify(messages).length);
  assert.equal(measured.afterChars, JSON.stringify(measured.messages).length);
  assert.equal(messages[1].content[0].text, body, "immutable source evidence is not replaced");
});

test("projection uses archived stub and path facts without reading the recall body", async (t) => {
  const body = 'archived text with Unicode 🧪';
  const f = queryFixture([record("saved", body, 3, { args: { path: "private/proof.txt", extra: "command metadata" } })]);
  await f.indexer.reconstructFromSessionAsync(f.ctx, () => {});
  const reads = t.mock.method(f.ctx.sessionManager, "getEntryForScan");
  const messages = [assistantToolCall(modelNamed("gpt-6-astra"), "saved", "read"), toolResult("saved", "read", body)];

  const projected = (await pruneMessages(messages, f.indexer));
  assert.match(projected.messages[1].content[0].text, /ref `saved@3`/);
  const protectedResult = (await pruneMessages(messages, f.indexer, undefined, undefined,
    { protectedTools: [], protectedPaths: ["private/**"] }));
  assert.equal(protectedResult.messages[1], messages[1]);
  assert.equal(reads.mock.callCount(), 0);

  const recalled = (await f.run({ toolCallIds: ["saved"] })).details.results[0];
  assert.equal(recalled.text, body);
  assert.equal(reads.mock.callCount(), 0, "recall is served by Rust, not by decoding the archive in Pi");
});

test("pruning a failed execution retains ERROR and its independent evidence reference", async () => {
  const f = queryFixture([record("failed", "failure detail", 3, { isError: true })]);
  const messages = [assistantToolCall(modelNamed("gpt-6-astra"), "failed", "read"),
    { ...toolResult("failed", "read", "failure detail"), isError: true }];
  const projected = (await pruneMessages(messages, f.indexer)).messages;
  assert.equal(projected[1].isError, true);
  assert.match(projected[1].content[0].text, /status ERROR/);
  assert.match(projected[1].content[0].text, /ref `failed@3`/);
});

test("protected reads retain disjoint ranges, changed bytes and later failures", () => {
  const model = modelNamed("gpt-6-astra");
  const pair = (id, offset, text, isError = false) => [
    assistantToolCall(model, id, "read", { path: "/skills/a/SKILL.md", offset, limit: 80 }),
    { ...toolResult(id, "read", text), isError },
  ];
  const first = pair("first", 1, "instructions");
  for (const later of [pair("next", 81, "next page"), pair("next", 1, "changed instructions"), pair("next", 1, "instructions", true)]) {
    assert.deepEqual(findSuperseded([...first, ...later], () => true), []);
  }
  assert.deepEqual(findSuperseded([...first, ...pair("same", 1, "instructions")], () => true).map((c) => c.toolCallId), ["first"]);
});

test("legacy archive-only records never authorize pruning after rejected preparation or reload", async () => {
  const legacy = record("legacy-only", "EXACT_LEGACY_OUTPUT");
  delete legacy.resultTimestamp;
  legacy.archiveOnly = true;
  const f = queryFixture([legacy]);
  const message = toolResult("legacy-only", "read", "EXACT_LEGACY_OUTPUT");
  delete message.timestamp;
  const messages = [assistantToolCall(modelNamed("gpt-6-astra"), "legacy-only", "read"), message];
  assert.equal((await f.indexer.isSummarized("legacy-only")), false);
  assert.equal((await pruneMessages(messages, f.indexer)).messages[1], message);
});

test("registerNestedCapture ignores duplicate active ids and late children after parent tool_result", async () => {
  const { registerNestedCapture } = await import("../../src/condense/nested-capture.ts");
  const { ToolCallIndexer } = await import("../../src/condense/indexer.ts");
  const { mkdtempSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const dir = mkdtempSync(join(tmpdir(), "metis-nested-cap-"));
  try {
    const handlers = new Map();
    const pi = { on: (ev, fn) => handlers.set(ev, fn), appendEntry: () => {} };
    const ctx = { sessionManager: { getSessionDir: () => dir, getSessionId: () => "s1" } };
    const clear = registerNestedCapture(pi, new ToolCallIndexer(), () => false);

    // Duplicate nested id must not double-increment pending and strand unfinished=true.
    handlers.get("tool_execution_start")({ toolCallId: "dup", parentToolCallId: "root-dup", args: {} });
    handlers.get("tool_execution_start")({ toolCallId: "dup", parentToolCallId: "root-dup", args: { v: 2 } });
    await handlers.get("tool_execution_end")({ toolCallId: "dup", parentToolCallId: "root-dup", toolName: "read", result: { content: [] }, isError: false }, ctx);
    await handlers.get("tool_execution_end")({ toolCallId: "dup", parentToolCallId: "root-dup", toolName: "read", result: { content: [] }, isError: false }, ctx);
    const dupRes = handlers.get("tool_result")({ toolCallId: "root-dup", details: {} });
    assert.equal(dupRes?.details?.metisNested?.unfinished, false);

    // Late nested child after parent tool_result must not recreate an orphaned root entry.
    handlers.get("tool_execution_start")({ toolCallId: "ok", parentToolCallId: "root-late", args: {} });
    await handlers.get("tool_execution_end")({ toolCallId: "ok", parentToolCallId: "root-late", toolName: "read", result: { content: [] }, isError: false }, ctx);
    const parentRes = handlers.get("tool_result")({ toolCallId: "root-late", details: {} });
    assert.equal(parentRes?.details?.metisNested?.unfinished, false);
    handlers.get("tool_execution_start")({ toolCallId: "late", parentToolCallId: "root-late", args: {} });
    await handlers.get("tool_execution_end")({ toolCallId: "late", parentToolCallId: "root-late", toolName: "read", result: { content: [] }, isError: false }, ctx);
    assert.equal(handlers.get("tool_result")({ toolCallId: "root-late", details: {} }), undefined);
    clear();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
