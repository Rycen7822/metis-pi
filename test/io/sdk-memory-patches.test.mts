import assert from "node:assert/strict";
import { describe, it } from "node:test";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const agentSessionModUrl = pathToFileURL(
  path.join(root, "node_modules/@earendil-works/pi-coding-agent/dist/core/agent-session.js"),
).href;

describe("Pi SDK memory patch (0003)", () => {
  it("0003: AgentSession.releaseArchivedToolResults and restoreArchivedToolResults preserve entry IDs", async () => {
    const { AgentSession } = await import(agentSessionModUrl);
    const largeBodyA = "A".repeat(16_384);
    const largeBodyB = "B".repeat(16_384);
    const msgOld = {
      role: "toolResult",
      toolCallId: "call-reused",
      toolName: "read",
      content: [{ type: "text", text: largeBodyA }],
      details: { huge: "X".repeat(4096) },
      isError: false,
      timestamp: 1000,
    };
    const msgNew = {
      role: "toolResult",
      toolCallId: "call-reused",
      toolName: "read",
      content: [{ type: "text", text: largeBodyB }],
      isError: false,
      timestamp: 2000,
    };
    const userMsg = { role: "user", content: "hello", timestamp: 500 };

    const entryIds = new WeakMap<object, string>([
      [msgOld, "jsonl-entry-old"],
      [msgNew, "jsonl-entry-new"],
    ]);
    const fakeSession = {
      agent: { state: { messages: [userMsg, msgOld, msgNew] } },
      _entryIdsByMessage: entryIds,
    };

    const stubText = "[pruned: t1 — query via context_tree_query]";
    const released = AgentSession.prototype.releaseArchivedToolResults.call(fakeSession, [
      { toolCallId: "call-reused", timestamp: 1000, stubText },
    ]);

    assert.equal(released, 1);
    const updatedOld = fakeSession.agent.state.messages[1] as any;
    const untouchedNew = fakeSession.agent.state.messages[2] as any;

    assert.notEqual(updatedOld, msgOld);
    assert.deepEqual(updatedOld.content, [{ type: "text", text: stubText }]);
    assert.equal(updatedOld.details, undefined);
    assert.equal(entryIds.get(updatedOld), "jsonl-entry-old");

    // Reused toolCallId with different timestamp must remain untouched.
    assert.equal(untouchedNew, msgNew);
    assert.equal(untouchedNew.content[0].text, largeBodyB);

    // Repeat call with same stub must be an idempotent no-op.
    const releasedAgain = AgentSession.prototype.releaseArchivedToolResults.call(fakeSession, [
      { toolCallId: "call-reused", timestamp: 1000, stubText },
    ]);
    assert.equal(releasedAgain, 0);

    // Policy change (/pruner off or protectedPaths): restore original verbatim preserving entry ID.
    const restored = AgentSession.prototype.restoreArchivedToolResults.call(fakeSession, [
      { toolCallId: "call-reused", timestamp: 1000, message: msgOld },
    ]);
    assert.equal(restored, 1);
    assert.equal(fakeSession.agent.state.messages[1], msgOld);
    assert.equal((fakeSession.agent.state.messages[1] as any).content[0].text, largeBodyA);
    assert.equal(entryIds.get(fakeSession.agent.state.messages[1]!), "jsonl-entry-old");
  });
});
