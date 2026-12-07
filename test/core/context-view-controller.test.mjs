import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  CompactionGuard,
  diffConversationMessages,
  diffSystemState,
  redactMessage,
  registerContextCapture,
  SnapshotStore,
} from "../../src/context-view/capture.ts";
import { ContextViewController } from "../../src/context-view/controller.ts";

function makeTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "metis-ctx-ctrl-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test("capture redacts image base64 and signatures, and diffs system & conversation changes cleanly", () => {
  const redacted = redactMessage({
    role: "user",
    timestamp: 1,
    content: [
      { type: "text", text: "look" },
      { type: "image", mimeType: "image/png", data: "AAAA".repeat(100) },
    ],
  });
  assert.equal(redacted.content[1].type, "text");
  assert.match(redacted.content[1].text, /^\[image image\/png ~/);

  const sysDiff = diffSystemState(
    [{ role: "system", content: "Old", sections: { cwd: "<cwd>\n/a\n</cwd>" }, toolsAdded: [], timestamp: 1 }],
    [{ role: "system", content: "New", sections: { cwd: "<cwd>\n/b\n</cwd>", extra: "<extra>\nhi\n</extra>" }, toolsAdded: [], timestamp: 2 }],
  );
  assert.ok(sysDiff.some((c) => c.type === "content" && c.text === "New"));
  assert.ok(sysDiff.some((c) => c.type === "section" && c.name === "extra"));

  const convDiff = diffConversationMessages(
    [{ role: "user", content: "hi", timestamp: 1 }],
    [
      { role: "user", content: "hi", timestamp: 1 },
      { role: "custom", customType: "hint", content: "injected", timestamp: 2, details: { source: "my-ext" } },
    ],
  );
  assert.equal(convDiff.length, 1);
  assert.equal(convDiff[0]?.change, "added");
  assert.equal(convDiff[0]?.sourceLabel, "my-ext");
});

test("ContextViewController supports Usage 3-level drilldown, Injections filter/diff, icon persistence, and compaction guard", (t) => {
  const dir = makeTempDir(t);
  const store = new SnapshotStore();
  const compaction = new CompactionGuard();
  const handlers = new Map();
  compaction.register({ on(ev, fn) { handlers.set(ev, fn); } });

  const provider = {
    getSystemPrompt: () => "You are Pi.\n<cwd>\n/repo\n</cwd>",
    getSystemPromptOptions: () => ({}),
    getAllTools: () => [],
    getActiveTools: () => [],
    getProjectionMessages: () => [
      { role: "user", content: "First user turn", timestamp: 1 },
      { role: "user", content: "Second user turn", timestamp: 2 },
    ],
    getContextUsage: () => ({ tokens: 200, contextWindow: 100_000, percent: 0.2 }),
    getAutoCompactReserveTokens: () => 20_000,
    getModel: () => ({ provider: "anthropic", api: "anthropic-messages", id: "claude-opus" }),
    getModelLabel: () => "anthropic/claude-opus",
    getRoster: () => [],
  };

  const ctrl = new ContextViewController({ agentDir: dir, store, compaction, provider });
  let st = ctrl.getState();
  assert.equal(st.tab, "usage");
  assert.equal(st.sourceBadge, "Live projection");
  assert.equal(st.usage?.level, 1);
  assert.equal(st.usage?.canZoom, true);

  ctrl.handleAction("open_category", { id: "user-messages" });
  st = ctrl.getState();
  assert.equal(st.usage?.level, 2);
  assert.equal(st.usage?.blocks.length, 2);

  ctrl.handleAction("open_block", { index: 1 });
  st = ctrl.getState();
  assert.equal(st.usage?.level, 3);
  assert.match(st.usage?.previewLines[0]?.text ?? "", /Second user turn/);

  const copied = ctrl.handleAction("copy");
  assert.equal(copied.copyText, "Second user turn");

  ctrl.handleAction("cycle_icon_style");
  ctrl.handleAction("set_tab", { tab: "injections" });
  st = ctrl.getState();
  assert.equal(st.tab, "injections");
  assert.ok((st.injections?.rows.length ?? 0) >= 2);

  ctrl.handleAction("open_injection", { id: "base-prompt" });
  st = ctrl.getState();
  assert.equal(st.injections?.level, 2);

  handlers.get("session_before_compact")?.();
  st = ctrl.getState();
  assert.match(st.error, /compaction/i);
  handlers.get("session_compact")?.();

  ctrl.dispose();
  assert.match(readFileSync(join(dir, "metis-pi.toml"), "utf8"), /iconStyle = "Circle"/);
});

test("registerContextCapture attaches wire summary synchronously, prevents zombie setImmediate resurrection, and activates CompactionGuard on beforeRemoteCompact", async () => {
  const handlers = new Map();
  const events = new Map();
  let preparedCb = null;
  const pi = {
    on(ev, fn) {
      const list = handlers.get(ev) ?? [];
      list.push(fn);
      handlers.set(ev, list);
    },
    onProviderRequestPrepared(cb) {
      preparedCb = cb;
      return () => { preparedCb = null; };
    },
    events: {
      on(ev, fn) {
        const list = events.get(ev) ?? [];
        list.push(fn);
        events.set(ev, list);
        return () => {};
      },
      emit(ev, payload) {
        for (const fn of events.get(ev) ?? []) fn(payload);
      },
    },
  };
  const store = new SnapshotStore();
  const compaction = new CompactionGuard();
  registerContextCapture(pi, store, compaction);

  const ctx = {
    hasUI: true,
    model: { provider: "openai", api: "openai-responses", id: "gpt-5" },
    getSystemPrompt: () => "sys",
    sessionManager: {
      getLeafId: () => "l1",
      buildSessionProjection: () => ({ messages: [{ role: "user", content: "hi" }] }),
    },
  };

  for (const fn of handlers.get("context_with_system") ?? []) fn({ messages: [{ role: "user", content: "hi" }] }, ctx);
  preparedCb?.({ payload: { tools: [{ name: "a" }] }, model: { provider: "openai", api: "openai-responses", id: "gpt-5" } });
  await new Promise((r) => setImmediate(r));
  assert.equal(store.get()?.wireSummary?.toolCount, 1);

  for (const fn of handlers.get("context_with_system") ?? []) fn({ messages: [{ role: "user", content: "old" }] }, ctx);
  for (const fn of handlers.get("session_start") ?? []) fn({}, ctx);
  assert.equal(store.get(), undefined);
  await new Promise((r) => setImmediate(r));
  assert.equal(store.get(), undefined, "delayed setImmediate must not resurrect cleared snapshot");

  const ac = new AbortController();
  pi.events.emit("metis:before-remote-compact", { waits: [], signal: ac.signal });
  assert.equal(compaction.isCompacting(), true);
  ac.abort();
  assert.equal(compaction.isCompacting(), false);
});
