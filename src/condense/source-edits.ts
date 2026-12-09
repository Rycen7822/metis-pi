import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import { reverseBranchEntryReferences } from "../session-history.ts";
import { bareToolCallId } from "./occurrence-key.ts";
import { normalizeSummaryToolCallRefs } from "./summary-refs.ts";
import { CUSTOM_TYPE_SUMMARY } from "./types.ts";

export type NativeProjection = ReturnType<ExtensionContext["sessionManager"]["buildSessionProjection"]>;
export const MESSAGE_SOURCES = { entries: "message-sources" } as const;

export const summaryIdentity = (message: any): string =>
  JSON.stringify([message.timestamp, message.content, message.details]);

export const summaryToolIds = (message: any): string[] =>
  message.customType === CUSTOM_TYPE_SUMMARY
    ? normalizeSummaryToolCallRefs(message.details).map(ref => bareToolCallId(ref.toolCallId))
    : [];

export type SourceEdits = ReturnType<typeof readSourceEdits>;

/** Transient read view of source edits in a projection; never a writer's authorization across awaits. */
export function readSourceEdits(
  ctx: ExtensionContext,
  projection: NativeProjection = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES),
) {
  const changedToolIds = new Set<string>();
  const editedToolIds = new Set<string>();
  const editedSummaries = new Set<string>();
  for (const { sourceEntry: source, messages } of projection.entries) {
    const summary = source.type === "custom_message" && source.customType === CUSTOM_TYPE_SUMMARY;
    const original: any = source.type === "message" ? source.message : summary ? source : undefined;
    if (!original || (!summary && original.role !== "toolResult" && original.role !== "assistant")) continue;
    const effective = messages[0];
    // Unedited native projections share evidence; avoid serializing its payloads.
    if (
      messages.length === 1 && effective && "content" in effective && effective.content === original.content
      && ("details" in effective ? effective.details : undefined) === original.details
      && (!summary || effective.role === "custom")
    ) continue;
    const sameEvidence = messages.length === 1
      && JSON.stringify([(effective as any).content, (effective as any).details]) === JSON.stringify([original.content, original.details]);
    // Prompt protection ignores ordinary execution metadata; source freshness does not.
    const unchanged = summary
      ? sameEvidence && effective?.role === "custom"
      : messages.length === 1 && effective && "content" in effective && JSON.stringify(effective.content) === JSON.stringify(original.content);
    if (sameEvidence && unchanged) continue;
    const ids = summary
      ? summaryToolIds(source)
      : original.role === "toolResult"
        ? [original.toolCallId]
        : (original.content ?? []).filter((block: any) => block.type === "toolCall").map((block: any) => block.id);
    if (!sameEvidence) ids.forEach((id: string) => changedToolIds.add(id));
    if (unchanged) continue;
    ids.forEach((id: string) => editedToolIds.add(id));
    if (summary) for (const message of messages) editedSummaries.add(summaryIdentity(message));
  }
  return { projection, changedToolIds, editedToolIds, editedSummaries };
}

export function indexAnchorIds(entries: NativeProjection["entries"]) {
  type Anchor = { id: string; ordinal: number };
  const starts = new Map<number, Anchor | undefined>();
  const finals = new Map<number, Anchor | undefined>();
  const roles = new Map<string, Anchor | undefined>();
  for (const [ordinal, entry] of entries.entries()) {
    for (const message of entry.messages) {
      if (Number.isNaN(message.timestamp)) continue;
      const key = `${message.role}:${message.timestamp}`;
      if (!roles.has(key)) roles.set(key, { id: entry.sourceEntry.id, ordinal });
      else if (roles.get(key)?.ordinal !== ordinal) roles.set(key, undefined);
      const anchors = message.role === "assistant" ? finals : message.role === "user" || message.role === "custom" ? starts : undefined;
      if (!anchors) continue;
      if (anchors.has(message.timestamp)) {
        if (anchors.get(message.timestamp)?.ordinal !== ordinal) anchors.set(message.timestamp, undefined);
      } else {
        anchors.set(message.timestamp, { id: entry.sourceEntry.id, ordinal });
      }
    }
  }
  return (role: "start" | "final", timestamp: number, messageRole?: string) =>
    (messageRole ? roles.get(`${messageRole}:${timestamp}`) : (role === "start" ? starts : finals).get(timestamp))?.id;
}

export function hasActiveDurableSummary(sessionManager: ExtensionContext["sessionManager"]): boolean {
  let stopAtFirstKeptId: string | undefined;
  let sawCompaction = false;
  for (const ref of reverseBranchEntryReferences(sessionManager)) {
    if (ref.type === "custom_message" && ref.customType === CUSTOM_TYPE_SUMMARY) return true;
    if (ref.type === "compaction") {
      if (!sawCompaction) {
        sawCompaction = true;
        if (!ref.firstKeptEntryId) break;
        stopAtFirstKeptId = ref.firstKeptEntryId;
        continue;
      }
      if (stopAtFirstKeptId && ref.id === stopAtFirstKeptId) break;
      continue;
    }
    if (stopAtFirstKeptId && ref.id === stopAtFirstKeptId) break;
  }
  return false;
}
