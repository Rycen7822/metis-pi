import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import { SessionManager, SettingsManager, createEventBus } from "@earendil-works/pi-coding-agent";
import { stringify } from "smol-toml";
import registerCondense from "../../extensions/condense.ts";
import { projectArguments } from "../../src/condense/argument-history.ts";
import { groupBatchesByMode } from "../../src/condense/batch-capture.ts";
import { extractChainRecords } from "../../src/condense/chain-compressor.ts";
import { applyChainCompressions } from "../../src/condense/chain-range-prune.ts";
import { encodePruneConfig } from "../../src/condense/config.ts";
import { hashToolResult } from "../../src/condense/content-hash.ts";
import { ToolCallIndexer } from "../../src/condense/indexer.ts";
import { createJsonSizeMeasurer } from "../../src/condense/json-size.ts";
import { closeCondenseBlobClient, headPreview, writeBlobNative } from "../../src/condense/spill.ts";
import { projectionFingerprint } from "../../src/condense/token-estimator.ts";
import { CompactionGuard, SnapshotStore, registerContextCapture } from "../../src/context-view/capture.ts";
import { NativeHelperClient, resolveServeIpcBinary } from "../../src/native-helper/client.ts";

const require = createRequire(import.meta.url);
const O200K_PATH = require.resolve("tiktoken/encoders/o200k_base.json");

function parseArgs(argv) {
  let jsonOut;
  let comparePath;
  let scale = "default";
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--json" && argv[i + 1]) jsonOut = argv[++i];
    else if (argv[i] === "--compare" && argv[i + 1]) comparePath = argv[++i];
    else if (argv[i] === "--scale" && argv[i + 1]) scale = argv[++i];
  }
  return { jsonOut, comparePath, scale };
}

function readVmRssKiB(pid) {
  if (!pid || process.platform !== "linux") return null;
  try {
    const status = readFileSync(`/proc/${pid}/status`, "utf8");
    const m = /^VmRSS:\s+(\d+)\s+kB$/m.exec(status);
    return m ? Number(m[1]) : null;
  } catch {
    return null;
  }
}

function stats(samples) {
  const sorted = [...samples].sort((a, b) => a - b);
  const sum = sorted.reduce((a, b) => a + b, 0);
  const pick = (p) => sorted[Math.min(sorted.length - 1, Math.floor((sorted.length - 1) * p))] ?? 0;
  return {
    count: sorted.length,
    meanMs: Number((sum / Math.max(1, sorted.length)).toFixed(3)),
    p50Ms: Number(pick(0.5).toFixed(3)),
    p95Ms: Number(pick(0.95).toFixed(3)),
    totalMs: Number(sum.toFixed(3)),
  };
}

function makeRecord(id, body, ts, extra = {}) {
  return {
    toolCallId: id,
    toolName: extra.toolName ?? "read",
    args: extra.args ?? { path: `src/mod-${id}.ts` },
    argsExcerpt: JSON.stringify(extra.args ?? { path: `src/mod-${id}.ts` }).slice(0, 120),
    resultText: body,
    resultChars: body.length,
    isError: false,
    timestamp: ts,
    resultTimestamp: ts,
    contentHash: hashToolResult(extra.toolName ?? "read", body),
    ...extra,
  };
}

async function benchB1InteractiveContext(rootDir, turns, iters) {
  const dir = mkdtempSync(join(rootDir, "b1-"));
  const prevDir = process.env.PI_CODING_AGENT_DIR;
  process.env.PI_CODING_AGENT_DIR = dir;
  writeFileSync(join(dir, "settings.json"), JSON.stringify({ compaction: { enabled: false, reserveTokens: 500 } }));
  writeFileSync(
    join(dir, "metis-pi.toml"),
    stringify({
      contextPrune: encodePruneConfig({
        enabled: true,
        pruneOn: "agent-message",
        minBatchChars: 2048,
        showPruneStatusLine: true,
        chainCompression: { enabled: true, minWorkTurns: 0, minRecentTokens: 0, minGainTokens: 1, minGainFraction: 0 },
      }),
    }),
  );

  const sm = SessionManager.create(dir, dir);
  const hooks = new Map();
  const events = createEventBus();
  const preparedListeners = [];
  const api = "openai-responses";
  const model = {
    id: "gpt-5",
    name: "gpt-5",
    api,
    provider: "openai",
    baseUrl: "http://invalid",
    reasoning: false,
    input: ["text"],
    contextWindow: 200_000,
    maxTokens: 16_000,
    cost: { input: 1, output: 1, cacheRead: 0.25, cacheWrite: 1 },
  };
  const pi = {
    events,
    getCompactionSettings: () => SettingsManager.inMemory({ compaction: { enabled: false, reserveTokens: 500 } }).getCompactionSettings(model),
    getAllTools: () => [],
    getActiveTools: () => [],
    on(name, fn) {
      hooks.set(name, [...(hooks.get(name) ?? []), fn]);
    },
    onProviderRequestPrepared(cb) {
      preparedListeners.push(cb);
      return () => {};
    },
    registerTool() {},
    registerCommand() {},
    registerMessageRenderer() {},
    appendEntry(type, data) {
      sm.appendCustomEntry(type, data);
    },
    sendMessage(message) {
      sm.appendCustomMessageEntry(message.customType, message.content, message.display, message.details);
    },
  };

  const ctx = {
    sessionManager: sm,
    model,
    cwd: dir,
    mode: "native-ui",
    hasUI: true,
    isIdle: () => true,
    hasPendingMessages: () => false,
    getSystemPrompt: () => "System prompt for condense benchmark.",
    getContextUsage: () => ({ tokens: 80_000, contextWindow: 200_000 }),
    modelRegistry: { find: () => model, getAvailable: () => [model], getAll: () => [model] },
    ui: { setStatus() {}, setWidget() {}, notify() {} },
  };

  const store = new SnapshotStore();
  const compaction = new CompactionGuard();
  const disposeCapture = registerContextCapture(pi, store, compaction);
  registerCondense(pi);

  const emit = async (name, event = {}) => {
    let result;
    for (const fn of hooks.get(name) ?? []) result = (await fn(event, ctx)) ?? result;
    return result;
  };

  await emit("session_start");

  let ts = 1000;
  sm.appendMessage({ role: "user", content: "Analyze the repository thoroughly", timestamp: ts++ });
  const bigBody = "line: const value = computeSomethingImportant(alpha, beta, gamma);\n".repeat(160);
  const indexBatch = [];
  const summaryRefs = [];
  for (let i = 0; i < turns; i++) {
    const id = `c-${i}`;
    sm.appendMessage({
      role: "assistant",
      api,
      provider: model.provider,
      model: model.id,
      content: [{ type: "toolCall", id, name: "bash", arguments: { command: `cat file-${i}.ts` } }],
      stopReason: "toolUse",
      timestamp: ts++,
    });
    const resTs = ts++;
    const body = `[turn ${i}] ${bigBody}`;
    sm.appendMessage({
      role: "toolResult",
      toolCallId: id,
      toolName: "bash",
      content: [{ type: "text", text: body }],
      isError: false,
      timestamp: resTs,
    });
    indexBatch.push(makeRecord(id, body, resTs, { toolName: "bash", args: { command: `cat file-${i}.ts` } }));
    summaryRefs.push({ toolCallId: id, resultTimestamp: resTs, shortId: `t${i + 1}` });
    if (indexBatch.length === 25 || i === turns - 1) {
      sm.appendCustomEntry("context-prune-index", { toolCalls: indexBatch.splice(0) });
      sm.appendCustomMessageEntry("context-prune-summary", `Summary up to turn ${i}.`, false, {
        toolCallRefs: summaryRefs.splice(0),
      });
    }
  }

  // Warm once so recovery & initial sync are complete
  const initialMessages = sm.buildSessionProjection().messages;
  const warmRes = await emit("context", { messages: initialMessages });
  const warmAfter = warmRes?.messages ?? initialMessages;
  await emit("context_with_system", { messages: warmAfter });
  await new Promise((r) => setImmediate(r));

  const samples = [];
  const cpuStart = process.cpuUsage();
  let lastAfter = warmAfter;
  for (let i = 0; i < iters; i++) {
    const msgs = sm.buildSessionProjection().messages;
    const t0 = performance.now();
    const res = await emit("context", { messages: msgs });
    const after = res?.messages ?? msgs;
    lastAfter = after;
    await emit("context_with_system", { messages: after });
    for (const cb of preparedListeners) {
      cb({ payload: { model: model.id, tools: [], input: after }, model });
    }
    samples.push(performance.now() - t0);
    await new Promise((r) => setImmediate(r));
  }
  const cpuDelta = process.cpuUsage(cpuStart);

  // Measure whether snapshot eagerly pinned unpruned baseText when /context was never opened
  const latestRaw = store.latest ?? store._latest;
  const eagerPinnedBaseTextBytes = Array.isArray(latestRaw?.conversationChanges)
    ? latestRaw.conversationChanges.reduce((sum, c) => sum + (c.baseText?.length ?? 0), 0)
    : 0;

  // Verify opening /context still yields complete conversation changes
  const openedSnap = store.get();
  const openedChanges = openedSnap?.conversationChanges?.length ?? 0;

  await emit("session_shutdown");
  disposeCapture();
  if (prevDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
  else process.env.PI_CODING_AGENT_DIR = prevDir;
  rmSync(dir, { recursive: true, force: true });

  return {
    turns,
    iters,
    latency: stats(samples),
    cpuMs: Number(((cpuDelta.user + cpuDelta.system) / 1000).toFixed(3)),
    projectedCount: lastAfter.length,
    eagerPinnedBaseTextBytes,
    openedChanges,
  };
}

async function benchB2MetisCondense(rootDir, recordCount) {
  const dir = mkdtempSync(join(rootDir, "b2-"));
  const manager = SessionManager.create(dir, dir);
  const indexer = new ToolCallIndexer();
  let ts = 100;
  manager.appendMessage({ role: "user", content: "Start long session", timestamp: ts++ });

  const parentKey = "parent-root@101";
  const allKeys = [];
  const childKeys = [];
  const batchSize = 20;
  let midLeaf = null;

  for (let i = 0; i < recordCount; i += batchSize) {
    const batch = [];
    for (let j = 0; j < batchSize && i + j < recordCount; j++) {
      const idx = i + j;
      const id = `tc-${idx}`;
      const rts = ts++;
      const body = `result-${idx}-` + "payload-data-0123456789abcdef\n".repeat(12);
      const rec = makeRecord(id, body, rts, {
        toolName: idx % 3 === 0 ? "bash" : idx % 3 === 1 ? "read" : "edit",
        parentToolCallId: idx % 10 === 0 ? parentKey : undefined,
        spillPath: idx % 2 === 0 ? join(dir, `spill-${idx}.txt`) : undefined,
        resultPreview: idx % 2 === 0 ? JSON.stringify("preview-".repeat(120)) : undefined,
      });
      batch.push(rec);
      allKeys.push(`${id}@${rts}`);
      if (idx % 10 === 0) childKeys.push(`${id}@${rts}`);
    }
    manager.appendCustomEntry("context-prune-index", { toolCalls: batch });
    if (i === Math.floor(recordCount / 2)) midLeaf = manager.getLeafId();
  }
  const branchALeaf = manager.getLeafId();

  // Create branch B off midLeaf
  manager.branch(midLeaf);
  for (let k = 0; k < 20; k++) {
    const rts = ts++;
    manager.appendCustomEntry("context-prune-index", {
      toolCalls: [makeRecord(`branch-b-${k}`, `branch-b-body-${k}`, rts)],
    });
  }
  const branchBLeaf = manager.getLeafId();
  manager.branch(branchALeaf);

  // Append 150 non-index entries to exercise retainsIndex
  for (let n = 0; n < 150; n++) {
    manager.appendMessage({ role: "user", content: `followup ${n}`, timestamp: ts++ });
  }

  // Initial sync
  const tSync0 = performance.now();
  await indexer.reconstructFromSessionAsync({ sessionManager: manager }, () => {});
  const initialSyncMs = Number((performance.now() - tSync0).toFixed(3));

  // Append 100 more non-index entries after sync and run 50 small queries (stale synced.leaf test)
  for (let n = 0; n < 100; n++) {
    manager.appendMessage({ role: "user", content: `post-sync ${n}`, timestamp: ts++ });
  }
  const retainSamples = [];
  for (let q = 0; q < 50; q++) {
    const t0 = performance.now();
    await indexer.getProjectionEvidence(allKeys[q % allKeys.length]);
    retainSamples.push(performance.now() - t0);
  }

  // getRecordGroups (60 keys)
  const sampleKeys = allKeys.slice(0, 60);
  const tGroups0 = performance.now();
  await indexer.getRecordGroups(sampleKeys);
  const getRecordGroupsMs = Number((performance.now() - tGroups0).toFixed(3));

  // children() query (parent scan)
  const tChildren0 = performance.now();
  const kids = await indexer.children(parentKey);
  const childrenMs = Number((performance.now() - tChildren0).toFixed(3));

  // directoryPage after 10 incremental appends (directory_layout invalidation test)
  const dirSamples = [];
  for (let a = 0; a < 10; a++) {
    const rts = ts++;
    manager.appendCustomEntry("context-prune-index", {
      toolCalls: [makeRecord(`inc-${a}`, `inc-body-${a}`, rts)],
    });
    const t0 = performance.now();
    await indexer.directoryPage(0, 4096);
    dirSamples.push(performance.now() - t0);
  }

  // Branch switch select() A <-> B (6 switches)
  const switchSamples = [];
  const headA = manager.getLeafId();
  for (let s = 0; s < 6; s++) {
    manager.branch(s % 2 === 0 ? branchBLeaf : headA);
    const t0 = performance.now();
    await indexer.directoryPage(0, 2048);
    switchSamples.push(performance.now() - t0);
  }
  manager.branch(headA);

  // Large >4 MiB record readRecord (multi-chunk)
  const largeTs = ts++;
  const largeBody = "L".repeat(5 * 1024 * 1024);
  manager.appendCustomEntry("context-prune-index", {
    toolCalls: [makeRecord("huge-rec", largeBody, largeTs, { toolName: "read" })],
  });
  const tLarge0 = performance.now();
  const hugeRec = await indexer.getRecord(`huge-rec@${largeTs}`);
  const largeRecordReadMs = Number((performance.now() - tLarge0).toFixed(3));

  const rssKiB = readVmRssKiB(indexer.client?.pid);
  await indexer.releaseNativeState();
  rmSync(dir, { recursive: true, force: true });

  return {
    recordCount,
    initialSyncMs,
    staleLeafQueries: stats(retainSamples),
    getRecordGroups60Ms: getRecordGroupsMs,
    childrenCount: kids.length,
    childrenMs,
    directoryPageAfterAppend: stats(dirSamples),
    branchSwitchSelect: stats(switchSamples),
    largeRecord5MiBReadMs: largeRecordReadMs,
    largeRecordVerified: hugeRec?.resultText?.length === largeBody.length,
    metisCondenseRssKiB: rssKiB,
  };
}

async function benchB3ServeIpcAndBpe(rootDir) {
  const dir = mkdtempSync(join(rootDir, "b3-"));
  const binary = resolveServeIpcBinary();
  if (!binary) {
    rmSync(dir, { recursive: true, force: true });
    return { skipped: "no metis_serve_ipc binary" };
  }

  // 1. 4 MiB condense_write_blob x 5
  const blob4M = "0123456789abcdef\n".repeat(235_000); // ~3.99 MB
  const blobSamples = [];
  for (let i = 0; i < 5; i++) {
    const t0 = performance.now();
    await writeBlobNative({
      target_path: join(dir, `blob-${i}.txt`),
      text: blob4M,
      tool_name: "bash",
      preview_max_bytes: 2048,
    });
    blobSamples.push(performance.now() - t0);
  }
  closeCondenseBlobClient();

  // 2. Concurrent dual-session BPE token_compare + long run piece (L=2000)
  const clientA = new NativeHelperClient({ binaryPath: binary, ipc: true, idleTimeoutMs: 5_000 });
  const clientB = new NativeHelperClient({ binaryPath: binary, ipc: true, idleTimeoutMs: 5_000 });

  const makeMsg = (seed, repeats = 60) =>
    JSON.stringify({
      role: "toolResult",
      content: [{ type: "text", text: `Session-${seed} output: ` + "function alphaBetaGamma(x) { return x + 1; }\n".repeat(repeats) }],
    });
  const longPieceMsg = JSON.stringify({
    role: "user",
    content: "ab".repeat(1200) + " " + "cd".repeat(1200),
  });

  const msgsA = Array.from({ length: 16 }, (_, i) => makeMsg(`A-${i}`));
  const msgsB = Array.from({ length: 16 }, (_, i) => makeMsg(`B-${i}`));

  // Warm encoder load
  await clientA.request("token_compare", { encoder_path: O200K_PATH, before: [msgsA[0]], after: [], absolute: true });

  // Interleaved cross-session cache test + concurrent calls
  const tConcurrent0 = performance.now();
  for (let r = 0; r < 6; r++) {
    await Promise.all([
      clientA.request("token_compare", { encoder_path: O200K_PATH, before: msgsA, after: msgsA.slice(0, 8), absolute: true }),
      clientB.request("token_compare", { encoder_path: O200K_PATH, before: msgsB, after: msgsB.slice(0, 8), absolute: true }),
    ]);
    // Small delta diff (triggers retain(used) thrash before fix!)
    await clientA.request("token_compare", { encoder_path: O200K_PATH, before: [makeMsg(`A-delta-${r}`, 10)], after: [], absolute: false });
  }
  const concurrentInterleavedMs = Number((performance.now() - tConcurrent0).toFixed(3));

  const longSamples = [];
  for (let r = 0; r < 8; r++) {
    const t0 = performance.now();
    await clientA.request("token_count", { encoder_path: O200K_PATH, texts: [longPieceMsg] });
    longSamples.push(performance.now() - t0);
  }

  const ping = await clientA.request("ping", {}).catch(() => null);
  const rssKiB = readVmRssKiB(ping?.pid);

  await Promise.all([clientA.dispose(), clientB.dispose()]);
  rmSync(dir, { recursive: true, force: true });

  return {
    writeBlob4MiB: stats(blobSamples),
    concurrentInterleavedBpeMs: concurrentInterleavedMs,
    longRunBpeCount: stats(longSamples),
    metisServeIpcRssKiB: rssKiB,
  };
}

function benchB4TsPipelineMicro(scale) {
  const C = scale === "small" ? 150 : 400;
  const N = C * 4;
  // Build synthetic message stream with C chains
  const messages = [];
  const chains = [];
  const chainEntries = [];
  let ts = 100;
  for (let c = 0; c < C; c++) {
    const uTs = ts++;
    messages.push({ role: "user", content: `Task ${c}`, timestamp: uTs });
    const aTs = ts++;
    const tcId = `tc-${c}`;
    messages.push({
      role: "assistant",
      content: [{ type: "toolCall", id: tcId, name: "bash", arguments: { command: `run ${c}` } }],
      stopReason: "toolUse",
      timestamp: aTs,
    });
    const rTs = ts++;
    messages.push({
      role: "toolResult",
      toolCallId: tcId,
      toolName: "bash",
      content: [{ type: "text", text: "ok ".repeat(100) }],
      isError: false,
      timestamp: rTs,
    });
    const fTs = ts++;
    messages.push({
      role: "assistant",
      content: [{ type: "text", text: `Done ${c}` }],
      stopReason: "stop",
      timestamp: fTs,
    });
    const bounds = { startUserTimestamp: uTs, finalAssistantTimestamp: fTs };
    chains.push(bounds);
    chainEntries.push({
      ...bounds,
      blockId: `blk-${c}`,
      toolRefs: [`t${c + 1}`],
      rangeSummaryText: `Compressed chain ${c}`,
      compressedAt: fTs + 1,
      droppedOccurrenceKeys: [`${tcId}@${rTs}`],
    });
  }

  // 1. applyChainCompressions (C chains)
  const applySamples = [];
  for (let i = 0; i < 15; i++) {
    const t0 = performance.now();
    applyChainCompressions(messages, chainEntries, (entry) => entry.rangeSummaryText ?? "");
    applySamples.push(performance.now() - t0);
  }

  // 2. extractChainRecords (C chains over N messages)
  const extractSamples = [];
  for (let i = 0; i < 5; i++) {
    const t0 = performance.now();
    for (const ch of chains) extractChainRecords(messages, ch, () => false);
    extractSamples.push(performance.now() - t0);
  }

  // 3. groupBatchesByMode (k=24 large calls)
  const largeLog = Array.from({ length: 180 }, (_, l) => `src/file-${l}.ts:10: warning: unused variable x_${l}`).join("\n");
  const batches = [
    {
      turnIndex: 1,
      toolCalls: Array.from({ length: 24 }, (_, k) => ({
        toolCallId: `gb-${k}`,
        toolName: "bash",
        args: { command: `npm test -- shard ${k}` },
        argsExcerpt: `{"command":"npm test -- shard ${k}"}`,
        resultText: largeLog,
        resultChars: largeLog.length,
        isError: false,
        timestamp: 500 + k,
        resultTimestamp: 500 + k,
      })),
    },
  ];
  const groupSamples = [];
  for (let i = 0; i < 10; i++) {
    const t0 = performance.now();
    groupBatchesByMode(batches, "agent-message");
    groupSamples.push(performance.now() - t0);
  }

  // 4. headPreview on 8 MiB string
  const huge8M = "A".repeat(8 * 1024 * 1024);
  const previewSamples = [];
  for (let i = 0; i < 10; i++) {
    const t0 = performance.now();
    headPreview(huge8M, 2048);
    previewSamples.push(performance.now() - t0);
  }

  // 5. jsonSizes.measure (double pass simulating before/after)
  const measurer = createJsonSizeMeasurer();
  const afterMsgs = messages.map((m, i) => (i % 10 === 2 ? { ...m, content: [{ type: "text", text: "[stub]" }] } : m));
  const jsonSizeSamples = [];
  for (let i = 0; i < 20; i++) {
    const t0 = performance.now();
    measurer.measure(messages);
    measurer.measure(afterMsgs);
    jsonSizeSamples.push(performance.now() - t0);
  }

  // 6. projectArguments with 1 active group (tests WeakMap reuse vs throwaway)
  const dummyGroups = [
    {
      blockId: "ag-1",
      sourceIds: ["nonexistent"],
      toolCallIds: ["none"],
      fingerprints: ["0".repeat(64)],
      text: "summary",
      createdAt: 1,
    },
  ];
  const argSamples = [];
  for (let i = 0; i < 10; i++) {
    const t0 = performance.now();
    projectArguments(messages, dummyGroups, { paths: [], tools: [] });
    argSamples.push(performance.now() - t0);
  }

  // 7. projectionFingerprint
  const fpSamples = [];
  for (let i = 0; i < 10; i++) {
    const t0 = performance.now();
    projectionFingerprint(messages);
    fpSamples.push(performance.now() - t0);
  }

  return {
    chainCount: C,
    messageCount: N,
    applyChainCompressions: stats(applySamples),
    extractChainRecordsLoop: stats(extractSamples),
    groupBatchesByMode24: stats(groupSamples),
    headPreview8MiB: stats(previewSamples),
    jsonSizesDoubleMeasure: stats(jsonSizeSamples),
    projectArguments: stats(argSamples),
    projectionFingerprint: stats(fpSamples),
  };
}

function printComparison(before, after) {
  const rows = [
    ["B1 typical (50t) p50 ms", before.b1Typical.latency.p50Ms, after.b1Typical.latency.p50Ms],
    ["B1 long (400t) p50 ms", before.b1Long.latency.p50Ms, after.b1Long.latency.p50Ms],
    ["B1 long eager baseText B", before.b1Long.eagerPinnedBaseTextBytes, after.b1Long.eagerPinnedBaseTextBytes],
    ["B2 staleLeafQueries p50 ms", before.b2.staleLeafQueries.p50Ms, after.b2.staleLeafQueries.p50Ms],
    ["B2 getRecordGroups60 ms", before.b2.getRecordGroups60Ms, after.b2.getRecordGroups60Ms],
    ["B2 children ms", before.b2.childrenMs, after.b2.childrenMs],
    ["B2 directoryPage p50 ms", before.b2.directoryPageAfterAppend.p50Ms, after.b2.directoryPageAfterAppend.p50Ms],
    ["B2 branchSwitch p50 ms", before.b2.branchSwitchSelect.p50Ms, after.b2.branchSwitchSelect.p50Ms],
    ["B2 largeRecord5MiB ms", before.b2.largeRecord5MiBReadMs, after.b2.largeRecord5MiBReadMs],
    ["B2 metis_condense RSS KiB", before.b2.metisCondenseRssKiB, after.b2.metisCondenseRssKiB],
    ["B3 writeBlob4MiB p50 ms", before.b3.writeBlob4MiB?.p50Ms, after.b3.writeBlob4MiB?.p50Ms],
    ["B3 concurrent BPE ms", before.b3.concurrentInterleavedBpeMs, after.b3.concurrentInterleavedBpeMs],
    ["B3 longRunBpe p50 ms", before.b3.longRunBpeCount?.p50Ms, after.b3.longRunBpeCount?.p50Ms],
    ["B3 metis_serve_ipc RSS KiB", before.b3.metisServeIpcRssKiB, after.b3.metisServeIpcRssKiB],
    ["B4 applyChainCompressions p50 ms", before.b4.applyChainCompressions.p50Ms, after.b4.applyChainCompressions.p50Ms],
    ["B4 extractChainRecords p50 ms", before.b4.extractChainRecordsLoop.p50Ms, after.b4.extractChainRecordsLoop.p50Ms],
    ["B4 groupBatchesByMode24 p50 ms", before.b4.groupBatchesByMode24.p50Ms, after.b4.groupBatchesByMode24.p50Ms],
    ["B4 headPreview8MiB p50 ms", before.b4.headPreview8MiB.p50Ms, after.b4.headPreview8MiB.p50Ms],
    ["B4 jsonSizesDoubleMeasure p50 ms", before.b4.jsonSizesDoubleMeasure.p50Ms, after.b4.jsonSizesDoubleMeasure.p50Ms],
    ["B4 projectArguments p50 ms", before.b4.projectArguments.p50Ms, after.b4.projectArguments.p50Ms],
  ];
  console.log("\n=== Before vs After ===");
  for (const [label, b, a] of rows) {
    if (typeof b !== "number" || typeof a !== "number") continue;
    const pct = b === 0 ? (a === 0 ? "0.0%" : "+inf") : `${(((a - b) / b) * 100).toFixed(1)}%`;
    console.log(`${label.padEnd(36)} ${String(b).padStart(10)} -> ${String(a).padStart(10)}  (${pct})`);
  }
}

async function main() {
  const { jsonOut, comparePath, scale } = parseArgs(process.argv.slice(2));
  const workRoot = mkdtempSync(join(tmpdir(), "metis-condense-bench-"));
  try {
    const longTurns = scale === "small" ? 150 : scale === "large" ? 800 : 400;
    const recCount = scale === "small" ? 400 : scale === "large" ? 2000 : 1000;
    const b1Typical = await benchB1InteractiveContext(workRoot, 50, 10);
    const b1Long = await benchB1InteractiveContext(workRoot, longTurns, 8);
    const b2 = await benchB2MetisCondense(workRoot, recCount);
    const b3 = await benchB3ServeIpcAndBpe(workRoot);
    const b4 = benchB4TsPipelineMicro(scale);
    const report = {
      timestamp: new Date().toISOString(),
      node: process.version,
      scale,
      b1Typical,
      b1Long,
      b2,
      b3,
      b4,
    };
    console.log(JSON.stringify(report, null, 2));
    if (jsonOut) {
      mkdirSync(join(jsonOut, ".."), { recursive: true });
      writeFileSync(jsonOut, JSON.stringify(report, null, 2) + "\n");
    }
    if (comparePath) {
      const baseline = JSON.parse(readFileSync(comparePath, "utf8"));
      printComparison(baseline, report);
    }
  } finally {
    rmSync(workRoot, { recursive: true, force: true });
  }
}

await main();
