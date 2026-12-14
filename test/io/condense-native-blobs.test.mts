import test from "node:test";
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";
import { queryFixture, record } from "../helpers/condense-query.mjs";
import {
  blobDirFor,
  blobPathFor,
  closeCondenseBlobClient,
  copyArchiveNative,
  headPreview,
  importOutputArchive,
  readArchivePageNative,
  resolveCondenseBlobHelperBin,
  spillOversizedBatch,
  writeBlobNative,
} from "../../src/condense/spill.ts";
import { hashToolResult } from "../../src/condense/content-hash.ts";
import { DEFAULT_CONFIG } from "../../src/condense/config.ts";
import type { CapturedToolCall } from "../../src/condense/types.ts";

function restoreEnv(
  t: test.TestContext,
  saved: { blobBin: string | undefined; helperBin: string | undefined },
): void {
  t.after(() => {
    if (saved.blobBin === undefined) delete process.env.METIS_CONDENSE_BLOB_BIN;
    else process.env.METIS_CONDENSE_BLOB_BIN = saved.blobBin;
    if (saved.helperBin === undefined) delete process.env.METIS_SERVE_IPC_BIN;
    else process.env.METIS_SERVE_IPC_BIN = saved.helperBin;
    closeCondenseBlobClient();
  });
}

function snapshotEnv() {
  return {
    blobBin: process.env.METIS_CONDENSE_BLOB_BIN,
    helperBin: process.env.METIS_SERVE_IPC_BIN,
  };
}

test("native blob RPC ops match Node SHA-256, UTF-8 preview, permissions, stat metadata and errno codes", async (t) => {
  const dir = temporaryDirectory(t, "condense-native-ops-");
  const saved = snapshotEnv();
  restoreEnv(t, saved);

  const helperBin = resolveCondenseBlobHelperBin();
  if (!helperBin) {
    // Fallback mode: native wrappers must return undefined cleanly without spawning.
    const emptyFile = join(dir, "empty.txt");
    writeFileSync(emptyFile, "hello");
    assert.equal(
      await copyArchiveNative({
        source_path: emptyFile,
        target_path: join(dir, "copy.txt"),
        expected_bytes: 5,
        preview_max_bytes: 64,
      }),
      undefined,
    );
    assert.equal(
      await writeBlobNative({
        target_path: join(dir, "written.txt"),
        text: "hello",
        preview_max_bytes: 64,
        tool_name: "read",
      }),
      undefined,
    );
    assert.equal(
      await readArchivePageNative({ path: emptyFile, prefix: "", offset: 0, budget: 2048 }),
      undefined,
    );
    return;
  }

  // 1. condense_copy_archive streams >64 KiB exact prefix with 0o700 dir + 0o600 file.
  const srcPath = join(dir, "source.log");
  const copiedText = "α😀line-entry\n".repeat(6000);
  writeFileSync(srcPath, `${copiedText}IGNORED_TRAILING_TAIL`, "utf8");
  const expectedBytes = Buffer.byteLength(copiedText, "utf8");
  const copyTarget = join(dir, "private-blobs", "copied.txt");

  const copied = await copyArchiveNative({
    source_path: srcPath,
    target_path: copyTarget,
    expected_bytes: expectedBytes,
    preview_max_bytes: 50,
  });
  assert.ok(copied, "expected native copyArchiveNative result when helper binary is configured");
  assert.equal(copied.bytes_written, expectedBytes);
  assert.equal(copied.head_preview, headPreview(copiedText, 50));
  assert.equal(readFileSync(copyTarget, "utf8"), copiedText);
  if (process.platform !== "win32") {
    assert.equal(statSync(dirname(copyTarget)).mode & 0o777, 0o700);
    assert.equal(statSync(copyTarget).mode & 0o777, 0o600);
  }

  // 2. condense_write_blob writes 0o600 file and matches hashToolResult + headPreview (including lone surrogates).
  const writeTarget = join(dir, "written-blobs", "blob.txt");
  const payload = "first line 中文\nsecond 😀 line\nthird line";
  const written = await writeBlobNative({
    target_path: writeTarget,
    text: payload,
    preview_max_bytes: 24,
    tool_name: "bash",
  });
  assert.ok(written);
  assert.equal(written.bytes_written, Buffer.byteLength(payload, "utf8"));
  assert.equal(written.head_preview, headPreview(payload, 24));
  assert.equal(written.content_hash, hashToolResult("bash", payload));
  assert.equal(readFileSync(writeTarget, "utf8"), payload);
  if (process.platform !== "win32") {
    assert.equal(statSync(writeTarget).mode & 0o777, 0o600);
  }

  // Lone UTF-16 surrogates sanitize identically to Node UTF-8 encoding.
  const loneSurrogate = "ok\uD800mid\uDFFFend";
  const loneTarget = join(dir, "written-blobs", "lone.txt");
  const loneWritten = await writeBlobNative({
    target_path: loneTarget,
    text: loneSurrogate,
    preview_max_bytes: 64,
    tool_name: "read",
  });
  assert.ok(loneWritten);
  assert.equal(loneWritten.bytes_written, Buffer.byteLength(loneSurrogate, "utf8"));
  assert.equal(loneWritten.content_hash, hashToolResult("read", loneSurrogate));
  assert.equal(readFileSync(loneTarget, "utf8"), Buffer.from(loneSurrogate, "utf8").toString("utf8"));

  // >4 MiB blob writes stay on the native path without falling back to JS fs.
  const largePayload = `head-line-α\n${"x".repeat(4 * 1024 * 1024 + 4096)}`;
  const largeTarget = join(dir, "written-blobs", "large.txt");
  const largeWritten = await writeBlobNative({
    target_path: largeTarget,
    text: largePayload,
    preview_max_bytes: 32,
    tool_name: "bash",
  });
  assert.ok(largeWritten);
  assert.equal(largeWritten.bytes_written, Buffer.byteLength(largePayload, "utf8"));
  assert.equal(largeWritten.head_preview, "head-line-α");
  assert.equal(largeWritten.content_hash, hashToolResult("bash", largePayload));
  assert.equal(statSync(largeTarget).size, Buffer.byteLength(largePayload, "utf8"));
  if (process.platform !== "win32") {
    assert.equal(statSync(largeTarget).mode & 0o777, 0o600);
  }

  // 3. condense_read_page matches Node fs.stat metadata (including exact IEEE-754 mtimeMs) & UTF-8 boundary trimming.
  const nodeStat = statSync(copyTarget);
  const page = await readArchivePageNative({
    path: copyTarget,
    prefix: "PREFIX😀\n",
    offset: 0,
    budget: 16,
  });
  assert.ok(page);
  assert.equal(page.size, nodeStat.size);
  assert.equal(page.ino, nodeStat.ino);
  assert.equal(Object.is(page.mtime_ms, nodeStat.mtimeMs), true);
  assert.equal(page.total, Buffer.byteLength("PREFIX😀\n", "utf8") + nodeStat.size);
  assert.equal(page.bytes_consumed, Buffer.byteLength(page.text, "utf8"));
  assert.ok(page.bytes_consumed >= 17, "trimmed read window must retain >= budget + 1 bytes");
  assert.equal(page.raw_bytes_base64, undefined);

  // 4. Real domain & filesystem errors propagate with exact codes (never silently downgraded).
  await assert.rejects(
    readArchivePageNative({ path: join(dir, "missing.txt"), prefix: "", offset: 0, budget: 2048 }),
    (err: NodeJS.ErrnoException) => err.code === "ENOENT",
  );
  await assert.rejects(
    readArchivePageNative({
      path: copyTarget,
      prefix: "",
      offset: 0,
      budget: 2048,
      snapshot_bytes: nodeStat.size + 1,
    }),
    (err: NodeJS.ErrnoException) =>
      err.message === "Archived snapshot is incomplete" && err.code === undefined,
  );
});

test("query-tool cursors remain bit-compatible when switching between native helper and Node fallback mid-pagination", async (t) => {
  const dir = temporaryDirectory(t, "condense-native-cursor-");
  const saved = snapshotEnv();
  restoreEnv(t, saved);

  const archivePath = join(dir, "fused-body.txt");
  const body = "\uFEFF" + "中文😀line\\\t\"\n".repeat(600) + "FINAL_MARKER";
  writeFileSync(archivePath, body, "utf8");
  const bodyBytes = Buffer.byteLength(body, "utf8");
  const resultPrefix = "[fused header α😀]";

  const f = queryFixture([
    record("fused", "", 3, {
      spillPath: archivePath,
      spillBytes: bodyBytes,
      resultPrefix,
      archiveSource: "fused-command-output",
      archiveComplete: true,
    }),
  ]);

  // Page 1 in current mode (native when METIS_CONDENSE_BLOB_BIN is set).
  const page1 = (await f.run({ toolCallIds: ["fused"], maxBytes: 2048 })).details;
  assert.ok(page1.nextCursor, "archive should span multiple pages");
  let collected = page1.results[0].text as string;
  let cursor: string | null = page1.nextCursor;

  // Toggle between explicit Node fallback ("0") and original env on every subsequent page.
  let step = 0;
  while (cursor) {
    step++;
    if (step % 2 === 1) {
      process.env.METIS_CONDENSE_BLOB_BIN = "0";
      delete process.env.METIS_SERVE_IPC_BIN;
    } else {
      if (saved.blobBin === undefined) delete process.env.METIS_CONDENSE_BLOB_BIN;
      else process.env.METIS_CONDENSE_BLOB_BIN = saved.blobBin;
      if (saved.helperBin === undefined) delete process.env.METIS_SERVE_IPC_BIN;
      else process.env.METIS_SERVE_IPC_BIN = saved.helperBin;
    }
    const next = (await f.run({ toolCallIds: ["fused"], maxBytes: 2048, cursor })).details;
    assert.equal(next.results[0].error, undefined);
    collected += next.results[0].text as string;
    cursor = next.nextCursor;
    assert.ok(step < 100, "pagination must make progress");
  }
  assert.equal(collected, `${resultPrefix}\n${body}`);

  // Restore original env and confirm cursor invalidation when file changes.
  if (saved.blobBin === undefined) delete process.env.METIS_CONDENSE_BLOB_BIN;
  else process.env.METIS_CONDENSE_BLOB_BIN = saved.blobBin;
  const freshFirst = (await f.run({ toolCallIds: ["fused"], maxBytes: 2048 })).details;
  assert.ok(freshFirst.nextCursor);
  writeFileSync(archivePath, `${body}_MUTATED`, "utf8");
  await assert.rejects(
    f.run({ toolCallIds: ["fused"], maxBytes: 2048, cursor: freshFirst.nextCursor }),
    /Archived output changed/,
  );

  // Confirm ENOENT code is preserved in page.error when archive disappears.
  rmSync(archivePath);
  const missing = (await f.run({ toolCallIds: ["fused"] })).details.results[0];
  assert.match(missing.error as string, /Archive unavailable \(ENOENT\)/);
});

test("importOutputArchive preserves permissions, zero-byte copies, append-only sharing and incomplete snapshot rejection", async (t) => {
  const dir = temporaryDirectory(t, "condense-native-import-");
  const saved = snapshotEnv();
  restoreEnv(t, saved);

  const sessionId = "sess-1";
  const blobsDir = blobDirFor(dir, sessionId);

  // 1. Non-append-only copy of a >100 KiB file + trailing bytes excluded by source.bytes.
  const externalPath = join(dir, "external.log");
  const kept = "record α😀\n".repeat(10_000);
  writeFileSync(externalPath, `${kept}UNCAPTURED_TAIL`, "utf8");
  const keptBytes = Buffer.byteLength(kept, "utf8");
  const call: CapturedToolCall = {
    toolCallId: "call-large",
    toolName: "bash",
    args: { command: "echo hi" },
    resultText: "display preview\nsecond line",
    isError: false,
    resultTimestamp: 11,
    outputArchive: { path: externalPath, bytes: keptBytes, complete: true },
  };
  assert.equal(await importOutputArchive(call, dir, sessionId), true);
  assert.equal(call.spillPath, blobPathFor(dir, sessionId, "output-call-large@11"));
  assert.equal(call.spillBytes, keptBytes);
  assert.equal(call.resultText, "");
  assert.equal(call.resultPreview, "display preview\nsecond line");
  assert.equal(call.archiveAppendOnly, false);
  assert.equal(readFileSync(call.spillPath!, "utf8"), kept);
  if (process.platform !== "win32") {
    assert.equal(statSync(blobsDir).mode & 0o777, 0o700);
    assert.equal(statSync(call.spillPath!).mode & 0o777, 0o600);
  }

  // 2. Zero-byte archive copy.
  const emptySrc = join(dir, "empty.log");
  writeFileSync(emptySrc, "", "utf8");
  const emptyCall: CapturedToolCall = {
    toolCallId: "call-empty",
    toolName: "bash",
    args: { command: "true" },
    resultText: "",
    isError: false,
    resultTimestamp: 12,
    outputArchive: { path: emptySrc, bytes: 0, complete: true },
  };
  assert.equal(await importOutputArchive(emptyCall, dir, sessionId), true);
  assert.equal(emptyCall.spillBytes, 0);
  assert.equal(readFileSync(emptyCall.spillPath!, "utf8"), "");
  if (process.platform !== "win32") {
    assert.equal(statSync(emptyCall.spillPath!).mode & 0o777, 0o600);
  }

  // 3. Append-only exec log inside blob dir is shared without copying.
  mkdirSync(blobsDir, { recursive: true, mode: 0o700 });
  const execLog = join(blobsDir, "exec-01234567-89ab-cdef.log");
  writeFileSync(execLog, "append-only-body", "utf8");
  const sharedCall: CapturedToolCall = {
    toolCallId: "call-exec",
    toolName: "bash",
    args: { command: "run" },
    resultText: "tail",
    isError: false,
    resultTimestamp: 13,
    outputArchive: { path: execLog, bytes: 11, complete: true, appendOnly: true },
  };
  assert.equal(await importOutputArchive(sharedCall, dir, sessionId), true);
  assert.equal(sharedCall.spillPath, execLog);
  assert.equal(sharedCall.archiveAppendOnly, true);

  // 4. Incomplete snapshot rejects without creating target blob.
  const badTarget = blobPathFor(dir, sessionId, "output-call-bad@14");
  const badCall: CapturedToolCall = {
    toolCallId: "call-bad",
    toolName: "bash",
    args: {},
    resultText: "tail",
    isError: false,
    resultTimestamp: 14,
    outputArchive: { path: emptySrc, bytes: 99, complete: true },
  };
  await assert.rejects(importOutputArchive(badCall, dir, sessionId), /Incomplete output archive snapshot/);
  assert.equal(existsSync(badTarget), false);
});

test("transparent fallback recovers from unsupported-op or broken helper binaries and honors AbortSignal", async (t) => {
  const dir = temporaryDirectory(t, "condense-native-fallback-");
  const saved = snapshotEnv();
  restoreEnv(t, saved);

  // 1. Pre-aborted signal rejects immediately without spawning or hiding abort as Archive unavailable.
  const archiveFile = join(dir, "abort-test.txt");
  writeFileSync(archiveFile, "hello archive", "utf8");
  const fAbort = queryFixture([record("abort-call", "", 3, { spillPath: archiveFile, spillBytes: 13 })]);
  await assert.rejects(fAbort.run({ toolCallIds: ["abort-call"] }, AbortSignal.abort()), /abort/i);

  if (process.platform === "win32") return;

  // 2. An unavailable native blob operation falls back to Node fs.
  const unsupportedBin = join(dir, "fake-unsupported-helper.sh");
  writeFileSync(
    unsupportedBin,
    `#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\\([0-9][0-9]*\\).*/\\1/p')
  printf '{"id":%s,"ok":false,"error":"Unsupported op","code":"UNSUPPORTED_OP"}\\n' "\${id:-1}"
done
`,
    "utf8",
  );
  chmodSync(unsupportedBin, 0o755);
  process.env.METIS_CONDENSE_BLOB_BIN = unsupportedBin;
  delete process.env.METIS_SERVE_IPC_BIN;

  const sm = SessionManager.create(dir, dir);
  const f = queryFixture([], sm);
  const srcLog = join(dir, "fallback-src.log");
  writeFileSync(srcLog, "FALLBACK_ARCHIVE_BODY", "utf8");
  const batch = {
    turnIndex: 1,
    timestamp: 2,
    assistantText: "",
    toolCalls: [
      {
        ...record("fb-copy", "display", 3),
        outputArchive: { path: srcLog, complete: true },
      },
      record("fb-spill", "SPILLED_TEXT_中文😀\n".repeat(20), 4),
    ],
  };
  const handled = await spillOversizedBatch({
    batch,
    indexer: f.indexer,
    config: { ...DEFAULT_CONFIG, spillThreshold: 10, dedupByContentHash: false },
    sessionDir: dir,
    sessionId: sm.getSessionId(),
    appendEntry: (type, data) => sm.appendCustomEntry(type, data),
  });
  assert.deepEqual([...handled].sort(), ["fb-copy", "fb-spill"]);
  assert.equal((await f.run({ toolCallIds: ["fb-copy@3"] })).details.results[0].text, "FALLBACK_ARCHIVE_BODY");
  assert.equal(
    (await f.run({ toolCallIds: ["fb-spill@4"] })).details.results[0].text,
    "SPILLED_TEXT_中文😀\n".repeat(20),
  );

  // 3. Crashing helper binary falls back transparently to Node fs.
  const crashBin = join(dir, "fake-crash-helper.sh");
  writeFileSync(crashBin, "#!/bin/sh\nexit 1\n", "utf8");
  chmodSync(crashBin, 0o755);
  process.env.METIS_CONDENSE_BLOB_BIN = crashBin;

  assert.equal((await f.run({ toolCallIds: ["fb-copy@3"] })).details.results[0].text, "FALLBACK_ARCHIVE_BODY");
});
