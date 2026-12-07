import { estimateTokens, formatSize, type ExtensionAPI, type ExtensionContext } from "@earendil-works/pi-coding-agent";
import { declarationsEqual, getCurrentSystemMessage, getCurrentSystemPrompt } from "@earendil-works/pi-ai";
import { isMetisConfigTable, readMetisConfigSection, updateMetisConfig } from "../configuration/store.ts";
import { METIS_EVENTS, type BeforeRemoteCompactRequest } from "../collaboration.ts";
import { charTokens } from "./measure.ts";
import {
  ICON_STYLE_ORDER,
  type ContextViewSettings,
  type ConversationChange,
  type IconStyleName,
  type ModelIdentity,
  type RequestMessage,
  type RequestSnapshot,
  type SystemChange,
  type WireSummary,
} from "./types.ts";

export function readContextViewSettings(agentDir: string): ContextViewSettings {
  const { value } = readMetisConfigSection(agentDir, "contextView");
  if (!isMetisConfigTable(value)) return { enabled: true, iconStyle: "Square", mapCols: 16, mapRows: 16 };
  const rawStyle = typeof value.iconStyle === "string" ? value.iconStyle : "Square";
  const iconStyle: IconStyleName = (ICON_STYLE_ORDER as readonly string[]).includes(rawStyle) ? (rawStyle as IconStyleName) : "Square";
  const clampDim = (v: unknown) => (typeof v === "number" && Number.isInteger(v) ? Math.min(64, Math.max(4, v)) : 16);
  return {
    enabled: typeof value.enabled === "boolean" ? value.enabled : true,
    iconStyle,
    mapCols: clampDim(value.mapCols),
    mapRows: clampDim(value.mapRows),
  };
}

export function saveContextViewIconStyle(agentDir: string, iconStyle: IconStyleName): void {
  try {
    updateMetisConfig(agentDir, { contextView: { iconStyle } });
  } catch {}
}

interface PendingSnapshot {
  id: number;
  wireSummary?: WireSummary;
  materialize: () => RequestSnapshot;
}

export class SnapshotStore {
  private latest?: RequestSnapshot;
  private pending?: PendingSnapshot;
  private readonly listeners = new Set<(snap: RequestSnapshot | undefined) => void>();

  hasListeners(): boolean {
    return this.listeners.size > 0;
  }

  private isStaleId(id: number): boolean {
    const currentId = this.pending?.id ?? this.latest?.id;
    return currentId !== undefined && id < currentId;
  }

  private notify(snap: RequestSnapshot | undefined): void {
    for (const fn of this.listeners) fn(snap);
  }

  get(): RequestSnapshot | undefined {
    if (this.pending) {
      const pending = this.pending;
      this.pending = undefined;
      const snap = pending.materialize();
      this.latest = pending.wireSummary && !snap.wireSummary
        ? { ...snap, wireSummary: pending.wireSummary }
        : snap;
    }
    return this.latest;
  }

  publish(snapshot: RequestSnapshot): void {
    if (this.isStaleId(snapshot.id)) return;
    this.pending = undefined;
    this.latest = snapshot;
    this.notify(this.latest);
  }

  publishLazy(id: number, materialize: () => RequestSnapshot): void {
    if (this.isStaleId(id)) return;
    this.latest = undefined;
    this.pending = { id, materialize };
    if (this.listeners.size > 0) this.notify(this.get());
  }

  enrich(id: number, patch: Pick<RequestSnapshot, "systemChanges" | "conversationChanges">): void {
    if (!this.latest || this.latest.id !== id) return;
    this.latest = { ...this.latest, ...patch };
    this.notify(this.latest);
  }

  attachWireSummary(wire: WireSummary): void {
    if (this.pending) {
      this.pending.wireSummary = wire;
      if (this.listeners.size > 0) this.notify(this.get());
      return;
    }
    if (!this.latest) return;
    this.latest = { ...this.latest, wireSummary: wire };
    this.notify(this.latest);
  }

  clear(): void {
    if (!this.latest && !this.pending) return;
    this.latest = undefined;
    this.pending = undefined;
    this.notify(undefined);
  }

  subscribe(fn: (snap: RequestSnapshot | undefined) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }
}

export class CompactionGuard {
  private active = false;
  private readonly listeners = new Set<(active: boolean) => void>();
  private unsubBeforeRemote?: () => void;

  isCompacting(): boolean {
    return this.active;
  }

  subscribe(fn: (active: boolean) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private setActive(next: boolean): void {
    if (this.active === next) return;
    this.active = next;
    for (const fn of this.listeners) fn(next);
  }

  register(pi: ExtensionAPI): void {
    this.unsubBeforeRemote?.();
    this.unsubBeforeRemote = pi.events?.on?.(METIS_EVENTS.beforeRemoteCompact, (payload) => {
      this.setActive(true);
      const req = payload as Partial<BeforeRemoteCompactRequest> | undefined;
      if (req?.signal) {
        if (req.signal.aborted) this.setActive(false);
        else req.signal.addEventListener("abort", () => this.setActive(false), { once: true });
      }
    });
    pi.on("session_before_compact", () => { this.setActive(true); });
    pi.on("session_compact", () => { this.setActive(false); });
    pi.on("session_compact_failed", () => { this.setActive(false); });
    pi.on("session_start", () => { this.setActive(false); });
    pi.on("session_shutdown", () => { this.setActive(false); });
  }
}

function redactContentBlocks(content: unknown): unknown {
  if (typeof content === "string" || !Array.isArray(content)) return content;
  return content.map((block) => {
    if (!block || typeof block !== "object") return block;
    const b = block as Record<string, unknown>;
    if (b.type === "image" && typeof b.data === "string") {
      const approxBytes = Math.floor((b.data.length * 3) / 4);
      return { type: "text", text: `[image ${typeof b.mimeType === "string" ? b.mimeType : "binary"} ~${formatSize(approxBytes)}]` };
    }
    if (b.type === "text" && "textSignature" in b) {
      const { textSignature: _s, ...rest } = b;
      return rest;
    }
    if (b.type === "thinking" && typeof b.thinkingSignature === "string") {
      return { ...b, thinkingSignature: "x".repeat(b.thinkingSignature.length) };
    }
    if (b.type === "toolCall" && typeof b.thoughtSignature === "string") {
      return { ...b, thoughtSignature: "x".repeat(b.thoughtSignature.length) };
    }
    return b;
  });
}

export function redactMessage(msg: RequestMessage): RequestMessage {
  if (!("content" in msg)) return structuredClone(msg);
  return { ...structuredClone(msg), content: redactContentBlocks(msg.content) } as RequestMessage;
}

function messageText(msg: RequestMessage): string {
  if ("content" in msg) {
    if (typeof msg.content === "string") return msg.content;
    if (Array.isArray(msg.content)) {
      return msg.content
        .map((b) => {
          if (!b || typeof b !== "object") return "";
          const rec = b as unknown as Record<string, unknown>;
          if (rec.type === "text" && typeof rec.text === "string") return rec.text;
          if (rec.type === "thinking" && typeof rec.thinking === "string") return rec.thinking;
          if (rec.type === "toolCall" && typeof rec.name === "string") return `${rec.name}(${JSON.stringify(rec.arguments ?? {})})`;
          return `[${String(rec.type ?? "block")}]`;
        })
        .filter(Boolean)
        .join("\n");
    }
  }
  if ("summary" in msg && typeof msg.summary === "string") return msg.summary;
  if ("command" in msg && typeof msg.command === "string") return `$ ${msg.command}\n${String((msg as { output?: unknown }).output ?? "")}`;
  return "";
}

function canonicalMessageKey(msg: RequestMessage): string {
  const rec = msg as unknown as Record<string, unknown>;
  const stripped: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(rec)) {
    if (k === "timestamp" || k === "details" || k === "display" || k === "usage") continue;
    stripped[k] = v;
  }
  return JSON.stringify(stripped);
}

function contentToStr(content: unknown): string {
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content
      .map((b) => (b && typeof b === "object" && "text" in b && typeof (b as { text?: unknown }).text === "string"
        ? (b as { text: string }).text : ""))
      .filter(Boolean)
      .join("\n");
  }
  return "";
}

export function diffSystemState(
  baseMessages: readonly RequestMessage[],
  requestMessages: readonly RequestMessage[],
): SystemChange[] {
  const baseSys = getCurrentSystemMessage(baseMessages);
  const reqSys = getCurrentSystemMessage(requestMessages);
  if (!reqSys) return [];
  const changes: SystemChange[] = [];
  const baseContent = baseSys ? contentToStr(baseSys.content) : "";
  const reqContent = contentToStr(reqSys.content);
  if (reqContent !== baseContent) changes.push({ type: "content", text: reqContent });

  const baseSec = baseSys?.sections ?? {};
  const reqSec = reqSys.sections ?? {};
  const allNames = new Set([...Object.keys(baseSec), ...Object.keys(reqSec)]);
  for (const name of allNames) {
    const bv = baseSec[name] ?? null;
    const rv = reqSec[name] ?? null;
    if (bv !== rv) changes.push({ type: "section", name, text: rv });
  }

  const baseTools = new Map((baseSys?.toolsAdded ?? []).map((t) => [t.name, t]));
  const reqTools = new Map((reqSys.toolsAdded ?? []).map((t) => [t.name, t]));
  for (const [name, tool] of reqTools) {
    const prev = baseTools.get(name);
    if (!prev || !declarationsEqual(prev, tool)) changes.push({ type: "tool", name, declaration: tool });
  }
  for (const name of baseTools.keys()) {
    if (!reqTools.has(name)) changes.push({ type: "tool", name, declaration: null });
  }
  return changes;
}

function messageLabel(msg: RequestMessage): { label: string; customType?: string; sourceLabel?: string } {
  if (msg.role === "custom") {
    const details = (msg as { details?: unknown }).details;
    const src = details && typeof details === "object" && typeof (details as { source?: unknown }).source === "string"
      ? (details as { source: string }).source
      : undefined;
    return { label: `custom:${msg.customType}`, customType: msg.customType, ...(src ? { sourceLabel: src } : {}) };
  }
  if (msg.role === "toolResult") return { label: `toolResult:${msg.toolName}` };
  return { label: msg.role };
}

export function diffConversationMessages(
  baseMessages: readonly RequestMessage[],
  requestMessages: readonly RequestMessage[],
): ConversationChange[] {
  const base = baseMessages.filter((m) => m.role !== "system");
  const req = requestMessages.filter((m) => m.role !== "system");
  const baseKeys = base.map(canonicalMessageKey);
  const reqKeys = req.map(canonicalMessageKey);

  let prefix = 0;
  while (prefix < baseKeys.length && prefix < reqKeys.length && baseKeys[prefix] === reqKeys[prefix]) prefix++;
  let bEnd = baseKeys.length;
  let rEnd = reqKeys.length;
  while (bEnd > prefix && rEnd > prefix && baseKeys[bEnd - 1] === reqKeys[rEnd - 1]) { bEnd--; rEnd--; }
  if (prefix === bEnd && prefix === rEnd) return [];

  const changes: ConversationChange[] = [];
  const delSlice = base.slice(prefix, bEnd);
  const addSlice = req.slice(prefix, rEnd);
  const paired = Math.min(delSlice.length, addSlice.length);

  for (let i = 0; i < paired; i++) {
    const bMsg = delSlice[i]!;
    const rMsg = addSlice[i]!;
    if (bMsg.role === rMsg.role) {
      const bText = messageText(redactMessage(bMsg));
      const rText = messageText(redactMessage(rMsg));
      changes.push({
        change: "modified",
        role: rMsg.role,
        ...messageLabel(rMsg),
        text: rText,
        baseText: bText,
        tokens: Math.max(charTokens(rText.length), estimateTokens(rMsg)),
        baseTokens: Math.max(charTokens(bText.length), estimateTokens(bMsg)),
        message: redactMessage(rMsg),
      });
    } else {
      const bText = messageText(redactMessage(bMsg));
      changes.push({
        change: "deleted",
        role: bMsg.role,
        ...messageLabel(bMsg),
        text: "",
        baseText: bText,
        tokens: 0,
        baseTokens: Math.max(charTokens(bText.length), estimateTokens(bMsg)),
      });
      const rText = messageText(redactMessage(rMsg));
      changes.push({
        change: "added",
        role: rMsg.role,
        ...messageLabel(rMsg),
        text: rText,
        tokens: Math.max(charTokens(rText.length), estimateTokens(rMsg)),
        message: redactMessage(rMsg),
      });
    }
  }
  for (let i = paired; i < delSlice.length; i++) {
    const bMsg = delSlice[i]!;
    const bText = messageText(redactMessage(bMsg));
    changes.push({
      change: "deleted",
      role: bMsg.role,
      ...messageLabel(bMsg),
      text: "",
      baseText: bText,
      tokens: 0,
      baseTokens: Math.max(charTokens(bText.length), estimateTokens(bMsg)),
    });
  }
  for (let i = paired; i < addSlice.length; i++) {
    const rMsg = addSlice[i]!;
    const rText = messageText(redactMessage(rMsg));
    changes.push({
      change: "added",
      role: rMsg.role,
      ...messageLabel(rMsg),
      text: rText,
      tokens: Math.max(charTokens(rText.length), estimateTokens(rMsg)),
      message: redactMessage(rMsg),
    });
  }
  return changes;
}

function needsContentRedaction(content: unknown): boolean {
  if (!Array.isArray(content)) return false;
  for (const block of content) {
    if (!block || typeof block !== "object") continue;
    const b = block as Record<string, unknown>;
    if ((b.type === "image" && typeof b.data === "string")
      || (b.type === "text" && "textSignature" in b)
      || (b.type === "thinking" && typeof b.thinkingSignature === "string")
      || (b.type === "toolCall" && typeof b.thoughtSignature === "string")) {
      return true;
    }
  }
  return false;
}

function stripHeavyMediaForLazyCapture(msg: RequestMessage): RequestMessage {
  if (!("content" in msg) || !needsContentRedaction(msg.content)) return msg;
  return { ...msg, content: redactContentBlocks(msg.content) } as RequestMessage;
}

function jsonEscapedUtf8Length(text: string): number {
  let bytes = 2;
  let chunkStart = 0;
  const n = text.length;
  for (let i = 0; i < n; i++) {
    const code = text.charCodeAt(i);
    if (code >= 0x20 && code < 0x80 && code !== 0x22 && code !== 0x5c) continue;
    if (i > chunkStart) bytes += i - chunkStart;
    if (code === 0x22 || code === 0x5c || code === 0x08 || code === 0x0c || code === 0x0a || code === 0x0d || code === 0x09) {
      bytes += 2;
    } else if (code < 0x20) {
      bytes += 6;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff) {
      const next = i + 1 < n ? text.charCodeAt(i + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        i++;
      } else {
        bytes += 6;
      }
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      bytes += 6;
    } else {
      bytes += 3;
    }
    chunkStart = i + 1;
  }
  if (n > chunkStart) bytes += n - chunkStart;
  return bytes;
}

function jsonUtf8ByteLength(value: unknown): number {
  let extra = 0;
  const skeleton = JSON.stringify(value, (_k, v) => {
    if (typeof v === "string" && v.length >= 2048) {
      extra += jsonEscapedUtf8Length(v) - 2;
      return "";
    }
    return v;
  });
  return skeleton === undefined ? 0 : Buffer.byteLength(skeleton, "utf8") + extra;
}

function readBaselineAtLeaf(sessionManager: ExtensionContext["sessionManager"], leafId: string | null): readonly RequestMessage[] {
  const proj = sessionManager.buildSessionProjection() as {
    messages: readonly RequestMessage[];
    entries?: readonly { sourceEntry?: { id?: string }; messages?: readonly RequestMessage[] }[];
  };
  if (leafId && sessionManager.getLeafId() !== leafId && Array.isArray(proj.entries)) {
    const idx = proj.entries.findIndex((e) => e.sourceEntry?.id === leafId);
    if (idx >= 0) {
      const sliced: RequestMessage[] = [];
      for (let i = 0; i <= idx; i++) {
        const msgs = proj.entries[i]?.messages;
        if (msgs) sliced.push(...msgs);
      }
      return sliced;
    }
  }
  return proj.messages;
}

export function registerContextCapture(pi: ExtensionAPI, store: SnapshotStore, compaction: CompactionGuard): () => void {
  let nextId = 1;
  let sessionEpoch = 0;
  let lastHiddenTools: string[] = [];
  let unsubPrepared: (() => void) | undefined;

  compaction.register(pi);

  const attachPreparedListener = () => {
    if (unsubPrepared || !pi.onProviderRequestPrepared) return;
    unsubPrepared = pi.onProviderRequestPrepared(({ payload, model }) => {
      try {
        const rec = payload && typeof payload === "object" ? (payload as Record<string, unknown>) : {};
        const tools = Array.isArray(rec.tools) ? rec.tools.length : 0;
        const payloadBytes = jsonUtf8ByteLength(payload);
        store.attachWireSummary({
          provider: model.provider,
          api: model.api,
          model: model.id,
          toolCount: tools,
          payloadBytes,
        });
      } catch {}
    });
  };
  attachPreparedListener();

  const invalidateStore = () => {
    sessionEpoch++;
    store.clear();
  };

  pi.on("before_agent_start", (event) => {
    const hidden = (event as { systemPromptOptions?: { hiddenTools?: readonly string[] } }).systemPromptOptions?.hiddenTools;
    lastHiddenTools = Array.isArray(hidden) ? [...hidden] : [];
  });

  pi.on("context_with_system", (event, ctx: ExtensionContext) => {
    if (!ctx.hasUI) return;
    if ((ctx as { signal?: AbortSignal }).signal?.aborted) return;
    const captureId = nextId++;
    const captureEpoch = sessionEpoch;
    const leafId = ctx.sessionManager.getLeafId();
    const systemPrompt = ctx.getSystemPrompt();
    const model: ModelIdentity | undefined = ctx.model
      ? { provider: ctx.model.provider, api: ctx.model.api, id: ctx.model.id }
      : undefined;
    const modelLabel = ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : undefined;
    const hiddenTools = [...lastHiddenTools];
    const baseMeta = {
      id: captureId,
      capturedAt: Date.now(),
      leafId,
      model,
      modelLabel,
      systemPrompt,
      hiddenTools,
    };
    const forcedPromptFor = (baseline: readonly RequestMessage[]) => {
      const baselinePrompt = getCurrentSystemPrompt(baseline);
      return baselinePrompt !== undefined && systemPrompt !== baselinePrompt ? systemPrompt : undefined;
    };

    if (!store.hasListeners()) {
      const reqMessages = event.messages.map(stripHeavyMediaForLazyCapture);
      const sessionManager = ctx.sessionManager;
      store.publishLazy(captureId, () => {
        const baseline = readBaselineAtLeaf(sessionManager, leafId);
        return {
          ...baseMeta,
          forcedPrompt: forcedPromptFor(baseline),
          systemChanges: diffSystemState(baseline, reqMessages),
          conversationChanges: diffConversationMessages(baseline, reqMessages),
          requestMessages: reqMessages.map(redactMessage),
        };
      });
      return;
    }

    const baseline = ctx.sessionManager.buildSessionProjection().messages;
    const reqMessages = [...event.messages];

    store.publish({
      ...baseMeta,
      forcedPrompt: forcedPromptFor(baseline),
      systemChanges: [],
      conversationChanges: [],
      requestMessages: reqMessages.map(redactMessage),
    });

    setImmediate(() => {
      if (captureEpoch !== sessionEpoch) return;
      try {
        const systemChanges = diffSystemState(baseline, reqMessages);
        const conversationChanges = diffConversationMessages(baseline, reqMessages);
        store.enrich(captureId, { systemChanges, conversationChanges });
      } catch {}
    });
  });

  pi.on("session_start", () => {
    lastHiddenTools = [];
    invalidateStore();
    attachPreparedListener();
  });

  pi.on("session_compact", invalidateStore);
  pi.on("session_tree", invalidateStore);
  pi.on("model_select", invalidateStore);

  pi.on("session_shutdown", () => {
    lastHiddenTools = [];
    invalidateStore();
    unsubPrepared?.();
    unsubPrepared = undefined;
  });

  return () => {
    unsubPrepared?.();
    unsubPrepared = undefined;
  };
}
