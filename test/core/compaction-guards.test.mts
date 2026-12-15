import assert from "node:assert/strict";
import test from "node:test";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import { CompactionFailureBackoff, compactionFingerprint } from "../../src/context-compaction/backoff.ts";
import { findSafeCompactionCut } from "../../src/context-compaction/cut-boundary.ts";
import { COMPACTION_TOOL_RESULT_MAX_CHARS, clipTextHeadTail, projectCompactionReceipts } from "../../src/context-compaction/receipts.ts";
import { summarize } from "../../src/context-compaction/summary.ts";

test("projectCompactionReceipts preserves failure metadata within budget and marks unmatched calls", () => {
  const longOutput = `${"ok line\n".repeat(400)}FINAL_FAIL_MARKER`;
  const messages = [
    {
      role: "assistant",
      content: [
        { type: "toolCall", id: "c1", name: "bash", arguments: { command: "npm test", cwd: "/repo" } },
        { type: "toolCall", id: "c2", name: "bash", arguments: { command: "sleep 300" } },
      ],
      timestamp: 1,
    },
    {
      role: "toolResult",
      toolCallId: "c1",
      toolName: "bash",
      isError: true,
      details: { exitCode: 1, timedOut: true },
      content: [{ type: "text", text: longOutput }],
      timestamp: 2,
    },
  ] as unknown as AgentMessage[];

  const projected = projectCompactionReceipts(messages);
  assert.notEqual(projected[0], messages[0]);
  assert.notEqual(projected[1], messages[1]);

  const resultBlock = ((projected[1] as { content: Array<{ text: string }> }).content[0]?.text) ?? "";
  assert.ok(resultBlock.length <= COMPACTION_TOOL_RESULT_MAX_CHARS);
  assert.match(resultBlock, /^\[Tool receipt: name=bash; call=c1;.*isError=true; exitCode=1; timedOut=true; command=npm test; cwd=\/repo;/);
  assert.match(resultBlock, /FINAL_FAIL_MARKER/);

  const assistantBlocks = (projected[0] as { content: Array<{ type: string; text?: string }> }).content;
  const unmatched = assistantBlocks.at(-1)?.text ?? "";
  assert.match(unmatched, /Unmatched tool calls in this summary interval/);
  assert.match(unmatched, /call=c2/);
  assert.doesNotMatch(unmatched, /call=c1/);

  // Source messages stay untouched.
  assert.equal(((messages[0] as { content: unknown[] }).content).length, 2);
  assert.equal(((messages[1] as { content: Array<{ text: string }> }).content[0]?.text), longOutput);
});

test("clipTextHeadTail never splits UTF-16 surrogate pairs", () => {
  const emojiText = "😀".repeat(60);
  const clipped = clipTextHeadTail(emojiText, 35);
  assert.equal(clipped.isWellFormed(), true);
});

test("findSafeCompactionCut avoids splitting active tool call/result spans including reused IDs", () => {
  const call = (id: string) => ({
    messages: [{ role: "assistant", content: [{ type: "toolCall", id, name: "bash", arguments: {} }], timestamp: 1 } as unknown as AgentMessage],
  });
  const res = (id: string) => ({
    messages: [{ role: "toolResult", toolCallId: id, toolName: "bash", content: [{ type: "text", text: "ok" }], timestamp: 2 } as unknown as AgentMessage],
  });
  const usr = {
    messages: [{ role: "user", content: [{ type: "text", text: "hi" }], timestamp: 0 } as unknown as AgentMessage],
  };

  // Indices: 0:user, 1:call(id1), 2:res(id1), 3:call(id1 reused), 4:res(id1 reused), 5:user
  const entries = [usr, call("id1"), res("id1"), call("id1"), res("id1"), usr];
  // Cut at 2 splits call(1)/res(2) -> nearest safe cut is 1 or 3 (earlier checked first => 1).
  assert.equal(findSafeCompactionCut(entries, 2), 1);
  // Cut at 3 is between completed pair (1,2) and new pair (3,4) -> safe!
  assert.equal(findSafeCompactionCut(entries, 3), 3);
  // Cut at 4 splits call(3)/res(4) -> moves to 3.
  assert.equal(findSafeCompactionCut(entries, 4), 3);

  // Unmatched call spanning entire tail leaves only boundary before call (index 1).
  const openTail = [usr, call("open"), usr, usr];
  assert.equal(findSafeCompactionCut(openTail, 3), 1);
});

test("CompactionFailureBackoff gates only threshold retries by prefix fingerprint and respects manual/overflow", () => {
  const backoff = new CompactionFailureBackoff([5_000, 15_000, 30_000], 2);
  const fpA = compactionFingerprint({
    sessionId: "s1",
    model: { provider: "p", id: "m" },
    firstKeptEntryId: "e5",
    messagesToSummarize: [{ role: "user", content: "old", timestamp: 1 }],
  });
  assert.equal(backoff.shouldSkip(fpA, "threshold", 1_000), false);
  assert.equal(backoff.recordFailure(fpA, 1_000), 5_000);
  assert.equal(backoff.shouldSkip(fpA, "threshold", 3_000), true);
  assert.equal(backoff.consumeSkippedFlag(), true);
  assert.equal(backoff.consumeSkippedFlag(), false);
  assert.equal(backoff.shouldSkip(fpA, "manual", 3_000), false);
  assert.equal(backoff.shouldSkip(fpA, "overflow", 3_000), false);
  assert.equal(backoff.shouldSkip(fpA, "threshold", 6_000), false);
  assert.equal(backoff.recordFailure(fpA, 6_000), 15_000);
  backoff.recordSuccess(fpA);
  assert.equal(backoff.shouldSkip(fpA, "threshold", 6_500), false);
});

test("summarize grants reasoning models higher output budget and surfaces provider errorMessage", async () => {
  let capturedMaxTokens = 0;
  let capturedMaxRetries = -1;
  const ctx = {
    sessionManager: { getSessionId: () => "sess-1" },
    modelRegistry: {
      streamSimple(_model: unknown, _ctx: unknown, opts: { maxTokens?: number; maxRetries?: number }) {
        capturedMaxTokens = opts.maxTokens ?? 0;
        capturedMaxRetries = opts.maxRetries ?? -1;
        return {
          result: async () => ({
            stopReason: "error",
            errorMessage: "gemini-4-neon is currently experiencing high demand",
            content: [],
            usage: { input: 10, output: 0, totalTokens: 10 },
          }),
        };
      },
    },
  };
  const reasoningModel = {
    provider: "google-ai-ultra",
    id: "gemini-4-neon",
    api: "google-interactions",
    reasoning: true,
    contextWindow: 1_048_576,
    maxTokens: 65_536,
  };
  await assert.rejects(
    () => summarize(ctx as never, reasoningModel as never, {
      messages: [{ role: "user", content: "Summarize this research", timestamp: 1 }],
      signal: new AbortController().signal,
    }),
    /Metis compaction summary did not complete \(error: gemini-4-neon is currently experiencing high demand\)/,
  );
  assert.equal(capturedMaxTokens, 32_768);
  assert.equal(capturedMaxRetries, 1);
});
