import assert from "node:assert/strict";
import { describe, it } from "node:test";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const virtualCardModUrl = pathToFileURL(
  path.join(
    root,
    "node_modules/@earendil-works/pi-coding-agent/dist/modes/interactive/components/virtual-transcript-card.js",
  ),
).href;
const agentSessionModUrl = pathToFileURL(
  path.join(root, "node_modules/@earendil-works/pi-coding-agent/dist/core/agent-session.js"),
).href;

describe("Pi SDK memory patches (0035 & 0036)", () => {
  it("0035: VirtualTranscriptContainer dehydrates far-offscreen cards and rehydrates on scroll or search", async () => {
    const { VirtualTranscriptCard, VirtualTranscriptContainer } = await import(virtualCardModUrl);
    const makeCardComponent = (label: string, lineCount: number) => ({
      render: () => Array.from({ length: lineCount }, (_, idx) => `${label}:line-${idx}`),
      invalidate() {},
    });

    let viewport = { scrollTop: 900, viewportHeight: 40, searchActive: false };
    const container = new VirtualTranscriptContainer(() => viewport, 12);
    const rehydrateCalls = new Map<string, number>();
    const cards: any[] = [];

    for (let i = 0; i < 60; i++) {
      const entryId = `entry-${i}`;
      const lineCount = 20;
      const card = new VirtualTranscriptCard(
        entryId,
        makeCardComponent(entryId, lineCount),
        () => {
          rehydrateCalls.set(entryId, (rehydrateCalls.get(entryId) ?? 0) + 1);
          return makeCardComponent(entryId, lineCount);
        },
        lineCount,
      );
      cards.push(card);
      container.addChild(card);
    }

    assert.equal(container.viewportDependent, true);
    const linesAtBottom = container.render(80);
    assert.equal(linesAtBottom.length, 60 * 20, "dehydration must preserve exact line count");

    // Oldest cards far above viewport must be dehydrated; newest active tail must stay hydrated.
    assert.equal(cards[0].isDehydrated, true);
    assert.equal(cards[0].hydratedComponent, undefined);
    assert.equal(cards[10].isDehydrated, true);
    assert.equal(cards[59].isDehydrated, false);
    assert.equal(cards[48].isDehydrated, false);

    // Scroll back to top: card 0 must rehydrate lazily and render real text again.
    viewport = { scrollTop: 0, viewportHeight: 40, searchActive: false };
    const linesAtTop = container.render(80);
    assert.equal(linesAtTop.length, 60 * 20);
    assert.equal(cards[0].isDehydrated, false);
    assert.equal(rehydrateCalls.get("entry-0"), 1);
    assert.equal(linesAtTop[0], "entry-0:line-0");

    // Search mode must hydrate every card regardless of scroll position.
    viewport = { scrollTop: 900, viewportHeight: 40, searchActive: false };
    container.render(80);
    assert.equal(cards[0].isDehydrated, true);

    viewport = { scrollTop: 900, viewportHeight: 40, searchActive: true };
    const linesDuringSearch = container.render(80);
    assert.equal(linesDuringSearch.length, 60 * 20);
    assert.equal(cards.every((c) => !c.isDehydrated), true);
  });

  it("0036: AgentSession.releaseArchivedToolResults frees large bodies while preserving entry IDs", async () => {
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
  });
});
