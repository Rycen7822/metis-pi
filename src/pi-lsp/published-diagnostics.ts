import { documentKey } from "./files.ts";
import type { LspDiagnostic, LspServerAdapter } from "./types.ts";

const PUBLISHED_DIAGNOSTICS_SETTLE_MS = 800;
const MAX_PUBLICATIONS = 256;
type Publication = { version: number; diagnostics: LspDiagnostic[] };

/** Owns publication versions, waiters and grace/settle timers, independent of JSON-RPC requests. */
export class PublishedDiagnostics {
  #publications = new Map<string, Publication>();
  #waiters = new Map<string, Set<{ onPublish: (publication: Publication) => void; reject: (reason: unknown) => void }>>();
  #pins = new Map<string, number>();
  #nextVersion = 0;
  #closedReason: string | undefined;
  #adapter: Pick<LspServerAdapter, "name" | "diagnosticsSettleMs">;
  #timeoutMs: number;

  constructor(adapter: Pick<LspServerAdapter, "name" | "diagnosticsSettleMs">, timeoutMs: number) {
    this.#adapter = adapter;
    this.#timeoutMs = timeoutMs;
  }

  get(uri: string) {
    return this.#publications.get(documentKey(uri));
  }

  pin(uri: string): () => void {
    const key = documentKey(uri);
    this.#pins.set(key, (this.#pins.get(key) ?? 0) + 1);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const count = (this.#pins.get(key) ?? 0) - 1;
      if (count > 0) this.#pins.set(key, count);
      else this.#pins.delete(key);
      this.#evictOverflow();
    };
  }

  #evictOverflow() {
    if (this.#publications.size <= MAX_PUBLICATIONS) return;
    for (const candidate of this.#publications.keys()) {
      if (this.#publications.size <= MAX_PUBLICATIONS) break;
      if (this.#waiters.has(candidate) || this.#pins.has(candidate)) continue;
      this.#publications.delete(candidate);
    }
  }

  publish(uri: string, diagnostics: LspDiagnostic[]) {
    const key = documentKey(uri);
    const previous = this.#publications.get(key);
    const publication = { version: ++this.#nextVersion, diagnostics };
    if (previous) this.#publications.delete(key);
    this.#publications.set(key, publication);
    this.#evictOverflow();
    for (const waiter of [...this.#waiters.get(key) ?? []]) waiter.onPublish(publication);
  }

  rejectAll(message: string) {
    this.#closedReason = message;
    for (const waiters of this.#waiters.values()) {
      for (const waiter of [...waiters]) waiter.reject(new Error(message));
    }
    this.#waiters.clear();
  }

  wait(
    uri: string,
    fallback?: { afterVersion: number; diagnostics: LspDiagnostic[]; waitMs: number },
  ) {
    if (this.#closedReason !== undefined) {
      return Promise.reject(new Error(this.#closedReason));
    }
    const key = documentKey(uri);
    return new Promise<LspDiagnostic[]>((resolve, reject) => {
      let settleTimer: NodeJS.Timeout | undefined;
      let fallbackTimer: NodeJS.Timeout | undefined;
      let overallTimer: NodeJS.Timeout | undefined;
      let sawNonEmptyPublication = false;
      let latestPublication: Publication | undefined;
      const afterVersion = fallback?.afterVersion ?? 0;

      const dispose = () => {
        if (settleTimer) clearTimeout(settleTimer);
        if (fallbackTimer) clearTimeout(fallbackTimer);
        if (overallTimer) clearTimeout(overallTimer);
        const set = this.#waiters.get(key);
        set?.delete(waiter);
        if (set && set.size === 0) this.#waiters.delete(key);
        this.#evictOverflow();
      };
      const settleWith = (diagnostics: LspDiagnostic[]) => {
        dispose();
        resolve(diagnostics);
      };
      const fail = (reason: unknown) => {
        dispose();
        reject(reason);
      };
      const onPublish = (publication: Publication) => {
        if (publication.version <= afterVersion) return;
        latestPublication = publication;
        if (fallback && publication.diagnostics.length === 0 && !sawNonEmptyPublication) return;
        sawNonEmptyPublication ||= publication.diagnostics.length > 0;
        if (fallbackTimer) clearTimeout(fallbackTimer);
        if (settleTimer) clearTimeout(settleTimer);
        settleTimer = setTimeout(
          () => settleWith((this.#publications.get(key) ?? latestPublication)?.diagnostics ?? []),
          this.#adapter.diagnosticsSettleMs ?? PUBLISHED_DIAGNOSTICS_SETTLE_MS,
        );
        settleTimer.unref?.();
      };

      const waiter = { onPublish, reject: fail };
      const set = this.#waiters.get(key) ?? new Set<typeof waiter>();
      set.add(waiter);
      this.#waiters.set(key, set);

      if (fallback) {
        fallbackTimer = setTimeout(
          () => {
            const latest = this.#publications.get(key) ?? latestPublication;
            settleWith(latest && latest.version > afterVersion ? latest.diagnostics : fallback.diagnostics);
          },
          Math.min(fallback.waitMs, this.#timeoutMs),
        );
        fallbackTimer.unref?.();
      }
      overallTimer = setTimeout(() => {
        const latest = this.#publications.get(key) ?? latestPublication;
        if (latest && latest.version > afterVersion) {
          settleWith(latest.diagnostics);
        } else if (fallback) {
          settleWith(fallback.diagnostics);
        } else {
          fail(new Error(`${this.#adapter.name} LSP did not return diagnostics for ${uri} before timeout.`));
        }
      }, this.#timeoutMs);
      overallTimer.unref?.();

      const existing = this.#publications.get(key);
      if (existing) onPublish(existing);
    });
  }
}
