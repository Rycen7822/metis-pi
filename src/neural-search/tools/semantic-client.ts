import { createHash } from "node:crypto";
import { lstatSync, readFileSync, realpathSync, statSync, writeFileSync } from "node:fs";
import net from "node:net";
import path from "node:path";
import { SEMANTIC_EXECUTABLE, SEMANTIC_RUNTIME_PATH } from "../runtime/catalog.mjs";

export const SEMANTIC_RPC_PROTOCOL = 2;
export const MAX_READY_BYTES = 256;
export const MAX_REQUEST_BYTES = 1 << 20;
export const MAX_RESPONSE_BYTES = 34 << 20;
export const WIRE_BYTES = 16 << 20;
export const DIAGNOSTIC_BYTES = 16 << 10;
const HANDSHAKE_TIMEOUT_MS = 250;
const MAX_CURRENT_RECORD_BYTES = 64 * 1024;
const NS_PER_SECOND = 1_000_000_000n;

export const AMBIENT_KEYS = [
  "HOME",
  "METIS_SEMANTIC_RUNTIME_DIR",
  "TREE_SITTER_LANGUAGE_PACK_CACHE_DIR",
  "XDG_CACHE_HOME",
  "TMPDIR",
  "HF_HUB_OFFLINE",
  "HF_TOKEN",
  "HF_ENDPOINT",
  "HF_HOME",
  "HF_HUB_CACHE",
  "TOKENIZERS_PARALLELISM",
  "RAYON_NUM_THREADS",
  "OMP_NUM_THREADS",
] as const;

export const REQUEST_VARIABLE_KEYS = [
  "METIS_SEMANTIC_CACHE_POLICY_REQUEST",
  "METIS_SEMANTIC_CACHE_DIR",
  "METIS_SEMANTIC_CACHE_MAX_BYTES",
  "METIS_SEMANTIC_STAGE_TIMINGS_PATH",
  "METIS_SEMANTIC_RETRIEVAL_TRACE_PATH",
  "METIS_SEMANTIC_CACHE_DIAGNOSTICS_PATH",
  "METIS_SEMANTIC_DIAGNOSTICS_PATH",
] as const;

export type SemanticWireResult = { stdout: string; stderr: string };
export type BinaryIdentity = readonly [bigint, bigint, bigint, bigint, bigint];

export interface SemanticIdentity {
  protocol: number;
  binary: BinaryIdentity;
  environment: Record<string, string | null>;
}

export interface RuntimeTarget {
  binary: string;
  runtimeDir: string;
  treeSitterCache: string | undefined;
}

export interface SemanticRpcParams {
  root: string;
  cwd: string;
  query: string;
  model: string;
  limit: number;
  timeoutSeconds: number;
  policy: string;
  idleTimeoutSeconds: number;
  agentDir: string;
  signal: AbortSignal;
  env?: NodeJS.ProcessEnv;
  euid?: number;
  verifyPeerPid?: (pid: number, euid: number) => boolean;
}

class FrameSizeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "FrameSizeError";
  }
}

export class FrameDecoder {
  private chunks: Buffer[] = [];
  private totalBytes = 0;
  private expectedLen: number | null = null;

  push(chunk: Buffer, maxBytes: number): Buffer | null {
    if (chunk.length > 0) {
      this.chunks.push(chunk);
      this.totalBytes += chunk.length;
    }
    if (this.expectedLen === null) {
      if (this.totalBytes < 4) return null;
      const head = this.peekHeader();
      if (head === 0 || head > maxBytes) {
        throw new FrameSizeError(`invalid semantic service frame size: ${head} (max ${maxBytes})`);
      }
      this.expectedLen = head;
    }
    const needed = 4 + this.expectedLen;
    if (this.totalBytes < needed) return null;
    const combined = this.chunks.length === 1 ? this.chunks[0] : Buffer.concat(this.chunks, this.totalBytes);
    const payload = combined.subarray(4, needed);
    const remaining = combined.subarray(needed);
    this.chunks = remaining.length > 0 ? [Buffer.from(remaining)] : [];
    this.totalBytes = remaining.length;
    this.expectedLen = null;
    return payload;
  }

  private peekHeader(): number {
    if (this.chunks[0].length >= 4) return this.chunks[0].readUInt32LE(0);
    const header = Buffer.allocUnsafe(4);
    let copied = 0;
    for (const part of this.chunks) {
      const take = Math.min(4 - copied, part.length);
      part.copy(header, copied, 0, take);
      copied += take;
      if (copied === 4) break;
    }
    return header.readUInt32LE(0);
  }
}

export function encodeFrame(json: string, maxBytes: number): Buffer {
  const body = Buffer.from(json, "utf8");
  if (body.length === 0 || body.length > maxBytes) {
    throw new FrameSizeError(`semantic service frame exceeds size limit (${body.length} > ${maxBytes})`);
  }
  const frame = Buffer.allocUnsafe(4 + body.length);
  frame.writeUInt32LE(body.length, 0);
  body.copy(frame, 4);
  return frame;
}

export function resolveSocketPaths(env: NodeJS.ProcessEnv, euid: number): { root: string; socket: string } | null {
  const home = env.HOME;
  if (!home) return null;
  try {
    const canonicalHome = realpathSync(home);
    const hash = createHash("sha256").update(Buffer.from(canonicalHome, "utf8")).digest("hex");
    const root = `/tmp/metis-semantic-${euid}-${hash}`;
    return { root, socket: path.join(root, "rpc") };
  } catch {
    return null;
  }
}

export function verifySocketSecurity(root: string, socket: string, euid: number): boolean {
  try {
    const rootStat = lstatSync(root);
    if (!rootStat.isDirectory() || rootStat.uid !== euid || (rootStat.mode & 0o077) !== 0) return false;
    const sockStat = lstatSync(socket);
    if (!sockStat.isSocket() || sockStat.uid !== euid || (sockStat.mode & 0o077) !== 0) return false;
    return true;
  } catch {
    return false;
  }
}

function isExistingDirectory(dirPath: string): boolean {
  try {
    return statSync(dirPath).isDirectory();
  } catch {
    return false;
  }
}

export function resolveRuntimeTarget(env: NodeJS.ProcessEnv, agentDir: string): RuntimeTarget | null {
  if (env.METIS_SEMANTIC_RUNTIME_DIR) {
    const runtimeDir = path.resolve(env.METIS_SEMANTIC_RUNTIME_DIR);
    return {
      binary: path.join(runtimeDir, SEMANTIC_EXECUTABLE),
      runtimeDir,
      treeSitterCache: env.TREE_SITTER_LANGUAGE_PACK_CACHE_DIR,
    };
  }
  const base = path.resolve(agentDir, SEMANTIC_RUNTIME_PATH);
  const currentFile = path.join(base, "current");
  try {
    const st = lstatSync(currentFile);
    if (!st.isFile() || st.size > MAX_CURRENT_RECORD_BYTES) return null;
    const firstLine = readFileSync(currentFile, "utf8").split("\n", 1)[0];
    if (!/^runtime-[a-zA-Z0-9-]+$/.test(firstLine)) return null;
    const runtimeDir = path.join(base, firstLine);
    let treeSitterCache = env.TREE_SITTER_LANGUAGE_PACK_CACHE_DIR;
    const parsersDir = path.join(runtimeDir, "parsers");
    if (!treeSitterCache && isExistingDirectory(parsersDir)) {
      treeSitterCache = parsersDir;
    }
    return { binary: path.join(runtimeDir, SEMANTIC_EXECUTABLE), runtimeDir, treeSitterCache };
  } catch {
    return null;
  }
}

export function readBinaryIdentity(binaryPath: string): BinaryIdentity | null {
  try {
    const st = statSync(binaryPath, { bigint: true });
    if (!st.isFile()) return null;
    let ctimeSec = st.ctimeNs / NS_PER_SECOND;
    let ctimeNsec = st.ctimeNs % NS_PER_SECOND;
    if (ctimeNsec < 0n) {
      ctimeNsec += NS_PER_SECOND;
      ctimeSec -= 1n;
    }
    return [st.dev, st.ino, st.size, ctimeSec, ctimeNsec];
  } catch {
    return null;
  }
}

export function buildIdentity(
  binary: BinaryIdentity,
  env: NodeJS.ProcessEnv,
  runtimeDir: string,
  treeSitterCache: string | undefined,
): SemanticIdentity {
  const environment: Record<string, string | null> = {};
  for (const key of AMBIENT_KEYS) {
    if (key === "METIS_SEMANTIC_RUNTIME_DIR") environment[key] = runtimeDir;
    else if (key === "TREE_SITTER_LANGUAGE_PACK_CACHE_DIR") environment[key] = treeSitterCache ?? null;
    else environment[key] = env[key] ?? null;
  }
  return { protocol: SEMANTIC_RPC_PROTOCOL, binary, environment };
}

export function buildRequestVariables(env: NodeJS.ProcessEnv, cwd: string, policy: string): Record<string, string | null> {
  const vars: Record<string, string | null> = {};
  for (const name of REQUEST_VARIABLE_KEYS) {
    if (name === "METIS_SEMANTIC_CACHE_POLICY_REQUEST") {
      vars[name] = policy;
      continue;
    }
    let value = env[name];
    if (value !== undefined && (name.endsWith("_PATH") || name === "METIS_SEMANTIC_CACHE_DIR") && !path.isAbsolute(value)) {
      value = path.resolve(cwd, value);
    }
    vars[name] = value ?? null;
  }
  return vars;
}

export function buildSearchArgv(
  binary: string,
  root: string,
  query: string,
  model: string,
  limit: number,
  timeoutSeconds: number,
  idleTimeoutSeconds: number,
): string[] {
  return [
    binary,
    "--shared-service",
    "--idle-timeout-seconds", String(idleTimeoutSeconds),
    "--service-timeout-seconds", String(timeoutSeconds),
    "--json", "--explain", "--metis-protocol", "1",
    "--model", model, "-n", String(limit), "--", query, root,
  ];
}

export function serializeSearchRequest(
  identity: SemanticIdentity,
  argv: readonly string[],
  cwd: string,
  variables: Record<string, string | null>,
  timeoutMs: number,
  idleSeconds: number,
): string {
  const binaryJson = `[${identity.binary.map(value => value.toString()).join(",")}]`;
  return `{"command":"search","identity":{"protocol":${identity.protocol},"binary":${binaryJson},`
    + `"environment":${JSON.stringify(identity.environment)}},`
    + `"argv":${JSON.stringify(argv)},"cwd":${JSON.stringify(cwd)},`
    + `"variables":${JSON.stringify(variables)},"timeout_ms":${timeoutMs},"idle_seconds":${idleSeconds}}`;
}

function defaultVerifyPeerPid(pid: number, euid: number): boolean {
  try {
    return statSync(`/proc/${pid}`).uid === euid;
  } catch {
    return false;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function parseReady(payload: Buffer): { protocol: number; pid: number } | null {
  try {
    const parsed: unknown = JSON.parse(payload.toString("utf8"));
    if (!isRecord(parsed)) return null;
    const keys = Object.keys(parsed);
    if (keys.length !== 2 || !("protocol" in parsed) || !("pid" in parsed)) return null;
    const { protocol, pid } = parsed;
    if (protocol !== SEMANTIC_RPC_PROTOCOL) return null;
    if (typeof pid !== "number" || !Number.isSafeInteger(pid) || pid <= 0 || pid > 0xffffffff) return null;
    return { protocol, pid };
  } catch {
    return null;
  }
}

interface DaemonResponse {
  stdout: string;
  stderr: string;
  exit: number;
  service: unknown;
}

function parseResponse(payload: Buffer): DaemonResponse {
  let parsed: unknown;
  try {
    parsed = JSON.parse(payload.toString("utf8"));
  } catch (error) {
    throw new Error("Invalid semantic service JSON response.", { cause: error });
  }
  if (!isRecord(parsed)
    || Object.keys(parsed).length !== 4
    || typeof parsed.stdout !== "string"
    || typeof parsed.stderr !== "string"
    || typeof parsed.exit !== "number"
    || !Number.isInteger(parsed.exit) || parsed.exit < 0 || parsed.exit > 255
    || !("service" in parsed)) {
    throw new Error("Invalid semantic service response shape.");
  }
  return { stdout: parsed.stdout, stderr: parsed.stderr, exit: parsed.exit, service: parsed.service };
}

function truncateDiagnostics(text: string): string {
  if (!text) return "";
  const buf = Buffer.from(text, "utf8");
  const kept = buf.length > DIAGNOSTIC_BYTES ? buf.subarray(0, DIAGNOSTIC_BYTES) : buf;
  return kept.toString("utf8").trim();
}

function shouldFallbackResponse(reply: DaemonResponse): boolean {
  return reply.exit !== 0 && (
    reply.stderr.includes("SERVICE_VERSION_MISMATCH:")
    || reply.stderr.includes("semantic service is draining")
  );
}

/**
 * Attempt a direct Protocol v2 RPC call to the already-running semantic daemon.
 * Returns null whenever the caller should transparently fall back to spawning
 * the CLI (missing socket, unsafe permissions, startup/version mismatch,
 * or transient pre-response disconnect).
 */
export async function trySemanticRpc(params: SemanticRpcParams): Promise<SemanticWireResult | null> {
  params.signal.throwIfAborted();
  const env = params.env ?? process.env;
  const euid = params.euid ?? process.geteuid?.();
  if (euid === undefined) return null;
  const timeoutMs = params.timeoutSeconds * 1000;
  if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0 || timeoutMs > 3_600_000) return null;
  if (!Number.isSafeInteger(params.idleTimeoutSeconds) || params.idleTimeoutSeconds < 1 || params.idleTimeoutSeconds > 86_400) {
    return null;
  }
  const absCwd = path.resolve(params.cwd);
  const paths = resolveSocketPaths(env, euid);
  if (!paths || !verifySocketSecurity(paths.root, paths.socket, euid)) return null;
  const target = resolveRuntimeTarget(env, params.agentDir);
  if (!target) return null;
  const binaryId = readBinaryIdentity(target.binary);
  if (!binaryId) return null;
  const identity = buildIdentity(binaryId, env, target.runtimeDir, target.treeSitterCache);
  const argv = buildSearchArgv(
    target.binary, params.root, params.query, params.model, params.limit,
    params.timeoutSeconds, params.idleTimeoutSeconds,
  );
  const variables = buildRequestVariables(env, absCwd, params.policy);
  let requestFrame: Buffer;
  try {
    const json = serializeSearchRequest(identity, argv, absCwd, variables, timeoutMs, params.idleTimeoutSeconds);
    requestFrame = encodeFrame(json, MAX_REQUEST_BYTES);
  } catch {
    return null;
  }
  const verifyPeer = params.verifyPeerPid ?? defaultVerifyPeerPid;
  const serviceInfoPath = env.METIS_SEMANTIC_SERVICE_INFO_PATH;
  const responseTimeoutMs = (params.timeoutSeconds + 5) * 1000;

  return new Promise<SemanticWireResult | null>((resolve, reject) => {
    const socket = net.createConnection(paths.socket);
    const decoder = new FrameDecoder();
    let stage: "ready" | "response" = "ready";
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;

    const cleanup = (): void => {
      if (timer !== undefined) {
        clearTimeout(timer);
        timer = undefined;
      }
      params.signal.removeEventListener("abort", onAbort);
    };

    const settleResolve = (value: SemanticWireResult | null): void => {
      if (settled) return;
      settled = true;
      cleanup();
      socket.destroy();
      resolve(value);
    };

    const settleReject = (reason: unknown): void => {
      if (settled) return;
      settled = true;
      cleanup();
      socket.destroy();
      reject(reason);
    };

    const onAbort = (): void => settleReject(params.signal.reason);
    params.signal.addEventListener("abort", onAbort, { once: true });
    if (params.signal.aborted) {
      onAbort();
      return;
    }

    timer = setTimeout(() => settleResolve(null), HANDSHAKE_TIMEOUT_MS);

    socket.on("error", () => {
      if (params.signal.aborted) settleReject(params.signal.reason);
      else settleResolve(null);
    });

    socket.on("close", () => {
      if (settled) return;
      if (params.signal.aborted) settleReject(params.signal.reason);
      else settleResolve(null);
    });

    socket.on("data", (chunk: Buffer) => {
      if (settled) return;
      if (stage === "ready") {
        let readyPayload: Buffer | null;
        try {
          readyPayload = decoder.push(chunk, MAX_READY_BYTES);
        } catch {
          settleResolve(null);
          return;
        }
        if (readyPayload === null) return;
        const hello = parseReady(readyPayload);
        if (!hello || !verifyPeer(hello.pid, euid)) {
          settleResolve(null);
          return;
        }
        stage = "response";
        if (timer !== undefined) clearTimeout(timer);
        timer = setTimeout(() => {
          settleReject(new Error(`Semantic service response timed out after ${params.timeoutSeconds}s; no partial results returned.`));
        }, responseTimeoutMs);
        socket.write(requestFrame);
        return;
      }

      let responsePayload: Buffer | null;
      try {
        responsePayload = decoder.push(chunk, MAX_RESPONSE_BYTES);
      } catch (error) {
        settleReject(error);
        return;
      }
      if (responsePayload === null) return;

      let reply: DaemonResponse;
      try {
        reply = parseResponse(responsePayload);
      } catch (error) {
        settleReject(error);
        return;
      }
      if (shouldFallbackResponse(reply)) {
        settleResolve(null);
        return;
      }
      if (Buffer.byteLength(reply.stdout, "utf8") > WIRE_BYTES) {
        settleReject(new Error(
          "Semantic CLI JSON exceeds the16MiB transport limit; reduce result limit or scope. No partial JSON returned.",
        ));
        return;
      }
      if (serviceInfoPath) {
        try {
          writeFileSync(path.resolve(absCwd, serviceInfoPath), `${JSON.stringify(reply.service)}\n`);
        } catch (error) {
          settleReject(error);
          return;
        }
      }
      const stderr = truncateDiagnostics(reply.stderr);
      if (reply.exit !== 0) {
        settleReject(new Error(`Semantic CLI failed (${reply.exit}): ${stderr || "no diagnostic"}`));
        return;
      }
      settleResolve({ stdout: reply.stdout, stderr });
    });
  });
}

export async function runSemanticRpcWithFallback(
  params: SemanticRpcParams,
  fallback: () => Promise<SemanticWireResult>,
): Promise<SemanticWireResult> {
  params.signal.throwIfAborted();
  const direct = await trySemanticRpc(params);
  if (direct !== null) return direct;
  params.signal.throwIfAborted();
  return fallback();
}
