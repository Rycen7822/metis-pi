// Narrow, explicit bridge from Pi's real ExtensionContext to this extension's
// stable display snapshot, checked against the supported public Pi types:
//   ctx.model: {id, name, provider, contextWindow} | undefined
//   ctx.thinkingLevel: ThinkingLevel | undefined   ("off" is a real level)
//   ctx.getContextUsage(): {tokens, contextWindow, percent} | undefined
//   ctx.cwd, ctx.mode ("tui" guards all chrome)
// All reads go through the LIVE context: its getters stay dynamic, so a
// model/effort switch shows up without a restart. Values are validated at the
// boundary — no unknown/as-any escape, invalid pieces degrade to "unknown".

import { calculateContextTokens, type ExtensionUIContext, type SessionEntryMetadata } from "@earendil-works/pi-coding-agent";
import type { CondenseContextUsage } from "../collaboration.ts";
import { CUSTOM_TYPE_CHAIN, CUSTOM_TYPE_SUMMARY } from "../condense/types.ts";

export interface ModelSnapshot {
  id: string;
  /** Optional display name; id remains the default display. */
  name?: string;
  /** Real provider id (kept verbatim when no display name is known). */
  provider?: string;
  contextWindow?: number;
}

export interface ContextUsageSnapshot {
  tokens: number | null;
  contextWindow: number;
  /** Previous request usage cannot establish the current window percentage. */
  percent: number | null;
  /** Omitted for the host's ordinary context usage. */
  source?: "condense-estimate" | "previous-request";
}

/** Structural subset of the real ExtensionContext. Shape-verified against the
 * host types by host-smoke; tests inject the same structural fakes. */
export interface HostContextLike {
  mode?: string;
  hasUI?: boolean;
  cwd?: string;
  model?: unknown;
  thinkingLevel?: unknown;
  getContextUsage?: () => unknown;
  sessionManager?: {
    getEntriesMetadata?: () => unknown[];
    getSessionId?: () => string;
    getLeafId?: () => string | null;
    getEntryMetadata?: (id: string) => SessionEntryMetadata | undefined;
  };
  ui?: Partial<UiSurface>;
}

type UiSurface = Pick<ExtensionUIContext,
  "setEditorComponent" | "getEditorComponent" | "setFooter" | "setHeader" | "setWidget" |
  "setWorkingMessage" | "setWorkingVisible" | "setWorkingIndicator" | "setStatus" | "theme">;

function isCondenseRewrite(entry: SessionEntryMetadata): boolean {
  if (entry.type === "custom") return entry.customType === CUSTOM_TYPE_CHAIN;
  return entry.type === "custom_message" && entry.customType === CUSTOM_TYPE_SUMMARY;
}

/** Recover freshness without loading message bodies or replaying the rewrite.
 * Undefined means normal host usage; null means a rewrite has no older receipt in this window. */
function usageBeforeCondenseRewrite(
  manager: HostContextLike["sessionManager"], leaf: string | null | undefined,
): number | null | undefined {
  if (!manager?.getEntryMetadata) return undefined;
  let rewritten = false;
  while (leaf) {
    const entry = manager.getEntryMetadata(leaf);
    if (!entry || entry.type === "compaction" || entry.type === "branch_summary") break;
    leaf = entry.parentId;
    if (isCondenseRewrite(entry)) rewritten = true;
    if (entry.type !== "message" || entry.message.role !== "assistant") continue;
    const { usage, stopReason } = entry.message;
    if (!usage || stopReason === "error" || stopReason === "aborted") continue;
    const tokens = calculateContextTokens(usage);
    if (Number.isFinite(tokens) && tokens > 0) return rewritten ? tokens : undefined;
  }
  return rewritten ? null : undefined;
}

/** Only verified journal-only changes can reuse the current usage sample. */
function onlyJournalAppends(manager: HostContextLike["sessionManager"], leaf: string | null | undefined,
  previous: string | null | undefined): boolean {
  if (!manager?.getEntryMetadata || previous === undefined) return false;
  try {
    // Bound work performed from render, including malformed/cyclic metadata.
    for (let hops = 0; hops < 128; hops++) {
      if (leaf === previous) return true;
      if (!leaf) return false;
      const entry = manager.getEntryMetadata(leaf);
      if (entry?.id !== leaf || entry.type !== "custom" || isCondenseRewrite(entry)) return false;
      leaf = entry.parentId;
    }
  } catch { /* Optional metadata cannot establish reuse; fall back to the native estimator. */ }
  return false;
}

function finiteNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function nonEmptyString(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

/** Validate a raw host model object into the display shape. Returns undefined
 * when no usable id exists (a model without id is not displayable). */
export function toModelSnapshot(model: unknown): ModelSnapshot | undefined {
  if (!model || typeof model !== "object") return undefined;
  const record = model as Record<string, unknown>;
  const id = nonEmptyString(record.id);
  if (!id) return undefined;
  const snapshot: ModelSnapshot = { id };
  const name = nonEmptyString(record.name);
  if (name) snapshot.name = name;
  const provider = nonEmptyString(record.provider);
  if (provider) snapshot.provider = provider;
  const contextWindow = finiteNumber(record.contextWindow);
  if (contextWindow !== undefined && contextWindow > 0) snapshot.contextWindow = contextWindow;
  return snapshot;
}

/** Validate a raw ContextUsage. Missing/invalid pieces become null, never NaN. */
export function toContextUsageSnapshot(raw: unknown): ContextUsageSnapshot | undefined {
  if (!raw || typeof raw !== "object") return undefined;
  const record = raw as Record<string, unknown>;
  const contextWindow = finiteNumber(record.contextWindow);
  if (contextWindow === undefined || contextWindow <= 0) return undefined;
  const tokens = finiteNumber(record.tokens);
  const percent = finiteNumber(record.percent);
  return { tokens: tokens ?? null, contextWindow, percent: percent !== undefined && percent >= 0 ? percent : null };
}

const THINKING_LEVELS = new Set(["off", "minimal", "low", "medium", "high", "xhigh", "max"]);

export class HostData {
  #ctx: HostContextLike | undefined;
  #revision = 0;
  #contextUsage: {
    model: ModelSnapshot | undefined;
    sessionId: string | undefined;
    leafId: string | null | undefined;
    read: () => unknown;
    value: ContextUsageSnapshot | undefined;
  } | undefined;

  #projectedTokens: number | undefined;

  /** Bind the live context (session_start) or clear it (shutdown). */
  bind(ctx: HostContextLike | undefined): void {
    this.#ctx = ctx;
    this.resetContextUsage();
  }

  resetContextUsage(): void {
    this.#projectedTokens = undefined;
    this.bump();
  }

  setCondenseContextUsage({ sessionId, tokens }: CondenseContextUsage): boolean {
    if (this.#ctx?.sessionManager?.getSessionId?.() !== sessionId) return false;
    this.#projectedTokens = tokens ?? undefined;
    if (tokens === null) this.bump();
    else this.bumpDisplay();
    return true;
  }

  /** Model/effort/context-impacting events bump the revision so a single
   * refresh never mixes a new model's window with an old model's percent. */
  bump(): void {
    this.#revision += 1;
    this.#contextUsage = undefined;
  }

  /** Native 1.4 getContextUsage() projects the persisted branch, not the
   * in-flight agent message. Revisit reuse if that host contract changes.
   * Without a known branch/model and a valid sample, keep retrying as before. */
  bumpDisplay(): void {
    this.#revision += 1;
    const cached = this.#contextUsage;
    if (!cached?.value || !cached.model || !cached.sessionId || cached.leafId === undefined)
      this.#contextUsage = undefined;
  }

  get revision(): number {
    return this.#revision;
  }

  get bound(): boolean {
    return this.#ctx !== undefined;
  }

  get mode(): string {
    return typeof this.#ctx?.mode === "string" ? this.#ctx.mode : "unknown";
  }

  get hasUI(): boolean {
    return this.#ctx?.hasUI === true;
  }

  /** True only for the real TUI process; print/json/rpc never get chrome. */
  get isTui(): boolean {
    return this.mode === "tui";
  }

  /** Read the model through the LIVE context (never a session_start copy). */
  getModel(): ModelSnapshot | undefined {
    return toModelSnapshot(this.#ctx?.model);
  }

  /** Current thinking level; "off" is a valid, explicitly shown level. */
  getThinkingLevel(): string | undefined {
    const level = this.#ctx?.thinkingLevel;
    return typeof level === "string" && THINKING_LEVELS.has(level) ? level : undefined;
  }

  getContextUsage(): ContextUsageSnapshot | undefined {
    const usage = this.getStoredContextUsage();
    const tokens = this.#projectedTokens;
    return usage && tokens !== undefined
      ? { ...usage, tokens, percent: tokens / usage.contextWindow * 100, source: "condense-estimate" } : usage;
  }

  private getStoredContextUsage(): ContextUsageSnapshot | undefined {
    const read = this.#ctx?.getContextUsage;
    if (typeof read !== "function") return undefined;
    try {
      const model = this.getModel();
      const manager = this.#ctx?.sessionManager;
      const sessionId = manager?.getSessionId?.();
      const leafId = manager?.getLeafId?.();
      const cached = this.#contextUsage;
      // The host rebuilds the entire persisted session projection here. Display
      // revisions can reuse it until a context-impacting event or live branch/
      // model change. The leaf check also covers entries appended AFTER our handler
      // (message_end, context edits and other extensions' custom entries).
      if (cached && cached.read === read && cached.sessionId === sessionId
        && cached.model?.id === model?.id && cached.model?.provider === model?.provider
        && cached.model?.contextWindow === model?.contextWindow
        && (cached.leafId === leafId || onlyJournalAppends(manager, leafId, cached.leafId))) {
        cached.leafId = leafId;
        return cached.value;
      }
      const native = toContextUsageSnapshot(read.call(this.#ctx));
      const previous = native && usageBeforeCondenseRewrite(manager, leafId);
      const value: ContextUsageSnapshot | undefined = native && previous !== undefined
        ? { ...native, tokens: previous, percent: null, source: "previous-request" } : native;
      this.#contextUsage = { model, sessionId, leafId, read, value };
      return value;
    } catch {
      // Keep the existing unavailable-on-failure contract, but do not cache a
      // transient failure as a successful empty/unknown sample.
      this.#contextUsage = undefined;
      return undefined;
    }
  }

  getCwd(): string {
    return typeof this.#ctx?.cwd === "string" ? this.#ctx.cwd : "";
  }

  /** Whether the live context exposes session metadata (footer
   * shows Σ only when the source truly exists — no fabricated zeros). */
  get hasSessionManager(): boolean {
    return typeof this.#ctx?.sessionManager?.getEntriesMetadata === "function";
  }

  get ui(): Partial<UiSurface> {
    return this.#ctx?.ui ?? {};
  }

  /** Session entries for the session-scope usage ledger (bounded reads only
   * on init/restore/verified structure changes — never per tick/render). */
  getSessionEntries(): unknown[] {
    const manager = this.#ctx?.sessionManager;
    if (!manager || typeof manager.getEntriesMetadata !== "function") return [];
    try {
      const entries = manager.getEntriesMetadata();
      return Array.isArray(entries) ? entries : [];
    } catch {
      return [];
    }
  }
}
