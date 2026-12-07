import { createHash } from "node:crypto";
import { projectionCalls, type ProjectionEvidence, type ToolCallIndexer, type ToolStubEvidence } from "./indexer.ts";
import type { ChainCompressionConfig, ErrorPurgeConfig } from "./types.ts";
import { isProtected, type ProtectionConfig } from "./protected.ts";
import { applyChainCompressions } from "./chain-range-prune.ts";
import { referencedBlocks } from "./nested-placeholders.ts";
import { chainMembers, isSharedChain } from "./chain-model.ts";
import type { SingleChainCompressionEntry } from "./types.ts";
import { purgeErroredArgs } from "./error-purge.ts";
import { inGraceRecoveryToolCallIds } from "./recovery-grace.ts";
import { bareToolCallId, occKey } from "./occurrence-key.ts";
import { sweepOrphanToolResults } from "./orphan-sweep.ts";
import type { DiagnosticSink } from "./diagnostics.ts";
import { applySupersede, type SupersedeState } from "./supersede.ts";

/**
 * Estimate of a message array's context weight. Serializing the whole array
 * (not just visible text) is deliberate: it counts tool-call argument bodies
 * (error-purge) and tool-result arrays (stub-replace / chain-range) so all
 * reclaim mechanisms register.
 */
export function sizeMessages(messages: any[]): number {
  return JSON.stringify(messages).length;
}

/**
 * Transforms the `context` event message array in five phases:
 *
 * Phase 1 — stub-replace: ToolResultMessages for summarized tool calls are
 * replaced with short stubs pointing the model at `context_tree_query`.
 *
 * Why stubs instead of dropping the message entirely:
 *   - Dropping orphans the matching `toolCall` block inside the
 *     preceding AssistantMessage. pi-ai's `transformMessages` then
 *     injects a synthetic `{ role: "toolResult", isError: true,
 *     content: "No result provided" }` for every orphan, which the LLM
 *     reads as a real tool failure. Replacing the toolResult with a
 *     stub keeps role alternation intact and suppresses that injection.
 *   - The stub carries the short ref (`tN`) the model can pass to
 *     `context_tree_query` to recover the raw output, so the breadcrumb
 *     to recovery is present on the toolResult itself, not only in the
 *     separate summary message.
 *
 * Phase 1b — supersede: protected reads (never indexed) whose `args.path`
 * is read again later in the same context are replaced with a one-line
 * "superseded" stub, but only once `SupersedeState.floor` says the pruner
 * is rewriting at/before their position anyway (or the cache is cold).
 * See src/supersede.ts. Runs before phase 3 so a superseded read inside a
 * compressed chain relocates as the stub, not the verbatim body.
 *
 * Phase 2 — error purge: replaces failed toolCall arg bodies with stubs after a
 * cooldown, reclaiming context from large `write`/`edit` arguments that will
 * never succeed. The toolResult error message stays visible.
 *
 * Phase 3 — chain range prune: committed closed ranges drop middle assistant
 * and toolResult messages, replacing them with a synthetic user message
 * wrapping the existing summary text. Automatic scheduling uses the rolling
 * window; committed ranges also apply with `chainCompression.enabled=false`.
 *
 * Phase 4 — orphan sweep: structural post-condition run unconditionally over
 * the final array. Removes any toolResult whose matching toolCall id is not
 * open: opened by the most recent assistant turn and uninterrupted by a
 * barrier (any non-assistant/non-toolResult message) — see
 * src/orphan-sweep.ts. Reference-preserving when nothing is swept, so a
 * clean render still returns the identical input array.
 *
 * Return shape:
 *   - `pruned: true`  — at least one change happened; the returned
 *     `messages` is a freshly allocated array.
 *   - `pruned: false` — nothing matched; the returned `messages` is the
 *     **original input array reference** so the caller can cheaply skip
 *     the reconstruction path.
 *   - `beforeChars` / `afterChars` — serialized context size (`sizeMessages`)
 *     before and after pruning when `pruned` is true. When `pruned` is false
 *     both are `0`: a no-op sentinel, not a measurement. `measureSize: false`
 *     also leaves both at `0` while still performing every pruning phase.
 *     Projection/maintenance callers can opt out of display-only serialization;
 *     callers that need the measurements retain the default eager values.
 *
 * AssistantMessage tool-call blocks (which carry the IDs) are kept
 * unchanged so the model can still reference them by id when calling
 * `context_tree_query`.
 */
export async function pruneMessages(
  messages: any[],
  indexer: ToolCallIndexer,
  chainCompression?: ChainCompressionConfig,
  errorPurge?: ErrorPurgeConfig,
  protection?: ProtectionConfig,
  recoveryGraceTurns: number = 0,
  diagnostics?: DiagnosticSink,
  supersede?: { state: SupersedeState; isProtected: (toolName: string, args: unknown) => boolean },
  editedToolIds: ReadonlySet<string> = new Set(),
  chainViews?: SingleChainCompressionEntry[],
  measureSize = true,
  evidence?: ReadonlyMap<string, ProjectionEvidence>,
): Promise<{ messages: any[]; pruned: boolean; beforeChars: number; afterChars: number }> {
  const projected = evidence ?? await indexer.projection(projectionCalls(messages));
  let pruned = false;
  const inGrace = inGraceRecoveryToolCallIds(messages, recoveryGraceTurns);
  let next: any[] | undefined;
  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i];
    if (msg.role !== "toolResult" || editedToolIds.has(msg.toolCallId)) {
      if (next) next[i] = msg;
      continue;
    }

    // Fail-closed: when the message carries a timestamp, the occurrence key
    // is tried first. The bare id is consulted only as a fallback, and only
    // when `hasLegacyBareRecord` confirms it is LEGACY-ONLY (no occurrence
    // siblings) - a mixed bare+occurrence id fails closed there too, since a
    // live result under a reused id is not the legacy one. A permissive
    // bare-id fallback would stub a live result because an older occurrence
    // (or the legacy record) of the same provider id was summarized.
    const key = typeof msg.timestamp === "number" ? occKey(msg.toolCallId, msg.timestamp) : msg.toolCallId;
    const record = projected.get(key);
    // Render-time re-check: a record summarized before protectedPaths
    // covered it is repaired here — the raw toolResult still lives in the
    // session JSONL, so skipping the stub restores it verbatim.
    if (!record || record.archiveOnly || record.metadataUnavailable || inGrace.has(key)
      || (protection && isProtected(record.toolName, { path: record.argumentPath }, protection))) {
      if (next) next[i] = msg;
      continue;
    }
    if (!next) {
      next = messages.slice();
      pruned = true;
    }
    next[i] = toolResultStub(msg, record, record.ref);
  }

  let current: any[] = next ?? messages;

  if (supersede) {
    const afterSupersede = applySupersede(current, supersede.state, supersede.isProtected);
    if (afterSupersede !== current) {
      current = afterSupersede;
      pruned = true;
    }
  }

  if (errorPurge?.enabled) {
    const afterPurge = purgeErroredArgs(current, errorPurge);
    if (afterPurge !== current) {
      current = afterPurge;
      pruned = true;
    }
  }

  // enabled schedules automatic compression; committed ranges remain active
  // after it is switched off, including explicit /pruner compact results.
  if (chainCompression) {
    // Shared views require a current gain authorization from the runtime.
    const chainEntries = (chainViews ?? (await indexer.getChainEntries(current)).filter(entry => !isSharedChain(entry))
      .flatMap(chainMembers)).filter(entry =>
      !(entry.droppedOccurrenceKeys ?? entry.droppedToolCallIds).some(key => editedToolIds.has(bareToolCallId(key))));
    if (chainEntries.length > 0) {
      const resolve = async (entry: SingleChainCompressionEntry) => entry.rangeSummaryText
        ?? await indexer.getPerBatchSummaryTextForToolCallIds(entry.droppedOccurrenceKeys ?? entry.droppedToolCallIds);
      const texts = new Map(await Promise.all(chainEntries.map(async entry => [entry, await resolve(entry)] as const)));
      const refs = new Set([...texts.values()].flatMap(referencedBlocks));
      const blocks = new Map(await Promise.all([...refs].map(async id => {
        const entry = await indexer.findChainEntryByBlockId(id);
        return [id, entry && (await Promise.all(chainMembers(entry).map(resolve))).join("\n\n")] as const;
      })));
      const chainSummaryText = (entry: SingleChainCompressionEntry): string => texts.get(entry) ?? "";
      const blockSummaryLookup = (blockId: string): string | undefined => blocks.get(blockId) || undefined;
      const compressed = applyChainCompressions(
        current,
        chainEntries,
        chainSummaryText,
        chainCompression.stripFinalAssistantThinking,
        blockSummaryLookup,
        diagnostics,
      );
      if (compressed !== current) {
        current = compressed;
        pruned = true;
      }
    }
  }

  // Phase 4: orphan sweep — structural post-condition. Reference-preserving
  // when clean, so a no-op render leaves the prompt-cache prefix untouched.
  const swept = sweepOrphanToolResults(current);
  if (swept.messages !== current) {
    current = swept.messages;
    pruned = true;
    const sortedIds = [...swept.sweptIds].sort();
    // Hash the id list into a short, stable dedup key instead of the raw
    // sorted join: a growing orphan set would otherwise write ever-longer
    // keys ("a", "a,b", "a,b,c", ...), and DiagnosticSink.seen retains every
    // prefix forever - O(n^2) characters over a session's lifetime.
    const dedupKey = createHash("sha1").update(sortedIds.join(",")).digest("hex").slice(0, 16);
    const shown = sortedIds.slice(0, 5);
    const more = sortedIds.length > shown.length ? ` ... +${sortedIds.length - shown.length} more` : "";
    diagnostics?.report(
      "orphan-sweep",
      dedupKey,
      `swept ${swept.sweptIds.length} orphan toolResult(s): ${shown.join(", ")}${more}`,
    );
  }

  return pruned
    ? { messages: current, pruned,
      beforeChars: measureSize ? sizeMessages(messages) : 0,
      afterChars: measureSize ? sizeMessages(current) : 0 }
    : { messages, pruned, beforeChars: 0, afterChars: 0 };
}

export function toolResultStub(msg: any, record: ToolStubEvidence | undefined, ref: string): any {
  const text = record?.spillPath
    ? [
        `[Captured output archived — ${record.spillBytes ?? "?"} bytes${record.archiveComplete === false ? "; INCOMPLETE captured prefix" : ""}.]`,
        `Tool: ${record.toolName}`,
        record.archiveSource === "fused-command-output" ? `Mutation and command evidence:` : `Preview (head):`,
        record.resultPreview ?? "",
        `Captured output — read this file (offset/limit supported): ${record.spillPath}`,
        `Or use context_tree_query with ref \`${ref}\`.`,
      ].join("\n")
    : "[Captured " +
      `${msg.toolName}` +
      " output retained, status " +
      `${msg.isError ? "ERROR" : "OK"}` +
      ", ref `" +
      `${ref}` +
      "`. Use context_tree_query to retrieve full output.]";
  return {
    role: "toolResult",
    toolCallId: msg.toolCallId,
    toolName: msg.toolName,
    content: [{ type: "text", text }],
    isError: msg.isError,
    timestamp: msg.timestamp,
  };
}
