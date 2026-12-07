import type { AssistantMessage, UserMessage } from "@earendil-works/pi-ai";
import { CUSTOM_TYPE_SUMMARY } from "./types.ts";
import type { ChainBounds, SingleChainCompressionEntry } from "./types.ts";
import { substituteBlockRefs } from "./nested-placeholders.ts";
import { extractToolResultText } from "./batch-capture.ts";
import { consumedToolResults, isChainAnchorCustom, isConversationBoundary } from "./chain-detector.ts";
import { bareToolCallId, occKey, resultTimestampOf } from "./occurrence-key.ts";
import type { DiagnosticSink } from "./diagnostics.ts";
import { isSubagentControl } from "./protected.ts";
import { retainSummaryGroup } from "./summary-refs.ts";

export function isPerBatchSummaryMessage(msg: any): boolean {
  return msg.role === "custom" && msg.customType === CUSTOM_TYPE_SUMMARY;
}

function summaryRefs(msg: any): { toolCallId: string; resultTimestamp?: number }[] {
  return msg.details?.toolCallRefs ?? [];
}

/**
 * A ref with a `resultTimestamp` is matched by exact occurrence key against
 * `droppedOccKeys` - a live turn reusing a dropped chain's bare id must not
 * suppress that live turn's summary. A ref with no `resultTimestamp` (legacy)
 * falls back to bare-id membership in `droppedBareIds`, since no occurrence
 * discriminant was ever recorded for it.
 */
export function perBatchSummaryOverlapsDropped(
  msg: any,
  droppedOccKeys: ReadonlySet<string>,
  droppedBareIds?: ReadonlySet<string>,
): boolean {
  return summaryRefs(msg).some((r) =>
    r.resultTimestamp !== undefined
      ? droppedOccKeys.has(occKey(r.toolCallId, r.resultTimestamp))
      : droppedBareIds?.has(bareToolCallId(r.toolCallId)) === true,
  );
}

export function withoutThinkingBlocks(msg: AssistantMessage): AssistantMessage {
  return { ...msg, content: msg.content.filter((c) => c.type !== "thinking") };
}

export function buildSyntheticChainMessage(
  entry: SingleChainCompressionEntry,
  summary: string,
  blockSummaryLookup?: (blockId: string) => string | undefined,
  protectedOutputs: { tool: string; text: string }[] = [],
): UserMessage & { metisDerived: { kind: "condense-chain"; blockId: string } } {
  const resolvedSummary = blockSummaryLookup
    ? substituteBlockRefs(summary, blockSummaryLookup, { selfBlockId: entry.blockId })
    : summary;
  const tools = entry.toolRefs.join(",");
  const protectedBlocks = protectedOutputs
    .map((p) => `\n\n<protected-output tool="${p.tool}">\n${p.text}\n</protected-output>`)
    .join("");
  return {
    role: "user",
    metisDerived: { kind: "condense-chain", blockId: entry.blockId },
    content: [
      {
        type: "text",
        text: `<compressed-chain id="${entry.blockId}" tools="${tools}">\n${resolvedSummary}${protectedBlocks}\n</compressed-chain>`,
      },
    ],
    // compressedAt is the deterministic timestamp — set at compression-decision time,
    // never collides with real user messages whose timestamps come from the live session clock
    timestamp: entry.compressedAt,
  };
}

/**
 * Builds a source-local resolver for persisted chain index ranges.
 *
 * New half-open groups use explicit checkpoint roles; committed legacy ranges
 * retain their user/custom → final-assistant anchors. Each anchor must be unique.
 * bodyStart includes an assistant checkpoint only when its calls belong to the
 * group; user/custom anchors remain outside the replacement body. Never infer a
 * drop from bare tool IDs or a timestamp window when an anchor is missing.
 */
// One synchronous source view only. Positions are not authority across an await
// or evidence of unchanged content; duplicates remain ambiguous, even at one leaf.
export function createRangeResolver(messages: any[]) {
  const starts = new Map<number, number>(), finals = new Map<number, number>(), checkpoints = new Map<string, number>();
  const consumed = consumedToolResults(messages);
  for (let i = 0; i < messages.length; i++) {
    const message = messages[i];
    if (Number.isNaN(message.timestamp)) continue;
    const anchors = message.role === "user" || isChainAnchorCustom(message) ? starts
      : message.role === "assistant" ? finals : undefined;
    if (anchors) anchors.set(message.timestamp, anchors.has(message.timestamp) ? -1 : i);
    if (isConversationBoundary(message)) {
      const key = `${message.role}:${message.timestamp}`;
      checkpoints.set(key, checkpoints.has(key) ? -1 : i);
    }
  }
  return (entry: ChainBounds) => {
    if (entry.finalAssistantTimestamp === null) return null;
    const bounds = entry.checkpointBoundary;
    const startIndex = bounds ? checkpoints.get(`${bounds.startRole}:${entry.startUserTimestamp}`) : starts.get(entry.startUserTimestamp);
    const endIndex = bounds ? checkpoints.get(`${bounds.endRole}:${entry.finalAssistantTimestamp}`) : finals.get(entry.finalAssistantTimestamp);
    if (startIndex === undefined || endIndex === undefined || startIndex < 0 || startIndex >= endIndex) return null;
    return { startIndex, endIndex, bodyStart: bounds?.startRole === "assistant" ? startIndex : startIndex + 1, consumed };
  };
}

export function resolveRange(entry: ChainBounds, messages: any[]) {
  return entry.finalAssistantTimestamp === null ? null : createRangeResolver(messages)(entry);
}

export function applyChainCompressions(
  messages: any[],
  chainEntries: SingleChainCompressionEntry[],
  summaryTextForChain: (entry: SingleChainCompressionEntry) => string,
  stripFinalThinking: boolean,
  blockSummaryLookup?: (blockId: string) => string | undefined,
  diagnostics?: DiagnosticSink,
): any[] {
  if (chainEntries.length === 0) return messages;

  // Only the projection owner's marker establishes synthetic identity. User
  // text can quote the wrapper without claiming a committed representation.
  const existingSyntheticBlockIds = new Set<string>();
  for (const msg of messages) {
    if (msg.role === "user" && msg.metisDerived?.kind === "condense-chain")
      existingSyntheticBlockIds.add(msg.metisDerived.blockId);
  }

  const resolved: { entry: SingleChainCompressionEntry; startIndex: number; endIndex: number }[] = [];
  const resolve = createRangeResolver(messages);
  for (const entry of chainEntries) {
    const range = resolve(entry);
    if (!range) {
      diagnostics?.report(
        "unresolved-range",
        entry.blockId,
        `blockId=${entry.blockId} start=${entry.startUserTimestamp} final=${entry.finalAssistantTimestamp}`,
      );
      continue;
    }
    resolved.push({ entry, ...range });
  }

  const orderByStart = resolved.map((_, index) => index).sort(
    (a, b) => resolved[a]!.startIndex - resolved[b]!.startIndex || a - b,
  );
  const nested = new Uint8Array(resolved.length);
  let maxEnd = -1;
  for (let i = 0; i < orderByStart.length;) {
    const start = resolved[orderByStart[i]!]!.startIndex;
    let j = i;
    while (j < orderByStart.length && resolved[orderByStart[j]!]!.startIndex === start) j++;
    if (maxEnd > start) {
      for (let k = i; k < j; k++) nested[orderByStart[k]!] = 1;
    }
    for (let k = i; k < j; k++) {
      const end = resolved[orderByStart[k]!]!.endIndex;
      if (end > maxEnd) maxEnd = end;
    }
    i = j;
  }

  const accepted: typeof resolved = [];
  const claimedStart = new Set<number>();
  for (let idx = 0; idx < resolved.length; idx++) {
    const candidate = resolved[idx]!;
    const isNested = nested[idx] === 1;
    if (isNested || claimedStart.has(candidate.startIndex)) {
      // Same DiagnosticKind as a genuinely unresolvable boundary, but a
      // distinct dedup-key prefix: this is a benign, expected skip (nested or
      // duplicate range), not a compression failure. Keeping the kind fixed
      // to the spec's set while still making the two cases greppable.
      if (diagnostics) {
        const loser = isNested
          ? resolved.find(
            (other) => other !== candidate && candidate.startIndex > other.startIndex && candidate.startIndex < other.endIndex,
          )
          : undefined;
        diagnostics.report(
          "unresolved-range",
          `overlap:${candidate.entry.blockId}`,
          loser
            ? `blockId=${candidate.entry.blockId} skipped: range nests inside blockId=${loser.entry.blockId}`
            : `blockId=${candidate.entry.blockId} skipped: range duplicates startIndex=${candidate.startIndex} already claimed`,
        );
      }
      continue;
    }
    claimedStart.add(candidate.startIndex);
    accepted.push(candidate);
  }

  if (accepted.length === 0) return messages;

  const dropIndices = new Set<number>();
  const stripAtIndex = new Set<number>();
  const checkpointAtIndex = new Set<number>();
  const insertAfterIndex = new Map<number, ReturnType<typeof buildSyntheticChainMessage>>();
  const droppedBareIds = new Set<string>();
  const droppedOccKeys = new Set<string>();
  const protectedByBlock = new Map<string, { tool: string; text: string }[]>();
  const groups = new Map<string, { entry: SingleChainCompressionEntry; startIndex: number; bodies: string[]; refSet: Set<string> }>();

  for (const { entry, startIndex, endIndex } of accepted) {
    // An existing body proves only its original coverage. Never hide additional
    // members when reapplying a shared ID to an already-derived input.
    if (existingSyntheticBlockIds.has(entry.blockId)) {
      if (stripFinalThinking && !entry.checkpointBoundary) stripAtIndex.add(endIndex);
      continue;
    }
    const protectedIds = new Set(entry.protectedToolCallIds ?? []);
    const actual = new Set<string>();
    const startAssistant = entry.checkpointBoundary?.startRole === "assistant";
    for (let i = startAssistant ? startIndex : startIndex + 1; i < endIndex; i++) {
      const msg = messages[i];
      if (startAssistant && i === startIndex) checkpointAtIndex.add(i);
      else dropIndices.add(i);
      if (msg.role === "toolResult") {
        actual.add(msg.toolCallId);
        droppedBareIds.add(msg.toolCallId);
        droppedOccKeys.add(occKey(msg.toolCallId, resultTimestampOf(msg.timestamp)));
        if (protectedIds.has(msg.toolCallId) || isSubagentControl(msg.toolName)) {
          const arr = protectedByBlock.get(entry.blockId) ?? [];
          arr.push({ tool: msg.toolName, text: extractToolResultText(msg) });
          protectedByBlock.set(entry.blockId, arr);
        }
      } else if (msg.role === "assistant") {
        for (const block of msg.content ?? []) {
          if (block.type === "toolCall") {
            actual.add(block.id);
            droppedBareIds.add(block.id);
          }
        }
      }
    }
    // Diagnostic-only cross-check: the range always wins.
    const recorded = new Set((entry.droppedToolCallIds ?? []).map(bareToolCallId));
    if (recorded.size !== actual.size || [...recorded].some((id) => !actual.has(id))) {
      diagnostics?.report(
        "range-id-mismatch",
        entry.blockId,
        `blockId=${entry.blockId} recorded=${recorded.size} actual=${actual.size}`,
      );
    }
    if (stripFinalThinking && !entry.checkpointBoundary) stripAtIndex.add(endIndex);
    const group = groups.get(entry.blockId);
    if (group) {
      group.bodies.push(summaryTextForChain(entry));
      for (const ref of entry.toolRefs) group.refSet.add(ref);
    } else {
      groups.set(entry.blockId, {
        entry: { ...entry },
        startIndex,
        bodies: [summaryTextForChain(entry)],
        refSet: new Set(entry.toolRefs),
      });
    }
  }
  for (const [blockId, group] of groups) {
    const mergedEntry = group.refSet.size === group.entry.toolRefs.length
      ? group.entry
      : { ...group.entry, toolRefs: [...group.refSet] };
    insertAfterIndex.set(group.startIndex, buildSyntheticChainMessage(
      mergedEntry,
      group.bodies.join("\n\n"),
      blockSummaryLookup,
      protectedByBlock.get(blockId) ?? [],
    ));
  }

  // 4. emit. Drops are role-restricted: user-role messages (including the
  //    already-inserted synthetic, which is user-role) and third-party custom
  //    messages inside a range are preserved. Preserving the synthetic is what
  //    makes re-application a true no-op.
  const out: any[] = [];
  for (let i = 0; i < messages.length; i++) {
    let msg = messages[i];
    const isSummary = isPerBatchSummaryMessage(msg);
    const group = isSummary ? retainSummaryGroup(msg, ref => ref.resultTimestamp !== undefined
      ? !droppedOccKeys.has(occKey(ref.toolCallId, ref.resultTimestamp))
      : !droppedBareIds.has(bareToolCallId(ref.toolCallId))) : undefined;
    if (group === null) continue;
    if (group) msg = { ...msg, ...group };
    const droppable = msg.role === "assistant" || msg.role === "toolResult" || (isSummary && !group);
    if (dropIndices.has(i) && droppable) continue;
    // Coverage, not index membership: in agent-message batching the per-batch
    // summary is appended AFTER finalAssistantTimestamp, outside the range.
    if (isSummary && !group && perBatchSummaryOverlapsDropped(msg, droppedOccKeys, droppedBareIds)) continue;

    if (checkpointAtIndex.has(i)) out.push({ ...msg, content: msg.content.filter((block: any) =>
      block.type !== "toolCall" && (!stripFinalThinking || block.type !== "thinking")) });
    else if (msg.role === "assistant" && stripAtIndex.has(i)) out.push(withoutThinkingBlocks(msg));
    else out.push(msg);

    const synthetic = insertAfterIndex.get(i);
    if (synthetic) out.push(synthetic);
  }
  return out;
}
