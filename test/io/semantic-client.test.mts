import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  AMBIENT_KEYS,
  DIAGNOSTIC_BYTES,
  encodeFrame,
  FrameDecoder,
  MAX_REQUEST_BYTES,
  MAX_RESPONSE_BYTES,
  REQUEST_VARIABLE_KEYS,
  SEMANTIC_RPC_PROTOCOL,
  WIRE_BYTES,
  buildIdentity,
  buildRequestVariables,
  buildSearchArgv,
  readBinaryIdentity,
  resolveRuntimeTarget,
  resolveSocketPaths,
  runSemanticRpcWithFallback,
  serializeSearchRequest,
  trySemanticRpc,
  verifySocketSecurity,
  type SemanticRpcParams,
} from "../../src/neural-search/tools/semantic-client.ts";

const linuxX64 = process.platform === "linux" && process.arch === "x64";

function createTempDir(t: test.TestContext, prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function createFakeRuntime(t: test.TestContext): { runtimeDir: string; binary: string } {
  const runtimeDir = createTempDir(t, "metis-uds-runtime-");
  const binDir = path.join(runtimeDir, "bin");
  fs.mkdirSync(binDir, { recursive: true });
  const binary = path.join(binDir, "metis_semantic");
  fs.writeFileSync(binary, "fake-semantic-binary");
  return { runtimeDir, binary };
}

async function createMockDaemon(
  t: test.TestContext,
  handler: (socket: net.Socket) => void,
): Promise<{ home: string; root: string; socketPath: string; server: net.Server }> {
  const euid = process.geteuid!();
  const home = createTempDir(t, "metis-uds-home-");
  const paths = resolveSocketPaths({ HOME: home }, euid);
  assert.ok(paths);
  fs.mkdirSync(paths.root, { mode: 0o700 });
  t.after(() => fs.rmSync(paths.root, { recursive: true, force: true }));
  const server = net.createServer(handler);
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(paths.socket, () => {
      fs.chmodSync(paths.socket, 0o600);
      resolve();
    });
  });
  t.after(async () => {
    server.close();
  });
  return { home, root: paths.root, socketPath: paths.socket, server };
}

function baseParams(
  home: string,
  runtimeDir: string,
  overrides: Partial<SemanticRpcParams> = {},
): SemanticRpcParams {
  const env: NodeJS.ProcessEnv = {
    HOME: home,
    METIS_SEMANTIC_RUNTIME_DIR: runtimeDir,
    HF_HUB_OFFLINE: "1",
    ...(overrides.env ?? {}),
  };
  return {
    root: home,
    cwd: home,
    query: "find auth handler",
    model: "auto",
    limit: 5,
    timeoutSeconds: 30,
    policy: JSON.stringify({ budget_mib: 512, source: "/tmp/metis.toml", stamp: null }),
    idleTimeoutSeconds: 300,
    agentDir: home,
    signal: new AbortController().signal,
    ...overrides,
    env,
  };
}

test("FrameDecoder handles split headers, split payloads, coalesced frames, and size caps", () => {
  const frameA = encodeFrame('{"a":1}', MAX_REQUEST_BYTES);
  const frameB = encodeFrame('{"b":"hello"}', MAX_REQUEST_BYTES);
  assert.equal(frameA.readUInt32LE(0), 7);

  const decoder = new FrameDecoder();
  // Feed header byte by byte and payload in chunks.
  for (let i = 0; i < frameA.length - 1; i++) {
    assert.equal(decoder.push(frameA.subarray(i, i + 1), 1024), null);
  }
  const outA = decoder.push(Buffer.concat([frameA.subarray(frameA.length - 1), frameB]), 1024);
  assert.equal(outA?.toString("utf8"), '{"a":1}');
  const outB = decoder.push(Buffer.alloc(0), 1024);
  assert.equal(outB?.toString("utf8"), '{"b":"hello"}');

  // Zero-length header must fail immediately.
  const zero = Buffer.alloc(4);
  zero.writeUInt32LE(0, 0);
  assert.throws(() => new FrameDecoder().push(zero, 1024), /invalid semantic service frame size/);

  // Oversized header must fail immediately without buffering payload.
  const huge = Buffer.alloc(4);
  huge.writeUInt32LE(MAX_RESPONSE_BYTES + 1, 0);
  assert.throws(() => new FrameDecoder().push(huge, MAX_RESPONSE_BYTES), /invalid semantic service frame size/);

  // encodeFrame rejects empty and > maxBytes payloads.
  assert.throws(() => encodeFrame("", 1024), /exceeds size limit/);
  assert.throws(() => encodeFrame("12345", 4), /exceeds size limit/);
});

test("identity, variables, runtime resolution, and 64-bit BigInt serialization match Protocol v2", t => {
  const agentDir = createTempDir(t, "metis-uds-agent-");
  const base = path.join(agentDir, "metis/neural-search/semantic/linux-x64");
  const rtDir = path.join(base, "runtime-Test123");
  fs.mkdirSync(path.join(rtDir, "bin"), { recursive: true });
  fs.mkdirSync(path.join(rtDir, "parsers"), { recursive: true });
  const binPath = path.join(rtDir, "bin", "metis_semantic");
  fs.writeFileSync(binPath, "elf-placeholder");
  fs.writeFileSync(path.join(base, "current"), "runtime-Test123\n");

  const resolved = resolveRuntimeTarget({ HOME: agentDir }, agentDir);
  assert.deepEqual(resolved, {
    binary: binPath,
    runtimeDir: rtDir,
    treeSitterCache: path.join(rtDir, "parsers"),
  });

  // Explicit TREE_SITTER_LANGUAGE_PACK_CACHE_DIR overrides parsers dir.
  const explicitTs = resolveRuntimeTarget(
    { HOME: agentDir, TREE_SITTER_LANGUAGE_PACK_CACHE_DIR: "/custom/parsers" },
    agentDir,
  );
  assert.equal(explicitTs?.treeSitterCache, "/custom/parsers");

  // Invalid current pointer returns null (triggers CLI fallback).
  fs.writeFileSync(path.join(base, "current"), "../../escape\n");
  assert.equal(resolveRuntimeTarget({ HOME: agentDir }, agentDir), null);

  // readBinaryIdentity matches statSync BigInt fields exactly.
  const st = fs.statSync(binPath, { bigint: true });
  const binId = readBinaryIdentity(binPath);
  assert.ok(binId);
  assert.equal(binId[0], st.dev);
  assert.equal(binId[1], st.ino);
  assert.equal(binId[2], st.size);
  assert.equal(binId[3] * 1_000_000_000n + binId[4], st.ctimeNs);
  assert.ok(binId[4] >= 0n && binId[4] < 1_000_000_000n);

  // buildIdentity includes every AMBIENT key with null for unset vars.
  const id = buildIdentity(
    [1n, 18446744073709551615n, 42n, 1700000000n, 987654321n],
    { HOME: "/home/test", HF_HUB_OFFLINE: "1", TMPDIR: "" },
    rtDir,
    undefined,
  );
  assert.equal(id.protocol, SEMANTIC_RPC_PROTOCOL);
  assert.deepEqual(Object.keys(id.environment), [...AMBIENT_KEYS]);
  assert.equal(id.environment.HOME, "/home/test");
  assert.equal(id.environment.METIS_SEMANTIC_RUNTIME_DIR, rtDir);
  assert.equal(id.environment.TREE_SITTER_LANGUAGE_PACK_CACHE_DIR, null);
  assert.equal(id.environment.HF_HUB_OFFLINE, "1");
  assert.equal(id.environment.TMPDIR, "");
  assert.equal(id.environment.HF_TOKEN, null);

  // buildRequestVariables resolves relative *_PATH and METIS_SEMANTIC_CACHE_DIR against cwd.
  const vars = buildRequestVariables(
    { METIS_SEMANTIC_CACHE_DIR: "rel-cache", METIS_SEMANTIC_DIAGNOSTICS_PATH: "diag.json", METIS_SEMANTIC_CACHE_MAX_BYTES: "1024" },
    "/work/proj",
    '{"budget_mib":512}',
  );
  assert.deepEqual(Object.keys(vars), [...REQUEST_VARIABLE_KEYS]);
  assert.equal(vars.METIS_SEMANTIC_CACHE_POLICY_REQUEST, '{"budget_mib":512}');
  assert.equal(vars.METIS_SEMANTIC_CACHE_DIR, path.resolve("/work/proj", "rel-cache"));
  assert.equal(vars.METIS_SEMANTIC_DIAGNOSTICS_PATH, path.resolve("/work/proj", "diag.json"));
  assert.equal(vars.METIS_SEMANTIC_CACHE_MAX_BYTES, "1024");
  assert.equal(vars.METIS_SEMANTIC_RETRIEVAL_TRACE_PATH, null);

  // serializeSearchRequest preserves exact 64-bit u64 values beyond MAX_SAFE_INTEGER.
  const argv = buildSearchArgv(binPath, "/work/proj", "q", "code", 10, 60, 300);
  const raw = serializeSearchRequest(id, argv, "/work/proj", vars, 60_000, 300);
  assert.match(raw, /"binary":\[1,18446744073709551615,42,1700000000,987654321\]/);
  const parsed = JSON.parse(raw) as Record<string, unknown>;
  assert.equal(parsed.command, "search");
  assert.equal(parsed.cwd, "/work/proj");
  assert.equal(parsed.timeout_ms, 60_000);
  assert.equal(parsed.idle_seconds, 300);
});

test("verifySocketSecurity enforces directory/socket type, uid, and 0700/0600 permissions", { skip: !linuxX64 }, async t => {
  const euid = process.geteuid!();
  const { home, root, socketPath } = await createMockDaemon(t, socket => socket.destroy());

  // Symlinked HOME resolves to the same socket path.
  const linkHome = path.join(createTempDir(t, "metis-uds-link-"), "home-link");
  fs.symlinkSync(home, linkHome);
  assert.deepEqual(resolveSocketPaths({ HOME: linkHome }, euid), { root, socket: socketPath });

  // Valid dir 0700 + socket 0600 passes.
  assert.equal(verifySocketSecurity(root, socketPath, euid), true);

  // Wrong euid rejected.
  assert.equal(verifySocketSecurity(root, socketPath, euid + 1), false);

  // Permissive socket mode rejected.
  fs.chmodSync(socketPath, 0o644);
  assert.equal(verifySocketSecurity(root, socketPath, euid), false);
  fs.chmodSync(socketPath, 0o600);

  // Permissive dir mode rejected.
  fs.chmodSync(root, 0o755);
  assert.equal(verifySocketSecurity(root, socketPath, euid), false);
  fs.chmodSync(root, 0o700);

  // Symlinked socket rejected.
  const fakeLink = path.join(root, "rpc-link");
  fs.symlinkSync(socketPath, fakeLink);
  assert.equal(verifySocketSecurity(root, fakeLink, euid), false);
});

test("direct UDS RPC completes handshake, search, diagnostics truncation, and METIS_SEMANTIC_SERVICE_INFO_PATH", { skip: !linuxX64 }, async t => {
  const { runtimeDir, binary } = createFakeRuntime(t);
  let received: Record<string, unknown> | undefined;
  const bigDiag = "x".repeat(DIAGNOSTIC_BYTES + 500) + "\n";
  const expectedStdout = JSON.stringify({ protocol: 1, results: [] }) + "\n";

  const { home } = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      const payload = decoder.push(chunk, MAX_REQUEST_BYTES);
      if (!payload) return;
      received = JSON.parse(payload.toString("utf8")) as Record<string, unknown>;
      const response = {
        stdout: expectedStdout,
        stderr: bigDiag,
        exit: 0,
        service: { pid: process.pid, execution_ms: 1.25 },
      };
      socket.end(encodeFrame(JSON.stringify(response), MAX_RESPONSE_BYTES));
    });
  });

  const infoFile = "service-info.json";
  const result = await trySemanticRpc(baseParams(home, runtimeDir, {
    env: { METIS_SEMANTIC_SERVICE_INFO_PATH: infoFile },
  }));
  assert.ok(result);
  assert.equal(result.stdout, expectedStdout);
  assert.equal(Buffer.byteLength(result.stderr, "utf8"), DIAGNOSTIC_BYTES);
  assert.ok(received);
  assert.equal(received.command, "search");
  assert.equal((received.argv as string[])[0], binary);
  assert.equal(received.timeout_ms, 30_000);
  assert.equal(received.idle_seconds, 300);

  const writtenInfo = JSON.parse(fs.readFileSync(path.join(home, infoFile), "utf8")) as { pid: number };
  assert.equal(writtenInfo.pid, process.pid);
});

test("falls back transparently on missing socket, unsafe permissions, mismatch, draining, and disconnect", { skip: !linuxX64 }, async t => {
  const { runtimeDir } = createFakeRuntime(t);

  // 1. Missing socket -> fallback.
  const emptyHome = createTempDir(t, "metis-uds-missing-");
  let fallbackCalls = 0;
  const fallbackResult = await runSemanticRpcWithFallback(baseParams(emptyHome, runtimeDir), async () => {
    fallbackCalls += 1;
    return { stdout: "from-cli", stderr: "" };
  });
  assert.equal(fallbackCalls, 1);
  assert.equal(fallbackResult.stdout, "from-cli");

  // 2. Unsafe dir permissions -> never connects, falls back.
  let connected = false;
  const unsafe = await createMockDaemon(t, socket => {
    connected = true;
    socket.destroy();
  });
  fs.chmodSync(unsafe.root, 0o755);
  assert.equal(await trySemanticRpc(baseParams(unsafe.home, runtimeDir)), null);
  assert.equal(connected, false);
  fs.chmodSync(unsafe.root, 0o700);

  // 3. Protocol mismatch in Ready -> fallback.
  const badProto = await createMockDaemon(t, socket => {
    socket.end(encodeFrame(JSON.stringify({ protocol: 1, pid: process.pid }), 256));
  });
  assert.equal(await trySemanticRpc(baseParams(badProto.home, runtimeDir)), null);

  // 4. Peer PID verification failure -> fallback.
  const badPeer = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
  });
  assert.equal(await trySemanticRpc(baseParams(badPeer.home, runtimeDir, { verifyPeerPid: () => false })), null);

  // 5. SERVICE_VERSION_MISMATCH reply -> fallback.
  const mismatch = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (!decoder.push(chunk, MAX_REQUEST_BYTES)) return;
      socket.end(encodeFrame(JSON.stringify({
        stdout: "",
        stderr: "semantic: SERVICE_VERSION_MISMATCH: drain before changing runtime\n",
        exit: 2,
        service: null,
      }), MAX_RESPONSE_BYTES));
    });
  });
  assert.equal(await trySemanticRpc(baseParams(mismatch.home, runtimeDir)), null);

  // 6. Draining reply -> fallback.
  const draining = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (!decoder.push(chunk, MAX_REQUEST_BYTES)) return;
      socket.end(encodeFrame(JSON.stringify({
        stdout: "",
        stderr: "semantic: semantic service is draining; retry after shutdown\n",
        exit: 2,
        service: null,
      }), MAX_RESPONSE_BYTES));
    });
  });
  assert.equal(await trySemanticRpc(baseParams(draining.home, runtimeDir)), null);

  // 7. Transient disconnect before response -> fallback.
  const drop = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (decoder.push(chunk, MAX_REQUEST_BYTES)) socket.destroy();
    });
  });
  assert.equal(await trySemanticRpc(baseParams(drop.home, runtimeDir)), null);
});

test("real daemon errors and wire-size caps reject directly without fallback", { skip: !linuxX64 }, async t => {
  const { runtimeDir } = createFakeRuntime(t);

  // 1. Non-mismatch CLI error rejects directly.
  const cliError = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (!decoder.push(chunk, MAX_REQUEST_BYTES)) return;
      socket.end(encodeFrame(JSON.stringify({
        stdout: "",
        stderr: "semantic: INVALID_POLICY: bad budget\n",
        exit: 2,
        service: null,
      }), MAX_RESPONSE_BYTES));
    });
  });
  let calledFallback = false;
  await assert.rejects(
    runSemanticRpcWithFallback(baseParams(cliError.home, runtimeDir), async () => {
      calledFallback = true;
      return { stdout: "", stderr: "" };
    }),
    /Semantic CLI failed \(2\): semantic: INVALID_POLICY: bad budget/,
  );
  assert.equal(calledFallback, false);

  // 2. Response frame header > MAX_RESPONSE_BYTES (34 MiB) rejects immediately.
  const hugeHeader = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (!decoder.push(chunk, MAX_REQUEST_BYTES)) return;
      const header = Buffer.alloc(4);
      header.writeUInt32LE(MAX_RESPONSE_BYTES + 1, 0);
      socket.write(header);
    });
  });
  await assert.rejects(
    trySemanticRpc(baseParams(hugeHeader.home, runtimeDir)),
    /invalid semantic service frame size/,
  );

  // 3. Response stdout > WIRE_BYTES (16 MiB) rejects with exact transport error.
  const hugeStdout = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (!decoder.push(chunk, MAX_REQUEST_BYTES)) return;
      socket.end(encodeFrame(JSON.stringify({
        stdout: "a".repeat(WIRE_BYTES + 1),
        stderr: "",
        exit: 0,
        service: null,
      }), MAX_RESPONSE_BYTES));
    });
  });
  await assert.rejects(
    trySemanticRpc(baseParams(hugeStdout.home, runtimeDir)),
    /exceeds the16MiB transport limit/,
  );
});

test("AbortSignal destroys socket immediately to cancel daemon work and rejects with signal.reason", { skip: !linuxX64 }, async t => {
  const { runtimeDir } = createFakeRuntime(t);

  // Pre-aborted signal rejects before connecting.
  const preAborted = new AbortController();
  const preReason = new Error("already aborted");
  preAborted.abort(preReason);
  await assert.rejects(
    trySemanticRpc(baseParams(runtimeDir, runtimeDir, { signal: preAborted.signal })),
    err => err === preReason,
  );

  // Mid-flight abort closes UDS immediately and notifies peer.
  let resolveReceived!: () => void;
  const requestReceived = new Promise<void>(resolve => { resolveReceived = resolve; });
  let resolvePeerClosed!: () => void;
  const peerClosed = new Promise<void>(resolve => { resolvePeerClosed = resolve; });

  const { home } = await createMockDaemon(t, socket => {
    socket.write(encodeFrame(JSON.stringify({ protocol: 2, pid: process.pid }), 256));
    const decoder = new FrameDecoder();
    socket.on("data", (chunk: Buffer) => {
      if (decoder.push(chunk, MAX_REQUEST_BYTES)) resolveReceived();
    });
    socket.once("close", () => resolvePeerClosed());
  });

  const controller = new AbortController();
  const cancelReason = new Error("user cancelled search");
  const pending = runSemanticRpcWithFallback(
    baseParams(home, runtimeDir, { signal: controller.signal }),
    async () => {
      throw new Error("fallback must not run after abort");
    },
  );
  await requestReceived;
  controller.abort(cancelReason);
  await assert.rejects(pending, err => err === cancelReason);
  await peerClosed;
});

function discoverInstalledAgentDir(): string | null {
  if (!linuxX64) return null;
  const agentDir = process.env.METIS_SEMANTIC_AGENT_DIR
    ?? process.env.PI_CODING_AGENT_DIR
    ?? path.join(os.homedir(), ".pi", "agent");
  const base = path.join(agentDir, "metis", "neural-search", "semantic", "linux-x64");
  const currentFile = path.join(base, "current");
  if (!fs.existsSync(currentFile)) return null;
  const version = fs.readFileSync(currentFile, "utf8").trim();
  const rtDir = path.join(base, version);
  return fs.existsSync(path.join(rtDir, "bin", "metis_semantic")) ? agentDir : null;
}

function discoverInstalledRuntime(): string | null {
  if (!linuxX64) return null;
  if (process.env.METIS_SEMANTIC_RUNTIME_DIR) {
    const dir = path.resolve(process.env.METIS_SEMANTIC_RUNTIME_DIR);
    if (fs.existsSync(path.join(dir, "bin", "metis_semantic"))) return dir;
  }
  const agentDir = discoverInstalledAgentDir();
  if (!agentDir) return null;
  const base = path.join(agentDir, "metis", "neural-search", "semantic", "linux-x64");
  const version = fs.readFileSync(path.join(base, "current"), "utf8").trim();
  return path.join(base, version);
}

test("integration: direct Node UDS matches live semantic daemon CLI output byte-for-byte", { skip: !discoverInstalledRuntime() }, async t => {
  const runtimeDir = discoverInstalledRuntime()!;
  const binary = path.join(runtimeDir, "bin", "metis_semantic");
  const home = createTempDir(t, "metis-uds-live-home-");
  const corpus = createTempDir(t, "metis-uds-live-corpus-");
  fs.writeFileSync(path.join(corpus, "auth.ts"), [
    "export function verifyJwtSessionToken(token: string, secret: string): boolean {",
    "  return token.length > 0 && secret.length > 0;",
    "}",
  ].join("\n"));
  fs.writeFileSync(path.join(corpus, "math.ts"), "export const add = (a: number, b: number) => a + b;\n");

  const env: NodeJS.ProcessEnv = {
    ...process.env,
    HOME: home,
    METIS_SEMANTIC_RUNTIME_DIR: runtimeDir,
    HF_HUB_OFFLINE: "1",
  };
  if (!env.TREE_SITTER_LANGUAGE_PACK_CACHE_DIR && fs.existsSync(path.join(runtimeDir, "parsers"))) {
    env.TREE_SITTER_LANGUAGE_PACK_CACHE_DIR = path.join(runtimeDir, "parsers");
  }
  const euid = process.geteuid!();
  const sockPaths = resolveSocketPaths(env, euid);
  assert.ok(sockPaths);
  t.after(() => {
    spawnSync(binary, ["--service-control", "stop"], { env, encoding: "utf8", timeout: 5000 });
    fs.rmSync(sockPaths.root, { recursive: true, force: true });
  });

  const policy = JSON.stringify({ budget_mib: 256, source: path.join(home, "metis.toml"), stamp: null });
  const cliArgs = [
    "--shared-service", "--idle-timeout-seconds", "30", "--service-timeout-seconds", "60",
    "--json", "--explain", "--metis-protocol", "1", "--model", "code", "-n", "5", "--",
    "verify jwt session token", corpus,
  ];
  const cli = spawnSync(binary, cliArgs, {
    cwd: corpus,
    env: { ...env, METIS_SEMANTIC_CACHE_POLICY_REQUEST: policy },
    encoding: "utf8",
    timeout: 60_000,
  });
  assert.equal(cli.status, 0, `CLI failed: ${cli.stderr}`);

  const direct = await trySemanticRpc({
    root: corpus,
    cwd: corpus,
    query: "verify jwt session token",
    model: "code",
    limit: 5,
    timeoutSeconds: 60,
    policy,
    idleTimeoutSeconds: 30,
    agentDir: home,
    signal: new AbortController().signal,
    env,
  });
  assert.ok(direct !== null, "expected direct UDS hit against live semantic daemon");
  assert.equal(direct.stdout, cli.stdout);
  const parsed = JSON.parse(direct.stdout) as { protocol: number; results: Array<{ path: string }> };
  assert.equal(parsed.protocol, 1);
  assert.ok(parsed.results.length >= 1);
  assert.match(parsed.results[0].path, /auth\.ts$/);
});

test("integration: default launcher path (unset METIS_SEMANTIC_RUNTIME_DIR) matches live daemon identity", {
  skip: !discoverInstalledAgentDir(),
}, async t => {
  const agentDir = discoverInstalledAgentDir()!;
  const launcher = fileURLToPath(new URL("../../src/neural-search/assets/semantic/linux-x64/bin/metis_semantic", import.meta.url));
  const home = createTempDir(t, "metis-uds-launcher-home-");
  const corpus = createTempDir(t, "metis-uds-launcher-corpus-");
  fs.writeFileSync(path.join(corpus, "router.ts"), "export function dispatchHttpRequest(url: string) { return url.trim(); }\n");

  const env: NodeJS.ProcessEnv = { ...process.env, HOME: home, HF_HUB_OFFLINE: "1" };
  delete env.METIS_SEMANTIC_RUNTIME_DIR;
  delete env.TREE_SITTER_LANGUAGE_PACK_CACHE_DIR;

  const euid = process.geteuid!();
  const sockPaths = resolveSocketPaths(env, euid);
  assert.ok(sockPaths);
  t.after(() => {
    spawnSync(launcher, ["--service-control", "stop"], {
      env: { ...env, METIS_SEMANTIC_AGENT_DIR: agentDir },
      encoding: "utf8",
      timeout: 5000,
    });
    fs.rmSync(sockPaths.root, { recursive: true, force: true });
  });

  const policy = JSON.stringify({ budget_mib: 256, source: path.join(home, "metis.toml"), stamp: null });
  const cli = spawnSync(launcher, [
    "--shared-service", "--idle-timeout-seconds", "30", "--service-timeout-seconds", "60",
    "--json", "--explain", "--metis-protocol", "1", "--model", "code", "-n", "5", "--",
    "dispatch http request", corpus,
  ], {
    cwd: corpus,
    env: { ...env, METIS_SEMANTIC_AGENT_DIR: agentDir, METIS_SEMANTIC_CACHE_POLICY_REQUEST: policy },
    encoding: "utf8",
    timeout: 60_000,
  });
  assert.equal(cli.status, 0, `launcher CLI failed: ${cli.stderr}`);

  const direct = await trySemanticRpc({
    root: corpus,
    cwd: corpus,
    query: "dispatch http request",
    model: "code",
    limit: 5,
    timeoutSeconds: 60,
    policy,
    idleTimeoutSeconds: 30,
    agentDir,
    signal: new AbortController().signal,
    env,
  });
  assert.ok(direct !== null, "expected direct UDS hit for default launcher identity");
  assert.equal(direct.stdout, cli.stdout);
});
