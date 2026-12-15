import type { ExtensionAPI, ExtensionContext, SessionBeforeCompactEvent } from "@earendil-works/pi-coding-agent";
import { codexCompactionOwner, textCompactionMode } from "../collaboration.ts";
import { CompactionFailureBackoff, compactionFingerprint, notifyCompactionBackoffSkip } from "./backoff.ts";
import { projectCompactionReceipts } from "./receipts.ts";

export function registerNativeCompactionGuards(pi: ExtensionAPI): void {
  const backoff = new CompactionFailureBackoff();
  let activeFingerprint: string | undefined;

  pi.on("session_before_compact", (event: SessionBeforeCompactEvent, ctx: ExtensionContext) => {
    const remote = codexCompactionOwner(pi, ctx);
    const mode = textCompactionMode(pi);
    if (remote.route === "remote" || mode.enabled || (!remote.owns && mode.occ)) {
      activeFingerprint = undefined;
      return;
    }
    const { preparation } = event;
    const fingerprint = compactionFingerprint({
      sessionId: ctx.sessionManager.getSessionId(),
      model: ctx.model,
      firstKeptEntryId: preparation.firstKeptEntryId,
      previousSummary: preparation.previousSummary,
      messagesToSummarize: preparation.messagesToSummarize,
      turnPrefixMessages: preparation.turnPrefixMessages,
      isSplitTurn: preparation.isSplitTurn,
    });
    if (backoff.shouldSkip(fingerprint, event.reason)) {
      activeFingerprint = undefined;
      notifyCompactionBackoffSkip(ctx);
      return { cancel: true };
    }
    activeFingerprint = fingerprint;
    if (preparation.messagesToSummarize.length > 0) {
      preparation.messagesToSummarize = projectCompactionReceipts(preparation.messagesToSummarize);
    }
    if (preparation.turnPrefixMessages.length > 0) {
      preparation.turnPrefixMessages = projectCompactionReceipts(preparation.turnPrefixMessages);
    }
    return undefined;
  });

  pi.on("session_compact", () => {
    if (activeFingerprint) backoff.recordSuccess(activeFingerprint);
    activeFingerprint = undefined;
  });

  pi.on("session_compact_failed", (event) => {
    if (backoff.consumeSkippedFlag()) return;
    const aborted = Boolean(event && typeof event === "object" && (event as { aborted?: unknown }).aborted === true);
    if (activeFingerprint && !aborted) {
      backoff.recordFailure(activeFingerprint);
    }
    activeFingerprint = undefined;
  });

  pi.on("session_shutdown", () => {
    backoff.clear();
    activeFingerprint = undefined;
  });
}
