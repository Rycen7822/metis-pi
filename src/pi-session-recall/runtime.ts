import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { lstat, realpath } from "node:fs/promises";
import { isAbsolute, join, resolve, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveNativeBinary } from "../native-bin/resolve.mjs";
import { Type, type Static } from "typebox";
import { Check } from "typebox/value";
import { isMetisConfigTable, metisConfigPath, readMetisConfig, readOptionalConfigFile } from "../configuration/store.ts";
import { readJSON, selectedRuntime, SEMANTIC_RUNTIME_PATH } from "../neural-search/runtime/catalog.mjs";

export const recallScope = Type.Union([
  Type.Object({ kind: Type.Literal("all") }, { additionalProperties: false }),
  Type.Object({ kind: Type.Literal("project") }, { additionalProperties: false }),
  Type.Object({ kind: Type.Literal("session"), sessionPath: Type.String({ minLength: 1 }) }, { additionalProperties: false }),
  Type.Object({
    kind: Type.Literal("branch"), sessionPath: Type.String({ minLength: 1 }), leafId: Type.String({ minLength: 1 }),
  }, { additionalProperties: false }),
]);

type RecallScope = Static<typeof recallScope>;
interface LocalReranker {
  blinkDir: string;
  modelDir: string;
  threads?: number;
}
type NativeScope =
  | { kind: "all" }
  | { kind: "project"; cwd: string }
  | { kind: "session"; path: string }
  | { kind: "branch"; path: string; leaf: string };
type Operation =
  | { type: "refresh" }
  | { type: "maintain"; config: { file: string; sha256: string | null } }
  | { type: "search"; scope: NativeScope; query: string; refreshMillis: number };

const count = Type.Integer({ minimum: 0 });
const response = Type.Object({
  protocol: Type.Literal(1),
  coverage: Type.Object({
    indexedSources: count, pendingSources: count, incompleteSources: count, complete: Type.Boolean(),
  }),
  results: Type.Union([Type.Null(), Type.Object({
    engine: Type.Union([Type.Literal("exact"), Type.Literal("hnsw")]),
    staleCandidates: count,
    sessions: Type.Array(Type.Object({
      sessionPath: Type.String(), sessionId: Type.String(),
      hits: Type.Array(Type.Object({
        entryId: Type.String(),
        parentId: Type.Union([Type.String(), Type.Null()]),
        role: Type.Union([Type.Literal("user"), Type.Literal("assistant")]),
        text: Type.String(),
        score: Type.Number(),
      }), { maxItems: 3 }),
    }), { maxItems: 10 }),
  })]),
  reason: Type.Union([Type.String(), Type.Null()]),
  enhanced: Type.Optional(Type.Object({
    evidence: Type.String(), matchCount: Type.Integer({ minimum: 0, maximum: 10 }),
    outputTokens: Type.Integer({ minimum: 0, maximum: 2048 }), outputCap: Type.Integer({ minimum: 0, maximum: 2048 }),
  })),
  enhancedReason: Type.Optional(Type.String()),
});
type RecallResponse = Static<typeof response>;

function settings(agentDir: string, includeProof = false) {
  let source: string | undefined;
  const section = readMetisConfig(agentDir, file => (source = readOptionalConfigFile(file))).config.sessionRecall;
  const table = isMetisConfigTable(section) ? section : {};
  const days = table.hnswRetentionDays ?? 15;
  if (typeof days !== "number" || !Number.isSafeInteger(days) || days <= 0 || days > 0xffff_ffff) {
    throw new Error("sessionRecall.hnswRetentionDays must be a positive integer.");
  }
  const mode = table.hnsw ?? "off";
  if (mode !== "off" && mode !== "on") throw new Error('sessionRecall.hnsw must be "off" or "on".');
  return {
    backgroundIndex: table.backgroundIndex === true,
    enhanced: isMetisConfigTable(table.enhanced) ? table.enhanced : undefined,
    graph: { retentionDays: days, minNodes: mode === "on" ? 2048 : null },
    ...(includeProof
      ? { proof: { file: metisConfigPath(agentDir), sha256: source === undefined ? null : createHash("sha256").update(source).digest("hex") } }
      : {}),
  };
}

export function backgroundRecallEnabled(agentDir: string): boolean {
  return settings(agentDir).backgroundIndex;
}

function scopedPath(root: string, requested: string): string {
  const file = relative(root, resolve(root, requested));
  if (!file || file === ".." || file.startsWith(`..${sep}`) || isAbsolute(file)
    || (!file.endsWith(".jsonl") && !file.endsWith(".db"))) {
    throw new Error("Recall scope must refer to a session file inside the current session store.");
  }
  return file;
}

let enhancementRunning = false;

const isAbsolutePath = (value: unknown): value is string => typeof value === "string" && isAbsolute(value);

async function resolveReranker(
  agentDir: string,
  enhanced: Record<string, unknown> | undefined,
): Promise<{ reranker: LocalReranker } | { reason: string }> {
  const { blinkDir, modelDir, threads } = enhanced ?? {};
  const resolvedModelDir = modelDir ?? fileURLToPath(new URL("./assets/models/fleet-reranker-19m", import.meta.url));
  if (!isAbsolutePath(resolvedModelDir)
    || (threads !== undefined && (typeof threads !== "number" || !Number.isSafeInteger(threads) || threads <= 0 || threads > 0xffff_ffff))
    || (blinkDir !== undefined && !isAbsolutePath(blinkDir))) {
    return { reason: "invalid_config" };
  }
  const resolvedBlinkDir = blinkDir ?? await locateBlink(agentDir);
  if (!isAbsolutePath(resolvedBlinkDir)) return { reason: "blink_unavailable" };
  return {
    reranker: {
      blinkDir: resolvedBlinkDir,
      modelDir: resolvedModelDir,
      ...(threads !== undefined ? { threads } : {}),
    },
  };
}

export async function searchRecall(
  agentDir: string, sessionDir: string, cwd: string, query: string, scope: RecallScope = { kind: "all" },
  signal?: AbortSignal, mode: "hybrid" | "enhanced" = "hybrid",
): Promise<RecallResponse> {
  const root = await realpath(sessionDir);
  let range: NativeScope;
  switch (scope.kind) {
    case "all": range = scope; break;
    case "project": range = { kind: "project", cwd: resolve(cwd) }; break;
    case "session": range = { kind: "session", path: scopedPath(root, scope.sessionPath) }; break;
    case "branch": range = { kind: "branch", path: scopedPath(root, scope.sessionPath), leaf: scope.leafId }; break;
  }
  const options = settings(agentDir);
  const search: Operation = { type: "search", query, scope: range, refreshMillis: options.backgroundIndex ? 0 : 200 };
  if (mode === "hybrid") return runNative(agentDir, root, search, signal, options);
  const resolved = await resolveReranker(agentDir, options.enhanced);
  let enhancedReason = "reason" in resolved ? resolved.reason : "reranker_busy";
  if ("reranker" in resolved && !enhancementRunning) {
    enhancementRunning = true;
    try {
      const result = await runNative(agentDir, root, { ...search, refreshMillis: 200 }, signal, options, resolved.reranker);
      if (result.enhanced || result.enhancedReason) return result;
      enhancedReason = "worker_does_not_support_enhanced";
    } catch (error) {
      signal?.throwIfAborted();
      enhancedReason = error instanceof DOMException && error.name === "TimeoutError"
        ? "enhancement_timeout" : "enhancement_unavailable";
    } finally {
      enhancementRunning = false;
    }
  }
  return { ...await runNative(agentDir, root, search, signal, options), enhancedReason };
}

export async function refreshRecall(agentDir: string, sessionDir: string, signal: AbortSignal): Promise<RecallResponse> {
  return runNative(agentDir, await realpath(sessionDir), { type: "refresh" }, signal, settings(agentDir));
}

export async function maintainRecall(agentDir: string, sessionDir: string, signal: AbortSignal): Promise<RecallResponse | undefined> {
  const dir = join(agentDir, "cache/session-recall");
  if (!(await lstat(dir).catch(() => undefined))?.isDirectory()) return;
  const options = settings(agentDir, true);
  if (!options.backgroundIndex) options.graph.minNodes = null;
  return runNative(agentDir, await realpath(sessionDir), { type: "maintain", config: options.proof! }, signal, options);
}

const modelDirectory = Type.Object({ directory: Type.String({ minLength: 1 }) });
const semanticCatalog = Type.Object({
  models: Type.Object({ bekko128: Type.Optional(modelDirectory), "blink-code": Type.Optional(modelDirectory) }),
});

async function locateSemanticModel(agentDir: string, envKey: "METIS_BEKKO_DIR" | "METIS_BLINK_DIR", model: "bekko128" | "blink-code") {
  const override = process.env[envKey];
  if (override) return resolve(override);
  const runtime = await selectedRuntime(resolve(agentDir, SEMANTIC_RUNTIME_PATH));
  const catalog = runtime && await readJSON(join(runtime, "assets.json"));
  return Check(semanticCatalog, catalog) ? catalog.models[model]?.directory : undefined;
}

async function locateBekko(agentDir: string): Promise<string> {
  const directory = await locateSemanticModel(agentDir, "METIS_BEKKO_DIR", "bekko128");
  if (!directory) throw new Error("Missing local Bekko128 asset directory.");
  return directory;
}

const locateBlink = (agentDir: string) => locateSemanticModel(agentDir, "METIS_BLINK_DIR", "blink-code").catch(() => undefined);

let active = 0;

async function runNative(
  agentDir: string, root: string, operation: Operation, signal: AbortSignal | undefined, options: ReturnType<typeof settings>,
  reranker?: LocalReranker,
): Promise<RecallResponse> {
  if (process.platform !== "linux" || process.arch !== "x64") {
    throw new Error("Hybrid Recall currently requires Linux x64. Use literal search on this platform.");
  }
  const local = process.env.METIS_RECALL_RUNTIME_DIR;
  const executable = local ? join(resolve(local), "bin/metis_session_recall") :
    resolveNativeBinary("metis_session_recall", { fromUrl: import.meta.url });
  if (!executable || !(await lstat(executable).catch(() => undefined))?.isFile()) {
    throw new Error("The native Recall worker is not present. Update Metis with pi update --extensions, or use literal search.");
  }
  const modelDir = operation.type === "maintain" ? undefined :
    await locateBekko(agentDir).catch(() => {
      throw new Error("No shared Bekko128 asset. Run pi update --extensions to prepare the Semantic runtime, or use literal search.");
    });
  const payload = JSON.stringify({
    protocol: 1, root, cacheBase: join(agentDir, "cache/session-recall"), modelDir, graph: options.graph, operation, reranker,
  });
  if (Buffer.byteLength(payload) > 64 * 1024) throw new Error("Recall request is too large.");
  const deadline = AbortSignal.timeout(operation.type === "maintain" ? 65_000 : reranker ? 30_000 : 15_000);
  const requestSignal = signal ? AbortSignal.any([signal, deadline]) : deadline;
  requestSignal.throwIfAborted();
  // Allow a query to start while one refresh is active.
  if (active >= 3) throw new Error("Recall workers are busy; retry the query.");
  active++;
  try {
    const JSONText = await execute(executable, payload, requestSignal);
    requestSignal.throwIfAborted();
    const value: unknown = JSON.parse(JSONText);
    if (!Check(response, value) || (value.enhanced && value.enhanced.outputTokens > value.enhanced.outputCap)) {
      throw new Error("Unexpected Recall worker response or protocol version.");
    }
    return value;
  } finally {
    active--;
  }
}

function execute(executable: string, payload: string, signal: AbortSignal): Promise<string> {
  return new Promise((resolve, reject) => {
    const child = spawn(executable, [], { stdio: ["pipe", "pipe", "pipe"] });
    const text: Buffer[] = [], diagnostic: Buffer[] = [];
    let size = 0, errors = 0, failure: unknown;
    const stop = (reason: unknown) => {
      if (failure) return;
      failure = reason;
      child.kill("SIGKILL");
    };
    const abort = () => stop(signal.reason);
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
    child.on("error", stop);
    child.stdout.on("data", (chunk: Buffer) => {
      size += chunk.length;
      if (size > 128 * 1024) stop(new Error("Recall result exceeds the wire budget."));
      else text.push(chunk);
    });
    child.stderr.on("data", (chunk: Buffer) => {
      if (errors >= 4096) return;
      const prefix = chunk.subarray(0, 4096 - errors);
      errors += prefix.length;
      diagnostic.push(prefix);
    });
    child.stdin.on("error", stop);
    child.once("close", (code) => {
      signal.removeEventListener("abort", abort);
      if (failure) reject(failure);
      else if (code !== 0) reject(new Error(Buffer.concat(diagnostic).toString().trim() || "Recall worker failed."));
      else resolve(Buffer.concat(text).toString());
    });
    child.stdin.end(`${payload}\n`);
  });
}
