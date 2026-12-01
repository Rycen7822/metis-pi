import { normalizeContext, validateToolArguments } from "@earendil-works/pi-ai";
import { convertToLlm, createEventBus, initTheme, InteractiveMode } from "@earendil-works/pi-coding-agent";
import { CURSOR_MARKER, Input, KeybindingsManager, TUI_KEYBINDINGS, visibleWidth, type Component } from "@earendil-works/pi-tui";
import { setImmediate as nextTurn } from "node:timers/promises";
import { altScreen, container, screenLines } from "../helpers/ui-fixtures.mjs";
import { sgr } from "../helpers/terminal.mjs";
import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import goalExtension from "../../extensions/goal.ts";
import { createGoalExtension, type GoalRuntimeOptions } from "../../src/goal/runtime.ts";
import { extractEvidenceWindow } from "../../src/goal/evidence.ts";
import { MAX_JUDGE_VIEWER_LINES, formatJudgeViewerLines } from "../../src/goal/view.ts";
import { comparePrefixes, observePrefix } from "../../src/cache-prefix.ts";
import { modelNamed } from "../helpers/native-provider.mjs";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

test.beforeEach((t) => {
  (t as TestContext).mock.timers.enable({ apis: ["setInterval", "Date"], now: 1_700_000_000_000 });
});

function makeHost(
  t: TestContext,
  options: { autoCompactOnOpenAISafetyRefusal?: boolean; runtime?: GoalRuntimeOptions } = {},
) {
  const statusCalls: { key: string; text: string | undefined }[] = [];
  const entries: { type: string; data: any }[] = [];
  const handlers = new Map<string, (...args: any[]) => any>();
  const commands = new Map<string, any>();
  const tools = new Map<string, any>();
  const renderers = new Map<string, any>();
  const terminalInputHandlers = new Set<(data: string) => any>();
  let activeTools: string[] = ["read", "goal"];
  const sent: unknown[] = [];
  const sentOptions: unknown[] = [];
  const userMessages: unknown[] = [];
  const notifications: string[] = [];
  const compactions: any[] = [];

  const pi = {
    events: createEventBus(),
    appendEntry: (type: string, data: unknown) => entries.push({ type, data }),
    on: (event: string, handler: (...args: any[]) => any) => handlers.set(event, handler),
    registerCommand: (name: string, definition: unknown) => commands.set(name, definition),
    registerTool: (definition: { name: string }) => tools.set(definition.name, definition),
    registerMessageRenderer: (type: string, renderer: unknown) => renderers.set(type, renderer),
    getAllTools: () => [...tools.values()],
    getActiveTools: () => [...activeTools],
    setActiveTools: (names: string[]) => { activeTools = [...names]; },
    sendMessage: (message: unknown, options: unknown) => { sent.push(message); sentOptions.push(options); },
    sendUserMessage: (message: unknown) => userMessages.push(message),
  };

  const ctx = {
    mode: "rpc" as "rpc" | "tui",
    cwd: process.cwd(),
    hasUI: true,
    sessionManager: {
      getBranchMetadata: (): Array<{ id?: string; type: string; customType?: string; data?: unknown }> => [],
      getEntry() { return this.getBranchMetadata()[0]; },
      getSessionId: () => "goal-test-session",
    },
    hasPendingMessages: () => false,
    isIdle: () => true,
    abort: () => {},
    compact: (options: any) => { compactions.push(options); options.onComplete({}); },
    ui: {
      theme: { fg: (_key: string, text: string) => text },
      setStatus: (key: string, text: string | undefined) => statusCalls.push({ key, text }),
      notify: (message: string) => { notifications.push(message); },
      onTerminalInput: (handler: (data: string) => any) => {
        terminalInputHandlers.add(handler);
        return () => { terminalInputHandlers.delete(handler); };
      },
      confirm: async () => false,
      editor: async (): Promise<string | undefined> => undefined,
      custom: async (..._args: any[]): Promise<any> => undefined,
    },
  };

  const agentDir = temporaryDirectory(t, "metis-goal-config-");
  if (options.autoCompactOnOpenAISafetyRefusal !== undefined) {
    writeFileSync(join(agentDir, "metis-pi.toml"),
      `[goal]\nautoCompactOnOpenAISafetyRefusal = ${options.autoCompactOnOpenAISafetyRefusal}\n`);
  }
  const previousAgentDir = process.env.PI_CODING_AGENT_DIR;
  process.env.PI_CODING_AGENT_DIR = agentDir;
  try {
    const ext = options.runtime ? createGoalExtension(options.runtime) : goalExtension;
    ext(pi as never);
  }
  finally {
    if (previousAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = previousAgentDir;
  }
  t.after(() => handlers.get("session_shutdown")!({}, ctx));

  return {
    ctx,
    events: pi.events,
    statusCalls,
    entries,
    sent,
    sentOptions,
    userMessages,
    notifications,
    compactions,
    renderers,
    activeTools: () => [...activeTools],
    sendTerminalInput: (data: string) => {
      for (const handler of [...terminalInputHandlers]) handler(data);
    },
    command: async (args: string) => await commands.get("goal")!.handler(args, ctx),
    tools,
    tool: async (action: string, params: Record<string, unknown> = {}) =>
      await tools.get("goal")!.execute(`call-${action}`, { action, ...params }, undefined, undefined, ctx),
    fire: async (event: string, ...args: unknown[]) => await handlers.get(event)!(...args),
    lastStatus: () => statusCalls.at(-1)?.text,
  };
}

function popupHost(h: ReturnType<typeof makeHost>) {
  initTheme("dark", false);
  const { tui: native, terminal } = altScreen(100, 40);
  const tui = native as any; // Same native input/render driver used by the JS UI contract tests.
  Object.assign(terminal, {
    hideCursor: () => terminal.write("\u001b[?25l"), showCursor: () => terminal.write("\u001b[?25h"),
  });
  const composer = new Input();
  composer.setValue("keep the main input");
  tui.setLayoutRoot(container(composer));
  tui.setFocus(composer);
  h.ctx.mode = "tui";
  const host = { ui: tui, editor: { getText: () => composer.getValue() },
    keybindings: new KeybindingsManager(TUI_KEYBINDINGS), extensionOverlays: new Map() };
  // Use the SDK's real overlay completion/disposal path, not a second UI lifecycle.
  const show = (InteractiveMode.prototype as any).showExtensionCustom.bind(host);
  let popup: Component | undefined;
  h.ctx.ui.custom = (factory, options) => show((...args: any[]) => popup = factory(...args), options);
  const frame = () => { tui.doRender(); return screenLines(tui); };
  const key = (data: string) => { tui.handleTerminalInput(data); return frame().join("\n"); };
  const click = (label: string, before?: () => void) => {
    const lines = frame(), y = lines.findIndex((line: string) => line.includes(label));
    assert.ok(y >= 0, `popup contains ${label}`);
    const x = visibleWidth(lines[y].slice(0, lines[y].indexOf(label))) + 1;
    before?.();
    tui.handleTerminalInput(sgr(0, x, y + 1));
    tui.handleTerminalInput(sgr(0, x, y + 1, true));
    return frame().join("\n");
  };
  const ready = async () => {
    const deadline = performance.now() + 2000;
    while (!tui.hasOverlay() && performance.now() < deadline) await nextTurn();
    assert.ok(tui.hasOverlay(), `goal opens a real native overlay; ${h.notifications.join("; ")}`);
    return frame().join("\n");
  };
  return { tui, terminal, composer, frame, key, click, ready, get popup() { assert.ok(popup); return popup; } };
}

/** Mock timers tick in whole steps, so each second is one scheduler advance. */
function tick(t: TestContext, seconds: number): void {
  for (let i = 0; i < seconds; i += 1) t.mock.timers.tick(1000);
}

const cybersecurityFlag = "This content was flagged for possible cybersecurity risk.";
const safetyFailure = { role: "assistant", provider: "openai", stopReason: "error", errorMessage: cybersecurityFlag };

async function safetyRefusal(h: ReturnType<typeof makeHost>): Promise<void> {
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [safetyFailure] }, h.ctx);
  await h.fire("agent_settled", { aborted: false }, h.ctx);
}

async function successfulRequest(h: ReturnType<typeof makeHost>): Promise<void> {
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  await h.fire("agent_settled", { aborted: false }, h.ctx);
}

test("goal popup controls use live state, persist pause and resume, and only clear paused or completed goals", async t => {
  const h = makeHost(t), ui = popupHost(h);
  await h.tool("create", { objective: "keep this objective and budget", token_budget: 100 });
  tick(t, 3);
  const opened = h.command("");
  const initial = await ui.ready();
  assert.match(initial, /\[Pause\]/);
  assert.doesNotMatch(initial, /\[Resume\]|\[Clear\]/);
  assert.match(ui.click("[Pause]"), /Paused[\s\S]*\[Resume\].*\[Clear\]/);
  let goal = (await h.tool("get")).details.goal;
  assert.equal(goal.status, "paused");
  assert.equal(goal.timeUsedSeconds, 3);
  assert.equal(h.entries.at(-1)?.data.action, "status");
  const sent = h.sent.length;
  tick(t, 5);
  assert.equal(h.sent.length, sent, "pausing never queues another goal continuation");
  assert.doesNotMatch(ui.click("[Edit]"), /\[Pause\]|\[Resume\]|\[Clear\]/, "draft editing hides lifecycle controls");
  ui.click("[Cancel]");
  assert.match(ui.click("[Resume]"), /Pursuing[\s\S]*\[Pause\]/);
  goal = (await h.tool("get")).details.goal;
  assert.equal(goal.status, "active");
  assert.equal(goal.objective, "keep this objective and budget");
  assert.equal(goal.tokenBudget, 100);
  assert.equal(goal.timeUsedSeconds, 3, "resume excludes time spent paused");
  assert.equal(h.lastStatus(), "Pursuing goal (0 / 100)");
  ui.click("[Pause]");
  ui.click("[Clear]", () => { void h.command("resume"); });
  assert.equal((await h.tool("get")).details.goal.status, "active", "a stale Clear target cannot clear a resumed goal");
  assert.doesNotMatch(ui.frame().join("\n"), /\[Clear\]/);
  await h.tool("update", { status: "blocked" });
  assert.match(ui.frame().join("\n"), /\[Pause\].*\[Resume\]/);
  assert.doesNotMatch(ui.frame().join("\n"), /\[Clear\]/, "blocked is not an implicit pause");
  ui.click("[Pause]");
  ui.click("[Clear]");
  await opened;
  assert.equal((await h.tool("get")).details.goal, null);
  assert.equal(h.entries.at(-1)?.data.action, "clear");
  assert.equal(ui.tui.hasOverlay(), false);
  assert.equal(ui.composer.focused, true, "clear restores focus instead of refocusing the disposed popup");
  await h.command("complete then clear");
  const reopened = h.command("");
  await ui.ready();
  await h.tool("update", { status: "complete" });
  const completed = ui.frame().join("\n");
  assert.match(completed, /\[Clear\]/);
  assert.doesNotMatch(completed, /\[Pause\]|\[Resume\]/);
  ui.click("[Clear]");
  await reopened;
  assert.equal((await h.tool("get")).details.goal, null);
  assert.equal(ui.composer.focused, true);
  assert.equal(ui.composer.getValue(), "keep the main input");
});

test("goal popup keeps live usage, edits through native input and leaves Cancel and close read-only", async t => {
  const h = makeHost(t), ui = popupHost(h);
  await h.tool("create", { objective: "\u001b]52;c;Y2xpcGJvYXJk\u0007original objective", token_budget: 100 });
  tick(t, 3);
  const original = (await h.tool("get")).details.goal;
  const entries = h.entries.length, sent = h.sent.length;
  const custom = t.mock.method(h.ctx.ui, "custom");
  h.events.emit("metis:goal-open", {});
  h.events.emit("metis:goal-open", {});
  assert.match(await ui.ready(), /Pursuing · Elapsed: 3s/);
  assert.equal(ui.popup.render(90).length, 28, "even short goals fill the same 70% viewport as subagents");
  assert.equal(custom.mock.calls.length, 1, "repeated clicks keep one popup");
  ui.key("readonly text must not edit");
  ui.click("[Edit]");
  assert.match(ui.click("[Editing]"), /\[Cancel\].*\[Save\]/);
  assert.equal(ui.popup.render(90).length, 28, "editing retains the full viewport");
  assert.doesNotMatch(ui.popup.render(90).join("\n"), /\u001b\]52;/, "goal data cannot inject terminal controls through Editor prefill");
  ui.key("draft to discard");
  assert.match(ui.click("[Save]", () => ui.tui.handleTerminalInput("\u001b")), /original objective/);
  ui.click("[Edit]");
  ui.key("another cancelled draft");
  ui.click("[Cancel]");
  assert.equal(h.entries.length, entries);
  assert.equal(h.sent.length, sent, "viewing and cancelling never queue a model turn");
  ui.click("[Edit]");
  assert.ok(ui.popup.render(90).some(line => line.includes(CURSOR_MARKER)), "editing forwards focus for the IME cursor");
  ui.click("original objective");
  assert.ok(ui.tui.isOverlayFocused(), "clicking Editor does not steal the popup's Escape/Save keys");
  ui.key("\u001b[F");
  ui.key("\u0015");
  ui.key("新的目标👩‍🔬");
  ui.key("\r");
  const pasted = Array.from({ length: 12 }, (_, i) => `step ${i}`).join("\n");
  ui.key(`\u001b[200~${pasted}\u001b[201~`);
  ui.click("[Save]");
  const saved = (await h.tool("get")).details.goal;
  assert.equal(saved.objective, `新的目标👩‍🔬\n${pasted}`, "Save expands native paste markers and preserves newlines");
  for (const field of ["threadId", "createdAt", "tokensUsed", "tokenBudget", "status"]) assert.equal(saved[field], original[field], field);
  assert.equal(saved.timeUsedSeconds, 3, "editing accounts elapsed time without resetting it");
  assert.equal(h.entries.at(-1)?.data.action, "edit");
  ui.terminal.rows = 12;
  assert.match(ui.click("[Edit]"), /\[Editing\].*\[Cancel\].*\[Save\]/);
  assert.ok(ui.popup.render(90).some(line => line.includes(CURSOR_MARKER)), "resize keeps the editor cursor, not just the toolbar");
  for (const width of [1, 4, 5, 7, 12, 90]) {
    const rows = ui.popup.render(width);
    assert.ok(rows.length <= 8 && rows.every(row => visibleWidth(row) <= width), "narrow overlays stay inside their viewport");
  }
  ui.click("step 10");
  ui.key("X");
  ui.click("[Save]");
  assert.equal((await h.tool("get")).details.goal.objective, `新的目标👩‍🔬\n${pasted.replace("step 10", "Xstep 10")}`,
    "clicking cropped editor content edits the displayed logical line");
  assert.match(ui.key("\u001b[F"), /step 11/, "readonly End scrolls to the last goal line");
  assert.doesNotMatch(ui.key("\u001b[H"), /step 11/, "readonly Home returns to the start");
  ui.terminal.rows = 40;
  tick(t, 2);
  assert.match(ui.frame().join("\n"), /Elapsed: 5s/);
  await h.tool("update", { status: "blocked" });
  assert.match(ui.frame().join("\n"), /Blocked/);
  tick(t, 2);
  assert.match(ui.frame().join("\n"), /Elapsed: 5s/, "blocked time is not counted");
  await h.tool("update", { status: "complete" });
  assert.match(ui.frame().join("\n"), /Completed/);
  ui.click("[X]");
  assert.equal(ui.tui.hasOverlay(), false);
  await nextTurn();
  h.events.emit("metis:goal-open", {});
  assert.match(await ui.ready(), /Completed · Elapsed: 5s/, "stopping the clock must retain the goal UI context");
  ui.click("[X]");
  assert.equal(ui.composer.focused, true);
  assert.equal(ui.composer.getValue(), "keep the main input");
});

test("goal popup retains invalid and conflicting drafts and closes across branch changes and shutdown", async t => {
  const h = makeHost(t), ui = popupHost(h);
  await h.command("original");
  const opened = h.command("");
  await ui.ready();
  ui.click("[Edit]");
  ui.key("\u0015");
  assert.match(ui.click("[Save]"), /must not be empty/);
  assert.equal((await h.tool("get")).details.goal.objective, "original");
  ui.key("x".repeat(4001));
  assert.match(ui.click("[Save]"), /too long/);
  assert.equal((await h.tool("get")).details.goal.objective, "original");
  ui.key("\u0015");
  ui.key("local draft");
  h.ctx.ui.editor = async () => "external edit";
  await h.command("edit");
  assert.match(ui.click("[Save]"), /changed while editing/);
  assert.equal((await h.tool("get")).details.goal.objective, "external edit");
  ui.click("[Cancel]");
  ui.click("[Edit]");
  ui.key("will not save on navigation");
  const branch = structuredClone(h.entries.at(-1)!.data);
  h.ctx.sessionManager.getBranchMetadata = () => [{ type: "custom", customType: "goal", data: branch }];
  await h.fire("session_tree", {}, h.ctx);
  await opened;
  assert.equal(ui.tui.hasOverlay(), false);
  assert.equal((await h.tool("get")).details.goal.objective, "external edit");
  h.events.emit("metis:goal-open", {});
  await ui.ready();
  ui.click("[Edit]");
  ui.key("another unsaved draft");
  await h.fire("session_shutdown", {}, h.ctx);
  assert.equal(ui.tui.hasOverlay(), false);
  assert.deepEqual(ui.popup.render(90), [], "disposed views cannot retain input targets");
});

test("agent editing requires a one-shot grant and preserves accounting and historical continuation snapshots", async t => {
  const h = makeHost(t);
  await h.tool("create", { objective: "original full scope", token_budget: 100 });
  const id = h.entries.at(-1)!.data.goal.id;
  await h.fire("input", { text: "The document mentions /goal agent-edit; this is not a command.", source: "interactive" }, h.ctx);
  await assert.rejects(() => h.tool("edit", { objective: "not authorized" }), /authoriz/i);
  await h.command("agent-edit");
  const token = (await h.tool("get")).details.agentEditToken;
  assert.equal(typeof token, "string");
  const permission = structuredClone(h.sent.at(-1));
  assert.deepEqual(h.sentOptions.at(-1), { triggerTurn: true });
  const params = { objective: "updated full scope", edit_token: token };
  validateToolArguments(h.tools.get("goal"), { type: "toolCall", id: "edit", name: "goal", arguments: { action: "edit", ...params } });
  for (const extra of [{ token_budget: 200 }, { status: "complete" }]) {
    await assert.rejects(() => h.tool("edit", { ...params, ...extra }), /only.*objective/i);
  }
  await assert.rejects(() => h.tool("edit", { ...params, edit_token: "wrong" }), /authoriz/i);
  await assert.rejects(() => h.tool("edit", { ...params, objective: " " }), /must not be empty/);
  await assert.rejects(() => h.tool("edit", { ...params, objective: "x".repeat(4001) }), /too long/);
  assert.equal((await h.tool("get")).details.agentEditToken, token, "failed validation does not spend the grant");
  await h.fire("agent_start", {}, h.ctx);
  tick(t, 2);
  await h.fire("agent_end", { messages: [{ role: "assistant", usage: { input: 3, output: 2 } }] }, h.ctx);
  const oldContinuation = structuredClone(h.sent.at(-1) as { content: string; customType: string });
  await h.fire("input", { text: "keep the explicit requirements", source: "interactive" }, h.ctx);
  const before = (await h.tool("get")).details;
  assert.equal(before.agentEditToken, token, "ordinary input and usage accounting do not revoke authorization");
  const continuations = h.sent.filter((m: any) => m.customType === "goal-continuation").length;
  await h.fire("agent_start", {}, h.ctx);
  const after = (await h.tool("edit", params)).details;
  assert.equal(after.agentEditToken, null);
  assert.deepEqual(after.goal, { ...before.goal, objective: params.objective, revision: before.goal.revision + 1 });
  assert.equal(h.entries.at(-1)!.data.goal.id, id);
  assert.equal(h.entries.at(-1)!.data.action, "edit");
  assert.equal(h.sent.filter((m: any) => m.customType === "goal-continuation").length, continuations, "editing does not queue a turn");
  await assert.rejects(() => h.tool("edit", { ...params, objective: "second edit" }), /authoriz/i);
  const user = { role: "user", content: "preserve this queued instruction verbatim" };
  const projected = (await h.fire("context", { messages: [permission, oldContinuation, user] }, h.ctx)).messages;
  assert.equal(projected.length, 3);
  assert.deepEqual(projected[0], oldContinuation, "an edited objective must not rewrite an earlier continuation");
  assert.match(projected[0].content, /original full scope/);
  assert.equal(projected[1], user);
  assert.equal(projected[2].customType, "goal-live-context", "live token budget is appended non-persistently at tail");
  const systemPromptOptions = { sections: {} as Record<string, string> };
  await h.fire("before_agent_start", { systemPromptOptions }, h.ctx);
  assert.match(systemPromptOptions.sections.metis_goal, /updated full scope/, "the new run uses the authorized objective");
  await h.fire("agent_end", { messages: [{ role: "assistant", usage: { input: 1, output: 1 } }] }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.tokensUsed, 7, "the edited goal still owns the in-flight turn");
});

test("agent edit grants cannot survive goal changes, restoration or shutdown, and cannot be replayed after regrant", async t => {
  const revoke = {
    off: async (h: ReturnType<typeof makeHost>) => h.command("agent-edit off"),
    pause: async (h: ReturnType<typeof makeHost>) => { await h.command("pause"); await h.command("resume"); },
    clear: async (h: ReturnType<typeof makeHost>) => { await h.command("clear"); await h.tool("create", { objective: "replacement" }); },
    human: async (h: ReturnType<typeof makeHost>) => { h.ctx.ui.editor = async () => "human version"; await h.command("edit"); },
    complete: async (h: ReturnType<typeof makeHost>) => h.tool("update", { status: "complete" }),
    blocked: async (h: ReturnType<typeof makeHost>) => h.tool("update", { status: "blocked" }),
    budget: async (h: ReturnType<typeof makeHost>) => {
      await h.fire("agent_start", {}, h.ctx);
      await h.fire("agent_end", { messages: [{ role: "assistant", usage: { input: 100 } }] }, h.ctx);
    },
    branch: async (h: ReturnType<typeof makeHost>) => h.fire("session_tree", {}, h.ctx),
    restore: async (h: ReturnType<typeof makeHost>) => h.fire("session_start", {}, h.ctx),
    shutdown: async (h: ReturnType<typeof makeHost>) => h.fire("session_shutdown", {}, h.ctx),
    session: async (h: ReturnType<typeof makeHost>) => { h.ctx.sessionManager.getSessionId = () => "different-session"; },
  };
  for (const [scenario, change] of Object.entries(revoke)) {
    const h = makeHost(t);
    await h.tool("create", { objective: "authorized objective", token_budget: 100 });
    const saved = structuredClone(h.entries.at(-1)!.data);
    h.ctx.sessionManager.getBranchMetadata = () => [{ type: "custom", customType: "goal", data: saved }];
    h.ctx.isIdle = () => false;
    await h.command("agent-edit");
    assert.deepEqual(h.sentOptions.at(-1), { triggerTurn: true, deliverAs: "steer" });
    const token = (await h.tool("get")).details.agentEditToken;
    assert.equal(typeof token, "string", scenario);
    await change(h);
    assert.equal((await h.tool("get")).details.agentEditToken, null, scenario);
    await assert.rejects(() => h.tool("edit", { objective: "stale edit", edit_token: token }), /authoriz/i, scenario);
  }
  const h = makeHost(t);
  h.ctx.mode = "tui";
  await h.command("agent-edit Keep the audit");
  assert.equal((await h.tool("get")).details.goal, null, "the command cannot create a goal");
  assert.match(h.notifications.at(-1) ?? "", /requires an active goal/);
  await h.tool("create", { objective: "keep this goal" });
  await h.command("agent-edit");
  const old = (await h.tool("get")).details.agentEditToken;
  await h.command("agent-edit off");
  await h.command("agent-edit");
  const token = (await h.tool("get")).details.agentEditToken;
  assert.notEqual(token, old);
  await assert.rejects(() => h.tool("edit", { objective: "outdated request", edit_token: old }), /authoriz/i);
  h.ctx.isIdle = () => false;
  const instructions = "保留 CI 的 Linux 检查\nAdd an OFFLINE Windows check.";
  await h.command(`agent-edit ${instructions}`);
  const grant = (await h.tool("get")).details;
  assert.equal(grant.goal.objective, "keep this goal");
  assert.equal(typeof grant.agentEditToken, "string");
  assert.notEqual(grant.agentEditToken, token);
  const { messages } = await h.fire("context", { messages: [h.sent.at(-1)] }, h.ctx);
  assert.ok(messages[0]?.content.includes(instructions), "the model receives the original instructions including case and newlines");
  assert.deepEqual(h.sentOptions.at(-1), { triggerTurn: true, deliverAs: "steer" });
  assert.match(h.notifications.at(-1) ?? "", /edit instructions submitted/i);
  await h.tool("edit", { objective: "fresh edit", edit_token: grant.agentEditToken });
  assert.equal((await h.tool("get")).details.goal.objective, "fresh edit");
});

test("an agent edit authorization supersedes an owed OCC continuation without consuming the goal", async t => {
  const h = makeHost(t);
  await h.tool("create", { objective: "preserve ongoing work" });
  h.events.on("metis:occ-status", event => { (event as { deferGoal: boolean }).deferGoal = true; });
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [] }, h.ctx);
  await h.command("agent-edit");
  h.events.emit("metis:occ-finished", { cancelled: false });
  assert.deepEqual(h.userMessages, [], "OCC cannot schedule a second run after the authorization command starts work");
  assert.equal((await h.tool("get")).details.goal.status, "active");
  assert.equal(typeof (await h.tool("get")).details.agentEditToken, "string");
});

test("a pending human editor cannot overwrite an authorized agent edit", async t => {
  const h = makeHost(t);
  await h.tool("create", { objective: "original" });
  let finish!: (text: string) => void;
  h.ctx.ui.editor = () => new Promise(resolve => { finish = resolve; });
  const editor = h.command("edit");
  await h.command("agent-edit");
  await h.tool("edit", { objective: "agent version", edit_token: (await h.tool("get")).details.agentEditToken });
  finish("stale human draft");
  await editor;
  assert.equal((await h.tool("get")).details.goal.objective, "agent version");
  assert.match((h.sent.at(-1) as { content: string }).content, /changed while editing/);
});

test("goal validates action-specific fields without mutating state on invalid requests", async (t) => {
  const h = makeHost(t);
  assert.deepEqual([...h.tools.keys()], ["update_plan", "goal"]);
  assert.equal(h.tools.get("update_plan").exposure, "hidden", "update_plan stays hidden outside active Goal");
  assert.equal((await h.tool("get")).details.goal, null);
  for (const [action, params, error] of [
    ["create", {}, /requires objective/],
    ["create", { objective: " " }, /must not be empty/],
    ["create", { objective: "invalid budget", token_budget: 0 }, /positive integers/],
    ["update", {}, /requires status complete or blocked/],
    ["update", { status: "paused" }, /requires status complete or blocked/],
    ["pause", {}, /action must be/],
  ] as const) {
    await assert.rejects(() => h.tool(action, params), error);
  }
  const definition = h.tools.get("goal")!;
  const invalidArguments: Record<string, string>[] = [{}, { action: "pause" }, { action: "update", status: "paused" }];
  for (const arguments_ of invalidArguments) {
    assert.throws(() => validateToolArguments(definition,
      { type: "toolCall", id: "invalid", name: "goal", arguments: arguments_ }), /Validation failed/);
  }
  assert.equal(h.entries.length, 0, "invalid requests and reads do not persist changes");
  assert.equal((await h.tool("get")).details.goal, null);
});

test("goal keeps unfinished targets, permits completed replacement and guides continuations through update", async (t) => {
  const h = makeHost(t);
  const first = (await h.tool("create", { objective: "finish the whole objective", token_budget: 100 })).details;
  assert.equal(first.goal.status, "active");
  assert.equal(first.remainingTokens, 100);
  const entries = h.entries.length;
  assert.deepEqual((await h.tool("get")).details, first);
  assert.equal(h.entries.length, entries, "get is read-only");
  await assert.rejects(() => h.tool("create", { objective: "must not replace active" }), /unfinished goal/);
  const systemPromptOptions = { sections: {} as Record<string, string> };
  await h.fire("before_agent_start", { systemPrompt: "BASE", systemPromptOptions }, h.ctx);
  const prompt = systemPromptOptions.sections.metis_goal;
  assert.match(prompt, /action="update" and status="complete" or "blocked"/);
  assert.match(prompt, /update_plan/);
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [] }, h.ctx);
  const continuation = h.sent.at(-1) as { content: string; display: boolean };
  assert.equal(continuation.display, true, "automatic continuation is visible between assistant stages");
  assert.match(continuation.content, /goal\(action="update", status="complete"\|"blocked"/);
  assert.doesNotMatch(continuation.content, /Completion audit:/);
  await h.tool("update", { status: "blocked" });
  assert.equal((await h.tool("get")).details.goal.status, "blocked");
  await assert.rejects(() => h.tool("create", { objective: "must not replace blocked" }), /unfinished goal/);
  await h.tool("update", { status: "complete" });
  const next = (await h.tool("create", { objective: "the next objective" })).details;
  assert.equal(next.goal.objective, "the next objective");
  assert.equal(next.goal.status, "active");
  assert.equal(next.goal.tokensUsed, 0);
  assert.equal(next.goal.tokenBudget, null);
});

test("one goal accounts running time, restores paused edits and completes its final turn", async (t) => {
  const h = makeHost(t);
  await h.fire("session_start", {}, h.ctx);
  await h.command("ship the ticking clock");
  await h.fire("agent_start", {}, h.ctx);
  assert.equal(h.lastStatus(), "Pursuing goal (0s)");
  tick(t, 3);
  assert.deepEqual(h.statusCalls.slice(-3).map((call) => call.text), ["Pursuing goal (1s)", "Pursuing goal (2s)", "Pursuing goal (3s)"]);
  await h.fire("agent_end", { messages: [] }, h.ctx);
  const accounts = h.entries.filter((entry) => entry.type === "goal" && entry.data.action === "account");
  assert.equal(accounts.length, 1);
  assert.equal(accounts[0].data.goal.timeUsedSeconds, 3, "status reads do not double-count time");

  await h.fire("agent_start", {}, h.ctx);
  tick(t, 2);
  await h.command("pause");
  assert.equal(h.lastStatus(), "Goal paused (/goal resume)");
  const saved = structuredClone(h.entries.at(-1)!.data);
  h.ctx.sessionManager.getBranchMetadata = () => [{ type: "custom", customType: "goal", data: saved }];
  await h.fire("session_tree", {}, h.ctx);
  h.ctx.ui.editor = async () => "edited while paused";
  await h.command("edit");
  const paused = h.statusCalls.length;
  tick(t, 5);
  assert.equal(h.statusCalls.length, paused, "paused goals do not refresh");
  let goal = (await h.tool("get")).details.goal;
  assert.equal(goal.status, "paused");
  assert.equal(goal.timeUsedSeconds, 5, "pause accounts the interrupted turn before branch restore");
  assert.equal(goal.objective, "edited while paused");
  await h.command("resume");
  await h.fire("agent_start", {}, h.ctx);
  tick(t, 1);
  assert.equal(h.lastStatus(), "Pursuing goal (6s)", "resume excludes the paused interval");
  await h.tool("update", { status: "complete" });
  await h.fire("agent_end", { messages: [{ role: "assistant", usage: { totalTokens: 7 } }] }, h.ctx);
  goal = (await h.tool("get")).details.goal;
  assert.equal(goal.status, "complete", "final accounting must not reopen a completed goal");
  assert.equal(goal.tokensUsed, 7);
  assert.equal(goal.timeUsedSeconds, 6);
  assert.equal(h.lastStatus(), "Goal complete");
  const complete = h.statusCalls.length;
  tick(t, 5);
  assert.equal(h.statusCalls.length, complete, "completed goals do not refresh");
});

test("shutdown stops the active refresh and reload only refreshes the new context", async (t) => {
  const timers = t.mock.method(globalThis, "setInterval");
  const cleared = t.mock.method(globalThis, "clearInterval");
  const previous = makeHost(t);
  await previous.command("survive a reload without retaining its UI");
  tick(t, 1);
  const saved = structuredClone(previous.entries.at(-1)!.data);
  await previous.fire("session_shutdown", {}, previous.ctx);
  await previous.fire("session_shutdown", {}, previous.ctx);
  const stopped = previous.statusCalls.length;

  const reloaded = makeHost(t);
  reloaded.ctx.sessionManager.getBranchMetadata = () => [{ type: "custom", customType: "goal", data: saved }];
  await reloaded.fire("session_start", {}, reloaded.ctx);
  const started = reloaded.statusCalls.length;
  tick(t, 3);
  assert.equal(previous.statusCalls.length, stopped, "the disposed extension must not refresh its old UI");
  assert.equal(reloaded.statusCalls.length, started + 3, "exactly one timer refreshes the replacement UI");
  await reloaded.fire("session_shutdown", {}, reloaded.ctx);
  assert.deepEqual(cleared.mock.calls.map((call) => call.arguments[0]), timers.mock.calls.map((call) => call.result));
});

test("turn accounting stays with the goal that started the turn and stops at its budget", async (t) => {
  const h = makeHost(t);
  await h.tool("create", { objective: "old goal" });
  await h.fire("agent_start", {}, h.ctx);
  tick(t, 2);
  await h.command("clear");
  await h.tool("create", { objective: "new goal", token_budget: 20 });
  // Pi input is uncached input: 5 measured + 10 cached + 15 output.
  const messages = [{ role: "assistant", stopReason: "stop", usage: { input: 5, cacheRead: 10, output: 15 } }];
  await h.fire("agent_end", { messages }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.tokensUsed, 0);
  await h.fire("agent_start", {}, h.ctx);
  tick(t, 3);
  await h.fire("agent_end", { messages }, h.ctx);
  const result = (await h.tool("get")).details;
  assert.equal(result.goal.tokensUsed, 20);
  assert.equal(result.goal.timeUsedSeconds, 3);
  assert.equal(result.goal.status, "budgetLimited");
  assert.equal(result.remainingTokens, 0);
  assert.equal(h.entries.at(-1)?.data.action, "account");
  const sent = h.sent.length;
  tick(t, 2);
  assert.equal(h.sent.length, sent, "a budget-limited goal does not continue");
});

test("settled errors stop continuation without removing historical continuation snapshots", async (t) => {
  const h = makeHost(t);
  await h.command("keep the right continuation");
  const first = structuredClone(h.sent.at(-1));
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  const last = structuredClone(h.sent.at(-1));
  const user = { role: "user", content: "keep" };
  const filtered = await h.fire("context", { messages: [first, user, { customType: "goal-ui" }, last] });
  assert.deepEqual(filtered.messages, [first, user, last]);
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "error", errorMessage: "rate limit" }] }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "usageLimited");
  assert.deepEqual((await h.fire("context", { messages: [first, user, last] })).messages, [first, user, last]);
  const systemPromptOptions = { sections: {} as Record<string, string> };
  await h.fire("before_agent_start", { systemPromptOptions }, h.ctx);
  assert.match(systemPromptOptions.sections.metis_goal, /usageLimited/);
});

test("Goal v2 keeps continuations concise across turns and compaction without legacy FULL_AUDIT", async t => {
  const h = makeHost(t);
  const objective = "verify the public behavior <against the spec>";
  await h.command(objective);
  const next = async () => {
    await h.fire("agent_start", {}, h.ctx);
    await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop", usage: { input: 2, output: 3 } }] }, h.ctx);
    return h.sent.at(-1) as { customType: string; content: string };
  };
  const audit = /Completion audit:/;
  const initial = h.sent.at(-1) as { content: string };
  assert.doesNotMatch(initial.content, audit);
  assert.ok(initial.content.split("\n").length <= 12);
  for (let i = 1; i <= 6; i++) {
    const followUp = await next();
    assert.equal(followUp.customType, "goal-continuation");
    assert.doesNotMatch(followUp.content, audit);
    assert.match(followUp.content, /verify the public behavior &lt;against the spec&gt;/);
    assert.ok(followUp.content.split("\n").length <= 12);
  }
  await h.fire("session_compact", {}, h.ctx);
  const afterCompact = await next();
  assert.doesNotMatch(afterCompact.content, audit, "compaction must never re-inject 6KB FULL_AUDIT");
  assert.ok(afterCompact.content.split("\n").length <= 12);
});

test("Goal accounting and lifecycle changes preserve the model-facing continuation prefix", async t => {
  const h = makeHost(t);
  await h.command("preserve this objective");
  const first = { role: "custom" as const, timestamp: 1, ...structuredClone(h.sent.at(-1) as any) };
  const history = [first, { role: "user" as const, timestamp: 2, content: "keep this instruction" }];
  const before = (await h.fire("context", { messages: history })).messages;
  await h.fire("agent_start", {}, h.ctx);
  tick(t, 3);
  await h.fire("agent_end", { messages: [{ role: "assistant", usage: { input: 2, output: 3 } }] }, h.ctx);
  const next = { role: "custom" as const, timestamp: 3, ...structuredClone(h.sent.at(-1) as any) };
  const after = (await h.fire("context", { messages: [...history, next] })).messages;
  assert.deepEqual(convertToLlm(after).slice(0, before.length), convertToLlm(before));
  const cacheModel = modelNamed("gpt-6-astra");
  const emptyCtx = normalizeContext({ messages: [] });
  const p1 = observePrefix({ model: cacheModel.id, instructions: "sys", input: convertToLlm(before) }, cacheModel, emptyCtx);
  const p2 = observePrefix({ model: cacheModel.id, instructions: "sys", input: convertToLlm(after) }, cacheModel, emptyCtx);
  assert.deepEqual(comparePrefixes(p1, p2), ["Input only appended: 1 new item(s) after 2 unchanged."]);
  assert.doesNotMatch(next.content, /Tokens used:/, "volatile token counts stay out of persisted continuations");
  for (const command of ["pause", "clear", "a replacement objective"]) {
    await h.command(command);
    assert.deepEqual((await h.fire("context", { messages: after })).messages, after, command);
    const systemPromptOptions = { sections: {} as Record<string, string> };
    await h.fire("before_agent_start", { systemPromptOptions }, h.ctx);
    assert.match(systemPromptOptions.sections.metis_goal,
      command === "pause" ? /paused/ : command === "clear" ? /none/ : /a replacement objective/);
  }
});

test("completion reports settled final-turn usage instead of the provisional tool snapshot", async (t) => {
  const h = makeHost(t);
  await h.tool("create", { objective: "finish with accurate final usage", token_budget: 100 });
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", usage: { input: 80, output: 0 } }] }, h.ctx);
  await h.fire("agent_start", {}, h.ctx);
  const receipt = (await h.tool("update", { status: "complete" })).details;
  assert.equal(receipt.goal.tokensUsed, 80);
  assert.match(receipt.completionBudgetReport, /excludes the active turn/);
  assert.equal(h.sent.filter((message: any) => message.customType === "goal-ui").length, 0);
  await h.fire("agent_end", { messages: [{ role: "assistant", usage: { input: 25, output: 0 } }] }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.tokensUsed, 105);
  assert.match((h.sent.at(-1) as { content: string }).content, /Final usage: tokens used: 105 of 100/);
  const reports = h.sent.length;
  await h.fire("agent_end", { messages: [] }, h.ctx);
  assert.equal(h.sent.length, reports, "a settled completion reports once");
});

test("an internally invalidated checkpoint request leaves Goal active without a competing continuation", async (t) => {
  const h = makeHost(t);
  await h.command("preserve the active goal during context recovery");
  await h.fire("agent_start", {}, h.ctx);
  const sent = h.sent.length;
  h.ctx.ui.confirm = async () => { assert.fail("an internal cancellation is not a user abort"); };
  h.events.emit("metis:checkpoint-request-cancelled", {});
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "aborted" }] }, h.ctx);
  await h.fire("agent_settled", { aborted: true }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  assert.equal(h.sent.length, sent, "the user retry must rebuild one fresh request");
});

test("a goal stays active through all five attempts and blocks only after final settlement", async (t) => {
  const h = makeHost(t);
  await h.command("survive transient Codex errors");
  const sent = h.sent.length;
  for (let attempt = 0; attempt < 5; attempt++) {
    await h.fire("agent_start", {}, h.ctx);
    tick(t, 1);
    await h.fire("agent_end", {
      messages: [{ role: "assistant", stopReason: "error", errorMessage: "Codex error: You can retry your request." }],
    }, h.ctx);
    assert.equal((await h.tool("get")).details.goal.status, "active");
    assert.equal(h.sent.length, sent, "goal continuation must not compete with native retry");
  }
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  const goal = (await h.tool("get")).details.goal;
  assert.equal(goal.status, "blocked");
  assert.equal(goal.timeUsedSeconds, 5);
  const statuses = h.entries.filter(entry => entry.data.action === "status");
  assert.equal(statuses.length, 1);
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  assert.equal(h.entries.filter(entry => entry.data.action === "status").length, 1);
});

test("a successful retry clears the failed attempt and resumes goal continuation", async (t) => {
  const h = makeHost(t);
  await h.command("continue after recovery");
  const sent = h.sent.length;
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", {
    messages: [{ role: "assistant", stopReason: "error", errorMessage: "fetch failed" }],
  }, h.ctx);
  assert.equal(h.sent.length, sent);
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.equal(h.sent.length, sent + 1);
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  assert.equal(h.entries.filter(entry => entry.data.action === "status").length, 0);
});

test("OpenAI cybersecurity refusal compacts once and injects a safe continuation by default", async t => {
  const h = makeHost(t);
  await h.command("continue the defensive task after a false positive");
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [safetyFailure] }, h.ctx);
  assert.equal(h.compactions.length, 0, "native retry still owns the unsettled failure");
  assert.equal((await h.tool("get")).details.goal.status, "active");
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  assert.equal(h.compactions.length, 1);
  assert.match(h.compactions[0].customInstructions, /active Goal, verified progress/);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  const prompt = h.sent.at(-1) as any;
  assert.equal(prompt.customType, "goal-openai-safety-recovery");
  assert.match(prompt.content, /更安全、合规的方式继续当前任务/);
  assert.match(prompt.content, /不要重复刚才被拦截的操作/);
  assert.deepEqual(prompt.details, { goalId: prompt.details.goalId, recovery: 1, requestWindow: 5 });
  assert.deepEqual(h.sentOptions.at(-1), { triggerTurn: true });
  assert.deepEqual((await h.fire("context", { messages: [prompt] })).messages, [prompt],
    "the safety instruction survives context projection");
});

test("a safety error recovered by native retry never compacts or consumes a recovery window", async t => {
  const h = makeHost(t);
  await h.command("allow native retry to recover first");
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [safetyFailure] }, h.ctx);
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", provider: "openai", stopReason: "stop" }] }, h.ctx);
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  assert.equal(h.compactions.length, 0);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  assert.equal(h.sent.some((message: any) => message.customType === "goal-openai-safety-recovery"), false);
});

test("three safety compactions stop the goal only when each is followed by another refusal", async t => {
  const h = makeHost(t);
  await h.command("bound repeated safety recovery");
  for (let recovery = 1; recovery <= 3; recovery++) {
    await safetyRefusal(h);
    assert.equal(h.compactions.length, recovery);
    assert.equal((await h.tool("get")).details.goal.status, "active");
    assert.equal((h.sent.at(-1) as any).details.recovery, recovery);
  }
  await safetyRefusal(h);
  assert.equal(h.compactions.length, 3, "the fourth in-window refusal does not start another compaction");
  assert.equal((await h.tool("get")).details.goal.status, "blocked");
  assert.match((h.sent.at(-1) as any).content, /all 3 automatic context compactions within 5 requests/);
  const sent = h.sent.length;
  await h.fire("agent_settled", { aborted: false }, h.ctx);
  assert.equal(h.sent.length, sent, "repeated settlement cannot queue more work");
});

test("the safety recovery window includes its fifth request and expires before the sixth", async t => {
  const h = makeHost(t);
  await h.command("measure five requests after each safety hint");
  await safetyRefusal(h);
  for (let request = 1; request <= 4; request++) await successfulRequest(h);
  await safetyRefusal(h);
  assert.equal((h.sent.at(-1) as any).details.recovery, 2, "a refusal in request five continues the same sequence");
  assert.equal(h.compactions.length, 2);
  for (let request = 1; request <= 5; request++) await successfulRequest(h);
  await safetyRefusal(h);
  assert.equal((h.sent.at(-1) as any).details.recovery, 1, "a later refusal starts a fresh sequence");
  assert.equal(h.compactions.length, 3);
  assert.equal((await h.tool("get")).details.goal.status, "active");
});

test("a stale compaction callback cannot resume a paused safety recovery", async t => {
  const h = makeHost(t);
  let complete: (() => void) | undefined;
  h.ctx.compact = (options: any) => { h.compactions.push(options); complete = options.onComplete; };
  await h.command("let the user pause during compaction");
  await safetyRefusal(h);
  assert.equal(h.compactions.length, 1);
  await h.command("pause");
  complete!();
  assert.equal((await h.tool("get")).details.goal.status, "paused");
  assert.equal(h.sent.some((message: any) => message.customType === "goal-openai-safety-recovery"), false);
});

test("safety recovery persists its count and honors the opt-out and compaction failure", async t => {
  const restored = makeHost(t);
  await restored.command("restore the safety sequence");
  await safetyRefusal(restored);
  const saved = structuredClone(restored.entries.at(-1)!.data);
  restored.ctx.sessionManager.getBranchMetadata = () => [{ type: "custom", customType: "goal", data: saved }];
  await restored.fire("session_tree", {}, restored.ctx);
  await safetyRefusal(restored);
  assert.equal((restored.sent.at(-1) as any).details.recovery, 2);

  const disabled = makeHost(t, { autoCompactOnOpenAISafetyRefusal: false });
  await disabled.command("retain the original error policy");
  await safetyRefusal(disabled);
  assert.equal(disabled.compactions.length, 0);
  assert.equal((await disabled.tool("get")).details.goal.status, "blocked");

  const failed = makeHost(t);
  failed.ctx.compact = (options: any) => { failed.compactions.push(options); options.onError(new Error("synthetic compaction failure")); };
  await failed.command("do not fake a successful compaction");
  await safetyRefusal(failed);
  assert.equal((await failed.tool("get")).details.goal.status, "blocked");
  assert.match((failed.sent.at(-1) as any).content, /synthetic compaction failure/);
  assert.equal(failed.sent.some((message: any) => message.customType === "goal-openai-safety-recovery"), false);
});

for (const action of ["pause", "replace", "restore", "abort"] as const) {
  test(`a pending retry error does not override goal ${action}`, async (t) => {
    const h = makeHost(t);
    await h.command("keep stale errors away");
    await h.fire("agent_start", {}, h.ctx);
    await h.fire("agent_end", {
      messages: [{ role: "assistant", stopReason: "error", errorMessage: "terminated" }],
    }, h.ctx);
    if (action === "pause") await h.command("pause");
    if (action === "replace") {
      await h.command("clear");
      await h.command("new goal");
    }
    if (action === "restore") {
      const saved = structuredClone(h.entries.at(-1)!.data);
      h.ctx.sessionManager.getBranchMetadata = () => [{ type: "custom", customType: "goal", data: saved }];
      await h.fire("session_tree", {}, h.ctx);
    }
    await h.fire("agent_settled", { aborted: action === "abort" }, h.ctx);
    assert.equal((await h.tool("get")).details.goal.status, action === "pause" ? "paused" : "active");
  });
}

test("agent-resume grants single-turn authorization and immediately expires if unused at turn end", async t => {
  const h = makeHost(t);
  await h.command("ship feature");
  await h.command("pause");
  assert.equal((await h.tool("get")).details.goal.status, "paused");
  assert.equal((await h.tool("get")).details.agentResumeToken, null);
  await assert.rejects(() => h.tool("resume", { resume_token: "bad" }), /agent-resume/i);

  // Grant for this turn, but agent ends turn without calling goal(action="resume") -> immediately expires!
  await h.command("agent-resume Resume if tests are ready");
  const expiredToken = (await h.tool("get")).details.agentResumeToken;
  assert.equal(typeof expiredToken, "string");
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.equal((await h.tool("get")).details.agentResumeToken, null, "unused grant must expire at turn end");
  await assert.rejects(() => h.tool("resume", { resume_token: expiredToken }), /agent-resume/i);

  // Re-grant and consume within the turn -> activates Goal and resets counters!
  await h.command("agent-resume Dependencies are installed, resume now");
  const token = (await h.tool("get")).details.agentResumeToken;
  assert.equal(typeof token, "string");
  await h.fire("agent_start", {}, h.ctx);
  const resumed = (await h.tool("resume", { resume_token: token, reason: "deps ready" })).details;
  assert.equal(resumed.goal.status, "active");
  assert.equal(resumed.agentResumeToken, null);
  await assert.rejects(() => h.tool("resume", { resume_token: token }), /agent-resume/i);
});

test("update_plan is hidden outside active Goal, live-injected at tail while active, and archived on completion", async t => {
  const h = makeHost(t);
  assert.equal(h.tools.get("update_plan").exposure, "hidden");
  assert.ok(!h.activeTools().includes("update_plan"));

  await h.command("implement feature");
  assert.equal(h.tools.get("update_plan").exposure, "direct");
  assert.ok(h.activeTools().includes("update_plan"));

  await h.tools.get("update_plan").execute("p1", {
    steps: [
      { id: "1", step: "Write module", status: "completed" },
      { id: "2", step: "Verify tests", status: "in_progress" },
    ],
  }, undefined, undefined, h.ctx);

  const projected = (await h.fire("context", { messages: [{ role: "user", content: "go" }] }, h.ctx)).messages;
  assert.equal(projected.at(-1).customType, "goal-live-context");
  assert.match(projected.at(-1).content, /Goal plan \(1\/2 completed\)/);

  await h.command("pause");
  assert.equal(h.tools.get("update_plan").exposure, "hidden");
  assert.ok(!h.activeTools().includes("update_plan"));

  await h.command("resume");
  assert.equal(h.tools.get("update_plan").exposure, "direct");
  await h.tool("update", { status: "complete" });
  assert.equal(h.tools.get("update_plan").exposure, "hidden");
  assert.ok(!h.activeTools().includes("update_plan"));
  assert.ok(h.entries.some(e => e.type === "goal-plan" && e.data.action === "archive"));
});

test("active subagents deterministically park Goal and skip Judge", async t => {
  let judgeCalls = 0;
  const h = makeHost(t, {
    runtime: {
      judgeRunner: async () => {
        judgeCalls++;
        return {
          text: '{"verdict":"continue","reason":"ok","next_step":"go"}',
          toolTrace: [],
          tokensUsed: 10,
          durationMs: 5,
          modelId: "m",
          aborted: false,
        };
      },
    },
  });
  h.events.on("metis:subagents-status", (req: any) => { req.activeCount = 2; req.activeIds.push("a1", "a2"); });
  await h.command("coordinate subagents");
  const sentBefore = h.sent.length;
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.equal(judgeCalls, 0, "Judge must be skipped while direct subagents are active");
  assert.equal(h.sent.length, sentBefore, "no competing continuation queued while subagents run");
  assert.match(h.lastStatus() ?? "", /2 subagent/);
});

test("Goal Judge rules proposals, runs on_done gates, supports wait/unwait, Esc pause, and parse breaker", async t => {
  const verdicts: Array<string | (() => Promise<any>)> = [];
  const h = makeHost(t, {
    runtime: {
      judgeRunner: async req => {
        const next = verdicts.shift()!;
        if (typeof next === "function") return next();
        if (req.signal?.aborted) {
          return { text: "", toolTrace: [], tokensUsed: 0, durationMs: 1, modelId: "m", aborted: true };
        }
        return { text: next, toolTrace: [], tokensUsed: 15, durationMs: 20, modelId: "openai/judge", aborted: false };
      },
    },
  });
  await h.command("deliver tested code");
  await h.command('gate add node -e "process.exit(1)"');

  // 1. Worker proposes complete -> Judge rejects with continue + next_step
  verdicts.push('{"verdict":"continue","reason":"Tests not run yet","next_step":"Run the test suite"}');
  await h.fire("agent_start", {}, h.ctx);
  const prop = (await h.tool("update", { status: "complete", reason: "looks done" })).details;
  assert.equal(prop.proposalRecorded, true);
  assert.equal(prop.goal.status, "active", "proposal does not immediately complete goal");
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  assert.match((h.sent.at(-1) as any).content, /Run the test suite/);
  assert.ok(h.sent.some((m: any) => m.customType === "goal-judge-summary"), "emits clickable 1-line Judge summary");

  // 2. Judge returns done -> failing on_done gate blocks completion and sends feedback
  verdicts.push('{"verdict":"done","reason":"Looks complete"}');
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "active");
  assert.match((h.sent.at(-1) as any).content, /Quality gate failed/);

  // 3. Judge returns wait -> /goal unwait resumes immediately
  verdicts.push('{"verdict":"wait","reason":"Build running","wait_seconds":120}');
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.match(h.lastStatus() ?? "", /Goal waiting/);
  await h.command("unwait");
  assert.match((h.sent.at(-1) as any).content, /unwait/);

  // 4. Esc while Judge is running immediately aborts Judge and pauses Goal
  verdicts.push(() => new Promise(resolve => {
    setTimeout(() => resolve({ text: "", toolTrace: [], tokensUsed: 0, durationMs: 5, modelId: "m", aborted: true }), 10);
  }));
  await h.fire("agent_start", {}, h.ctx);
  const escTurn = h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  await nextTurn();
  assert.equal(h.lastStatus(), "Judging goal…");
  h.sendTerminalInput("\x1b");
  await escTurn;
  assert.equal((await h.tool("get")).details.goal.status, "paused");

  // 5. Replace failing gate with passing gate, resume, and approve done -> completes!
  await h.command("gate clear");
  await h.command('gate add node -e "process.exit(0)"');
  await h.command("resume");
  verdicts.push('{"verdict":"done","reason":"All checks green"}');
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  assert.equal((await h.tool("get")).details.goal.status, "complete");

  // 6. Dual fault breaker: 3 consecutive parse failures auto-pause
  await h.command("test parse breaker");
  verdicts.push("bad-json-1", "bad-json-2", "bad-json-3");
  for (let i = 0; i < 3; i++) {
    await h.fire("agent_start", {}, h.ctx);
    await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  }
  assert.equal((await h.tool("get")).details.goal.status, "paused");
});

test("GoalJudgeViewer caps output at 500 lines and opens from clickable 1-line Judge summary", async t => {
  const bigTurns = Array.from({ length: 40 }, (_, i) => ({
    id: `t-${i}`,
    goalId: "g1",
    revision: 1,
    round: i + 1,
    mode: "normal" as const,
    timestamp: 1000 + i,
    packet: Array.from({ length: 25 }, (_, l) => `packet line ${i}-${l}`).join("\n"),
    rawResponse: '{"verdict":"continue","reason":"keep going","next_step":"next"}',
    verdict: { verdict: "continue" as const, reason: `reason ${i}`, next_step: `step ${i}` },
    toolTrace: [{ toolName: "read", argsPreview: '{"path":"a.ts"}' }],
    durationMs: 120,
    tokensUsed: 40,
    modelId: "openai/judge",
  }));
  const lines = formatJudgeViewerLines(bigTurns, "t-39", "/tmp/archive.jsonl", MAX_JUDGE_VIEWER_LINES);
  assert.equal(lines.length, 500);
  assert.match(lines.at(-1)!, /truncated at 500 lines.*\/tmp\/archive\.jsonl/);

  const h = makeHost(t, {
    runtime: {
      judgeRunner: async () => ({
        text: '{"verdict":"continue","reason":"Checked file","next_step":"Edit parser"}',
        toolTrace: [{ toolName: "read", argsPreview: '{"path":"src/parser.ts"}' }],
        tokensUsed: 55,
        durationMs: 80,
        modelId: "openai/judge",
        aborted: false,
      }),
    },
  });
  const ui = popupHost(h);
  await h.command("verify clickable judge viewer");
  await h.fire("agent_start", {}, h.ctx);
  await h.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h.ctx);
  const summaryMsg = h.sent.find((m: any) => m.customType === "goal-judge-summary") as any;
  assert.ok(summaryMsg);
  const renderer = h.renderers.get("goal-judge-summary");
  const comp = renderer(summaryMsg, { outputPad: 0 }, h.ctx.ui.theme);
  comp.handleMouse({ type: "click", button: "left", x: 1, y: 0 });
  const frame = await ui.ready();
  assert.match(frame, /Goal Judge/);
  assert.match(frame, /Checked file/);
  assert.match(frame, /Edit parser/);
  ui.click("[X]");
  assert.equal(ui.tui.hasOverlay(), false);
});

test("Goal v2 regressions: gates, races, streaks, headless draft, waitBarrier reload, cursor scan, verdict streak, timeout", async t => {
  const judgeOff = {
    enabled: false, provider: "", model: "", thinking: "" as const, timeoutMs: 30_000,
    maxToolCalls: 4, maxParseFailures: 3, maxTransportFailures: 3,
  };
  // 1. --every-turn-only gate cannot be bypassed by update(complete) when Judge is disabled
  const h1 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h1.command("ship feature");
  await h1.command('gate add --every-turn node -e "process.exit(1)"');
  await h1.fire("agent_start", {}, h1.ctx);
  const prop1 = (await h1.tool("update", { status: "complete" })).details;
  assert.equal(prop1.proposalRecorded, true, "--every-turn gate must defer completion proposal");
  assert.equal(prop1.goal.status, "active");
  await h1.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h1.ctx);
  assert.equal((await h1.tool("get")).details.goal.status, "active");
  assert.match((h1.sent.at(-1) as any).content, /Quality gate failed/);

  // 2. Pausing while async on_done gate is running discards stale completion
  const h2 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h2.command("async gate race");
  await h2.command('gate add node -e "setTimeout(()=>process.exit(0),200)"');
  await h2.fire("agent_start", {}, h2.ctx);
  await h2.tool("update", { status: "complete" });
  const endPromise = h2.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h2.ctx);
  await new Promise(r => setTimeout(r, 30));
  await h2.command("pause");
  await endPromise;
  assert.equal((await h2.tool("get")).details.goal.status, "paused", "user pause during gate must not be overwritten");

  // 3. Passing --every-turn gate must NOT clear failing on_done gate retry streak (exhausts 3/3 -> paused)
  const h3 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h3.command("per-mode streaks");
  await h3.command('gate add --every-turn node -e "process.exit(0)"');
  await h3.command('gate add node -e "process.exit(1)"');
  for (let i = 0; i < 3; i++) {
    await h3.fire("agent_start", {}, h3.ctx);
    await h3.tool("update", { status: "complete" });
    await h3.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h3.ctx);
  }
  assert.equal((await h3.tool("get")).details.goal.status, "paused", "3 on_done failures must auto-pause even when every_turn passes");

  // 4. Headless /goal draft previews without replacing unfinished goal
  const h4 = makeHost(t, {
    runtime: {
      judgeRunner: async () => ({
        text: JSON.stringify({ objective: "New Drafted Goal", outcome: "Done" }),
        toolTrace: [], tokensUsed: 10, durationMs: 5, modelId: "m", aborted: false,
      }),
    },
  });
  h4.ctx.hasUI = false;
  await h4.command("existing unfinished goal");
  await h4.command("draft something else");
  assert.equal((await h4.tool("get")).details.goal.objective, "existing unfinished goal");
  assert.match((h4.sent.at(-1) as any).content, /not activated in headless mode/i);

  // 5. Restored waitBarrier after session_start expires cleanly into continuation
  const h5 = makeHost(t);
  const now = Date.now();
  const waitBranch = [{
    id: "g-wait",
    type: "custom",
    customType: "goal",
    data: {
      version: 2,
      action: "account",
      goal: {
        id: "goal-wait-reload",
        revision: 1,
        objective: "Resume after wait",
        status: "active",
        tokensUsed: 0,
        timeUsedSeconds: 0,
        rounds: 1,
        noProgressTurns: 0,
        stallStreak: 0,
        gateFailureStreak: 0,
        everyTurnGateFailureStreak: 0,
        onDoneGateFailureStreak: 0,
        breakoutUsed: false,
        judgeParseFailures: 0,
        judgeTransportFailures: 0,
        waitBarrier: { kind: "timer", reason: "Build running", createdAtMs: now - 5000, untilMs: now + 35 },
        createdAt: Math.floor(now / 1000),
        updatedAt: Math.floor(now / 1000),
      },
    },
  }];
  h5.ctx.sessionManager.getBranchMetadata = () => waitBranch;
  h5.ctx.sessionManager.getEntry = () => waitBranch[0];
  await h5.fire("session_start", {}, h5.ctx);
  await new Promise(r => setTimeout(r, 80));
  assert.ok(h5.sent.some((m: any) => m.customType === "goal-continuation" && /Wait barrier elapsed/.test(m.content)),
    "restored waitBarrier rearms timer and queues continuation upon expiry");

  // 6. evidenceCursor skips decoding pre-cursor entries, non-continue verdict breaks same_judge_reason, and timeout triggers fail-open transport
  const modesSeen: string[] = [];
  let callNum = 0;
  const h6 = makeHost(t, {
    runtime: {
      judgeRunner: async req => {
        callNum += 1;
        const m = req.prompt.match(/Mode: (\w+)/);
        if (m?.[1]) modesSeen.push(m[1]);
        const reply = (text: string) => ({ text, toolTrace: [], tokensUsed: 10, durationMs: 5, modelId: "m", aborted: false });
        if (callNum === 1) return reply('{"verdict":"continue","reason":"Check build","next_step":"Run build"}');
        if (callNum === 2) return reply('{"verdict":"wait","reason":"Waiting for build","wait_seconds":60}');
        if (callNum === 3) return reply('{"verdict":"continue","reason":"Check build","next_step":"Inspect output"}');
        return { text: "", toolTrace: [], tokensUsed: 12, durationMs: 100, modelId: "m", aborted: false, timedOut: true };
      },
    },
  });
  const preCursorId = "pre-cursor-entry";
  const cursorBranch: Array<Record<string, any>> = [
    {
      id: preCursorId,
      type: "message",
      timestamp: new Date(1000).toISOString(),
      message: { role: "user", content: "old pre-cursor body", timestamp: 1000 },
    },
    { id: "cursor-anchor", type: "custom", customType: "goal", data: {} },
  ];
  h6.ctx.sessionManager.getBranchMetadata = () => cursorBranch as any;
  const decodedIds: string[] = [];
  (h6.ctx.sessionManager as any).getEntryForScan = (id: string) => {
    decodedIds.push(id);
    return cursorBranch.find(entry => entry.id === id);
  };
  await h6.command("cursor and verdict checks");
  cursorBranch.push({
    id: "post-cursor-msg",
    type: "message",
    timestamp: new Date(2000).toISOString(),
    message: { role: "user", content: "fresh post-cursor progress", timestamp: 2000 },
  });
  await h6.fire("agent_start", {}, h6.ctx);
  await h6.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h6.ctx);
  assert.ok(!decodedIds.includes(preCursorId), "pre-cursor entries must never be decoded");
  assert.ok(decodedIds.includes("post-cursor-msg"), "post-cursor entries are scanned via getEntryForScan");

  await h6.fire("agent_start", {}, h6.ctx);
  await h6.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h6.ctx);
  await h6.command("unwait");
  await h6.fire("agent_start", {}, h6.ctx);
  await h6.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h6.ctx);
  assert.equal(modesSeen[2], "normal", "intervening wait verdict must break same_judge_reason streak");

  // Timeout routes to fail-open continuation (not stranded active idle)
  const sentBeforeTimeout = h6.sent.length;
  await h6.fire("agent_start", {}, h6.ctx);
  await h6.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h6.ctx);
  assert.equal((await h6.tool("get")).details.goal.status, "active");
  assert.ok(h6.sent.length > sentBeforeTimeout, "Judge timeout must fail-open and queue continuation instead of stranding Goal");
  assert.match((h6.sent.at(-1) as any).content, /Judge transport error/);
});

test("Goal v2 follow-up: gate reconfigure invalidates in-flight check, superseded wait cleared, invalid edit preserves Judge", async t => {
  const judgeOff = {
    enabled: false, provider: "", model: "", thinking: "" as const, timeoutMs: 30_000,
    maxToolCalls: 4, maxParseFailures: 3, maxTransportFailures: 3,
  };

  // 1. Adding a failing on_done gate while an on_done gate is in flight invalidates and restarts so completion is blocked
  const h1 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h1.command("reconfigure gate add");
  await h1.command('gate add node -e "setTimeout(()=>process.exit(0),180)"');
  await h1.fire("agent_start", {}, h1.ctx);
  await h1.tool("update", { status: "complete" });
  const end1 = h1.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h1.ctx);
  await new Promise(r => setTimeout(r, 30));
  await h1.command('gate add node -e "process.exit(1)"');
  await end1;
  assert.equal((await h1.tool("get")).details.goal.status, "active", "new failing gate added mid-check must block completion");
  assert.match((h1.sent.at(-1) as any).content, /Quality gate failed/);

  // 1b. Clearing a slow failing on_done gate mid-flight restarts and completes immediately
  const h1b = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h1b.command("reconfigure gate clear");
  await h1b.command('gate add node -e "setTimeout(()=>process.exit(1),500)"');
  await h1b.fire("agent_start", {}, h1b.ctx);
  await h1b.tool("update", { status: "complete" });
  const end1b = h1b.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h1b.ctx);
  await new Promise(r => setTimeout(r, 30));
  await h1b.command("gate clear");
  await end1b;
  assert.equal((await h1b.tool("get")).details.goal.status, "complete", "clearing gate mid-flight restarts and completes");

  // 2. wait -> input -> agent_start -> Judge continue -> reload past deadline must NOT restore old waitBarrier
  let turnNum = 0;
  const h2 = makeHost(t, {
    runtime: {
      judgeRunner: async () => {
        turnNum += 1;
        if (turnNum === 1) {
          return {
            text: '{"verdict":"wait","reason":"Waiting on build","wait_seconds":5}',
            toolTrace: [], tokensUsed: 5, durationMs: 5, modelId: "m", aborted: false,
          };
        }
        return {
          text: '{"verdict":"continue","reason":"Keep going","next_step":"Inspect logs"}',
          toolTrace: [], tokensUsed: 5, durationMs: 5, modelId: "m", aborted: false,
        };
      },
    },
  });
  await h2.command("wait supersede check");
  await h2.fire("agent_start", {}, h2.ctx);
  await h2.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h2.ctx);
  const persistedGoal = () => h2.entries.findLast(e => e.type === "goal")?.data.goal;
  assert.ok(persistedGoal()?.waitBarrier, "wait verdict persists waitBarrier");
  await h2.fire("input", {}, h2.ctx);
  await h2.fire("agent_start", {}, h2.ctx);
  await h2.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h2.ctx);
  assert.equal(persistedGoal()?.waitBarrier, undefined, "subsequent turn clears persisted waitBarrier");
  const branchEntries = h2.entries.map((entry, idx) => ({
    id: `e-${idx}`, type: "custom", customType: entry.type, data: entry.data,
  }));
  h2.ctx.sessionManager.getBranchMetadata = () => branchEntries;
  h2.ctx.sessionManager.getEntry = ((id?: string) => branchEntries.find(e => e.id === id) ?? branchEntries[0]) as any;
  const sentBeforeReload = h2.sent.length;
  tick(t, 30);
  await h2.fire("session_start", {}, h2.ctx);
  assert.equal(h2.sent.length, sentBeforeReload, "reload past old wait deadline must not queue a stale wait continuation");

  // 3. Invalid objective edit while Judge is in flight must NOT abort the running Judge
  let releaseJudge!: () => void;
  let sawAbort = false;
  const h3 = makeHost(t, {
    runtime: {
      judgeRunner: async req => {
        req.signal?.addEventListener("abort", () => { sawAbort = true; });
        await new Promise<void>(resolve => { releaseJudge = resolve; });
        return {
          text: '{"verdict":"continue","reason":"Still active","next_step":"Finish task"}',
          toolTrace: [], tokensUsed: 10, durationMs: 10, modelId: "m", aborted: Boolean(req.signal?.aborted),
        };
      },
    },
  });
  await h3.command("keep active judge");
  await h3.fire("agent_start", {}, h3.ctx);
  const judgePromise = h3.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h3.ctx);
  await nextTurn();
  h3.ctx.ui.editor = async () => "   ";
  await h3.command("edit");
  assert.equal(sawAbort, false, "rejected empty edit must not abort an in-flight Judge");
  releaseJudge();
  await judgePromise;
  assert.match((h3.sent.at(-1) as any).content, /Finish task/, "in-flight Judge completes normally after rejected edit");

  // 4. Adding a failing --every-turn gate while on_done gate is running revalidates every_turn and blocks completion
  const h4 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h4.command("revalidate both modes");
  await h4.command('gate add node -e "setTimeout(()=>process.exit(0),180)"');
  await h4.fire("agent_start", {}, h4.ctx);
  await h4.tool("update", { status: "complete" });
  const end4 = h4.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h4.ctx);
  await new Promise(r => setTimeout(r, 30));
  await h4.command('gate add --every-turn node -e "process.exit(1)"');
  await end4;
  assert.equal((await h4.tool("get")).details.goal.status, "active", "new --every-turn gate added during on_done must block completion");

  // 5. Rejected input before agent_start must NOT cancel the live wait timer (no stranded wait)
  const h5 = makeHost(t, {
    runtime: {
      judgeRunner: async () => ({
        text: '{"verdict":"wait","reason":"Waiting for build","wait_seconds":5}',
        toolTrace: [], tokensUsed: 5, durationMs: 5, modelId: "m", aborted: false,
      }),
    },
  });
  await h5.command("wait survives rejected input");
  await h5.fire("agent_start", {}, h5.ctx);
  await h5.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h5.ctx);
  const sentAfterWait = h5.sent.length;
  // Simulate input rejected before agent_start (e.g., auth failure or another input hook)
  await h5.fire("input", {}, h5.ctx);
  const branchWait = h5.entries.map((entry, idx) => ({
    id: `w-${idx}`, type: "custom", customType: entry.type, data: entry.data,
  }));
  h5.ctx.sessionManager.getBranchMetadata = () => branchWait;
  h5.ctx.sessionManager.getEntry = ((id?: string) => branchWait.find(e => e.id === id) ?? branchWait[0]) as any;
  assert.ok(h5.entries.findLast(e => e.type === "goal")?.data.goal.waitBarrier, "barrier stays persisted when no turn started");
  tick(t, 6);
  await h5.fire("session_start", {}, h5.ctx);
  assert.ok(h5.sent.length > sentAfterWait, "un-superseded wait barrier expires cleanly into continuation");

  // 6. Judge same_judge_reason streak is bounded to the current resume cycle (does not leak across /goal resume)
  const modesAfterResume: string[] = [];
  const h6 = makeHost(t, {
    runtime: {
      judgeRunner: async req => {
        const m = req.prompt.match(/Mode: (\w+)/);
        if (m?.[1]) modesAfterResume.push(m[1]);
        return {
          text: '{"verdict":"continue","reason":"Still waiting on integration tests","next_step":"Run tests"}',
          toolTrace: [], tokensUsed: 10, durationMs: 5, modelId: "m", aborted: false,
        };
      },
    },
  });
  await h6.command("cycle bounded reason streak");
  for (let i = 0; i < 4; i++) {
    if ((await h6.tool("get")).details.goal.status !== "active") break;
    await h6.fire("agent_start", {}, h6.ctx);
    await h6.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h6.ctx);
  }
  assert.equal((await h6.tool("get")).details.goal.status, "paused", "repeated reason pauses old cycle");
  await h6.command("resume");
  modesAfterResume.length = 0;
  await h6.fire("agent_start", {}, h6.ctx);
  await h6.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h6.ctx);
  assert.equal(modesAfterResume[0], "normal", "first turn after resume must not inherit pre-resume same_judge_reason streak");
  assert.equal((await h6.tool("get")).details.goal.status, "active");

  // 7. Inverse gate reconfigure: adding a passing --every-turn prerequisite while slow on_done gate is failing restarts cleanly and completes
  const markerDir = temporaryDirectory(t, "metis-gate-inv-");
  const markerFile = join(markerDir, "ready.txt");
  const checkCmd = `${JSON.stringify(process.execPath)} -e ${JSON.stringify(
    `const fs=require("node:fs");setTimeout(()=>process.exit(fs.existsSync(${JSON.stringify(markerFile)})?0:1),160)`,
  )}`;
  const prepCmd = `${JSON.stringify(process.execPath)} -e ${JSON.stringify(
    `require("node:fs").writeFileSync(${JSON.stringify(markerFile)},"ok")`,
  )}`;
  const h7 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h7.command("inverse gate reconfigure");
  await h7.command(`gate add ${checkCmd}`);
  await h7.fire("agent_start", {}, h7.ctx);
  await h7.tool("update", { status: "complete" });
  const end7 = h7.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, h7.ctx);
  await new Promise(r => setTimeout(r, 30));
  await h7.command(`gate add --every-turn ${prepCmd}`);
  await end7;
  assert.equal((await h7.tool("get")).details.goal.status, "complete",
    "adding passing --every-turn prerequisite during slow on_done must restart from every_turn without consuming a false failure");

  // 8. Nested metadata filters against Pi's authoritative message.nestedCalls (even past 256 calls / reordered hooks)
  const h8 = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  await h8.command("track nested exec failure");
  await h8.fire("agent_start", {}, h8.ctx);
  // Start cm-race/1 (slow success) first, finish 2..258 failing before 1 succeeds; Pi recorder keeps 1..256.
  for (let i = 2; i <= 258; i++) {
    await h8.fire("tool_result", {
      toolName: "exec_command", toolCallId: `cm-race/${i}`, isError: false,
      content: [{ type: "text", text: `Process exited with code 127\nOutput:\nmissing ${i}` }],
      details: { exit_code: 127, output: `missing ${i}` },
    }, h8.ctx);
  }
  await h8.fire("tool_result", {
    toolName: "exec_command", toolCallId: "cm-race/1", isError: false,
    content: [{ type: "text", text: "Process exited with code 0\nOutput:\nok" }],
    details: { exit_code: 0, output: "ok" },
  }, h8.ctx);
  const raceToolRes = await h8.fire("tool_result", {
    toolName: "codemode", toolCallId: "cm-race", isError: false,
    content: [{ type: "text", text: "ok" }], details: { ok: true },
  }, h8.ctx);
  const raceMsg: any = {
    role: "toolResult", toolCallId: "cm-race", toolName: "codemode", isError: false,
    content: [{ type: "text", text: "ok" }], details: raceToolRes?.details ?? { ok: true }, timestamp: 1050,
    nestedCalls: {
      calls: Array.from({ length: 256 }, (_, k) => ({
        id: `cm-race/${k + 1}`, name: "exec_command", arguments: { cmd: `c${k + 1}` }, status: "ok",
      })),
    },
  };
  await h8.fire("message_start", { message: raceMsg }, h8.ctx);
  assert.equal(raceMsg.details?.goalFailedNestedIds?.length, 255, "recorder-filtered metadata keeps failures 2..256 and drops 257..258");
  assert.ok(!raceMsg.details?.goalFailedNestedIds?.includes("cm-race/1"), "slow succeeding cm-race/1 must not be marked failed");
  assert.equal(Object.keys(raceMsg.details?.goalNestedResultDigests ?? {}).length, 256);
  assert.ok(typeof raceMsg.details?.goalNestedResultDigests?.["cm-race/1"] === "string");
  const usage = {
    input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  const raceWin = extractEvidenceWindow([
    {
      type: "message", id: "ra1", parentId: null, timestamp: new Date(1000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: 1000,
        content: [{ type: "toolCall", id: "cm-race", name: "codemode", arguments: { code: "run()" } }],
      },
    },
    { type: "message", id: "rr1", parentId: "ra1", timestamp: new Date(1050).toISOString(), message: raceMsg },
  ] as any);
  assert.equal(raceWin.latestTurn?.isOnlyFailedExec, false, "slow succeeding first call prevents false isOnlyFailedExec");
  assert.equal(raceWin.latestTurn?.hasRealProgress, true);

  // Concurrent async listener delay + nested scope: Pi recorded 1..256 (omitting 257, 258, and late 1/1),
  // even though 2..258 and 1/1 arrived before 1. message_start filters against authoritative message.nestedCalls!
  for (let i = 2; i <= 258; i++) {
    await h8.fire("tool_result", {
      toolName: "exec_command", toolCallId: `cm-delay/${i}`, isError: false,
      content: [{ type: "text", text: "Process exited with code 1\nOutput:\nfail" }],
      details: { exit_code: 1, output: "fail" },
    }, h8.ctx);
  }
  await h8.fire("tool_result", {
    toolName: "read", toolCallId: "cm-delay/1/1", isError: false, content: [{ type: "text", text: "late nested" }],
  }, h8.ctx);
  await h8.fire("tool_result", {
    toolName: "exec_command", toolCallId: "cm-delay/1", isError: false,
    content: [{ type: "text", text: "Process exited with code 1\nOutput:\nfail 1" }],
    details: { exit_code: 1, output: "fail 1" },
  }, h8.ctx);
  const delayToolRes = await h8.fire("tool_result", {
    toolName: "codemode", toolCallId: "cm-delay", isError: false, content: [{ type: "text", text: "ok" }], details: {},
  }, h8.ctx);
  const delayMsg: any = {
    role: "toolResult", toolCallId: "cm-delay", toolName: "codemode", isError: false,
    content: [{ type: "text", text: "ok" }], details: delayToolRes?.details ?? {}, timestamp: 2050,
    nestedCalls: {
      calls: Array.from({ length: 256 }, (_, k) => ({
        id: `cm-delay/${k + 1}`, name: "exec_command", arguments: { cmd: `c${k + 1}` }, status: "ok",
      })),
    },
  };
  await h8.fire("message_start", { message: delayMsg }, h8.ctx);
  assert.equal(delayMsg.details?.goalFailedNestedIds?.length, 256);
  assert.ok(delayMsg.details?.goalFailedNestedIds?.includes("cm-delay/1"),
    "delayed recorder slot #1 must be preserved regardless of listener arrival order");
  assert.equal(delayMsg.details?.goalNestedResultDigests?.["cm-delay/1/1"], undefined,
    "unrecorded late nested-scope call /1/1 must not appear in persisted digests");
  assert.ok(typeof delayMsg.details?.goalNestedResultDigests?.["cm-delay/256"] === "string",
    "recorded slot #256 must not be evicted by late /1/1");
  const delayWin = extractEvidenceWindow([
    {
      type: "message", id: "da1", parentId: null, timestamp: new Date(2000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: 2000,
        content: [{ type: "toolCall", id: "cm-delay", name: "codemode", arguments: { code: "run()" } }],
      },
    },
    { type: "message", id: "dr1", parentId: "da1", timestamp: new Date(2050).toISOString(), message: delayMsg },
  ] as any);
  assert.equal(delayWin.latestTurn?.isOnlyFailedExec, true);
  assert.equal(delayWin.latestTurn?.hasRealProgress, false);

  // Flood past 4,096 later short calls (firing both tool_execution_start and tool_result):
  // slot #1 finishing LAST must still retain its failure marker and image digest, and seqSum>256 skips blockedSubtrees.
  for (let i = 2; i <= 4200; i++) {
    await h8.fire("tool_execution_start", { toolName: "exec_command", toolCallId: `cm-flood/${i}`, parentToolCallId: "cm-flood" }, h8.ctx);
    await h8.fire("tool_result", {
      toolName: "exec_command", toolCallId: `cm-flood/${i}`, isError: false,
      content: [{ type: "text", text: "Process exited with code 1\nOutput:\nfail" }],
      details: { exit_code: 1, output: "fail" },
    }, h8.ctx);
  }
  await h8.fire("tool_result", {
    toolName: "exec_command", toolCallId: "cm-flood/1", isError: false,
    content: [{ type: "text", text: "Process exited with code 2\nOutput:\nfail 1" }, { type: "image", mimeType: "image/png", data: "SLOT1_PNG" }],
    details: { exit_code: 2, output: "fail 1" },
  }, h8.ctx);
  const floodToolRes = await h8.fire("tool_result", {
    toolName: "codemode", toolCallId: "cm-flood", isError: false, content: [{ type: "text", text: "ok" }], details: {},
  }, h8.ctx);
  const floodMsg: any = {
    role: "toolResult", toolCallId: "cm-flood", toolName: "codemode", isError: false,
    content: [{ type: "text", text: "ok" }], details: floodToolRes?.details ?? {}, timestamp: 3050,
    nestedCalls: {
      calls: Array.from({ length: 256 }, (_, k) => ({
        id: `cm-flood/${k + 1}`, name: "exec_command", arguments: { cmd: `c${k + 1}` }, status: "ok",
      })),
    },
  };
  await h8.fire("message_start", { message: floodMsg }, h8.ctx);
  assert.equal(floodMsg.details?.goalFailedNestedIds?.length, 256);
  assert.ok(floodMsg.details?.goalFailedNestedIds?.includes("cm-flood/1"),
    "slot #1 finishing after 4,200 later calls must never be dropped");
  assert.ok(typeof floodMsg.details?.goalNestedResultDigests?.["cm-flood/1"] === "string");

  // Nested-batch flood: /1/1 (SDK slot 2) completes first, followed by 25 wrappers x 200 children (>5,000 calls).
  // Already-buffered /1/1 must NEVER be evicted by unrecorded outer wrappers!
  await h8.fire("tool_result", {
    toolName: "read", toolCallId: "cm-deep/1/1", isError: false,
    content: [{ type: "text", text: "Read image file [image/png]" }, { type: "image", mimeType: "image/png", data: "DEEP_SLOT2_PNG" }],
  }, h8.ctx);
  for (let w = 2; w <= 26; w++) {
    for (let c = 1; c <= 200; c++) {
      await h8.fire("tool_result", {
        toolName: "read", toolCallId: `cm-deep/${w}/${c}`, isError: false, content: [{ type: "text", text: "ok" }],
      }, h8.ctx);
    }
    await h8.fire("tool_result", {
      toolName: "codemode", toolCallId: `cm-deep/${w}`, isError: false, content: [{ type: "text", text: "ok" }],
    }, h8.ctx);
  }
  const deepToolRes = await h8.fire("tool_result", {
    toolName: "codemode", toolCallId: "cm-deep", isError: false, content: [{ type: "text", text: "ok" }], details: {},
  }, h8.ctx);
  const deepMsg: any = {
    role: "toolResult", toolCallId: "cm-deep", toolName: "codemode", isError: false,
    content: [{ type: "text", text: "ok" }], details: deepToolRes?.details ?? {}, timestamp: 4050,
    nestedCalls: {
      calls: [
        { id: "cm-deep/1", name: "codemode", arguments: {}, status: "ok" },
        { id: "cm-deep/1/1", name: "read", arguments: { path: "s.png" }, status: "ok" },
      ],
    },
  };
  await h8.fire("message_start", { message: deepMsg }, h8.ctx);
  assert.ok(typeof deepMsg.details?.goalNestedResultDigests?.["cm-deep/1/1"] === "string",
    "recorded deep slot /1/1 must never be evicted by >4,096 subsequent nested-batch calls");

  // Causal subtree pruning + non-codemode root exclusion:
  // Once 256 calls complete, wrappers starting later (/2..10) block all 3-level descendants (/w/c/g);
  // non-codemode extension roots are never buffered and never leak after completion or agent_end.
  await h8.fire("tool_call", { toolName: "custom_ext", toolCallId: "ext-root", input: {} }, h8.ctx);
  await h8.fire("tool_result", {
    toolName: "read", toolCallId: "ext-root/1", isError: false, content: [{ type: "text", text: "ignored" }],
  }, h8.ctx);
  const extRes = await h8.fire("tool_result", {
    toolName: "custom_ext", toolCallId: "ext-root", isError: false, content: [{ type: "text", text: "ok" }], details: {},
  }, h8.ctx);
  assert.equal(extRes, undefined, "non-codemode root must not attach or retain nested codemode metadata");

  for (let i = 1; i <= 256; i++) {
    await h8.fire("tool_execution_start", { toolName: "read", toolCallId: `cm-3l/1/${i}`, parentToolCallId: "cm-3l/1" }, h8.ctx);
    await h8.fire("tool_result", {
      toolName: "read", toolCallId: `cm-3l/1/${i}`, isError: false, content: [{ type: "text", text: `r${i}` }],
    }, h8.ctx);
  }
  await h8.fire("tool_execution_start", { toolName: "codemode", toolCallId: "cm-3l/2", parentToolCallId: "cm-3l" }, h8.ctx);
  await h8.fire("tool_result", {
    toolName: "read", toolCallId: "cm-3l/2/1/1", isError: false, content: [{ type: "text", text: "pruned descendant" }],
  }, h8.ctx);
  const threeLevelRes = await h8.fire("tool_result", {
    toolName: "codemode", toolCallId: "cm-3l", isError: false, content: [{ type: "text", text: "ok" }], details: {},
  }, h8.ctx);
  assert.equal(threeLevelRes?.details?.goalNestedResultDigests?.["cm-3l/2/1/1"], undefined,
    "descendants of wrappers starting after 256 completions must not be buffered");
  assert.ok(typeof threeLevelRes?.details?.goalNestedResultDigests?.["cm-3l/1/1"] === "string");

  // 9. Escape (onTerminalInput) AND native session.abort() (ctx.signal) cancel running gates and prevent terminal completion
  let termListener: ((data: string) => unknown) | undefined;
  const hGateEsc = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  hGateEsc.ctx.ui.onTerminalInput = (fn: (data: string) => unknown) => {
    termListener = fn;
    return () => { if (termListener === fn) termListener = undefined; };
  };
  await hGateEsc.command("cancel gate with esc");
  await hGateEsc.command('gate add node -e "setTimeout(()=>process.exit(0),400)"');
  await hGateEsc.fire("agent_start", {}, hGateEsc.ctx);
  await hGateEsc.tool("update", { status: "complete" });
  const endGateEsc = hGateEsc.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, hGateEsc.ctx);
  await new Promise(r => setTimeout(r, 30));
  assert.ok(termListener, "gate execution must register terminal Esc listener");
  termListener!("\x1b");
  await endGateEsc;
  assert.equal((await hGateEsc.tool("get")).details.goal.status, "paused",
    "pressing Esc while a passing completion gate runs must cancel it and pause instead of completing");

  const hostAc = new AbortController();
  const hGateAbort = makeHost(t, { runtime: { configOverride: { judge: judgeOff } } });
  (hGateAbort.ctx as any).signal = hostAc.signal;
  await hGateAbort.command("cancel gate via host abort signal");
  await hGateAbort.command('gate add node -e "setTimeout(()=>process.exit(0),400)"');
  await hGateAbort.fire("agent_start", {}, hGateAbort.ctx);
  await hGateAbort.tool("update", { status: "complete" });
  const endGateAbort = hGateAbort.fire("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] }, hGateAbort.ctx);
  await new Promise(r => setTimeout(r, 30));
  hostAc.abort();
  await endGateAbort;
  assert.equal((await hGateAbort.tool("get")).details.goal.status, "paused",
    "native session.abort() signal during a passing completion gate must cancel it and pause instead of completing");

  // 10. Goal's own intra-turn loop-guard ctx.abort() pre-aborts ctx.signal, but must NOT pause before gates or label Judge as Esc;
  //     live terminal Esc during Judge after a loop-guard abort STILL cancels Judge and pauses the Goal.
  const guardAc = new AbortController();
  const judgeModes: string[] = [];
  const hGuardSelfAbort = makeHost(t, {
    runtime: {
      judgeRunner: async ({ prompt }) => {
        const modeMatch = prompt.match(/Mode: (\S+)/);
        judgeModes.push(modeMatch?.[1] ?? "unknown");
        return {
          text: JSON.stringify({ verdict: "continue", reason: "Try another path", next_step: "Inspect logs" }),
          toolTrace: [],
          tokensUsed: 12,
          durationMs: 1,
          modelId: "m",
          aborted: false,
        };
      },
    },
  });
  (hGuardSelfAbort.ctx as any).signal = guardAc.signal;
  (hGuardSelfAbort.ctx as any).abort = () => guardAc.abort();
  await hGuardSelfAbort.command("break out after first loop-guard self-abort");
  await hGuardSelfAbort.command('gate add --every-turn node -e "process.exit(0)"');
  await hGuardSelfAbort.fire("agent_start", {}, hGuardSelfAbort.ctx);
  for (let i = 0; i < 4; i++) {
    await hGuardSelfAbort.fire("tool_call", { toolName: "bash", toolCallId: `lg-${i}`, input: { command: "false" } }, hGuardSelfAbort.ctx);
    await hGuardSelfAbort.fire("tool_result", {
      toolName: "bash", toolCallId: `lg-${i}`, isError: true, content: [{ type: "text", text: "exit 1" }],
    }, hGuardSelfAbort.ctx);
  }
  assert.equal(guardAc.signal.aborted, true, "loop guard 4th identical failing call must trigger ctx.abort()");
  await hGuardSelfAbort.fire("agent_end", { messages: [{ role: "assistant", stopReason: "aborted" }] }, hGuardSelfAbort.ctx);
  assert.equal((await hGuardSelfAbort.tool("get")).details.goal.status, "active",
    "loop-guard self-abort must pass through every-turn gate and Judge breakout without prematurely pausing");
  assert.deepEqual(judgeModes, ["breakout"], "first loop-guard self-abort must reach Judge in breakout mode");

  const guardEscAc = new AbortController();
  let guardEscTerm: ((data: string) => unknown) | undefined;
  const hGuardEsc = makeHost(t, {
    runtime: {
      judgeRunner: async ({ signal }) => new Promise((resolve) => {
        const timer = setTimeout(() => resolve({
          text: JSON.stringify({ verdict: "continue", reason: "late", next_step: "next" }),
          toolTrace: [],
          tokensUsed: 5,
          durationMs: 1,
          modelId: "m",
          aborted: false,
        }), 400);
        signal?.addEventListener("abort", () => {
          clearTimeout(timer);
          resolve({ text: "", toolTrace: [], tokensUsed: 0, durationMs: 1, modelId: "m", aborted: true });
        }, { once: true });
      }),
    },
  });
  (hGuardEsc.ctx as any).signal = guardEscAc.signal;
  (hGuardEsc.ctx as any).abort = () => guardEscAc.abort();
  hGuardEsc.ctx.ui.onTerminalInput = (fn: (data: string) => unknown) => {
    guardEscTerm = fn;
    return () => { if (guardEscTerm === fn) guardEscTerm = undefined; };
  };
  await hGuardEsc.command("esc cancels judge after loop-guard self-abort");
  await hGuardEsc.fire("agent_start", {}, hGuardEsc.ctx);
  for (let i = 0; i < 4; i++) {
    await hGuardEsc.fire("tool_call", { toolName: "bash", toolCallId: `lge-${i}`, input: { command: "false" } }, hGuardEsc.ctx);
    await hGuardEsc.fire("tool_result", {
      toolName: "bash", toolCallId: `lge-${i}`, isError: true, content: [{ type: "text", text: "exit 1" }],
    }, hGuardEsc.ctx);
  }
  assert.equal(guardEscAc.signal.aborted, true);
  const endGuardEsc = hGuardEsc.fire("agent_end", { messages: [{ role: "assistant", stopReason: "aborted" }] }, hGuardEsc.ctx);
  await new Promise(r => setTimeout(r, 30));
  assert.ok(guardEscTerm, "Judge must still register terminal Esc listener after loop-guard self-abort");
  guardEscTerm!("\x1b");
  await endGuardEsc;
  assert.equal((await hGuardEsc.tool("get")).details.goal.status, "paused",
    "pressing Esc during Judge after loop-guard self-abort must cancel Judge and pause Goal");

  // Direct and nested image reads persist bounded digests without journaling raw image data.
  const directImgRes = await h8.fire("tool_result", {
    toolName: "read", toolCallId: "direct-img-1", isError: false,
    content: [{ type: "text", text: "Read image file [image/png]" }, { type: "image", mimeType: "image/png", data: "DIRECT_PNG_B64" }],
    details: {},
  }, h8.ctx);
  assert.ok(typeof directImgRes?.details?.goalResultDigest === "string");
  assert.ok(!JSON.stringify(directImgRes?.details).includes("DIRECT_PNG_B64"));

  const imgDigests: string[] = [];
  for (const [idx, b64] of ["IMG_BYTES_ONE", "IMG_BYTES_TWO"].entries()) {
    const root = `cm-img-${idx}`;
    await h8.fire("tool_call", { toolName: "read", toolCallId: `${root}/1`, input: { path: "shot.png" } }, h8.ctx);
    await h8.fire("tool_result", {
      toolName: "read", toolCallId: `${root}/1`, isError: false,
      content: [{ type: "text", text: "Read image file [image/png]" }, { type: "image", mimeType: "image/png", data: b64 }],
    }, h8.ctx);
    const res = await h8.fire("tool_result", {
      toolName: "codemode", toolCallId: root, isError: false, content: [{ type: "text", text: "done" }], details: {},
    }, h8.ctx);
    const digest = res?.details?.goalNestedResultDigests?.[`${root}/1`];
    assert.ok(typeof digest === "string" && !JSON.stringify(res?.details).includes(b64));
    imgDigests.push(digest);
  }
  assert.notEqual(imgDigests[0], imgDigests[1], "nested reads returning different PNG bytes must have distinct digests");
});
