import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  MAX_REQUEST_FRAME_BYTES,
  SearchDaemonClient,
  createDaemonFileFinderStatic,
  getSharedDaemonClient,
  isDaemonBinaryFailed,
  resolveDaemonBinaryPath,
  wrapSyncFinder,
} from "../../src/neural-search/native/daemon-client.ts";
import { loadSdk } from "../../src/neural-search/native/sdk.ts";
import { contentPage, searchContent } from "../../src/neural-search/native/content.ts";
import type { FileFinderApi } from "../../src/neural-search/native/binding/api.ts";

const repoRoot = fileURLToPath(new URL("../../", import.meta.url));

function locateDaemonBinary(): { path: string | null; explicit: boolean } {
  const envBin = process.env.METIS_SEARCH_DAEMON_BIN?.trim();
  if (envBin) {
    return { path: path.resolve(envBin), explicit: true };
  }
  const bundled = resolveDaemonBinaryPath();
  if (bundled) {
    return { path: bundled, explicit: false };
  }
  const exe = process.platform === "win32" ? "metis_search_daemon.exe" : "metis_search_daemon";
  const candidates = [
    path.join(repoRoot, "native/services/crates/metis-search-daemon/target/release", exe),
    path.join(repoRoot, "native/services/crates/metis-search-daemon/target/debug", exe),
  ];
  for (const candidate of candidates) {
    try {
      if (fs.statSync(candidate).isFile()) return { path: candidate, explicit: false };
    } catch { /* try next candidate */ }
  }
  return { path: null, explicit: false };
}

interface OrderedCleanup {
  readonly beforeRm: Array<() => Promise<void> | void>;
  readonly dirs: string[];
}

const testCleanups = new WeakMap<test.TestContext, OrderedCleanup>();

function getOrderedCleanup(t: test.TestContext): OrderedCleanup {
  let entry = testCleanups.get(t);
  if (!entry) {
    entry = { beforeRm: [], dirs: [] };
    testCleanups.set(t, entry);
    t.after(async () => {
      for (const fn of entry!.beforeRm) {
        try { await fn(); } catch { /* best-effort teardown */ }
      }
      for (const dir of entry!.dirs) {
        fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
      }
    });
  }
  return entry;
}

function createTempDir(t: test.TestContext, prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  getOrderedCleanup(t).dirs.push(dir);
  return dir;
}

function beforeTempDirCleanup(t: test.TestContext, fn: () => Promise<void> | void): void {
  getOrderedCleanup(t).beforeRm.push(fn);
}

function createFixtureRepo(t: test.TestContext): string {
  const dir = createTempDir(t, "metis-search-daemon-repo-");
  fs.mkdirSync(path.join(dir, "src/utils"), { recursive: true });
  fs.mkdirSync(path.join(dir, "docs"), { recursive: true });
  fs.writeFileSync(
    path.join(dir, "src/main.ts"),
    [
      "export function bootMain() {",
      "  const alpha = 1;",
      "  return 'hello alpha';",
      "}",
      "",
    ].join("\n"),
  );
  fs.writeFileSync(
    path.join(dir, "src/utils/helper.ts"),
    [
      "// Helper utilities",
      "export function computeAlpha(value: number) {",
      "  return value + 42;",
      "}",
      "export function computeGamma() { return 'gamma'; }",
      "",
    ].join("\n"),
  );
  fs.writeFileSync(
    path.join(dir, "docs/guide.md"),
    [
      "# Search Guide",
      "Line before match",
      "NeedleToken EXACT_CASE_MARKER",
      "Line after match",
      "",
    ].join("\n"),
  );
  for (let i = 0; i < 8; i++) {
    fs.writeFileSync(
      path.join(dir, `src/page_${String(i).padStart(2, "0")}.txt`),
      `paginated_marker in file ${i}\nsecond line ${i}\n`,
    );
  }
  return dir;
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

async function waitUntil(predicate: () => boolean, timeoutMs = 3_000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return true;
    await new Promise(resolve => setTimeout(resolve, 20));
  }
  return predicate();
}

async function waitForPidExit(pid: number, timeoutMs = 3_000): Promise<boolean> {
  return waitUntil(() => !pidAlive(pid), timeoutMs);
}

const located = locateDaemonBinary();
if (located.explicit && located.path) {
  assert.ok(fs.existsSync(located.path), `METIS_SEARCH_DAEMON_BIN does not exist: ${located.path}`);
}
const daemonBin = located.path;

test("wrapSyncFinder adapts legacy synchronous FileFinderApi to Promises", async () => {
  let destroyed = false;
  const sync: FileFinderApi = {
    get isDestroyed() { return destroyed; },
    destroy() { destroyed = true; },
    fileSearch(query) {
      return {
        ok: true,
        value: {
          items: [{ relativePath: `${query}.ts`, gitStatus: "clean", totalFrecencyScore: 5 }],
          totalMatched: 1, totalFiles: 1, topScore: 100,
        },
      };
    },
    mixedSearch(query) {
      return { ok: true, value: { items: [{ type: "file", item: { relativePath: query, fileName: query } }] } };
    },
    grep(pattern) {
      return {
        ok: true,
        value: {
          indexVersion: 1,
          items: [{ relativePath: "a.ts", gitStatus: "clean", totalFrecencyScore: 0, lineNumber: 1, lineContent: pattern }],
          totalMatched: 1, totalFilesSearched: 1, totalFiles: 1, filteredFileCount: 1,
          nextCursor: null, nativeMultilineLimited: false, nativeOutputTruncated: false,
        },
      };
    },
    multiGrep(options) { return this.grep(options.patterns[0] ?? ""); },
    scanFiles() { return { ok: true, value: undefined }; },
    getScanProgress() {
      return { ok: true, value: { scannedFilesCount: 1, isScanning: false, isWatcherReady: true, isReady: true, indexVersion: 1 } };
    },
    async waitForScan() { return { ok: true, value: true }; },
    healthCheck() {
      return {
        ok: true,
        value: {
          version: "0.11.0",
          git: { available: true, repositoryFound: false, libgit2Version: "1.9.0" },
          filePicker: { initialized: true, indexedFiles: 1 },
          frecency: { initialized: false },
          queryTracker: { initialized: false },
        },
      };
    },
  };

  const asyncFinder = wrapSyncFinder(sync);
  assert.equal(asyncFinder.isDestroyed, false);
  const files = await asyncFinder.fileSearch("foo");
  assert.equal(files.ok, true);
  if (files.ok) assert.equal(files.value.items[0]?.relativePath, "foo.ts");
  const mixed = await asyncFinder.mixedSearch("foo");
  assert.equal(mixed.ok, true);
  const grep = await asyncFinder.grep("needle");
  assert.equal(grep.ok, true);
  const multi = await asyncFinder.multiGrep({ patterns: ["needle"] });
  assert.equal(multi.ok, true);
  const scan = await asyncFinder.scanFiles();
  assert.equal(scan.ok, true);
  const progress = await asyncFinder.getScanProgress();
  assert.equal(progress.ok, true);
  const waited = await asyncFinder.waitForScan(100);
  assert.deepEqual(waited, { ok: true, value: true });
  const health = await asyncFinder.healthCheck();
  assert.equal(health.ok, true);
  asyncFinder.destroy();
  assert.equal(asyncFinder.isDestroyed, true);
});

test("resolveDaemonBinaryPath prefers METIS_SEARCH_DAEMON_BIN and rejects missing paths", t => {
  const prev = process.env.METIS_SEARCH_DAEMON_BIN;
  t.after(() => {
    if (prev === undefined) delete process.env.METIS_SEARCH_DAEMON_BIN;
    else process.env.METIS_SEARCH_DAEMON_BIN = prev;
  });

  const dir = createTempDir(t, "metis-resolve-bin-");
  const fakeBin = path.join(dir, "metis_search_daemon");
  fs.writeFileSync(fakeBin, "");

  process.env.METIS_SEARCH_DAEMON_BIN = fakeBin;
  assert.equal(resolveDaemonBinaryPath(), fakeBin);

  process.env.METIS_SEARCH_DAEMON_BIN = path.join(dir, "does-not-exist");
  assert.equal(resolveDaemonBinaryPath(), null);
});

test(
  "metis_search_daemon end-to-end via loadSdk: create, scan, fileSearch, mixedSearch, grep, multiGrep, healthCheck, destroy",
  { skip: !daemonBin },
  async t => {
  const prevEnv = process.env.METIS_SEARCH_DAEMON_BIN;
  process.env.METIS_SEARCH_DAEMON_BIN = daemonBin!;
  t.after(() => {
    if (prevEnv === undefined) delete process.env.METIS_SEARCH_DAEMON_BIN;
    else process.env.METIS_SEARCH_DAEMON_BIN = prevEnv;
  });

  const repo = createFixtureRepo(t);
  const dbDir = createTempDir(t, "metis-search-daemon-db-");
  const { FileFinder } = await loadSdk();

  const created = await FileFinder.create({
    basePath: repo,
    frecencyDbPath: path.join(dbDir, "frecency"),
    historyDbPath: path.join(dbDir, "history"),
    enableFsRootScanning: false,
    enableHomeDirScanning: false,
    followSymlinks: false,
  });
  assert.equal(created.ok, true, created.ok ? undefined : created.error);
  const finder = created.value;
  beforeTempDirCleanup(t, async () => {
    if (!finder.isDestroyed) finder.destroy();
    await getSharedDaemonClient(daemonBin!).shutdown();
  });

  const ready = await finder.waitForScan(10_000);
  assert.deepEqual(ready, { ok: true, value: true });

  const progress = await finder.getScanProgress();
  assert.equal(progress.ok, true);
  if (progress.ok) {
    assert.equal(progress.value.isReady, true);
    assert.ok(progress.value.scannedFilesCount >= 11);
    assert.ok(progress.value.indexVersion >= 1);
  }

  // fileSearch
  const files = await finder.fileSearch("helper.ts", { offset: 0, pageSize: 10 });
  assert.equal(files.ok, true);
  if (files.ok) {
    assert.ok(files.value.totalMatched >= 1);
    assert.ok(files.value.items.some(item => item.relativePath.endsWith("src/utils/helper.ts")));
  }

  // Unsupported type: filter parity
  const badType = await finder.fileSearch("type:ts helper");
  assert.equal(badType.ok, false);
  if (!badType.ok) assert.match(badType.error, /Unsupported type:/);

  // mixedSearch
  const mixed = await finder.mixedSearch("utils", { pageSize: 20 });
  assert.equal(mixed.ok, true);
  if (mixed.ok) {
    assert.ok(mixed.value.items.length > 0);
  }

  // grep with context + case-sensitive
  const grep = await finder.grep("NeedleToken", {
    constraints: "docs/**",
    mode: "plain",
    smartCase: false,
    beforeContext: 1,
    afterContext: 1,
    pageSize: 20,
  });
  assert.equal(grep.ok, true);
  if (grep.ok) {
    assert.equal(grep.value.items.length, 1);
    assert.equal(grep.value.items[0]?.relativePath, "docs/guide.md");
    assert.equal(grep.value.items[0]?.lineNumber, 3);
    assert.deepEqual(grep.value.items[0]?.contextBefore, ["Line before match"]);
    assert.deepEqual(grep.value.items[0]?.contextAfter, ["Line after match"]);
  }

  // grep regex fallback + contentPage async pagination
  const page1 = await contentPage(
    finder,
    cursor => searchContent(finder, "paginated_marker", "", { mode: "plain", pageSize: 2, cursor }),
    2,
  );
  assert.equal(page1.result.items.length, 2);
  assert.ok(page1.progress, "expected continuation progress for paginated_marker");
  const page2 = await contentPage(
    finder,
    cursor => searchContent(finder, "paginated_marker", "", { mode: "plain", pageSize: 2, cursor }),
    2,
    page1.progress,
  );
  assert.equal(page2.result.items.length, 2);
  assert.notEqual(page1.result.items[0]?.relativePath, page2.result.items[0]?.relativePath);

  // Stale cursor rejection
  const stale = await finder.grep("paginated_marker", {
    pageSize: 2,
    cursor: { _offset: 1, _indexVersion: page1.result.indexVersion + 999 },
  });
  assert.equal(stale.ok, false);
  if (!stale.ok) assert.match(stale.error, /Content index changed/);

  // multiGrep
  const multi = await finder.multiGrep({ patterns: ["computeGamma", "NeedleToken"], pageSize: 20 });
  assert.equal(multi.ok, true);
  if (multi.ok) {
    assert.equal(multi.value.items.length, 2);
  }
  const lfMulti = await finder.multiGrep({ patterns: ["line1\nline2"] });
  assert.equal(lfMulti.ok, false);

  // scanFiles + healthCheck
  const rescan = await finder.scanFiles();
  assert.equal(rescan.ok, true);

  const health = await finder.healthCheck(repo);
  assert.equal(health.ok, true);
  if (health.ok) {
    assert.equal(health.value.version, "0.11.0");
    assert.equal(health.value.filePicker.initialized, true);
    assert.equal(health.value.frecency.initialized, true);
    assert.equal(health.value.queryTracker.initialized, true);
    assert.equal(health.value.git.available, true);
  }

  // destroy + post-destroy check
  finder.destroy();
  assert.equal(finder.isDestroyed, true);
  const afterDestroy = await finder.fileSearch("main");
  assert.equal(afterDestroy.ok, false);
  if (!afterDestroy.ok) assert.match(afterDestroy.error, /destroyed/);
});

test("metis_search_daemon keeps Node event loop non-blocking during concurrent searches", { skip: !daemonBin }, async t => {
  const repo = createTempDir(t, "metis-search-daemon-load-");
  const lines = Array.from({ length: 200 }, (_, idx) => `const payload_${idx} = "search_benchmark_line_${idx}_abcdef0123456789";`).join("\n");
  for (let i = 0; i < 120; i++) {
    fs.writeFileSync(
      path.join(repo, `file_${String(i).padStart(3, "0")}.ts`),
      `${lines}\nexport const marker_${i} = ${i === 119 ? '"RARE_NEEDLE_AT_TAIL"' : '"common"'};\n`,
    );
  }

  const client = new SearchDaemonClient(daemonBin!, { idleTimeoutMs: 10_000 });
  beforeTempDirCleanup(t, async () => { await client.shutdown(); });

  const created = await client.create({ basePath: repo });
  assert.equal(created.ok, true);
  const finder = created.value;
  beforeTempDirCleanup(t, () => { if (!finder.isDestroyed) finder.destroy(); });

  const waited = await finder.waitForScan(10_000);
  assert.deepEqual(waited, { ok: true, value: true });

  // Measure event-loop responsiveness while running a burst of concurrent daemon operations.
  let ticks = 0;
  let maxGapMs = 0;
  let lastTick = performance.now();
  const timer = setInterval(() => {
    const now = performance.now();
    maxGapMs = Math.max(maxGapMs, now - lastTick);
    lastTick = now;
    ticks++;
  }, 5);

  try {
    const burst = [];
    for (let round = 0; round < 20; round++) {
      burst.push(
        finder.grep("RARE_NEEDLE_AT_TAIL", { mode: "plain", pageSize: 20 }),
        finder.grep("search_benchmark_line_19[0-9]", { mode: "regex", pageSize: 20 }),
        finder.multiGrep({ patterns: ["RARE_NEEDLE_AT_TAIL", "marker_050"], pageSize: 20 }),
        finder.fileSearch("file_119.ts", { pageSize: 10 }),
        finder.mixedSearch("file_0", { pageSize: 10 }),
      );
    }
    const results = await Promise.all(burst);
    for (const res of results) {
      assert.equal(res.ok, true, res.ok ? undefined : res.error);
    }
  } finally {
    clearInterval(timer);
  }

  assert.ok(ticks >= 1, `expected event-loop timer ticks during concurrent searches, got ${ticks}`);
  assert.ok(maxGapMs < 250, `expected non-blocking event loop (max gap ${maxGapMs.toFixed(1)}ms)`);
});

test("SearchDaemonClient shares one daemon, recovers from crash, and shuts down when last finder closes", { skip: !daemonBin }, async t => {
  const repoA = createFixtureRepo(t);
  const repoB = createTempDir(t, "metis-search-daemon-repo-b-");
  fs.writeFileSync(path.join(repoB, "only_b.txt"), "TOKEN_ONLY_IN_B\n");

  const client = new SearchDaemonClient(daemonBin!, { idleTimeoutMs: 10_000 });
  beforeTempDirCleanup(t, async () => { await client.shutdown(); });

  // Lazy spawn: no daemon process before first create.
  assert.equal(client.activeProcessPid(), null);

  const resA = await client.create({ basePath: repoA });
  assert.equal(resA.ok, true);
  const finderA = resA.value;
  const pid1 = client.activeProcessPid();
  assert.ok(pid1 !== null && pidAlive(pid1));

  const resB = await client.create({ basePath: repoB });
  assert.equal(resB.ok, true);
  const finderB = resB.value;
  // Both finders reuse the exact same daemon process.
  assert.equal(client.activeProcessPid(), pid1);

  assert.deepEqual(await finderA.waitForScan(10_000), { ok: true, value: true });
  assert.deepEqual(await finderB.waitForScan(10_000), { ok: true, value: true });

  // Destroying finder A leaves finder B and the shared daemon alive.
  finderA.destroy();
  const grepB = await finderB.grep("TOKEN_ONLY_IN_B");
  assert.equal(grepB.ok, true);
  if (grepB.ok) assert.equal(grepB.value.items.length, 1);

  // Crash the daemon with SIGKILL: finder B becomes destroyed, client recovers automatically.
  process.kill(pid1!, "SIGKILL");
  assert.equal(await waitForPidExit(pid1!), true, "killed daemon should exit");
  assert.equal(await waitUntil(() => finderB.isDestroyed, 2_000), true, "finder owned by crashed daemon should report isDestroyed");
  const afterCrash = await finderB.fileSearch("only_b");
  assert.equal(afterCrash.ok, false);

  // Next create automatically restarts a fresh daemon process.
  const resC = await client.create({ basePath: repoB });
  assert.equal(resC.ok, true, resC.ok ? undefined : resC.error);
  const finderC = resC.value;
  const pid2 = client.activeProcessPid();
  assert.ok(pid2 !== null && pid2 !== pid1 && pidAlive(pid2));
  assert.deepEqual(await finderC.waitForScan(10_000), { ok: true, value: true });
  const grepC = await finderC.grep("TOKEN_ONLY_IN_B");
  assert.equal(grepC.ok, true);

  // Destroying the last active finder shuts down the daemon cleanly.
  finderC.destroy();
  assert.equal(await waitForPidExit(pid2!, 3_000), true, "daemon should exit cleanly after last finder closes");
  assert.equal(await waitUntil(() => client.activeProcessPid() === null, 2_000), true);
});

test("metis_search_daemon exits automatically when idle with no active handles", { skip: !daemonBin }, async t => {
  const client = new SearchDaemonClient(daemonBin!, { idleTimeoutMs: 150 });
  t.after(async () => { await client.shutdown(); });

  // Trigger lazy spawn with a failing create so 0 handles remain active.
  const bad = await client.create({ basePath: path.join(os.tmpdir(), `nonexistent-${Date.now()}-${Math.random()}`) });
  assert.equal(bad.ok, false);

  const pid = client.activeProcessPid();
  if (pid !== null) {
    assert.equal(await waitForPidExit(pid, 3_000), true, "idle daemon should exit after --idle-timeout-ms");
  }
  assert.equal(await waitUntil(() => client.activeProcessPid() === null, 2_000), true);
});

test("daemon client rejects >16 MiB requests locally and falls back to FFI on startup failure", async t => {
  const dir = createTempDir(t, "metis-search-daemon-fallback-");
  const badBin = path.join(dir, process.platform === "win32" ? "broken.exe" : "broken_daemon");
  fs.writeFileSync(badBin, "not-a-valid-binary");

  let fallbackCalls = 0;
  const fallbackStatic = {
    async create() {
      fallbackCalls++;
      return {
        ok: true as const,
        value: wrapSyncFinder({
          isDestroyed: false,
          destroy() {},
          fileSearch: () => ({ ok: true, value: { items: [], totalMatched: 0, totalFiles: 0, topScore: 0 } }),
          mixedSearch: () => ({ ok: true, value: { items: [] } }),
          grep: () => ({ ok: false, error: "unused" }),
          multiGrep: () => ({ ok: false, error: "unused" }),
          scanFiles: () => ({ ok: true, value: undefined }),
          getScanProgress: () => ({
            ok: true,
            value: { scannedFilesCount: 0, isScanning: false, isWatcherReady: true, isReady: true, indexVersion: 1 },
          }),
          waitForScan: async () => ({ ok: true, value: true }),
          healthCheck: () => ({ ok: false, error: "unused" }),
        }),
      };
    },
  };

  const finderStatic = createDaemonFileFinderStatic(badBin, async () => fallbackStatic);
  const first = await finderStatic.create({ basePath: dir });
  assert.equal(first.ok, true);
  assert.equal(isDaemonBinaryFailed(badBin), true);
  const second = await finderStatic.create({ basePath: dir });
  assert.equal(second.ok, true);
  assert.equal(fallbackCalls, 2);

  if (daemonBin) {
    const client = new SearchDaemonClient(daemonBin, { idleTimeoutMs: 5_000 });
    beforeTempDirCleanup(t, async () => { await client.shutdown(); });
    const created = await client.create({ basePath: dir });
    assert.equal(created.ok, true);
    if (created.ok) {
      beforeTempDirCleanup(t, () => created.value.destroy());
      const oversized = "a".repeat(MAX_REQUEST_FRAME_BYTES + 1024);
      const res = await created.value.fileSearch(oversized);
      assert.equal(res.ok, false);
      if (!res.ok) assert.match(res.error, /maximum transport frame size/);

      // Unpaired UTF-16 surrogates must be normalized before JSON serialization instead of hanging.
      const loneSurrogate = await created.value.fileSearch("\ud800");
      assert.equal(loneSurrogate.ok, true);
    }
  }
});

test("late abandoned create cleanup is bounded and drains without explicit shutdown", { skip: process.platform === "win32" }, async t => {
  const dir = createTempDir(t, "metis-search-daemon-late-cleanup-");
  const peerScript = path.join(dir, "fake_peer.mjs");
  const logFile = path.join(dir, "ops.log");
  fs.writeFileSync(
    peerScript,
    `#!${process.execPath}
import fs from "node:fs";
import readline from "node:readline";
const logPath = ${JSON.stringify(logFile)};
let nextHandle = 1;
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", line => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  fs.appendFileSync(logPath, JSON.stringify({ op: req.op, params: req.params }) + "\\n");
  if (req.op === "create") {
    const handle = nextHandle++;
    if (req.params?.basePath?.endsWith("/slow")) {
      setTimeout(() => {
        process.stdout.write(JSON.stringify({ request_id: req.request_id, ok: true, data: { handle } }) + "\\n");
      }, 400);
      return;
    }
    process.stdout.write(JSON.stringify({ request_id: req.request_id, ok: true, data: { handle } }) + "\\n");
    return;
  }
  if (req.op === "files") {
    process.stdout.write(JSON.stringify({
      request_id: req.request_id,
      ok: true,
      data: { items: [], totalMatched: 0, totalFiles: 0, topScore: 0 },
    }) + "\\n");
    return;
  }
  if (req.op === "destroy") {
    // Ack handle 1 promptly; intentionally never ack handle 2 (late abandoned create).
    if (req.params?.handle === 1) {
      process.stdout.write(JSON.stringify({ request_id: req.request_id, ok: true, data: {} }) + "\\n");
    }
    return;
  }
  if (req.op === "shutdown") {
    process.stdout.write(JSON.stringify({ request_id: req.request_id, ok: true, data: {} }) + "\\n");
    process.exit(0);
  }
});
`,
    { mode: 0o755 },
  );

  const client = new SearchDaemonClient(peerScript, {
    idleTimeoutMs: 30_000,
    handshakeTimeoutMs: 250,
    cleanupTimeoutMs: 180,
  });
  beforeTempDirCleanup(t, async () => { await client.shutdown(); });

  const healthy = await client.create({ basePath: `${dir}/ok` });
  assert.equal(healthy.ok, true);
  if (!healthy.ok) return;
  const pid = client.activeProcessPid();
  assert.ok(pid !== null && pidAlive(pid));

  const timedOut = await client.create({ basePath: `${dir}/slow` });
  assert.equal(timedOut.ok, false);

  // Wait for the late create reply to trigger background destroy of handle 2.
  assert.equal(
    await waitUntil(() => fs.existsSync(logFile) && fs.readFileSync(logFile, "utf8").includes('"handle":2'), 2_000),
    true,
    "expected background destroy for late abandoned handle 2",
  );

  // Wait past cleanupTimeoutMs: healthy finder must remain alive and functional.
  await new Promise(resolve => setTimeout(resolve, 260));
  assert.equal(healthy.value.isDestroyed, false);
  const search = await healthy.value.fileSearch("anything");
  assert.equal(search.ok, true);

  // Trigger a second late abandoned handle (3) and close the last foreground handle while cleanup is still pending.
  const timedOut2 = await client.create({ basePath: `${dir}/slow` });
  assert.equal(timedOut2.ok, false);
  assert.equal(
    await waitUntil(() => fs.readFileSync(logFile, "utf8").includes('"handle":3'), 2_000),
    true,
    "expected background destroy for late abandoned handle 3",
  );
  healthy.value.destroy();
  assert.equal(await waitForPidExit(pid, 3_000), true, "peer must exit once last foreground handle closes");
  assert.equal(await waitUntil(() => client.activeProcessPid() === null, 2_000), true);
});

test(
  "metis_search_daemon shared IPC shares one daemon, enforces cache_budget, and deduplicates workspaces",
  { skip: !daemonBin },
  async t => {
    const repo = createFixtureRepo(t);
    const sockDir = createTempDir(t, "metis-search-ipc-");
    const ipcEndpoint = process.platform === "win32"
      ? `\\\\.\\pipe\\metis-search-test-${process.pid}-${Date.now()}`
      : path.join(sockDir, "search.sock");

    const clientA = new SearchDaemonClient(daemonBin!, {
      ipcEndpoint,
      idleTimeoutMs: 400,
      cacheBudgetMb: 32,
    });
    const clientB = new SearchDaemonClient(daemonBin!, {
      ipcEndpoint,
      idleTimeoutMs: 400,
      cacheBudgetMb: 32,
    });
    beforeTempDirCleanup(t, async () => {
      await clientA.shutdown();
      await clientB.shutdown();
    });

    const pingA = await clientA.ping();
    const pingB = await clientB.ping();
    assert.equal(pingA.ok, true);
    assert.equal(pingB.ok, true);
    if (!pingA.ok || !pingB.ok) return;
    assert.equal(pingA.value.pid, pingB.value.pid, "both clients must share one daemon PID");
    assert.equal(pingA.value.cacheBudgetMb, 32);
    const daemonPid = pingA.value.pid;

    const finderA = await clientA.create({ basePath: repo });
    const finderB = await clientB.create({ basePath: repo });
    assert.equal(finderA.ok, true);
    assert.equal(finderB.ok, true);
    if (!finderA.ok || !finderB.ok) return;

    await finderA.value.waitForScan(5_000);
    const pingShared = await clientA.ping();
    assert.equal(pingShared.ok, true);
    if (pingShared.ok) {
      assert.equal(pingShared.value.activeHandles, 2);
      assert.equal(pingShared.value.sharedWorkspaces, 1, "same basePath must deduplicate to one workspace");
    }

    // Destroying A's handle must keep B's handle functional.
    finderA.value.destroy();
    const resB = await finderB.value.fileSearch("helper");
    assert.equal(resB.ok, true);
    if (resB.ok) {
      assert.ok(resB.value.items.some(i => i.relativePath.endsWith("helper.ts")));
    }

    finderB.value.destroy();
    await clientA.shutdown();
    await clientB.shutdown();
    assert.equal(await waitForPidExit(daemonPid, 4_000), true, "shared daemon should exit after idle timeout");
  },
);
