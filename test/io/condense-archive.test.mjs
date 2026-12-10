import test from "node:test";
import assert from "node:assert/strict";
import { directoryRows, record, queryFixture } from "../helpers/condense-query.mjs";
import { writeFileSync, readFileSync, rmSync, existsSync, mkdirSync } from "node:fs";
import { basename, join } from "node:path";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";
import { captureBatch } from "../../src/condense/batch-capture.ts";
import { pruneMessages } from "../../src/condense/pruner.ts";
import { assistantToolCall, toolResult } from "../helpers/vendor-codex-sessions.mjs";
import { modelNamed } from "../helpers/native-provider.mjs";
import { archiveBatches, blobPathFor, spillOversizedBatch } from "../../src/condense/spill.ts";
import { DEFAULT_CONFIG } from "../../src/condense/config.ts";
import { ExecOutputArchive } from "../../src/execution/exec/output-archive.ts";

test("spill paths preserve distinct occurrence bodies after reload and keep existing archive paths readable", async (t) => {
  const dir = temporaryDirectory(t, "condense-spill-identity-");
  const sm = SessionManager.create(dir, dir);
  const { ctx, indexer, run } = queryFixture([], sm);
  const originals = [
    ["a:b", "COLON_BODY\nα😀"],
    ["a/b", "SLASH_BODY\n中文"],
    ["a_b", "UNDERSCORE_BODY"],
  ];
  const batch = {
    turnIndex: 1,
    timestamp: 2,
    assistantText: "",
    toolCalls: originals.map(([id, text]) => record(id, text, 3)),
  };
  const spill = { indexer, sessionDir: dir, sessionId: sm.getSessionId(),
    appendEntry: (type, data) => sm.appendCustomEntry(type, data) };
  let baselines = 0;
  const handled = await spillOversizedBatch({ ...spill, batch,
    config: { ...DEFAULT_CONFIG, spillThreshold: 1, dedupByContentHash: false },
    async beforeIndex() {
      baselines++;
      for (const [id] of originals) assert.equal((await indexer.getRecord(`${id}@3`)), undefined);
    } });
  assert.equal(baselines, 1, "one pre-change baseline for the complete batch");
  assert.equal(handled.size, originals.length, "every spilled occurrence contributes to the action count");
  await indexer.reconstructFromSessionAsync(ctx, () => {});
  for (const [id, original] of originals) {
    const page = (await run({ toolCallIds: [`${id}@3`] })).details.results[0];
    assert.equal(page.text, original);
    assert.equal(page.complete, true);
  }
  assert.equal(new Set(await Promise.all(originals.map(async ([id]) => (await indexer.getRecord(`${id}@3`)).spillPath))).size, originals.length);
  for (const id of ["safe_id", "a:b@3", "a/b@3", "very-long:" + "中".repeat(500)]) {
    const path = blobPathFor(dir, sm.getSessionId(), id);
    assert.ok(Buffer.byteLength(basename(path)) <= 255);
    assert.equal(path, blobPathFor(dir, sm.getSessionId(), id));
  }

  // Existing entries retain their recorded path; filename changes do not rename recovery evidence.
  const legacyDirectory = join(dir, `${sm.getSessionId()}-blobs`);
  mkdirSync(legacyDirectory, { recursive: true });
  const legacyPath = join(legacyDirectory, "legacy_id_7.txt");
  writeFileSync(legacyPath, "LEGACY_ORIGINAL");
  sm.appendCustomEntry("context-prune-index", {
    toolCalls: [record("legacy:id", "", 7, { spillPath: legacyPath, spillBytes: 15 })],
  });
  await indexer.reconstructFromSessionAsync(ctx, () => {});
  assert.equal((await run({ toolCallIds: ["legacy:id@7"] })).details.results[0].text, "LEGACY_ORIGINAL");

  const duplicate = await spillOversizedBatch({ ...spill,
    batch: { ...batch, toolCalls: [record("duplicate", originals[0][1], 4)] },
    config: { ...DEFAULT_CONFIG, spillThreshold: 1, dedupByContentHash: true },
    async beforeIndex() {
      baselines++;
      assert.equal((await indexer.getRecord("duplicate@4")), undefined, "dedup measures before publishing its reference");
    } });
  assert.ok(duplicate.has("duplicate"));
  assert.equal(baselines, 2);
  assert.equal((await run({ toolCallIds: ["duplicate@4"] })).details.results[0].text, originals[0][1]);
});

test("cold directory preserves historical refs without retaining or loading payloads for listing", async t => {
  const prefix = JSON.stringify({ path: "old.txt", content: "" }).length - 2;
  const args = { path: "old.txt", content: "x".repeat(255 - prefix) + "😀" + "large args ".repeat(1000) };
  const first = record("reused", "ORIGINAL_ONE 宽字符", 3, { args });
  const second = record("reused", "ORIGINAL_TWO", 5);
  const f = queryFixture([first, second]);
  f.ctx.sessionManager.appendCustomEntry("context-prune-index",
    { toolCalls: [first], backfilled: true, refs: [{ shortId: "t70", toolCallId: "reused", resultTimestamp: 3 }] });
  const kept = f.ctx.sessionManager.appendMessage({ role: "user", content: "current window", timestamp: 10 });
  f.ctx.sessionManager.appendCompaction("old tasks compressed", kept, 1000);
  await f.indexer.reconstructFromSessionAsync(f.ctx, () => {});
  const reader = f.ctx.sessionManager.getEntryForScan.bind(f.ctx.sessionManager);
  const reads = [];
  t.mock.method(f.ctx.sessionManager, "getEntryForScan", id => { reads.push(id); return reader(id); });
  const directory = (await directoryRows(f.indexer));
  assert.equal(directory.length, 2);
  assert.ok(directory.every(entry => !("args" in entry) && !("resultText" in entry)));
  assert.equal(directory.find(entry => entry.ref === "t70").argsPreview, JSON.stringify(first.args).slice(0, 256));
  assert.equal((await f.indexer.lookupByContent(first.toolName, first.resultText)), "reused@3");
  assert.equal((await f.indexer.resolveToolCallId("reused")), undefined, "reused bare IDs remain ambiguous");
  assert.deepEqual(reads, [], "directory and dedup lookup must not hydrate old payloads");
  assert.equal((await f.run({ toolCallIds: ["t70"] })).details.results[0].text, first.resultText);
  assert.deepEqual(reads, [], "the addressed record is read by Rust, not SessionManager in Pi");
  assert.equal((await f.indexer.getRecord("reused@5")).resultText, second.resultText);
  assert.deepEqual((await f.indexer.getRecordsForId("reused")).map(call => call.resultTimestamp), [3, 5],
    "repeated archive entries do not duplicate or reorder occurrences");
});

test("spill previews survive publication and reload without replacing a reused live occurrence", async t => {
  const dir = temporaryDirectory(t, "condense-preview-");
  const sm = SessionManager.create(dir, dir), f = queryFixture([], sm);
  const raw = "ARCHIVED α😀\n".repeat(120), other = "STILL LIVE";
  const batch = {
    turnIndex: 1, timestamp: 1, assistantText: "",
    toolCalls: [record("reused", raw, 3), record("reused", other, 6), record("related", "related output", 9)],
  };
  const messages = [
    assistantToolCall(modelNamed("gpt-6-astra"), "reused", "read"),
    { ...toolResult("reused", "read", raw), timestamp: 3 },
    assistantToolCall(modelNamed("gpt-6-astra"), "reused", "read"),
    { ...toolResult("reused", "read", other), timestamp: 6 },
  ];
  const [covered, , related] = await archiveBatches([batch], {
    indexer: f.indexer, sessionDir: dir, sessionId: sm.getSessionId(), spillThreshold: 1,
    spillPreviewBytes: 30, appendEntry: (type, data) => sm.appendCustomEntry(type, data),
  });
  assert.equal((await pruneMessages(messages, f.indexer)).messages, messages);

  const previews = t.mock.method(sm, "getEntryForScan");
  sm.appendCustomMessageEntry("context-prune-summary", "archived work", false, { toolCallRefs: [covered, related] });
  assert.ok(previews.mock.callCount() <= 1, "publishing two occurrences in one journal must not re-decode it");
  previews.mock.resetCalls();
  const projected = (await pruneMessages(messages, f.indexer)).messages;
  assert.match(projected[1].content[0].text, /ARCHIVED α😀/);
  assert.ok(projected[1].content[0].text.includes(covered.shortId));
  assert.equal(projected[3], messages[3]);
  assert.deepEqual((await pruneMessages(messages, f.indexer)).messages, projected);
  assert.equal(previews.mock.callCount(), 0, "published previews need no repeated archive read");
  previews.mock.restore();

  const reloaded = queryFixture([], SessionManager.open(sm.getSessionFile(), dir));
  assert.deepEqual((await pruneMessages(messages, reloaded.indexer)).messages, projected);
  const recalled = (await reloaded.run({ toolCallIds: [covered.shortId] })).details.results[0];
  assert.equal(recalled.text, raw);
  assert.equal(recalled.complete, true);
});

test("a summary ref does not authorize stubbing a missing occurrence under a reused ID", async () => {
  const f = queryFixture([record("reused", "", 6)]);
  const ref = { shortId: "t7", toolCallId: "reused", resultTimestamp: 3 };
  f.ctx.sessionManager.appendCustomMessageEntry("context-prune-summary", "archived work", false, { toolCallRefs: [ref] });
  const raw = { ...toolResult("reused", "read", "raw evidence"), timestamp: 3 };
  const messages = [assistantToolCall(modelNamed("gpt-6-astra"), "reused", "read"), raw];
  assert.equal((await pruneMessages(messages, f.indexer)).messages[1], raw);
  const page = (await f.run({ toolCallIds: [ref.shortId] })).details.results[0];
  assert.match(page.error, /not found.*archive/i);
});

test("a modern occurrence disables the legacy bare-ID shortcut after reload", async () => {
  const legacy = { ...record("legacy", "legacy output"), resultTimestamp: undefined };
  const f = queryFixture([legacy, legacy]);
  const extra = { toolCallId: "legacy", resultTimestamp: 99 };
  assert.equal((await f.indexer.projection([extra])).has("legacy@99"), true);
  f.ctx.sessionManager.appendCustomEntry("context-prune-index", { toolCalls: [record("legacy", "new output", 9)] });
  await f.indexer.reconstructFromSessionAsync(f.ctx, () => {});

  assert.equal((await f.indexer.projection([extra])).has("legacy@99"), false);
  assert.deepEqual((await f.indexer.getRecordsForId("legacy")).map(call => call.resultText), ["legacy output", "new output"]);
});

test("all archive publication paths preserve original evidence before and after Native compaction", async t => {
  const dir = temporaryDirectory(t, "condense-live-retention-");
  const sm = SessionManager.create(dir, dir), f = queryFixture([], sm);
  const appendEntry = (type, data) => sm.appendCustomEntry(type, data);
  const batch = call => ({ turnIndex: 1, timestamp: 2, assistantText: "", toolCalls: [call] });
  const options = { indexer: f.indexer, sessionDir: dir, sessionId: sm.getSessionId(), appendEntry,
    spillThreshold: 100000, spillPreviewBytes: 64 };
  const originalRead = sm.getEntryForScan.bind(sm), reads = [];
  t.mock.method(sm, "getEntryForScan", id => { reads.push(id); return originalRead(id); });
  for (let generation = 0; generation < 3; generation++) {
    const call = record(`live-${generation}`, "durable output ".repeat(200), generation + 3,
      { args: { code: `script ${generation}\n` + "x".repeat(32000) } });
    if (generation === 0) await archiveBatches([batch(call)], options);
    else if (generation === 1) f.indexer.addBatch(batch(call), appendEntry);
    else (await f.indexer.registerDuplicate("live-2@5", "live-0@3", appendEntry, call));
    const key = `${call.toolCallId}@${call.resultTimestamp}`;
    reads.length = 0;
    assert.deepEqual((await f.indexer.getRecord(key)).args, call.args);
    const kept = sm.appendMessage({ role: "user", content: "new window", timestamp: 100 + generation });
    sm.appendCompaction("old work compacted", kept, 10000);
    assert.equal((await f.run({ toolCallIds: [key] })).details.results[0].text, call.resultText);
    assert.deepEqual(reads, [], "the native journal serves original recall before and after compaction");
    assert.equal((await directoryRows(f.indexer)).length, generation + 1);
  }
});

test("cancelled cold reconstruction cannot publish a partial directory and remains retryable", async t => {
  const f = queryFixture([record("existing", "EXISTING")]);
  t.after(() => f.indexer.releaseNativeState());
  f.ctx.sessionManager.appendCustomEntry("context-prune-index", { toolCalls: [record("new", "NEW")] });
  const controller = new AbortController();
  const pending = f.indexer.reconstructFromSessionAsync(f.ctx, () => controller.signal.throwIfAborted());
  controller.abort();
  await assert.rejects(pending, { name: "AbortError" });
  await assert.rejects(f.indexer.directoryPage(0, 1024), /not bound/);
  await f.indexer.reconstructFromSessionAsync(f.ctx, () => {});
  assert.equal((await f.indexer.getRecord("existing@3")).resultText, "EXISTING");
  assert.equal((await f.indexer.getRecord("new@3")).resultText, "NEW");
});

test("archive retries reuse occurrence refs, append only changed records and restore missing spill evidence", async t => {
  const dir = temporaryDirectory(t, "condense-archive-retry-");
  const sm = SessionManager.create(dir, dir), f = queryFixture([], sm);
  const calls = [record("small", "small body", 3), record("large", "large body ".repeat(100), 4)];
  const batch = toolCalls => ({ turnIndex: 1, timestamp: 2, assistantText: "", toolCalls: structuredClone(toolCalls) });
  const options = { indexer: f.indexer, sessionDir: dir, sessionId: sm.getSessionId(), spillThreshold: 100,
    spillPreviewBytes: 30, appendEntry: (type, data) => sm.appendCustomEntry(type, data) };
  const entries = () => sm.getEntries().filter(entry => entry.type === "custom"
    && entry.customType === "context-prune-index" && entry.data.toolCalls.length > 0);
  const first = await archiveBatches([batch(calls)], options);
  for (let i = 0; i < 3; i++) assert.deepEqual(await archiveBatches([batch(calls)], options), first);
  assert.equal(entries().length, 1, "unchanged retries do not journal another archive");
  const extra = record("small", "different execution", 5);
  const mixed = await archiveBatches([batch([calls[1], extra, calls[0]])], options);
  assert.deepEqual([mixed[0], mixed[2]], [first[1], first[0]], "mixed batches keep input order and existing refs");
  assert.equal(entries().length, 2);
  assert.deepEqual(entries()[1].data.toolCalls.map(call => `${call.toolCallId}@${call.resultTimestamp}`), ["small@5"]);
  assert.notEqual(mixed[1].shortId, first[0].shortId, "reused bare IDs do not merge independent occurrences");
  await f.indexer.reconstructFromSessionAsync(f.ctx, () => {});
  assert.deepEqual(await archiveBatches([batch(calls)], options), first, "durable refs also survive reconstruction");
  assert.equal(entries().length, 2);
  const spill = (await f.indexer.getRecord("large@4")).spillPath;
  rmSync(spill);
  assert.deepEqual(await archiveBatches([batch([calls[1]])], options), [first[1]], "missing evidence is repaired without renumbering");
  assert.equal(readFileSync(spill, "utf8"), calls[1].resultText);
  assert.equal(entries().length, 3);
  await f.indexer.reconstructFromSessionAsync(f.ctx, () => {});
  for (const [ref, call] of [[first[0], calls[0]], [first[1], calls[1]], [mixed[1], extra]]) {
    const result = (await f.run({ toolCallIds: [ref.shortId] })).details.results[0];
    assert.equal(result.text, call.resultText);
    assert.equal(result.complete, true);
  }
  const published = record("published", "previously indexed evidence", 6);
  f.indexer.addBatch(batch([published]), options.appendEntry);
  assert.equal((await f.indexer.isSummarized("published@6")), true);
  await archiveBatches([batch([published])], options);
  assert.equal((await f.indexer.isSummarized("published@6")), true, "adding a ref never downgrades existing pruning authorization");
});

test("failed archive replacement leaves the committed spill readable", async t => {
  const dir = temporaryDirectory(t, "condense-spill-replace-");
  const sm = SessionManager.create(dir, dir);
  const { indexer, run } = queryFixture([], sm);
  t.after(() => indexer.releaseNativeState());
  const options = { indexer, sessionDir: dir, sessionId: sm.getSessionId(), spillThreshold: 1,
    spillPreviewBytes: 30, appendEntry: (type, data) => sm.appendCustomEntry(type, data) };
  const batch = text => ({ turnIndex: 1, timestamp: 2, assistantText: "", toolCalls: [record("same", text, 3)] });
  const [ref] = await archiveBatches([batch("original output")], options);
  await assert.rejects(archiveBatches([batch("different output")], {
    ...options, appendEntry() { throw new Error("journal append failed"); },
  }), /journal append failed/);
  const page = (await run({ toolCallIds: [ref.shortId] })).details.results[0];
  assert.equal(page.text, "original output");
  assert.equal(page.complete, true);
});

test("spill recall reaches the tail; archive loss cannot masquerade as a complete preview", async (t) => {
  const dir = temporaryDirectory(t, "condense-spill-");
  const file = join(dir, "body.txt");
  const original = "α😀\n".repeat(4000) + "TAIL_ERROR";
  writeFileSync(file, original);
  const f = queryFixture([record("spill", "", 3, { spillPath: file, spillBytes: Buffer.byteLength(original), resultPreview: "DECEPTIVE_PREVIEW" })]);
  let cursor, restored = "";
  do {
    const body = JSON.parse((await f.run({ toolCallIds: ["spill"], maxBytes: 2048, cursor })).content[0].text);
    restored += body.results[0].text;
    cursor = body.nextCursor;
  } while (cursor);
  assert.equal(restored, original);
  rmSync(file);
  const result = await f.run({ toolCallIds: ["spill", "missing"] });
  assert.equal(result.isError, true);
  assert.doesNotMatch(result.content[0].text, /DECEPTIVE_PREVIEW/);
  assert.ok(result.details.results.every((page) => page.error && !page.complete && page.text === undefined));
});

test("execution archives survive display eviction, and recall pins append-only snapshots across growth", async (t) => {
  const dir = temporaryDirectory(t, "condense-archive-");
  const sm = SessionManager.create(dir, dir);
  const { indexer, run } = queryFixture([], sm);
  const directory = join(dir, `${sm.getSessionId()}-blobs`);
  const archive = new ExecOutputArchive(directory, 256);
  t.after(() => archive.close());
  const original = "START\r\n" + "中文\u001b[31m".repeat(1500) + "FIRST_END";
  archive.append(original);
  const info = archive.info();
  assert.ok(info);
  const assistant = {
    content: [{ type: "toolCall", id: "exec-original", name: "exec_command", arguments: { cmd: "producer" } }],
  };
  const batch = captureBatch(
    assistant,
    [
      {
        toolCallId: "exec-original",
        timestamp: 3,
        isError: false,
        content: [{ type: "text", text: "DISPLAY_TAIL" }],
        details: info,
      },
    ],
    1,
    2,
  );
  await spillOversizedBatch({
    batch,
    indexer,
    config: DEFAULT_CONFIG,
    sessionDir: dir,
    sessionId: sm.getSessionId(),
    appendEntry: (type, data) => sm.appendCustomEntry(type, data),
  });
  const first = (await run({ toolCallIds: ["exec-original"], maxBytes: 2048 })).details;
  archive.append("LATER OUTPUT THAT MUST NOT CHANGE THE OLD SNAPSHOT");
  archive.close();
  let body = first,
    restored = first.results[0].text;
  while (body.nextCursor) {
    body = (await run({ toolCallIds: ["exec-original"], maxBytes: 2048, cursor: body.nextCursor })).details;
    restored += body.results[0].text;
  }
  assert.equal(restored, original);
  assert.equal(first.results[0].source, "command-output");
  assert.equal(first.results[0].archiveComplete, true);
  assert.equal(
    (await indexer.getRecord("exec-original")).spillPath,
    info.fullOutputPath,
    "polls share the durable producer log",
  );
  assert.ok(existsSync(info.fullOutputPath));
  assert.equal(
    readFileSync(info.fullOutputPath, "utf8"),
    original + "LATER OUTPUT THAT MUST NOT CHANGE THE OLD SNAPSHOT",
  );

  const temporary = join(dir, "native-bash.log");
  writeFileSync(temporary, "native full output");
  const native = captureBatch(
    { content: [{ type: "toolCall", id: "bash-native", name: "bash", arguments: { command: "native" } }] },
    [
      {
        toolCallId: "bash-native",
        timestamp: 7,
        content: [{ type: "text", text: "native tail" }],
        details: { fullOutputPath: temporary },
      },
    ],
    2,
    6,
  );
  await spillOversizedBatch({
    batch: native,
    indexer,
    config: DEFAULT_CONFIG,
    sessionDir: dir,
    sessionId: sm.getSessionId(),
    appendEntry: (type, data) => sm.appendCustomEntry(type, data),
  });
  rmSync(temporary);
  assert.equal((await run({ toolCallIds: ["bash-native"] })).details.results[0].text, "native full output");
});

test("archive failure is explicit and incomplete captured prefixes are not reported as full output", async (t) => {
  const dir = temporaryDirectory(t, "condense-failed-archive-");
  const { ctx, indexer, run } = queryFixture([]);
  const blocked = join(dir, "not-a-directory"); writeFileSync(blocked, "file");
  const failed = new ExecOutputArchive(blocked, 1);
  assert.doesNotThrow(() => failed.append("command keeps running"));
  assert.equal(failed.info().fullOutputComplete, false);
  assert.match(failed.info().fullOutputError, /unavailable/i);
  failed.close();
  const partial = join(dir, "partial.log");
  writeFileSync(partial, "captured prefix");
  const batch = captureBatch(
    { content: [{ type: "toolCall", id: "partial", name: "bash", arguments: { command: "producer" } }] },
    [
      {
        toolCallId: "partial",
        timestamp: 4,
        content: [{ type: "text", text: "display tail" }],
        details: { fullOutputPath: partial, fullOutputComplete: false },
      },
    ],
    1,
    3,
  );
  await spillOversizedBatch({
    batch,
    indexer,
    config: DEFAULT_CONFIG,
    sessionDir: dir,
    sessionId: ctx.sessionManager.getSessionId(),
    appendEntry: (type, data) => ctx.sessionManager.appendCustomEntry(type, data),
  });
  const result = (await run({ toolCallIds: ["partial"] })).details.results[0];
  assert.equal(result.text, "captured prefix");
  assert.equal(result.archiveComplete, false);
  assert.match(result.error, /incomplete/i);
  assert.throws(
    () =>
      indexer.addBatch({ ...batch, toolCalls: [record("rejected", "unpublished")] }, () => {
        throw new Error("disk write failed");
      }),
    /disk write failed/,
  );
  assert.equal((await indexer.getRecord("rejected")), undefined, "failed persistence cannot authorize pruning");
  assert.throws(() => indexer.addBatch({ ...batch, toolCalls: [record("unwritten", "not persisted")] }, () => {}), /not persisted/);
  assert.equal((await indexer.getRecord("unwritten")), undefined);
});

test("ToolCallIndexer syncs SQLite .db session paths via incremental memory sync without failing JSONL verification", async (t) => {
  const dir = temporaryDirectory(t, "condense-sqlite-path-");
  const fakeDbPath = join(dir, "session.db");
  writeFileSync(fakeDbPath, "SQLite format 3\0not-jsonl");
  const { ctx, indexer } = queryFixture([record("sql-call-1", "SQLITE_OK_BODY", 11)]);
  t.mock.method(ctx.sessionManager, "getSessionFile", () => fakeDbPath);
  await indexer.reconstructFromSessionAsync(ctx, () => {});
  const rec = await indexer.getRecord("sql-call-1@11");
  assert.equal(rec?.resultText, "SQLITE_OK_BODY");
});
