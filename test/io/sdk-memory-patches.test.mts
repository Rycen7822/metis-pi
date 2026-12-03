import assert from "node:assert/strict";
import { describe, it } from "node:test";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { Container, ScrollView } from "@earendil-works/pi-tui";
import { HistoryWindow } from "../../src/appearance/chrome/history-window.ts";

const root = fileURLToPath(new URL("../../", import.meta.url));
const layoutModUrl = pathToFileURL(
  path.join(root, "node_modules/@earendil-works/pi-tui/dist/layout.js"),
).href;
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

  it("0035: view-only scroll redraw rehydrates offscreen cards and selectionRange pins selected cards", async () => {
    const { VirtualTranscriptCard, VirtualTranscriptContainer } = await import(virtualCardModUrl);
    const { renderLayoutFrame } = await import(layoutModUrl);
    const makeCardComponent = (label: string, lineCount: number) => ({
      render: () => Array.from({ length: lineCount }, (_, idx) => `${label}:line-${idx}`),
      invalidate() {},
    });

    let selectionRange: { startRow: number; endRow: number } | undefined;
    const documentContainer = new Container();
    Object.assign(documentContainer, { viewportDependent: true });
    let scrollView!: ScrollView;
    const chatContainer = new VirtualTranscriptContainer(
      () => ({
        scrollTop: scrollView.scrollTop,
        viewportHeight: scrollView.viewportHeight,
        searchActive: false,
        selectionRange,
      }),
      12,
    );
    const cards: any[] = [];
    for (let i = 0; i < 60; i++) {
      const entryId = `scroll-${i}`;
      const card = new VirtualTranscriptCard(
        entryId,
        makeCardComponent(entryId, 20),
        () => makeCardComponent(entryId, 20),
        20,
      );
      cards.push(card);
      chatContainer.addChild(card);
    }
    documentContainer.addChild(chatContainer);
    scrollView = new ScrollView(documentContainer, { follow: "end", primary: true });

    // Frame 1 establishes ScrollView layout dimensions; frame 2 at bottom dehydrates oldest card.
    const frameInit = renderLayoutFrame(scrollView, 80, 40, () => {});
    const frameBottom = renderLayoutFrame(scrollView, 80, 40, () => {}, frameInit.renderCache);
    assert.equal(cards[0].isDehydrated, true);

    // View-only scroll redraw (reusing previous renderCache, zero new messages) must rehydrate card 0.
    scrollView.scrollTo(0, { disableFollow: true });
    const frameTop = renderLayoutFrame(scrollView, 80, 40, () => {}, frameBottom.renderCache);
    assert.equal(cards[0].isDehydrated, false);
    assert.ok(frameTop.lines[0]?.includes("scroll-0:line-0"));

    // Scroll back to bottom while selection covers row 0..1000: card 0 must stay pinned hydrated.
    selectionRange = { startRow: 0, endRow: 1000 };
    scrollView.scrollTo(1160, { disableFollow: true });
    renderLayoutFrame(scrollView, 80, 40, () => {}, frameTop.renderCache);
    assert.equal(cards[0].isDehydrated, false);
  });

  it("0035: Appearance HistoryWindow descends into VirtualTranscriptContainer and hydrates scrolled cards", async () => {
    const { VirtualTranscriptCard, VirtualTranscriptContainer } = await import(virtualCardModUrl);
    const makeCardComponent = (label: string, lineCount: number) => ({
      render: () => Array.from({ length: lineCount }, (_, idx) => `${label}:line-${idx}`),
      invalidate() {},
    });

    const viewport = { scrollTop: 900, viewportHeight: 40, searchActive: false };
    const chatContainer = new VirtualTranscriptContainer(() => viewport, 12);
    const cards: any[] = [];
    for (let i = 0; i < 60; i++) {
      const entryId = `hw-${i}`;
      const card = new VirtualTranscriptCard(
        entryId,
        makeCardComponent(entryId, 20),
        () => makeCardComponent(entryId, 20),
        20,
      );
      cards.push(card);
      chatContainer.addChild(card);
    }
    // Pre-dehydrate oldest cards before HistoryWindow takes over.
    chatContainer.render(80);
    assert.equal(cards[0].isDehydrated, true);

    const documentContainer = new Container();
    documentContainer.addChild(chatContainer);
    const scroll = new ScrollView(documentContainer, { follow: "end", primary: true });
    const history = new HistoryWindow(documentContainer, scroll as any, Container);
    const rows = history.render(80);
    assert.equal(cards[0].isDehydrated, false);
    assert.equal(rows[0], "hw-0:line-0");
  });

  it("0036: AgentSession.releaseArchivedToolResults and restoreArchivedToolResults preserve entry IDs", async () => {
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
