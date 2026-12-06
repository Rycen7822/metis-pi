import { createHash } from "node:crypto";
import { createRequire } from "node:module";
import { Worker } from "node:worker_threads";
import { isDeepStrictEqual } from "node:util";
import { convertToLlm, estimateTokens, type SessionProjection } from "@earendil-works/pi-coding-agent";
import { loadNativeAddon } from "../native-helper/addon.ts";
import { getSharedHelperClient, NativeHelperClient, toWellFormedUtf8 } from "../native-helper/client.ts";

export interface TokenComparison {
  piBefore: number;
  piAfter: number;
  proxyDelta: number;
  proxyBefore?: number;
  proxyAfter?: number;
}
/** Shared objects are the fast path; rebuilt derived messages may preserve the same model-facing prefix. */
export function unchangedPrefixTokens(before: any[], after: any[]): number {
  let tokens = 0;
  for (let i = 0; i < Math.min(before.length, after.length); i++) {
    if (before[i] !== after[i] && !isDeepStrictEqual(convertToLlm([before[i]]), convertToLlm([after[i]]))) break;
    tokens += estimateTokens(before[i]);
  }
  return tokens;
}

type Job = {
  id: number; before: string[]; after: string[]; cacheKey: string;
  piBefore: number; piAfter: number; absolute: boolean;
  signal?: AbortSignal; abort: () => void;
  resolve: (result: TokenComparison | null) => void;
};

/** Content identity, including protection, recovery references and effective edits. */
export function projectionFingerprint(messages: any[]): string {
  const hash = createHash("sha256");
  for (const message of messages) hash.update(JSON.stringify(message)).update("\n");
  return hash.digest("hex");
}

// Keep brief pauses warm, but release the encoder after one minute without tokenization work.
const WORKER_IDLE_TIMEOUT_MS = 60_000;
// A flush alternates batch, stub and summary-overhead counts across concurrent candidates.
const MAX_CACHED_COMPARISONS = 64;
type ProxyCounts = Pick<TokenComparison, "proxyDelta" | "proxyBefore" | "proxyAfter">;
type RewriteMessage = Extract<SessionProjection["messages"][number], { role: "toolResult" | "custom" | "user" }>;
type RewriteCount = { before: number; after: number; piBefore: number; piAfter: number };
type EncoderBackend =
  | { readonly kind: "helper"; readonly client: NativeHelperClient; readonly unsubscribe: () => void }
  | { readonly kind: "worker"; readonly worker: Worker };
type BackendCompareResult = { delta?: number; before?: number; after?: number; error?: boolean };

const require = createRequire(import.meta.url);
let o200kEncoderPath: string | undefined;
function getO200kEncoderPath(): string {
  o200kEncoderPath ??= require.resolve("tiktoken/encoders/o200k_base.json");
  return o200kEncoderPath;
}

function rewriteFields(message: RewriteMessage) {
  return message.role === "toolResult"
    ? [message.role, message.toolCallId, message.toolName, message.content, message.isError]
    : [message.role, message.content];
}

/** One lazy encoder; FIFO keeps concurrent summary validations from displacing each other. */
export class TokenEstimator {
  private backend?: EncoderBackend;
  private retiring?: Promise<void>;
  private idleTimer?: ReturnType<typeof setTimeout>;
  private active?: Job;
  private activeAbort?: AbortController;
  private pending: Job[] = [];
  private nextId = 0;
  private cache = new Map<string, ProxyCounts>();
  private rewriteCounts = new Map<string, RewriteCount>();

  /** Ignore display metadata; cache counts, never admission decisions or archive validation. */
  async measureRewrite(before: RewriteMessage[], after: RewriteMessage[], signal: AbortSignal): Promise<RewriteCount | null> {
    signal.throwIfAborted();
    const key = projectionFingerprint([before.map(rewriteFields), after.map(rewriteFields)]);
    const cached = this.rewriteCounts.get(key);
    if (cached) return cached;
    const pi = (messages: RewriteMessage[]) => messages.reduce((sum, message) => sum + estimateTokens(message), 0);
    const piBefore = pi(before), piAfter = pi(after);
    const counts = await this.measure(before, after, signal);
    if (!counts) return null;
    signal.throwIfAborted();
    const result = { ...counts, piBefore, piAfter };
    const oldest = this.rewriteCounts.keys().next();
    if (this.rewriteCounts.size === MAX_CACHED_COMPARISONS && !oldest.done) this.rewriteCounts.delete(oldest.value);
    this.rewriteCounts.set(key, result);
    return result;
  }

  compare(before: any[], after: any[], signal?: AbortSignal, absolute = false): Promise<TokenComparison | null> {
    if (signal?.aborted) return Promise.resolve(null);
    // Pi counts remain full-context facts; shared identities are stable within this synchronous call.
    const piCounts = new Map<any, number>();
    const pi = (messages: any[]) => messages.reduce((total, message) => {
      let count = piCounts.get(message);
      if (count === undefined) { count = estimateTokens(message); piCounts.set(message, count); }
      return total + count;
    }, 0);
    const piBefore = pi(before), piAfter = pi(after);
    let snapshot: [string[], string[]], cacheKey: string;
    try {
      // Count only model-facing fields. In particular, custom.details/display
      // and tool execution metadata are not evidence sent to the model.
      const normalize = (messages: any[]) => convertToLlm(messages).map(message => JSON.stringify(message.role === "toolResult"
        ? { role: message.role, toolCallId: message.toolCallId, toolName: message.toolName,
          content: message.content, isError: message.isError }
        : { role: message.role, content: message.content }));
      let left = before, right = after;
      if (!absolute) {
        // The worker delta is additive per message. Cancel shared objects before serializing or
        // cloning them, preserving multiplicity; different objects still get full encoder checks.
        const copies = new Map<any, number>();
        for (const message of before) copies.set(message, (copies.get(message) ?? 0) + 1);
        for (const message of after) copies.set(message, (copies.get(message) ?? 0) - 1);
        const remaining = (messages: any[], sign: number) => messages.filter(message => {
          const count = copies.get(message) ?? 0;
          if (count * sign <= 0) return false;
          copies.set(message, count - sign);
          return true;
        });
        left = remaining(before, 1); right = remaining(after, -1);
      }
      snapshot = [normalize(left), normalize(right)];
      // Runtime owns full-source authorization. Encoder memoization counts only model-facing
      // fields, so render timestamps and display metadata must not force another measurement.
      const fingerprint = (messages: string[]) => {
        const hash = createHash("sha256");
        for (const message of messages) hash.update(message).update("\n");
        return hash.digest("hex");
      };
      cacheKey = `${absolute}:` + fingerprint(snapshot[0]) + ":" + fingerprint(snapshot[1]);
      const cached = this.cache.get(cacheKey);
      if (cached) {
        this.cache.delete(cacheKey);
        this.cache.set(cacheKey, cached);
        return Promise.resolve({ piBefore, piAfter, ...cached });
      }
      // Immutable counted text snapshots queued work now; the worker need not clone objects or serialize it again.
    }
    catch { return Promise.resolve(null); }
    const addon = loadNativeAddon();
    if (addon && !this.active && !this.retiring && this.pending.length === 0) {
      try {
        const raw = addon.compareTokensJson(JSON.stringify({
          encoder_path: getO200kEncoderPath(),
          before: snapshot[0].map(toWellFormedUtf8),
          after: snapshot[1].map(toWellFormedUtf8),
          absolute,
        }));
        const parsed = JSON.parse(raw) as BackendCompareResult;
        if (!parsed.error && typeof parsed.delta === "number" && Number.isFinite(parsed.delta)) {
          const measured: TokenComparison = {
            piBefore, piAfter,
            proxyDelta: parsed.delta, proxyBefore: parsed.before, proxyAfter: parsed.after,
          };
          this.cache.delete(cacheKey);
          this.cache.set(cacheKey, {
            proxyDelta: measured.proxyDelta, proxyBefore: measured.proxyBefore, proxyAfter: measured.proxyAfter,
          });
          if (this.cache.size > MAX_CACHED_COMPARISONS) {
            const oldest = this.cache.keys().next().value;
            if (oldest !== undefined) this.cache.delete(oldest);
          }
          return Promise.resolve(measured);
        }
      } catch {}
    }
    return new Promise(resolve => {
      const job: Job = { id: ++this.nextId, before: snapshot[0], after: snapshot[1], cacheKey, signal, resolve,
        piBefore, piAfter, absolute,
        abort: () => this.clear() };
      signal?.addEventListener("abort", job.abort, { once: true });
      if (this.active || this.retiring) this.pending.push(job);
      else this.start(job);
    });
  }

  async measure(before: any[], after: any[], signal?: AbortSignal): Promise<{ before: number; after: number } | null> {
    const result = await this.compare(before, after, signal, true);
    return result?.proxyBefore !== undefined && result.proxyAfter !== undefined
      ? { before: result.proxyBefore, after: result.proxyAfter } : null;
  }

  private finish(job: Job, result: TokenComparison | null) {
    job.signal?.removeEventListener("abort", job.abort);
    job.resolve(result);
  }

  private start(job: Job) {
    this.cancelIdleTimer();
    this.active = job;
    try {
      if (!this.backend) {
        const shared = getSharedHelperClient();
        if (shared) {
          let backend!: EncoderBackend;
          const offExit = shared.onExit(() => {
            if (this.backend === backend) this.clear();
          });
          const offRetire = shared.onRetire(() => {
            if (this.backend === backend) {
              this.backend = undefined;
              backend.kind === "helper" && backend.unsubscribe();
            }
          });
          backend = {
            kind: "helper",
            client: shared,
            unsubscribe: () => {
              offExit();
              offRetire();
            },
          };
          this.backend = backend;
        } else {
          const worker = new Worker(new URL("./token-worker.mjs", import.meta.url));
          const backend: EncoderBackend = { kind: "worker", worker };
          this.backend = backend;
          worker.on("message", (result: BackendCompareResult & { id?: number }) => {
            if (typeof result.id !== "number") return;
            this.onBackendResult(backend, result.id, result);
          });
          worker.on("error", () => { if (this.backend === backend) this.clear(); });
          worker.on("exit", () => { if (this.backend === backend) this.clear(); });
        }
      }
      const backend = this.backend;
      if (backend.kind === "helper") {
        const abort = new AbortController();
        this.activeAbort = abort;
        backend.client.ref();
        void backend.client.request<BackendCompareResult>("token_compare", {
          encoder_path: getO200kEncoderPath(),
          before: job.before.map(toWellFormedUtf8),
          after: job.after.map(toWellFormedUtf8),
          absolute: job.absolute,
        }, abort.signal).then(
          result => this.onBackendResult(backend, job.id, result),
          () => { if (this.backend === backend && this.active?.id === job.id) this.clear(); },
        );
      } else {
        backend.worker.ref();
        backend.worker.postMessage({ id: job.id, before: job.before, after: job.after, absolute: job.absolute });
      }
    } catch { this.clear(); }
  }

  private onBackendResult(backend: EncoderBackend, jobId: number, result: BackendCompareResult) {
    const current = this.active;
    if (this.backend !== backend || !current || current.id !== jobId) return;
    if (result.error || typeof result.delta !== "number" || !Number.isFinite(result.delta)) { this.clear(); return; }
    const measured: TokenComparison = {
      piBefore: current.piBefore, piAfter: current.piAfter,
      proxyDelta: result.delta, proxyBefore: result.before, proxyAfter: result.after,
    };
    this.cache.delete(current.cacheKey);
    this.cache.set(current.cacheKey, {
      proxyDelta: measured.proxyDelta, proxyBefore: measured.proxyBefore, proxyAfter: measured.proxyAfter,
    });
    if (this.cache.size > MAX_CACHED_COMPARISONS) {
      const oldest = this.cache.keys().next().value;
      if (oldest !== undefined) this.cache.delete(oldest);
    }
    this.active = undefined;
    this.activeAbort = undefined;
    this.finish(current, measured);
    const next = this.pending.shift();
    if (next) this.start(next);
    else this.scheduleIdleRelease(backend);
  }

  private cancelIdleTimer() {
    if (this.idleTimer) clearTimeout(this.idleTimer);
    this.idleTimer = undefined;
  }

  private scheduleIdleRelease(backend: EncoderBackend) {
    if (backend.kind === "helper") {
      // Shared helper owns its own unified idle timer across subsystems.
      return;
    }
    backend.worker.unref();
    this.idleTimer = setTimeout(() => {
      this.idleTimer = undefined;
      if (this.backend === backend && !this.active && !this.pending.length) this.retireBackend();
    }, WORKER_IDLE_TIMEOUT_MS);
    this.idleTimer.unref();
  }

  private retireBackend() {
    const backend = this.backend;
    this.backend = undefined;
    this.activeAbort?.abort();
    this.activeAbort = undefined;
    if (!backend) return;
    let retiring: Promise<void>;
    if (backend.kind === "helper") {
      backend.unsubscribe();
      retiring = backend.client.pendingCount === 0 ? backend.client.retire() : Promise.resolve();
    } else {
      backend.worker.unref();
      retiring = backend.worker.terminate().then(() => {});
    }
    this.retiring = retiring;
    void retiring.then(() => {
      if (this.retiring !== retiring) return;
      this.retiring = undefined;
      const next = this.pending.shift();
      if (next) this.start(next);
    }, () => {
      if (this.retiring !== retiring) return;
      this.retiring = undefined;
      this.clear();
    });
  }

  clear() {
    this.cancelIdleTimer();
    this.cache.clear();
    this.rewriteCounts.clear();
    if (this.active) this.finish(this.active, null);
    for (const job of this.pending) this.finish(job, null);
    this.active = undefined;
    this.pending = [];
    this.retireBackend();
  }
}
