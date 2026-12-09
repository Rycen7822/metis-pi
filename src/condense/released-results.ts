import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { projectBranchMessages } from "./batch-capture.ts";
import type { ProjectionEvidence } from "./indexer.ts";
import { bareToolCallId, occKey } from "./occurrence-key.ts";
import { isProtected, type ProtectionConfig } from "./protected.ts";
import { toolResultStub } from "./pruner.ts";
import { inGraceRecoveryToolCallIds } from "./recovery-grace.ts";
import type { NativeProjection, SourceEdits } from "./source-edits.ts";

const ARCHIVED_RELEASE_MIN_CHARS = 4096;

interface ReleasedEntry {
  deltaChars: number;
  stubText: string;
  entryId?: string;
  supersededPath?: string;
}

function toolResultKey(msg: { toolCallId: string; timestamp?: unknown }): string {
  return typeof msg.timestamp === "number" ? occKey(msg.toolCallId, msg.timestamp) : msg.toolCallId;
}

function estimateToolResultChars(msg: any): number {
  let total = 0;
  if (Array.isArray(msg.content)) {
    for (const block of msg.content) {
      if (!block || typeof block !== "object") continue;
      if (typeof block.text === "string") total += block.text.length;
      else if (typeof block.data === "string") total += block.data.length;
    }
  }
  if (msg.details !== undefined) total += 1024;
  return total;
}

/** Tracks archived tool results released from in-memory session state and restores them when needed. */
export class ReleasedToolResultsTracker {
  private readonly released = new Map<string, ReleasedEntry>();

  get size(): number {
    return this.released.size;
  }

  keys(): IterableIterator<string> {
    return this.released.keys();
  }

  clear(): void {
    this.released.clear();
  }

  restoreIfNeeded(params: {
    pi: ExtensionAPI;
    ctx: ExtensionContext;
    eventMessages: any[];
    projection: NativeProjection;
    source: SourceEdits;
    evidence: ReadonlyMap<string, ProjectionEvidence>;
    enabled: boolean;
    occEnabled: boolean;
    protection: ProtectionConfig;
    recoveryGraceTurns: number;
    supersedeActivated: ReadonlySet<string>;
  }): any[] {
    if (this.released.size === 0) return params.eventMessages;
    const {
      pi, ctx, eventMessages, projection, source, evidence, enabled,
      occEnabled, protection, recoveryGraceTurns, supersedeActivated,
    } = params;
    const inGrace = enabled ? inGraceRecoveryToolCallIds(eventMessages, recoveryGraceTurns) : undefined;
    const keysToRestore = new Set<string>();
    for (const [key, entry] of this.released.entries()) {
      if (!enabled || source.editedToolIds.has(bareToolCallId(key)) || inGrace?.has(key)) {
        keysToRestore.add(key);
        continue;
      }
      if (entry.supersededPath !== undefined) {
        if (
          occEnabled || source.editedToolIds.size > 0 || !supersedeActivated.has(key)
          || !isProtected("read", { path: entry.supersededPath }, protection)
        ) keysToRestore.add(key);
        continue;
      }
      const record = evidence.get(key);
      if (
        !record || record.archiveOnly || record.metadataUnavailable
        || isProtected(record.toolName, { path: record.argumentPath }, protection)
      ) keysToRestore.add(key);
    }
    if (keysToRestore.size === 0) return eventMessages;

    const restoredByKey = new Map<string, any>();
    for (const candidate of projection.messages as any[]) {
      if (candidate?.role !== "toolResult") continue;
      const candKey = toolResultKey(candidate);
      if (keysToRestore.has(candKey) && !restoredByKey.has(candKey)) restoredByKey.set(candKey, candidate);
    }
    if (restoredByKey.size < keysToRestore.size) {
      for (const key of keysToRestore) {
        if (restoredByKey.has(key)) continue;
        const entryId = this.released.get(key)?.entryId;
        const entry = entryId ? ctx.sessionManager.getEntryForScan(entryId) : undefined;
        if (!entry) continue;
        for (const candidate of projectBranchMessages([entry]) as any[]) {
          if (candidate?.role === "toolResult" && toolResultKey(candidate) === key) {
            restoredByKey.set(key, candidate);
            break;
          }
        }
      }
    }
    if (restoredByKey.size === 0) return eventMessages;

    const restorations: { toolCallId: string; timestamp?: number; message: any }[] = [];
    const nextMessages = eventMessages.map((msg) => {
      if (msg?.role !== "toolResult") return msg;
      const key = toolResultKey(msg);
      const entry = this.released.get(key);
      if (!entry || !keysToRestore.has(key)) return msg;
      this.released.delete(key);
      // Only overwrite if `eventMessages` still holds our stub; keep newer edits intact.
      const stillStub = Array.isArray(msg.content) && msg.content.length === 1
        && msg.content[0]?.type === "text" && msg.content[0].text === entry.stubText;
      const original = stillStub ? restoredByKey.get(key) : undefined;
      if (!original) return msg;
      restorations.push({
        toolCallId: msg.toolCallId,
        timestamp: typeof msg.timestamp === "number" ? msg.timestamp : undefined,
        message: original,
      });
      return original;
    });
    if (restorations.length > 0) pi.restoreArchivedToolResults?.(restorations);
    return nextMessages;
  }

  measureDelta(messages: any[]): number {
    if (this.released.size === 0) return 0;
    let delta = 0;
    for (const msg of messages) {
      if (msg?.role === "toolResult") delta += this.released.get(toolResultKey(msg))?.deltaChars ?? 0;
    }
    return delta;
  }

  releaseArchived(params: {
    pi: ExtensionAPI;
    baseMessages: any[];
    projectedMessages: any[];
    projection: NativeProjection;
    evidence: ReadonlyMap<string, ProjectionEvidence>;
    occEnabled: boolean;
    protection: ProtectionConfig;
    supersedeActivated: ReadonlySet<string>;
  }): void {
    const { pi, baseMessages, projectedMessages, projection, evidence, occEnabled, protection, supersedeActivated } = params;
    if (typeof pi.releaseArchivedToolResults !== "function") return;
    const keptRefs = new Set<unknown>(projectedMessages);
    const projectedStubByKey = new Map<string, string | null>();
    for (const msg of projectedMessages) {
      if (msg?.role !== "toolResult") continue;
      const stub = Array.isArray(msg.content) && msg.content.length === 1 && msg.content[0]?.type === "text"
        && typeof msg.content[0].text === "string" && msg.content[0].text.length < 2048
        ? msg.content[0].text : null;
      projectedStubByKey.set(toolResultKey(msg), stub);
    }
    const replacements: { toolCallId: string; timestamp?: number; stubText: string }[] = [];
    let entryIdByKey: Map<string, string> | undefined;
    const getEntryId = (key: string) => {
      if (!entryIdByKey) {
        entryIdByKey = new Map<string, string>();
        for (const entry of projection.entries) {
          for (const em of entry.messages as any[]) {
            if (em?.role === "toolResult") entryIdByKey.set(toolResultKey(em), entry.sourceEntry.id);
          }
        }
      }
      return entryIdByKey.get(key);
    };
    for (const msg of baseMessages) {
      if (msg?.role !== "toolResult" || keptRefs.has(msg)) continue;
      const rawChars = estimateToolResultChars(msg);
      if (rawChars < ARCHIVED_RELEASE_MIN_CHARS) continue;
      const key = toolResultKey(msg);
      const projectedStub = projectedStubByKey.get(key);
      if (projectedStub === null) continue;
      const record = evidence.get(key);
      let stubText: string | undefined;
      let supersededPath: string | undefined;
      if (
        record && !record.archiveOnly && !record.metadataUnavailable && record.archiveComplete !== false
        && !isProtected(record.toolName, { path: record.argumentPath }, protection)
      ) {
        stubText = projectedStub ?? toolResultStub(msg, record, record.ref).content?.[0]?.text;
      } else if (
        !occEnabled && supersedeActivated.has(key)
        && typeof projectedStub === "string" && projectedStub.startsWith("[Superseded: ")
      ) {
        const match = /^\[Superseded: (.+?) was read again later in this conversation/.exec(projectedStub);
        if (match && getEntryId(key)) {
          stubText = projectedStub;
          supersededPath = match[1];
        }
      }
      if (typeof stubText !== "string" || stubText.length >= rawChars) continue;
      replacements.push({
        toolCallId: msg.toolCallId,
        timestamp: typeof msg.timestamp === "number" ? msg.timestamp : undefined,
        stubText,
      });
      this.released.set(key, {
        deltaChars: rawChars - stubText.length,
        stubText,
        entryId: getEntryId(key),
        ...(supersededPath !== undefined ? { supersededPath } : {}),
      });
    }
    if (replacements.length > 0) pi.releaseArchivedToolResults(replacements);
  }
}
