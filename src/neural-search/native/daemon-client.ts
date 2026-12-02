// Out-of-process async client for `metis_search_daemon` (NDJSON over stdio),
// plus an async adapter around the legacy synchronous FFI finder.
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createHash } from "node:crypto";
import { statSync } from "node:fs";
import { createConnection, type Socket } from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  err,
  type FileFinderApi,
  type GrepOptions,
  type GrepResult,
  type HealthCheck,
  type InitOptions,
  type MixedSearchResult,
  type MultiGrepOptions,
  type Result,
  type ScanProgress,
  type SearchOptions,
  type SearchResult,
} from "./binding/api.ts";

export const MAX_FRAME_BYTES = 32 * 1024 * 1024;
export const MAX_REQUEST_FRAME_BYTES = 16 * 1024 * 1024;
export const DEFAULT_IDLE_TIMEOUT_MS = 300_000;
export const DEFAULT_CACHE_BUDGET_MB = 32;
export const DEFAULT_HANDSHAKE_TIMEOUT_MS = 10_000;
const DAEMON_READY_TIMEOUT_MS = 5_000;
const MAX_STDERR_BYTES = 8 * 1024;
const SHUTDOWN_SIGTERM_MS = 1_500;
const SHUTDOWN_SIGKILL_MS = 500;

export interface AsyncFileFinderApi {
  readonly isDestroyed: boolean;
  destroy(): void;
  fileSearch(query: string, options?: SearchOptions): Promise<Result<SearchResult>>;
  mixedSearch(query: string, options?: Pick<SearchOptions, "pageSize">): Promise<Result<MixedSearchResult>>;
  grep(pattern: string, options?: GrepOptions): Promise<Result<GrepResult>>;
  multiGrep(options: MultiGrepOptions): Promise<Result<GrepResult>>;
  scanFiles(): Promise<Result<void>>;
  getScanProgress(): Promise<Result<ScanProgress>>;
  waitForScan(timeoutMs?: number): Promise<Result<boolean>>;
  healthCheck(testPath?: string): Promise<Result<HealthCheck>>;
}

export type AsyncFileFinderStatic = {
  create(options: InitOptions): Promise<Result<AsyncFileFinderApi>>;
};

export interface DaemonClientOptions {
  idleTimeoutMs?: number;
  maxFrameBytes?: number;
  handshakeTimeoutMs?: number;
  cleanupTimeoutMs?: number;
  ipcEndpoint?: string;
  cacheBudgetMb?: number;
}

export interface SendOptions {
  readonly signal?: AbortSignal;
  readonly trackAbandonedCreate?: boolean;
  readonly background?: boolean;
}

type Refable = { ref?: () => void; unref?: () => void };

interface WireResponse {
  request_id: number;
  ok: boolean;
  data?: unknown;
  error?: string;
}

type RpcOutcome = { ok: true; data: unknown } | { ok: false; error: string };

interface PendingCall {
  resolve: (outcome: RpcOutcome) => void;
  reject: (error: Error) => void;
  readonly background?: boolean;
  cleanup?: () => void;
}

interface DaemonTransport {
  readonly kind: "stdio" | "ipc";
  readonly pid: number | null;
  readonly writable: boolean;
  write(chunk: string, cb: (error?: Error | null) => void): void;
  end(chunk?: string): void;
  destroy(): void;
  kill?(signal: NodeJS.Signals): void;
  setRef(keepAlive: boolean): void;
}

interface DaemonProcess {
  readonly transport: DaemonTransport;
  readonly pending: Map<number, PendingCall>;
  readonly abandonedCreates: Set<number>;
  readonly exitPromise: Promise<void>;
  resolveExit: () => void;
  lineChunks: Buffer[];
  lineBytes: number;
  stderrChunks: Buffer[];
  stderrBytes: number;
  activeHandles: number;
  inFlightCreates: number;
  shutdownWaiters: number;
  handshakeSucceeded: boolean;
  shutdownWhenDrained: boolean;
  shuttingDown: boolean;
  exited: boolean;
  closed: boolean;
  termTimer?: ReturnType<typeof setTimeout>;
  killTimer?: ReturnType<typeof setTimeout>;
}

interface WireGrepResult {
  items: GrepResult["items"];
  totalFilesSearched: number;
  totalFiles: number;
  filteredFileCount: number;
  nextFileOffset: number;
  outputLimits: number;
  regexFallbackError?: string;
  indexVersion: number;
}

function isExistingFile(filePath: string): boolean {
  try { return statSync(filePath).isFile(); }
  catch { return false; }
}

/** Resolve daemon binary from METIS_SEARCH_DAEMON_BIN first, then packaged repo asset. */
export function resolveDaemonBinaryPath(): string | null {
  if (process.env.METIS_SEARCH_DAEMON_BIN !== undefined) {
    const envBin = process.env.METIS_SEARCH_DAEMON_BIN.trim();
    if (!envBin) return null;
    const resolved = path.resolve(envBin);
    return isExistingFile(resolved) ? resolved : null;
  }
  if (process.arch !== "x64") return null;
  const relative = process.platform === "linux"
    ? "../../../assets/native-tools/search/linux-x64/metis_search_daemon"
    : process.platform === "win32"
      ? "../../../assets/native-tools/search/win32-x64/metis_search_daemon.exe"
      : null;
  if (!relative) return null;
  const candidate = fileURLToPath(new URL(relative, import.meta.url));
  return isExistingFile(candidate) ? candidate : null;
}

/** Computes a per-user, version-hash-isolated IPC endpoint for the shared `metis_search_daemon`. */
export function resolveSharedSearchEndpoint(binaryPath: string): string {
  let versionTag = binaryPath;
  try {
    const st = statSync(binaryPath);
    versionTag = `${binaryPath}:${st.size}:${Math.trunc(st.mtimeMs)}`;
  } catch {
    // Fall back to path-only identity if stat fails.
  }
  const hash = createHash("sha256").update(versionTag).digest("hex").slice(0, 12);
  if (process.platform === "win32") {
    const user = process.env.USERNAME || process.env.USER || "user";
    const userHash = createHash("sha256").update(user).digest("hex").slice(0, 8);
    return `\\\\.\\pipe\\metis-pi-search-${userHash}-${hash}`;
  }
  const runtimeDir = process.env.XDG_RUNTIME_DIR;
  const baseDir = runtimeDir
    ? path.join(runtimeDir, "metis-pi")
    : path.join(os.tmpdir(), `metis-pi-${typeof process.getuid === "function" ? process.getuid() : "user"}`);
  return path.join(baseDir, `search-${hash}.sock`);
}

function connectSocketOnce(endpoint: string): Promise<Socket> {
  return new Promise<Socket>((resolve, reject) => {
    const socket = createConnection(endpoint);
    const onConnect = () => {
      socket.off("error", onError);
      resolve(socket);
    };
    const onError = (error: Error) => {
      socket.off("connect", onConnect);
      socket.destroy();
      reject(error);
    };
    socket.once("connect", onConnect);
    socket.once("error", onError);
  });
}

function spawnDetachedSearchIpcDaemon(
  binaryPath: string,
  endpoint: string,
  idleTimeoutMs: number,
  cacheBudgetMb: number,
): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    let settled = false;
    const finish = (error?: Error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (error) reject(error);
      else resolve();
    };
    const child = spawn(
      binaryPath,
      [
        "--serve-ipc", endpoint,
        "--idle-timeout-ms", String(idleTimeoutMs),
        "--cache-budget-mb", String(cacheBudgetMb),
        "--notify-ready",
      ],
      { detached: true, stdio: ["ignore", "pipe", "ignore"], windowsHide: true },
    );
    const timer = setTimeout(() => {
      child.stdout?.destroy();
      child.unref();
      finish(new Error("Timed out waiting for metis_search_daemon IPC startup"));
    }, DAEMON_READY_TIMEOUT_MS);
    timer.unref();
    child.once("error", error => {
      child.stdout?.destroy();
      finish(error);
    });
    let buf = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk: string) => {
      buf += chunk;
      if (buf.includes("READY")) {
        child.stdout.destroy();
        child.unref();
        finish();
      }
    });
    child.stdout.once("end", () => {
      child.unref();
      finish();
    });
    child.once("exit", () => {
      child.stdout?.destroy();
      finish();
    });
  });
}

/** Wrap a synchronous legacy FFI finder behind the async interface. */
export function wrapSyncFinder(sync: FileFinderApi): AsyncFileFinderApi {
  return {
    get isDestroyed(): boolean { return sync.isDestroyed; },
    destroy(): void { sync.destroy(); },
    async fileSearch(query: string, options?: SearchOptions): Promise<Result<SearchResult>> {
      return sync.fileSearch(query, options);
    },
    async mixedSearch(query: string, options?: Pick<SearchOptions, "pageSize">): Promise<Result<MixedSearchResult>> {
      return sync.mixedSearch(query, options);
    },
    async grep(pattern: string, options?: GrepOptions): Promise<Result<GrepResult>> {
      return sync.grep(pattern, options);
    },
    async multiGrep(options: MultiGrepOptions): Promise<Result<GrepResult>> {
      return sync.multiGrep(options);
    },
    async scanFiles(): Promise<Result<void>> {
      return sync.scanFiles();
    },
    async getScanProgress(): Promise<Result<ScanProgress>> {
      return sync.getScanProgress();
    },
    waitForScan(timeoutMs?: number): Promise<Result<boolean>> {
      return sync.waitForScan(timeoutMs);
    },
    async healthCheck(testPath?: string): Promise<Result<HealthCheck>> {
      return sync.healthCheck(testPath);
    },
  };
}

function nonNegInt(value: number | undefined, fallback = 0): number {
  if (value === undefined || !Number.isFinite(value)) return fallback;
  return Math.max(0, Math.floor(value));
}

function validIndexVersion(value: number): boolean {
  return Number.isSafeInteger(value) && value > 0;
}

function readIndexVersion(raw: unknown): number {
  const value = Number(raw);
  if (!validIndexVersion(value)) {
    throw new Error("Native index revision is unavailable or exhausted; restart Pi.");
  }
  return value;
}

function decodeGrepResult(raw: WireGrepResult): GrepResult {
  const indexVersion = readIndexVersion(raw.indexVersion);
  if (typeof raw.outputLimits !== "number" || (raw.outputLimits & ~3)) {
    throw new Error("Invalid native output-limit flags.");
  }
  const items = raw.items.map(item => ({
    relativePath: item.relativePath,
    gitStatus: item.gitStatus,
    totalFrecencyScore: Number(item.totalFrecencyScore),
    lineNumber: Number(item.lineNumber),
    lineContent: item.lineContent,
    ...(item.contextBefore?.length ? { contextBefore: item.contextBefore } : {}),
    ...(item.contextAfter?.length ? { contextAfter: item.contextAfter } : {}),
  }));
  const regexFallbackError = raw.regexFallbackError;
  return {
    items,
    indexVersion,
    nativeMultilineLimited: !!(raw.outputLimits & 1),
    nativeOutputTruncated: !!(raw.outputLimits & 2),
    totalMatched: items.length,
    totalFiles: raw.totalFiles,
    totalFilesSearched: raw.totalFilesSearched,
    filteredFileCount: raw.filteredFileCount,
    nextCursor: raw.nextFileOffset ? { _offset: raw.nextFileOffset, _indexVersion: indexVersion } : null,
    ...(regexFallbackError ? { regexFallbackError } : {}),
  };
}

function decodeScanProgress(raw: ScanProgress): ScanProgress {
  const indexVersion = readIndexVersion(raw.indexVersion);
  return {
    scannedFilesCount: Number(raw.scannedFilesCount),
    isScanning: Boolean(raw.isScanning),
    isWatcherReady: Boolean(raw.isWatcherReady),
    isReady: Boolean(raw.isReady),
    indexVersion,
    ...(raw.scanError ? { scanError: raw.scanError } : {}),
    ...(raw.gitStatusError ? { gitStatusError: raw.gitStatusError } : {}),
    ...(raw.watcherError ? { watcherError: raw.watcherError } : {}),
  };
}

function setProcessRef(child: ChildProcessWithoutNullStreams, keepAlive: boolean): void {
  const targets: Refable[] = [child, child.stdin as Refable, child.stdout as Refable, child.stderr as Refable];
  for (const target of targets) {
    if (keepAlive) target.ref?.();
    else target.unref?.();
  }
}

export class SearchDaemonClient {
  private readonly binaryPath: string;
  private readonly idleTimeoutMs: number;
  private readonly maxFrameBytes: number;
  private readonly handshakeTimeoutMs: number;
  private readonly cleanupTimeoutMs: number;
  private readonly ipcEndpoint: string | undefined;
  private readonly cacheBudgetMb: number;
  private ipcDisabled = false;
  private connectingIpc: Promise<DaemonProcess> | null = null;
  private current: DaemonProcess | null = null;
  private readonly retiring = new Set<DaemonProcess>();
  private nextRequestId = 1;

  constructor(binaryPath: string, options: DaemonClientOptions = {}) {
    this.binaryPath = binaryPath;
    this.idleTimeoutMs = options.idleTimeoutMs ?? DEFAULT_IDLE_TIMEOUT_MS;
    this.maxFrameBytes = options.maxFrameBytes ?? MAX_FRAME_BYTES;
    this.handshakeTimeoutMs = options.handshakeTimeoutMs ?? DEFAULT_HANDSHAKE_TIMEOUT_MS;
    this.ipcEndpoint = options.ipcEndpoint;
    this.cacheBudgetMb = options.cacheBudgetMb ?? DEFAULT_CACHE_BUDGET_MB;
    const defaultCleanupMs = this.handshakeTimeoutMs > 0
      ? Math.min(this.handshakeTimeoutMs, SHUTDOWN_SIGTERM_MS)
      : SHUTDOWN_SIGTERM_MS;
    this.cleanupTimeoutMs = options.cleanupTimeoutMs ?? defaultCleanupMs;
  }

  /** PID of the currently live daemon process, or null when idle/not spawned. */
  activeProcessPid(): number | null {
    return this.current && !this.current.exited && !this.current.shuttingDown
      ? this.current.transport.pid
      : null;
  }

  async ping(): Promise<Result<{ pid: number; activeHandles: number; sharedWorkspaces: number; cacheBudgetMb: number }>> {
    try {
      const proc = await this.ensureProcessAsync();
      const outcome = await this.send(proc, "ping", {});
      if (!outcome.ok) return err(outcome.error);
      return {
        ok: true,
        value: outcome.data as { pid: number; activeHandles: number; sharedWorkspaces: number; cacheBudgetMb: number },
      };
    } catch (error) {
      return err(error instanceof Error ? error.message : String(error));
    }
  }

  async create(options: InitOptions): Promise<Result<AsyncFileFinderApi>> {
    return (await this.createWithDiagnostics(options)).result;
  }

  async createWithDiagnostics(
    options: InitOptions,
  ): Promise<{ result: Result<AsyncFileFinderApi>; startupFailed: boolean }> {
    if (Object.values(options).some(value => typeof value === "string" && value.includes("\0"))) {
      return { result: err("NUL is not supported in an index path."), startupFailed: false };
    }
    if (!options.basePath) {
      return { result: err("Base path is empty or invalid UTF-8"), startupFailed: false };
    }
    let proc: DaemonProcess;
    try {
      proc = await this.ensureProcessAsync();
    } catch (error) {
      return { result: err(error instanceof Error ? error.message : String(error)), startupFailed: true };
    }
    proc.inFlightCreates++;
    proc.shutdownWhenDrained = false;
    this.updateRef(proc);
    const callController = this.handshakeTimeoutMs > 0 ? new AbortController() : undefined;
    let callTimer: ReturnType<typeof setTimeout> | undefined;
    if (callController) {
      callTimer = setTimeout(() => {
        if (!proc.handshakeSucceeded && !proc.exited) {
          this.terminateFailedProcess(proc, new Error("Search daemon create handshake timed out."));
        } else {
          callController.abort(new Error("Search daemon index creation timed out."));
        }
      }, this.handshakeTimeoutMs);
      callTimer.unref();
    }
    try {
      const outcome = await this.send(proc, "create", {
        basePath: options.basePath,
        frecencyDbPath: options.frecencyDbPath ?? "",
        historyDbPath: options.historyDbPath ?? "",
        enableFsRootScanning: Boolean(options.enableFsRootScanning),
        enableHomeDirScanning: Boolean(options.enableHomeDirScanning),
        followSymlinks: Boolean(options.followSymlinks),
      }, { signal: callController?.signal, trackAbandonedCreate: true });
      if (!outcome.ok) {
        proc.handshakeSucceeded = true;
        return { result: err(outcome.error), startupFailed: false };
      }
      const handle = (outcome.data as { handle?: unknown } | undefined)?.handle;
      if (typeof handle !== "number" || !Number.isSafeInteger(handle) || handle <= 0) {
        const reason = "Native index creation returned an invalid handle.";
        const wasReady = proc.handshakeSucceeded;
        if (!wasReady) this.terminateFailedProcess(proc, new Error(reason));
        return { result: err(reason), startupFailed: !wasReady };
      }
      if (proc.exited || proc.shuttingDown) {
        return {
          result: err("Search daemon exited during index creation."),
          startupFailed: !proc.handshakeSucceeded,
        };
      }
      proc.handshakeSucceeded = true;
      proc.activeHandles++;
      this.updateRef(proc);
      return { result: { ok: true, value: new DaemonFileFinder(this, proc, handle) }, startupFailed: false };
    } catch (error) {
      return {
        result: err(error instanceof Error ? error.message : String(error)),
        startupFailed: !proc.handshakeSucceeded,
      };
    } finally {
      if (callTimer) clearTimeout(callTimer);
      proc.inFlightCreates = Math.max(0, proc.inFlightCreates - 1);
      this.maybeShutdownIfDrained(proc);
    }
  }

  /** Send an RPC to a specific daemon process instance. Rejects on crash/EOF/frame overflow/abort. */
  send(
    proc: DaemonProcess,
    op: string,
    params: Record<string, unknown>,
    options: SendOptions = {},
  ): Promise<RpcOutcome> {
    const { signal, trackAbandonedCreate = false, background = false } = options;
    if (proc.exited) {
      return Promise.reject(new Error("Search daemon process is not running."));
    }
    if (signal?.aborted) {
      return Promise.reject(signal.reason instanceof Error ? signal.reason : new Error("Search request aborted."));
    }
    const requestId = this.nextRequestId++;
    const payload = `${JSON.stringify(
      { request_id: requestId, op, params },
      (_key, value) => (typeof value === "string" ? value.toWellFormed() : value),
    )}\n`;
    const maxRequestBytes = Math.min(this.maxFrameBytes, MAX_REQUEST_FRAME_BYTES);
    if (Buffer.byteLength(payload, "utf8") > maxRequestBytes) {
      return Promise.reject(new Error("Search request exceeds maximum transport frame size."));
    }
    if (!proc.transport.writable) {
      return Promise.reject(new Error("Search daemon stdin is closed."));
    }
    return new Promise<RpcOutcome>((resolve, reject) => {
      const entry: PendingCall = { resolve, reject, background };
      if (signal) {
        const onAbort = () => {
          if (!proc.pending.delete(requestId)) return;
          if (trackAbandonedCreate && !proc.exited) proc.abandonedCreates.add(requestId);
          this.maybeShutdownIfDrained(proc);
          reject(signal.reason instanceof Error ? signal.reason : new Error("Search request aborted."));
        };
        signal.addEventListener("abort", onAbort, { once: true });
        entry.cleanup = () => signal.removeEventListener("abort", onAbort);
      }
      proc.pending.set(requestId, entry);
      this.updateRef(proc);
      try {
        proc.transport.write(payload, writeError => {
          if (!writeError) return;
          const pending = proc.pending.get(requestId);
          if (!pending) return;
          proc.pending.delete(requestId);
          pending.cleanup?.();
          this.maybeShutdownIfDrained(proc);
          pending.reject(new Error(`Search daemon write failed: ${writeError.message}`, { cause: writeError }));
        });
      } catch (error) {
        proc.pending.delete(requestId);
        entry.cleanup?.();
        this.maybeShutdownIfDrained(proc);
        reject(error instanceof Error ? error : new Error(String(error)));
      }
    });
  }

  /** Detach handle count and asynchronously release the remote handle. */
  releaseHandle(proc: DaemonProcess, handle: number): void {
    proc.activeHandles = Math.max(0, proc.activeHandles - 1);
    if (proc.activeHandles === 0) proc.shutdownWhenDrained = true;
    if (proc.exited || proc.shuttingDown) {
      this.updateRef(proc);
      return;
    }
    this.destroyHandleBestEffort(proc, handle);
  }

  private destroyHandleBestEffort(proc: DaemonProcess, handle: number): void {
    const controller = this.cleanupTimeoutMs > 0 ? new AbortController() : undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (controller) {
      timer = setTimeout(() => {
        controller.abort(new Error("Search daemon handle cleanup timed out."));
      }, this.cleanupTimeoutMs);
      timer.unref();
    }
    void this.send(proc, "destroy", { handle }, { signal: controller?.signal, background: true })
      .catch(() => {
        /* Best-effort teardown; process exit cleans up all handles. */
      })
      .finally(() => {
        if (timer) clearTimeout(timer);
        this.maybeShutdownIfDrained(proc);
      });
  }

  /** Cleanly shut down the currently active and retiring daemon processes, if any. */
  async shutdown(): Promise<void> {
    const procs = new Set<DaemonProcess>(this.retiring);
    if (this.current) procs.add(this.current);
    if (procs.size === 0) return;
    await Promise.all([...procs].map(async proc => {
      if (!proc.exited && !proc.shuttingDown) this.initiateShutdown(proc);
      if (proc.closed) return;
      proc.shutdownWaiters++;
      this.updateRef(proc);
      try {
        await proc.exitPromise;
      } finally {
        proc.shutdownWaiters = Math.max(0, proc.shutdownWaiters - 1);
        this.updateRef(proc);
      }
    }));
  }

  private async ensureProcessAsync(): Promise<DaemonProcess> {
    if (this.current && !this.current.exited && !this.current.shuttingDown) {
      return this.current;
    }
    if (this.ipcEndpoint && !this.ipcDisabled) {
      if (this.connectingIpc) return this.connectingIpc;
      const endpoint = this.ipcEndpoint;
      const connecting = (async () => {
        try {
          let socket: Socket;
          try {
            socket = await connectSocketOnce(endpoint);
          } catch {
            await spawnDetachedSearchIpcDaemon(this.binaryPath, endpoint, this.idleTimeoutMs, this.cacheBudgetMb);
            socket = await connectSocketOnce(endpoint);
          }
          return this.wrapIpcSocket(socket);
        } catch {
          this.ipcDisabled = true;
          return this.ensureStdioProcess();
        }
      })();
      this.connectingIpc = connecting;
      try {
        return await connecting;
      } finally {
        if (this.connectingIpc === connecting) this.connectingIpc = null;
      }
    }
    return this.ensureStdioProcess();
  }

  private wrapIpcSocket(socket: Socket): DaemonProcess {
    let resolveExit!: () => void;
    const exitPromise = new Promise<void>(resolve => { resolveExit = resolve; });
    const transport: DaemonTransport = {
      kind: "ipc",
      pid: null,
      get writable() { return !socket.destroyed && socket.writable; },
      write(chunk, cb) { socket.write(chunk, "utf8", cb); },
      end(chunk) {
        if (chunk !== undefined) socket.end(chunk, "utf8");
        else socket.end();
      },
      destroy() { socket.destroy(); },
      setRef(keepAlive) {
        if (socket.destroyed) return;
        if (keepAlive) socket.ref();
        else socket.unref();
      },
    };
    const proc: DaemonProcess = {
      transport,
      pending: new Map(),
      abandonedCreates: new Set(),
      exitPromise,
      resolveExit,
      lineChunks: [],
      lineBytes: 0,
      stderrChunks: [],
      stderrBytes: 0,
      activeHandles: 0,
      inFlightCreates: 0,
      shutdownWaiters: 0,
      handshakeSucceeded: false,
      shutdownWhenDrained: false,
      shuttingDown: false,
      exited: false,
      closed: false,
    };
    this.current = proc;
    socket.on("data", (chunk: Buffer) => this.onStdoutChunk(proc, chunk));
    socket.on("error", error => {
      if (!proc.shuttingDown && !proc.exited) {
        this.failProcess(proc, new Error(`Search daemon IPC error: ${error.message}`, { cause: error }));
      }
    });
    socket.once("close", () => this.onProcessExit(proc, 0, null));
    this.updateRef(proc);
    return proc;
  }

  private ensureStdioProcess(): DaemonProcess {
    if (this.current && !this.current.exited && !this.current.shuttingDown) {
      return this.current;
    }
    const child = spawn(
      this.binaryPath,
      ["--idle-timeout-ms", String(this.idleTimeoutMs), "--cache-budget-mb", String(this.cacheBudgetMb)],
      {
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      },
    );
    let resolveExit!: () => void;
    const exitPromise = new Promise<void>(resolve => { resolveExit = resolve; });
    const transport: DaemonTransport = {
      kind: "stdio",
      get pid() { return child.pid ?? null; },
      get writable() { return child.stdin.writable; },
      write(chunk, cb) { child.stdin.write(chunk, "utf8", cb); },
      end(chunk) {
        if (chunk !== undefined) child.stdin.end(chunk, "utf8");
        else child.stdin.end();
      },
      destroy() { child.stdin.destroy(); },
      kill(signal) { child.kill(signal); },
      setRef(keepAlive) { setProcessRef(child, keepAlive); },
    };
    const proc: DaemonProcess = {
      transport,
      pending: new Map(),
      abandonedCreates: new Set(),
      exitPromise,
      resolveExit,
      lineChunks: [],
      lineBytes: 0,
      stderrChunks: [],
      stderrBytes: 0,
      activeHandles: 0,
      inFlightCreates: 0,
      shutdownWaiters: 0,
      handshakeSucceeded: false,
      shutdownWhenDrained: false,
      shuttingDown: false,
      exited: false,
      closed: false,
    };
    this.current = proc;

    child.on("error", error => {
      this.failProcess(proc, new Error(`Search daemon failed to start (${this.binaryPath}): ${error.message}`, { cause: error }));
    });
    child.stdin.on("error", error => {
      if (!proc.shuttingDown && !proc.exited) {
        this.failProcess(proc, new Error(`Search daemon stdin error: ${error.message}`, { cause: error }));
      }
    });
    child.stdout.on("data", (chunk: Buffer) => this.onStdoutChunk(proc, chunk));
    child.stdout.on("error", error => {
      if (!proc.shuttingDown && !proc.exited) {
        this.failProcess(proc, new Error(`Search daemon stdout error: ${error.message}`, { cause: error }));
      }
    });
    child.stderr.on("data", (chunk: Buffer) => {
      if (proc.stderrBytes >= MAX_STDERR_BYTES) return;
      const kept = chunk.subarray(0, MAX_STDERR_BYTES - proc.stderrBytes);
      proc.stderrChunks.push(kept);
      proc.stderrBytes += kept.length;
    });
    child.stderr.on("error", () => {});
    child.once("close", (code, signal) => this.onProcessExit(proc, code, signal));

    this.updateRef(proc);
    return proc;
  }

  private maybeShutdownIfDrained(proc: DaemonProcess): void {
    this.updateRef(proc);
    if (
      !proc.exited
      && !proc.shuttingDown
      && proc.shutdownWhenDrained
      && proc.activeHandles === 0
      && proc.inFlightCreates === 0
      && proc.pending.size === 0
    ) {
      this.initiateShutdown(proc);
    }
  }

  private hasForegroundPending(proc: DaemonProcess): boolean {
    for (const call of proc.pending.values()) {
      if (!call.background) return true;
    }
    return false;
  }

  private updateRef(proc: DaemonProcess): void {
    const keepAlive = !proc.closed
      && (proc.shutdownWaiters > 0
        || (!proc.exited && !proc.shuttingDown && (proc.inFlightCreates > 0 || this.hasForegroundPending(proc))));
    proc.transport.setRef(keepAlive);
  }

  private onStdoutChunk(proc: DaemonProcess, chunk: Buffer): void {
    if (proc.exited) return;
    let start = 0;
    while (start < chunk.length) {
      const nl = chunk.indexOf(0x0a, start);
      if (nl === -1) {
        const tail = chunk.subarray(start);
        proc.lineBytes += tail.length;
        if (proc.lineBytes > this.maxFrameBytes) {
          this.abortOversizedFrame(proc);
          return;
        }
        proc.lineChunks.push(tail);
        return;
      }
      const part = chunk.subarray(start, nl);
      const total = proc.lineBytes + part.length;
      if (total > this.maxFrameBytes) {
        this.abortOversizedFrame(proc);
        return;
      }
      let lineBuf: Buffer;
      if (proc.lineChunks.length === 0) {
        lineBuf = part;
      } else {
        if (part.length > 0) proc.lineChunks.push(part);
        lineBuf = Buffer.concat(proc.lineChunks, total);
        proc.lineChunks = [];
      }
      proc.lineBytes = 0;
      start = nl + 1;
      if (lineBuf.length > 0 && lineBuf[lineBuf.length - 1] === 0x0d) {
        lineBuf = lineBuf.subarray(0, lineBuf.length - 1);
      }
      if (lineBuf.length === 0) continue;
      this.handleResponseLine(proc, lineBuf.toString("utf8"));
      if (proc.exited) return;
    }
  }

  private abortOversizedFrame(proc: DaemonProcess): void {
    proc.lineChunks = [];
    proc.lineBytes = 0;
    this.terminateFailedProcess(
      proc,
      new Error(`Search daemon response exceeded maximum frame size (${this.maxFrameBytes} bytes).`),
    );
  }

  private handleResponseLine(proc: DaemonProcess, text: string): void {
    let parsed: WireResponse;
    try {
      parsed = JSON.parse(text) as WireResponse;
    } catch (error) {
      this.terminateFailedProcess(
        proc,
        new Error(`Search daemon returned malformed JSON: ${error instanceof Error ? error.message : String(error)}`),
      );
      return;
    }
    if (!parsed || typeof parsed !== "object" || typeof parsed.request_id !== "number") {
      this.terminateFailedProcess(proc, new Error("Search daemon returned an invalid response envelope."));
      return;
    }
    const pending = proc.pending.get(parsed.request_id);
    if (!pending) {
      if (proc.abandonedCreates.delete(parsed.request_id) && parsed.ok && !proc.exited && !proc.shuttingDown) {
        const handle = (parsed.data as { handle?: unknown } | undefined)?.handle;
        if (typeof handle === "number" && Number.isSafeInteger(handle) && handle > 0) {
          this.destroyHandleBestEffort(proc, handle);
        }
      }
      return;
    }
    proc.pending.delete(parsed.request_id);
    pending.cleanup?.();
    this.maybeShutdownIfDrained(proc);
    if (parsed.ok) {
      pending.resolve({ ok: true, data: parsed.data });
    } else {
      pending.resolve({ ok: false, error: typeof parsed.error === "string" && parsed.error ? parsed.error : "Native search failed." });
    }
  }

  private terminateFailedProcess(proc: DaemonProcess, reason: Error): void {
    if (!proc.closed) this.retiring.add(proc);
    this.failProcess(proc, reason);
    try {
      if (proc.transport.kill) proc.transport.kill("SIGKILL");
      else proc.transport.destroy();
    } catch { /* already exited */ }
  }

  private failProcess(proc: DaemonProcess, reason: Error): void {
    proc.exited = true;
    if (this.current === proc) this.current = null;
    this.clearTimers(proc);
    this.updateRef(proc);
    proc.abandonedCreates.clear();
    const calls = [...proc.pending.values()];
    proc.pending.clear();
    for (const call of calls) {
      call.cleanup?.();
      call.reject(reason);
    }
  }

  private onProcessExit(proc: DaemonProcess, code: number | null, signal: NodeJS.Signals | null): void {
    proc.closed = true;
    this.retiring.delete(proc);
    const stderr = Buffer.concat(proc.stderrChunks).toString("utf8").trim();
    const detail = signal ? `signal ${signal}` : `code ${code ?? "unknown"}`;
    const suffix = stderr ? `: ${stderr}` : "";
    const reason = new Error(`Search daemon exited unexpectedly (${detail})${suffix}`);
    this.failProcess(proc, reason);
    proc.resolveExit();
  }

  private initiateShutdown(proc: DaemonProcess): void {
    if (proc.exited || proc.shuttingDown) return;
    proc.shuttingDown = true;
    this.retiring.add(proc);
    if (this.current === proc) this.current = null;
    this.updateRef(proc);
    try {
      if (proc.transport.writable) {
        const payload = `${JSON.stringify({ request_id: this.nextRequestId++, op: "shutdown" })}\n`;
        proc.transport.end(payload);
      } else {
        proc.transport.destroy();
      }
    } catch {
      /* Transport may already be closed. */
    }
    if (proc.transport.kind === "ipc") {
      proc.termTimer = setTimeout(() => {
        if (!proc.closed) proc.transport.destroy();
      }, SHUTDOWN_SIGKILL_MS);
      proc.termTimer.unref();
      return;
    }
    proc.termTimer = setTimeout(() => {
      if (proc.exited) return;
      try { proc.transport.kill?.("SIGTERM"); } catch { /* already exited */ }
      proc.killTimer = setTimeout(() => {
        if (proc.exited) return;
        try { proc.transport.kill?.("SIGKILL"); } catch { /* already exited */ }
      }, SHUTDOWN_SIGKILL_MS);
      proc.killTimer.unref();
    }, SHUTDOWN_SIGTERM_MS);
    proc.termTimer.unref();
  }

  private clearTimers(proc: DaemonProcess): void {
    if (proc.termTimer) { clearTimeout(proc.termTimer); proc.termTimer = undefined; }
    if (proc.killTimer) { clearTimeout(proc.killTimer); proc.killTimer = undefined; }
  }
}

class DaemonFileFinder implements AsyncFileFinderApi {
  private readonly client: SearchDaemonClient;
  private readonly proc: DaemonProcess;
  private readonly handle: number;
  private destroyed = false;

  constructor(client: SearchDaemonClient, proc: DaemonProcess, handle: number) {
    this.client = client;
    this.proc = proc;
    this.handle = handle;
  }

  get isDestroyed(): boolean {
    return this.destroyed || this.proc.exited;
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    this.client.releaseHandle(this.proc, this.handle);
  }

  private async invoke<T>(op: string, params: Record<string, unknown>, decode: (data: unknown) => T): Promise<Result<T>> {
    if (this.destroyed) return err("FileFinder instance has been destroyed.");
    if (this.proc.exited) return err("Search daemon exited unexpectedly; index is no longer available.");
    try {
      const outcome = await this.client.send(this.proc, op, { handle: this.handle, ...params });
      if (!outcome.ok) return err(outcome.error);
      return { ok: true, value: decode(outcome.data) };
    } catch (error) {
      return err(error instanceof Error ? error.message : String(error));
    }
  }

  async fileSearch(query: string, options?: SearchOptions): Promise<Result<SearchResult>> {
    if (query.includes("\0")) return err("NUL is not supported in native search input.");
    return this.invoke("files", {
      query,
      offset: nonNegInt(options?.offset),
      pageSize: nonNegInt(options?.pageSize),
    }, data => data as SearchResult);
  }

  async mixedSearch(query: string, options?: Pick<SearchOptions, "pageSize">): Promise<Result<MixedSearchResult>> {
    if (query.includes("\0")) return err("NUL is not supported in native search input.");
    return this.invoke("mixed", {
      query,
      pageSize: nonNegInt(options?.pageSize),
    }, data => data as MixedSearchResult);
  }

  async grep(pattern: string, options: GrepOptions = {}): Promise<Result<GrepResult>> {
    if (pattern.includes("\0") || options.constraints?.includes("\0")) {
      return err("NUL is not supported in native search input.");
    }
    if (options.cursor && !validIndexVersion(options.cursor._indexVersion)) {
      return err("Native content cursor has no valid index revision; restart the query without a cursor.");
    }
    return this.invoke("grep", {
      pattern,
      constraints: options.constraints ?? "",
      mode: options.mode ?? "plain",
      maxFileSize: nonNegInt(options.maxFileSize),
      maxMatchesPerFile: nonNegInt(options.maxMatchesPerFile),
      smartCase: options.smartCase === false ? false : true,
      fileOffset: nonNegInt(options.cursor?._offset),
      pageSize: nonNegInt(options.pageSize),
      timeBudgetMs: nonNegInt(options.timeBudgetMs),
      enforceTimeBudget: Boolean(options.enforceTimeBudget),
      beforeContext: nonNegInt(options.beforeContext),
      afterContext: nonNegInt(options.afterContext),
      expectedIndexVersion: nonNegInt(options.cursor?._indexVersion),
    }, data => decodeGrepResult(data as WireGrepResult));
  }

  async multiGrep(options: MultiGrepOptions): Promise<Result<GrepResult>> {
    if (this.destroyed) return err("FileFinder instance has been destroyed.");
    if (!options.patterns?.length) return err("patterns array must have at least 1 element");
    if (options.patterns.some(pattern => pattern.includes("\n"))) {
      return err("multiGrep patterns must not contain LF; use a single grep for multiline content.");
    }
    if (options.patterns.some(pattern => pattern.includes("\0")) || options.constraints?.includes("\0")) {
      return err("NUL is not supported in native search input.");
    }
    if (options.cursor && !validIndexVersion(options.cursor._indexVersion)) {
      return err("Native content cursor has no valid index revision; restart the query without a cursor.");
    }
    return this.invoke("multi_grep", {
      patterns: options.patterns,
      constraints: options.constraints ?? "",
      maxFileSize: nonNegInt(options.maxFileSize),
      maxMatchesPerFile: nonNegInt(options.maxMatchesPerFile),
      smartCase: options.smartCase === false ? false : true,
      fileOffset: nonNegInt(options.cursor?._offset),
      pageSize: nonNegInt(options.pageSize),
      timeBudgetMs: nonNegInt(options.timeBudgetMs),
      enforceTimeBudget: Boolean(options.enforceTimeBudget),
      beforeContext: nonNegInt(options.beforeContext),
      afterContext: nonNegInt(options.afterContext),
      expectedIndexVersion: nonNegInt(options.cursor?._indexVersion),
    }, data => decodeGrepResult(data as WireGrepResult));
  }

  async scanFiles(): Promise<Result<void>> {
    return this.invoke("scan", {}, () => undefined);
  }

  async getScanProgress(): Promise<Result<ScanProgress>> {
    return this.invoke("progress", {}, data => decodeScanProgress(data as ScanProgress));
  }

  async waitForScan(timeoutMs = 5000): Promise<Result<boolean>> {
    return this.invoke("wait_for_scan", { timeoutMs: nonNegInt(timeoutMs, 5000) }, data => Boolean((data as { ready?: unknown } | undefined)?.ready));
  }

  async healthCheck(testPath = ""): Promise<Result<HealthCheck>> {
    if (testPath.includes("\0")) return err("NUL is not supported in native search input.");
    return this.invoke("health", { path: testPath }, data => data as HealthCheck);
  }
}

const clientGlobal = globalThis as typeof globalThis & {
  __metisSearchDaemonClientsV1?: Map<string, SearchDaemonClient>;
  __metisSearchDaemonFailedBinsV1?: Set<string>;
};
const sharedClients = clientGlobal.__metisSearchDaemonClientsV1 ??= new Map<string, SearchDaemonClient>();
const failedDaemonBins = clientGlobal.__metisSearchDaemonFailedBinsV1 ??= new Set<string>();

export function isDaemonBinaryFailed(binaryPath: string): boolean {
  return failedDaemonBins.has(binaryPath);
}

export function getSharedDaemonClient(binaryPath: string): SearchDaemonClient {
  let client = sharedClients.get(binaryPath);
  if (!client) {
    const useIpc =
      process.env.METIS_SEARCH_NO_DAEMON !== "1" &&
      process.env.METIS_SEARCH_DAEMON_BIN === undefined;
    client = new SearchDaemonClient(
      binaryPath,
      useIpc ? { ipcEndpoint: resolveSharedSearchEndpoint(binaryPath) } : {},
    );
    sharedClients.set(binaryPath, client);
  }
  return client;
}

export function createDaemonFileFinderStatic(
  binaryPath: string,
  loadFallback?: () => Promise<AsyncFileFinderStatic>,
): AsyncFileFinderStatic {
  const client = getSharedDaemonClient(binaryPath);
  return {
    async create(options: InitOptions): Promise<Result<AsyncFileFinderApi>> {
      if (loadFallback && failedDaemonBins.has(binaryPath)) {
        return (await loadFallback()).create(options);
      }
      const { result, startupFailed } = await client.createWithDiagnostics(options);
      if (result.ok || !startupFailed || !loadFallback) return result;
      failedDaemonBins.add(binaryPath);
      try {
        return await (await loadFallback()).create(options);
      } catch {
        return result;
      }
    },
  };
}
