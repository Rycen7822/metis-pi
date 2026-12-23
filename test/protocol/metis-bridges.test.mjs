import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { btwTools, checkBtwToolAccess } from "../../src/btw/access-policy.ts";
import { METIS_EVENTS } from "../../src/collaboration.ts";
import { DEFAULT_CONFIG } from "../../src/condense/scalar-config.ts";
import {
	APPEARANCE_SUMMARY_STATUS_KEY,
	APPEARANCE_TELEMETRY_STATUS_KEY,
	AppearanceMetricsBridge,
	BTW_RESET_TYPE,
	BTW_VIEW_ID,
	BtwBridge,
	CompletionBridge,
	GOAL_JUDGE_SUMMARY_TARGET,
	GOAL_JUDGE_VIEW_ID,
	GOAL_VIEW_ID,
	GoalBridge,
	MCP_VIEW_ID,
	McpPanelBridge,
	NativeHostServer,
	NativeHostTransport,
	PROTOCOL_MAJOR,
	QUESTIONNAIRE_GLOBAL_NOTE_FIELD_ID,
	QuestionnaireBridge,
	SUBAGENTS_RECOVERY_STATUS_KEY,
	SUBAGENTS_VIEW_ID,
	SUBAGENTS_WIDGET_KEY,
	SubagentsBridge,
	WireStreamDecoder,
	buildGoalJudgeSummaryActionMeta,
	buildQuestionnaireDecisionPayload,
	encodeJsonLine,
	getNativeBridgeRegistry,
	isNativeUiMode,
	mapPiViewResponse,
	openCondenseSettingsForm,
	questionFieldId,
	runNativeQuestionnaire,
	utf16ToUtf8ByteOffset,
	utf8ByteOffsetToUtf16,
} from "../../src/tui-host/entry.ts";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");

class MinimalSessionManager {
	constructor(sessionId = "sess-bridges") {
		this.sessionId = sessionId;
		this.leafId = null;
	}
	getSessionId() {
		return this.sessionId;
	}
	getLeafId() {
		return this.leafId;
	}
	getStoreGeneration() {
		return 0;
	}
	getBranchViewEpoch() {
		return 0;
	}
	getEntryMetadata() {
		return undefined;
	}
	getEntriesMetadata() {
		return [];
	}
	getBranchMetadata() {
		return [];
	}
	getRawLineByteLength() {
		return undefined;
	}
	getEntry() {
		return undefined;
	}
	getLabel() {
		return undefined;
	}
}

async function createBridgeHarness(t, options = {}) {
	const dir = mkdtempSync(path.join(os.tmpdir(), "metis-bridges-test-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	const endpoint =
		process.platform === "win32"
			? `\\\\.\\pipe\\metis-bridges-test-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`
			: path.join(dir, "host.sock");

	const sm = new MinimalSessionManager();
	let capturedUi;
	const transport = new NativeHostTransport({ stdinLease: null });
	const server = new NativeHostServer({
		release: "0.25.0",
		transport,
		bootstrap: async () => ({
			sessionManager: sm,
			hasModel: true,
			projectTrusted: true,
			subscribe: () => () => {},
			bindExtensions: async (ui) => {
				capturedUi = ui;
				await options.onBind?.(ui, server);
			},
			reload: async () => {
				await options.onReload?.();
			},
			...(options.queryCompletions ? { queryCompletions: options.queryCompletions } : {}),
		}),
	});
	await transport.listen(endpoint);

	const socket = await new Promise((resolve, reject) => {
		const sock = net.createConnection(endpoint);
		sock.once("connect", () => resolve(sock));
		sock.once("error", reject);
	});
	t.after(async () => {
		socket.destroy();
		await server.shutdown("test_cleanup");
	});

	const decoder = new WireStreamDecoder();
	const queue = [];
	const waiters = [];
	socket.on("data", (chunk) => {
		for (const frame of decoder.push(chunk)) {
			if (frame.kind !== "json") continue;
			const env = frame.envelope;
			const idx = waiters.findIndex((w) => w.predicate(env));
			if (idx >= 0) {
				const waiter = waiters.splice(idx, 1)[0];
				clearTimeout(waiter.timer);
				waiter.resolve(env);
			} else {
				queue.push(env);
			}
		}
	});

	const send = (env) => {
		socket.write(encodeJsonLine(env));
	};

	const nextFrame = (predicate = () => true, timeoutMs = 4000) => {
		const existingIdx = queue.findIndex(predicate);
		if (existingIdx >= 0) return Promise.resolve(queue.splice(existingIdx, 1)[0]);
		return new Promise((resolve, reject) => {
			const waiter = {
				predicate,
				resolve,
				timer: setTimeout(() => {
					const pos = waiters.indexOf(waiter);
					if (pos >= 0) waiters.splice(pos, 1);
					reject(new Error(`Timed out waiting for frame (${timeoutMs}ms)`));
				}, timeoutMs),
			};
			waiters.push(waiter);
		});
	};

	let reqSeq = 0;
	const request = async (type, payload) => {
		const id = `req-${++reqSeq}`;
		send({ v: PROTOCOL_MAJOR, lane: "control", id, type, payload });
		return nextFrame((f) => f.type === "response" && f.payload?.requestId === id);
	};

	send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-1",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-bridges-test" },
	});
	await nextFrame((f) => f.type === "host.ready");

	return { dir, endpoint, server, ui: capturedUi, socket, send, nextFrame, request, queue };
}

test("Bridge registry enforces view generation staleness, op.cancel, and session transition cleanup", async (t) => {
	const transitions = [];
	let cancelledReason;
	let actionHits = 0;
	let viewGeneration = 0;

	const harness = await createBridgeHarness(t, {
		onBind: (ui, server) => {
			assert.equal(isNativeUiMode({ mode: "native-ui" }), true);
			assert.equal(isNativeUiMode({ mode: "tui" }), false);
			assert.equal(getNativeBridgeRegistry(ui), server.bridges);
			assert.equal(getNativeBridgeRegistry({ ...ui }), server.bridges);

			server.bridges.register({
				id: "demo-bridge",
				attach(host) {
					const opened = host.openView("goal", "Demo", { count: 0 }, "demo-view");
					viewGeneration = opened.generation;
					host.registerActionHandler("demo-view", (action) => {
						actionHits++;
						return { kind: action.kind, hits: actionHits };
					});
					host.registerCancellableOp("bridge-op-1", (reason) => {
						cancelledReason = reason;
					});
				},
				onSessionTransition(reason) {
					transitions.push(reason);
				},
			});
		},
	});

	const openFrame = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === "demo-view");
	assert.equal(openFrame.payload.generation, viewGeneration);

	const okResp = await harness.request("action", {
		target: "demo-view",
		kind: "ping",
		generation: viewGeneration,
	});
	assert.equal(okResp.payload.ok, true);
	assert.deepEqual(okResp.payload.result, { kind: "ping", hits: 1 });

	const staleResp = await harness.request("action", {
		target: "demo-view",
		kind: "ping",
		generation: viewGeneration + 99,
	});
	assert.equal(staleResp.payload.ok, false);
	assert.equal(staleResp.payload.error.code, "STALE_GENERATION");
	assert.equal(actionHits, 1);

	const cancelResp = await harness.request("op.cancel", {
		targetRequestId: "bridge-op-1",
		reason: "user_esc",
	});
	assert.equal(cancelResp.payload.ok, true);
	assert.equal(cancelledReason, "user_esc");

	const reloadResp = await harness.request("session.reload", {});
	assert.equal(reloadResp.payload.ok, true);
	assert.ok(transitions.includes("session_transition:session.reload"));
});

test("AppearanceMetricsBridge + extensions/appearance.ts emit pure-data telemetry without prototype patches", async (t) => {
	const appearanceExt = (await import("../../extensions/appearance.ts")).default;
	const handlers = new Map();
	const eventListeners = new Map();
	const eventBus = {
		on(channel, fn) {
			let set = eventListeners.get(channel);
			if (!set) {
				set = new Set();
				eventListeners.set(channel, set);
			}
			set.add(fn);
			return () => set.delete(fn);
		},
		emit(channel, data) {
			for (const fn of eventListeners.get(channel) ?? []) fn(data);
		},
	};
	const commands = new Map();
	const fakePi = {
		on(name, fn) {
			handlers.set(name, fn);
		},
		registerCommand(name, def) {
			commands.set(name, def);
		},
		getThinkingLevel: () => "high",
		getAllTools: () => [{ name: "exec_command", sourceInfo: { source: "metis-exec" } }],
		events: eventBus,
	};

	const harness = await createBridgeHarness(t);
	appearanceExt(fakePi);

	const ctx = {
		mode: "native-ui",
		hasUI: true,
		cwd: "/tmp/workspace",
		model: { id: "gpt-5.4", name: "GPT-5.4", provider: "openai", contextWindow: 200_000 },
		getContextUsage: () => ({ tokens: 40_000, contextWindow: 200_000, percent: 20 }),
		sessionManager: {
			getSessionId: () => "sess-appearance-1",
			getEntries: () => [
				{
					id: "entry-rebuilt-1",
					type: "message",
					message: {
						role: "assistant",
						provider: "openai",
						responseId: "resp-rebuilt-1",
						usage: { input: 300, output: 70, cacheRead: 100, cacheWrite: 0, totalTokens: 470, cost: { total: 0.005 } },
					},
				},
			],
		},
		ui: harness.ui,
	};

	handlers.get("session_start")({}, ctx);
	const bridge = harness.server.bridges.get("appearance");
	assert.ok(bridge instanceof AppearanceMetricsBridge);
	assert.equal(bridge.getSnapshot().sessionUsage?.input, 300);
	assert.equal(bridge.getSnapshot().sessionUsage?.output, 70);

	eventBus.emit(METIS_EVENTS.condenseContextUsage, {
		sessionId: "sess-appearance-1",
		tokens: 60_000,
	});
	assert.equal(bridge.getSnapshot().contextUsage?.tokens, 60_000);
	assert.equal(bridge.getSnapshot().contextUsage?.source, "condense-estimate");

	eventBus.emit(METIS_EVENTS.condenseContextUsage, {
		sessionId: "sess-appearance-1",
		tokens: null,
	});
	assert.equal(bridge.getSnapshot().contextUsage?.tokens, 40_000);
	assert.equal(bridge.getSnapshot().contextUsage?.source, "host");

	handlers.get("agent_start")({}, ctx);
	handlers.get("turn_start")({}, ctx);
	handlers.get("message_start")({ message: { role: "assistant" } }, ctx);
	handlers.get("message_update")({ assistantMessageEvent: { type: "thinking_delta", delta: "plan" } }, ctx);
	handlers.get("message_update")({ assistantMessageEvent: { type: "text_delta", delta: "result" } }, ctx);

	handlers.get("tool_execution_start")(
		{ toolCallId: "tc-code", toolName: "codemode", args: { code: "tools.read()" } },
		ctx,
	);
	handlers.get("tool_execution_start")(
		{ toolCallId: "tc-child", parentToolCallId: "tc-code", toolName: "exec_command", args: { cmd: "ls" } },
		ctx,
	);
	handlers.get("tool_execution_end")({ toolCallId: "tc-child", toolName: "exec_command", isError: false }, ctx);
	handlers.get("tool_execution_end")({ toolCallId: "tc-code", toolName: "codemode", isError: false }, ctx);

	const assistantMsg = {
		role: "assistant",
		provider: "openai",
		model: "gpt-5.4",
		responseModel: "gpt-5.4-2026-03",
		responseId: "resp-dedup-1",
		usage: { input: 1000, output: 250, cacheRead: 500, cacheWrite: 0, totalTokens: 1750, cost: { total: 0.02 } },
		stopReason: "error",
		errorMessage: "This content was flagged for possible cybersecurity risk.",
		content: [{ type: "text", text: "done" }],
	};
	handlers.get("message_end")({ message: assistantMsg }, ctx);
	handlers.get("message_end")({ message: assistantMsg }, ctx);
	handlers.get("agent_end")({ messages: [assistantMsg] }, ctx);
	handlers.get("agent_settled")({ aborted: false, stopReason: "stop" }, ctx);

	const snap = bridge.getSnapshot();
	assert.equal(snap.model?.responseModel, "gpt-5.4-2026-03");
	assert.equal(snap.sessionUsage?.input, 1300);
	assert.equal(snap.sessionUsage?.output, 320);
	assert.equal(snap.activeTools.length, 0);
	assert.equal(snap.recentTools.length, 2);
	const childTool = snap.recentTools.find((item) => item.toolCallId === "tc-child");
	assert.equal(childTool?.parentToolCallId, "tc-code");
	assert.equal(childTool?.source, "metis-exec");
	const codeTool = snap.recentTools.find((item) => item.toolCallId === "tc-code");
	assert.equal(codeTool?.isCodemode, true);
	assert.ok(snap.lastSafetyNotice && snap.lastSafetyNotice.length > 0);
	assert.ok(snap.lastSummary?.formattedLine.length > 0);

	const telemetryFrame = await harness.nextFrame(
		(f) => f.type === "status" && f.payload.key === APPEARANCE_TELEMETRY_STATUS_KEY,
	);
	assert.equal(JSON.parse(telemetryFrame.payload.text).sessionId, "sess-appearance-1");

	const summaryFrame = await harness.nextFrame(
		(f) => f.type === "status" && f.payload.key === APPEARANCE_SUMMARY_STATUS_KEY && typeof f.payload.text === "string",
	);
	assert.ok(summaryFrame.payload.text.length > 0);

	const safetyNotify = await harness.nextFrame(
		(f) => f.type === "notify" && f.payload.level === "error",
	);
	assert.ok(safetyNotify.payload.message.includes("safety"));

	const notifyCountBefore = harness.queue.filter((f) => f.type === "notify" && f.payload.level === "error").length;
	handlers.get("agent_end")({ messages: [assistantMsg] }, ctx);
	handlers.get("agent_settled")({ aborted: true, stopReason: "aborted" }, ctx);
	await new Promise((r) => setTimeout(r, 20));
	const notifyCountAfter = harness.queue.filter((f) => f.type === "notify" && f.payload.level === "error").length;
	assert.equal(notifyCountAfter, notifyCountBefore);

	commands.get("codex-ui").handler("", ctx);
	const diagNotify = await harness.nextFrame(
		(f) => f.type === "notify" && f.payload.message.includes("mode: native-ui"),
	);
	assert.ok(diagNotify.payload.message.includes("zero pi-tui imports"));
});

test("QuestionnaireBridge validates params, maps answers/previews, and fails closed on cancel/timeout/disconnect", async (t) => {
	const harness = await createBridgeHarness(t);
	const qBridge = new QuestionnaireBridge();
	harness.server.bridges.register(qBridge);

	const invalidResult = await qBridge.ask({
		questions: [
			{
				question: "Pick one?",
				header: "Pick",
				options: [
					{ label: "Other", description: "Reserved" },
					{ label: "Alpha", description: "First" },
				],
			},
		],
	});
	assert.equal(invalidResult.details.cancelled, true);
	assert.ok(invalidResult.content[0].text.includes("Other"));

	const dupResult = await qBridge.ask({
		questions: [
			{
				question: "Same?",
				header: "A",
				options: [
					{ label: "One", description: "1" },
					{ label: "Two", description: "2" },
				],
			},
			{
				question: "Same?",
				header: "B",
				options: [
					{ label: "Three", description: "3" },
					{ label: "Four", description: "4" },
				],
			},
		],
	});
	assert.equal(dupResult.details.cancelled, true);
	assert.equal(dupResult.details.error, "duplicate_question");

	const badModeResult = await qBridge.ask({
		mode: "block",
		questions: [
			{
				question: "Bad mode?",
				header: "BadMode",
				options: [
					{ label: "A", description: "1" },
					{ label: "B", description: "2" },
				],
			},
		],
	});
	assert.equal(badModeResult.details.cancelled, true);
	assert.equal(badModeResult.details.error, "invalid_mode");

	const params = {
		mode: "blocking",
		questions: [
			{
				question: "Choose architecture?",
				header: "Arch",
				options: [
					{ label: "Rust", description: "Native TUI", preview: "```rust\nfn main() {}\n```" },
					{ label: "JS", description: "Legacy TUI" },
				],
			},
			{
				question: "Enable features?",
				header: "Features",
				multiSelect: true,
				options: [
					{ label: "Mouse", description: "Pointer support" },
					{ label: "Color", description: "Truecolor" },
				],
			},
			{
				question: "Custom target?",
				header: "Target",
				options: [
					{ label: "Linux", description: "Default" },
					{ label: "macOS", description: "Apple" },
				],
			},
		],
	};

	const pending = qBridge.ask(params);
	const openFrame = await harness.nextFrame((f) => f.type === "decision.open" && f.payload.kind === "questionnaire");
	assert.equal(openFrame.payload.blockedKind, "question");
	assert.equal(openFrame.payload.fields.length, 4);
	assert.equal(openFrame.payload.fields[0].options[0].previewMarkdown, "```rust\nfn main() {}\n```");
	assert.equal(openFrame.payload.deadlineMs, undefined);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "q-reply-1",
		type: "decision.reply",
		payload: {
			requestId: openFrame.payload.requestId,
			cancelled: false,
			values: {
				[questionFieldId(0)]: { answer: "Rust", preview: "SPOOFED_PREVIEW", notes: "preferred" },
				[questionFieldId(1)]: { selected: ["Mouse", "Color", "SPOOFED_OPT"], answer: "Clipboard", preview: "SHOULD_DROP" },
				[questionFieldId(2)]: { answer: "FreeBSD", custom: true, preview: "SHOULD_DROP" },
				[QUESTIONNAIRE_GLOBAL_NOTE_FIELD_ID]: "Ship clean.",
			},
		},
	});
	const answered = await pending;
	assert.equal(answered.details.cancelled, false);
	assert.equal(answered.details.answers.length, 3);
	assert.equal(answered.details.answers[0].preview, "```rust\nfn main() {}\n```");
	assert.equal(answered.details.answers[0].notes, "preferred");
	assert.equal(answered.details.answers[1].kind, "multi");
	assert.deepEqual(answered.details.answers[1].selected, ["Mouse", "Color"]);
	assert.equal(answered.details.answers[1].answer, "Clipboard");
	assert.equal(answered.details.answers[1].preview, undefined);
	assert.equal(answered.details.answers[2].kind, "custom");
	assert.equal(answered.details.answers[2].answer, "FreeBSD");
	assert.equal(answered.details.answers[2].preview, undefined);
	assert.equal(answered.details.globalNote, "Ship clean.");

	const cancelPending = qBridge.ask({
		mode: "blocking",
		questions: [
			{
				question: "Proceed?",
				header: "Confirm",
				options: [
					{ label: "Yes", description: "Go" },
					{ label: "No", description: "Stop" },
				],
			},
		],
	});
	const cancelOpen = await harness.nextFrame((f) => f.type === "decision.open" && f.payload.title === "Confirm");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "q-cancel-1",
		type: "decision.reply",
		payload: { requestId: cancelOpen.payload.requestId, cancelled: true },
	});
	const cancelled = await cancelPending;
	assert.equal(cancelled.details.cancelled, true);
	assert.equal(cancelled.details.timedOut, undefined);
	assert.ok(cancelled.content[0].text.toLowerCase().includes("declined"));

	const skipPayload = buildQuestionnaireDecisionPayload(
		{
			mode: "skip",
			questions: [
				{
					question: "Optional cleanup?",
					header: "Cleanup",
					options: [
						{ label: "Clean", description: "Remove tmp" },
						{ label: "Keep", description: "Leave tmp" },
					],
				},
			],
		},
		{ nowMs: 1_000_000, skipTimeoutMs: 600_000 },
	);
	assert.equal(skipPayload.deadlineMs, 1_600_000);

	const fastTimeoutBridge = new QuestionnaireBridge({ skipTimeoutMs: 40 });
	harness.server.bridges.register(fastTimeoutBridge);
	const timeoutPending = fastTimeoutBridge.ask({
		mode: "skip",
		questions: [
			{
				question: "Optional cleanup?",
				header: "CleanupTimeout",
				options: [
					{ label: "Clean", description: "Remove tmp" },
					{ label: "Keep", description: "Leave tmp" },
				],
			},
		],
	});
	await harness.nextFrame((f) => f.type === "decision.open" && f.payload.title === "CleanupTimeout");
	const timedOut = await timeoutPending;
	assert.equal(timedOut.details.cancelled, true);
	assert.equal(timedOut.details.timedOut, true);
	assert.equal(timedOut.details.answers.length, 0);
	assert.ok(timedOut.content[0].text.includes("not a user decision or approval"));

	const disconnectPending = runNativeQuestionnaire(harness.ui, {
		mode: "blocking",
		questions: [
			{
				question: "Disconnect test?",
				header: "Disconnect",
				options: [
					{ label: "Approve", description: "Yes" },
					{ label: "Deny", description: "No" },
				],
			},
		],
	});
	await harness.nextFrame((f) => f.type === "decision.open" && f.payload.title === "Disconnect");
	harness.socket.destroy();
	const disconnected = await disconnectPending;
	assert.equal(disconnected.cancelled, true);
	assert.equal(disconnected.answers.length, 0);
});

test("BtwBridge streams under isolated streamId, enforces real access policy, aborts on downgrade, and hands off", async (t) => {
	assert.deepEqual(btwTools("read"), ["read", "grep", "find", "ls"]);
	assert.ok(btwTools("write").includes("bash"));
	assert.equal(checkBtwToolAccess("read", "bash")?.block, true);
	assert.equal(checkBtwToolAccess("write", "bash"), undefined);

	const persisted = [];
	const handoffs = [];
	const appliedTools = [];
	let abortCalls = 0;
	let releaseSlowPrompt;
	let activeMode = "fast";

	const makeSideSession = () => {
		const listeners = new Set();
		const emit = (ev) => {
			for (const fn of listeners) fn(ev);
		};
		return {
			sessionId: "btw-side-1",
			model: { provider: "anthropic", id: "claude-sonnet-4-6" },
			thinkingLevel: "medium",
			isStreaming: false,
			setActiveToolsByName(names) {
				appliedTools.push([...names]);
			},
			subscribe(fn) {
				listeners.add(fn);
				return () => listeners.delete(fn);
			},
			async prompt(text) {
				this.isStreaming = true;
				try {
					emit({ type: "message_start", message: { role: "assistant" } });
					emit({
						type: "message_update",
						message: { role: "assistant" },
						assistantMessageEvent: { type: "text_delta", delta: `Side reply to: ${text}` },
					});
					emit({
						type: "tool_execution_start",
						toolCallId: "btw-tc-1",
						toolName: "read",
						args: { path: "README.md" },
					});
					emit({
						type: "tool_execution_update",
						toolCallId: "btw-tc-1",
						toolName: "read",
						partialResult: { content: [{ type: "text", text: "line 1" }] },
					});
					emit({
						type: "tool_execution_end",
						toolCallId: "btw-tc-1",
						toolName: "read",
						isError: false,
						result: { content: [{ type: "text", text: "line 1\nline 2" }] },
					});
					if (activeMode === "slow") {
						await new Promise((resolve) => {
							releaseSlowPrompt = resolve;
						});
						emit({
							type: "message_end",
							message: { role: "assistant", stopReason: "aborted", content: [] },
						});
						return;
					}
					emit({
						type: "message_end",
						message: {
							role: "assistant",
							stopReason: "stop",
							content: [{ type: "text", text: `Side reply to: ${text}` }],
						},
					});
				} finally {
					this.isStreaming = false;
				}
			},
			async abort() {
				abortCalls++;
				releaseSlowPrompt?.();
			},
			dispose() {},
		};
	};

	const harness = await createBridgeHarness(t);
	const btwBridge = new BtwBridge({
		createSideSession: async () => makeSideSession(),
		summarizeThread: async (items) => `Summary of ${items.length} BTW turn(s)`,
		sendHandoffMessage: (summary) => {
			handoffs.push(summary);
		},
		appendEntry: (type, data) => {
			persisted.push({ type, data });
		},
		getModelLabel: () => "anthropic/claude-sonnet-4-6",
	});
	harness.server.bridges.register(btwBridge);

	await btwBridge.open();
	const opened = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === BTW_VIEW_ID);
	assert.equal(opened.payload.state.access, "read");
	assert.deepEqual(opened.payload.state.activeTools, btwTools("read"));

	const promptResp = await harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "prompt",
		payload: { text: "check status" },
	});
	assert.equal(promptResp.payload.ok, true);
	const started = await harness.nextFrame((f) => f.type === "run.started" && f.payload.streamKind === "btw");
	assert.ok(started.payload.runId.startsWith("btw-stream-"));
	const delta = await harness.nextFrame((f) => f.type === "block.delta" && f.payload.runId === started.payload.runId);
	assert.equal(delta.payload.delta, "Side reply to: check status");
	const toolStart = await harness.nextFrame((f) => f.type === "tool.started" && f.payload.runId === started.payload.runId);
	assert.equal(toolStart.payload.toolName, "read");
	const settled = await harness.nextFrame((f) => f.type === "run.settled" && f.payload.runId === started.payload.runId);
	assert.equal(settled.payload.aborted, false);
	assert.equal(btwBridge.getState().thread.length, 1);

	const writeResp = await harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "set_access",
		payload: { access: "write" },
	});
	assert.equal(writeResp.payload.ok, true);
	assert.equal(btwBridge.getState().access, "write");
	assert.deepEqual(appliedTools.at(-1), btwTools("write"));

	const badAccess = await harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "set_access",
		payload: { access: "root" },
	});
	assert.equal(badAccess.payload.ok, false);
	assert.equal(badAccess.payload.error.code, "INVALID_ACCESS");

	activeMode = "slow";
	const slowPromptReq = harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "prompt",
		payload: { text: "slow write task" },
	});
	await harness.nextFrame((f) => f.type === "run.started" && f.payload.streamKind === "btw");
	const downgradeResp = await harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "set_access",
		payload: { access: "read" },
	});
	assert.equal(downgradeResp.payload.ok, true);
	assert.equal(abortCalls, 1);
	await slowPromptReq;

	const cancelSlowReq = harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "prompt",
		payload: { text: "cancel via op.cancel" },
	});
	const slowStarted = await harness.nextFrame((f) => f.type === "run.started" && f.payload.streamKind === "btw");
	const opCancelResp = await harness.request("op.cancel", {
		targetRequestId: slowStarted.payload.runId,
		reason: "user_esc",
	});
	assert.equal(opCancelResp.payload.ok, true);
	await cancelSlowReq;
	assert.equal(abortCalls, 2);

	const expectedTurns = btwBridge.getState().thread.length;
	assert.ok(expectedTurns >= 1);
	const handoffResp = await harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "handoff",
	});
	assert.equal(handoffResp.payload.ok, true);
	assert.deepEqual(handoffs, [`Summary of my BTW side conversation:\n\nSummary of ${expectedTurns} BTW turn(s)`]);
	assert.ok(persisted.some((entry) => entry.type === BTW_RESET_TYPE));
	assert.equal(btwBridge.getState().thread.length, 0);
	assert.equal(btwBridge.getState().access, "read");

	const midResetPrompt = harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "prompt",
		payload: { text: "interrupted by reset" },
	});
	const resetStarted = await harness.nextFrame((f) => f.type === "run.started" && f.payload.streamKind === "btw");
	const midResetResp = await harness.request("action", { target: BTW_VIEW_ID, kind: "reset" });
	assert.equal(midResetResp.payload.ok, true);
	const resetSettled = await harness.nextFrame(
		(f) => f.type === "run.settled" && f.payload.runId === resetStarted.payload.runId,
	);
	assert.equal(resetSettled.payload.aborted, true);
	releaseSlowPrompt?.();
	await midResetPrompt;

	const midRestorePrompt = harness.request("action", {
		target: BTW_VIEW_ID,
		kind: "prompt",
		payload: { text: "interrupted by restore" },
	});
	const restoreStarted = await harness.nextFrame((f) => f.type === "run.started" && f.payload.streamKind === "btw");
	btwBridge.restoreThread([]);
	const restoreSettled = await harness.nextFrame(
		(f) => f.type === "run.settled" && f.payload.runId === restoreStarted.payload.runId,
	);
	assert.equal(restoreSettled.payload.aborted, true);
	releaseSlowPrompt?.();
	await midRestorePrompt;

	const closeResp = await harness.request("action", { target: BTW_VIEW_ID, kind: "close" });
	assert.equal(closeResp.payload.ok, true);
	await harness.nextFrame((f) => f.type === "view.close" && f.payload.viewId === BTW_VIEW_ID);
});

test("GoalBridge opens goal/goal_judge views, handles clickable judge-summary, and cancels gate/judge via op.cancel", async (t) => {
	let goalSnapshot = {
		id: "goal-42",
		objective: "Ship Wave 2 bridges cleanly",
		status: "active",
		elapsedSeconds: 120,
		gates: [{ command: "npm run check", mode: "required" }],
	};
	const controlCalls = [];
	const turns = [
		{ turnId: "turn-1", verdict: "continue", summaryLine: "Judge: needs tests" },
		{ turnId: "turn-2", verdict: "complete", summaryLine: "Judge: all verified" },
	];

	const harness = await createBridgeHarness(t);
	const goalBridge = new GoalBridge({
		getGoalSnapshot: () => goalSnapshot,
		getJudgeTurns: () => turns,
		getJudgeArchivePath: () => "/tmp/goal-judge.jsonl",
		controlGoal: (action, expectedGoalId) => {
			controlCalls.push({ action, expectedGoalId });
			if (action === "pause") goalSnapshot = { ...goalSnapshot, status: "paused" };
		},
		saveObjective: (objective) => {
			goalSnapshot = { ...goalSnapshot, objective };
		},
	});
	harness.server.bridges.register(goalBridge);

	const cardMeta = buildGoalJudgeSummaryActionMeta({
		turnId: "turn-2",
		verdict: "complete",
		summaryLine: "Judge: all verified",
	});
	assert.equal(cardMeta.clickable, true);
	assert.equal(cardMeta.action.target, GOAL_JUDGE_SUMMARY_TARGET);
	assert.equal(cardMeta.action.kind, "open_judge");

	const openJudgeResp = await harness.request("action", cardMeta.action);
	assert.equal(openJudgeResp.payload.ok, true);
	const judgeOpen = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === GOAL_JUDGE_VIEW_ID);
	assert.equal(judgeOpen.payload.state.selectedTurnId, "turn-2");
	assert.equal(judgeOpen.payload.state.turns.length, 2);

	goalBridge.openGoalView();
	await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === GOAL_VIEW_ID);

	const staleGoal = await harness.request("action", {
		target: GOAL_VIEW_ID,
		kind: "control",
		payload: { action: "pause", goalId: "goal-stale" },
	});
	assert.equal(staleGoal.payload.ok, false);
	assert.equal(staleGoal.payload.error.code, "STALE_GOAL");

	const badControl = await harness.request("action", {
		target: GOAL_VIEW_ID,
		kind: "control",
		payload: { action: "resume", goalId: "goal-42" },
	});
	assert.equal(badControl.payload.ok, false);
	assert.equal(badControl.payload.error.code, "INVALID_GOAL_CONTROL");

	const emptyObj = await harness.request("action", {
		target: GOAL_VIEW_ID,
		kind: "save_objective",
		payload: { objective: "   ", goalId: "goal-42" },
	});
	assert.equal(emptyObj.payload.ok, false);
	assert.equal(emptyObj.payload.error.code, "EMPTY_OBJECTIVE");

	const pauseResp = await harness.request("action", {
		target: GOAL_VIEW_ID,
		kind: "control",
		payload: { action: "pause", goalId: "goal-42" },
	});
	assert.equal(pauseResp.payload.ok, true);
	assert.equal(controlCalls[0].action, "pause");

	const gateController = new AbortController();
	const gateOp = goalBridge.beginGateOperation(gateController);
	assert.equal(goalBridge.getGoalViewState().activeGateOpId, gateOp.opId);
	const cancelGate = await harness.request("op.cancel", { targetRequestId: gateOp.opId, reason: "user_esc" });
	assert.equal(cancelGate.payload.ok, true);
	assert.equal(gateController.signal.aborted, true);
	assert.equal(gateOp.cancelledByUser(), true);
	gateOp.finish();

	const judgeController = new AbortController();
	const judgeOp = goalBridge.beginJudgeOperation(judgeController);
	assert.equal(goalBridge.getJudgeViewState().activeJudgeOpId, judgeOp.opId);
	const cancelJudge = await harness.request("op.cancel", { targetRequestId: judgeOp.opId, reason: "user_esc" });
	assert.equal(cancelJudge.payload.ok, true);
	assert.equal(judgeController.signal.aborted, true);
	assert.equal(judgeOp.cancelledByUser(), true);
	judgeOp.finish();

	const supersededGate = new AbortController();
	goalBridge.beginGateOperation(supersededGate, "Gate 1");
	const gate2 = new AbortController();
	const gateOp2 = goalBridge.beginGateOperation(gate2, "Gate 2");
	assert.equal(supersededGate.signal.aborted, true);
	await harness.nextFrame((f) => f.type === "working" && f.payload.message === "Gate 2");

	const siblingJudge = new AbortController();
	goalBridge.beginJudgeOperation(siblingJudge, undefined, "Sibling Judge");
	await harness.nextFrame((f) => f.type === "working" && f.payload.message === "Gate 2");
	harness.queue.length = 0;
	gateOp2.finish();
	const keptWorking = await harness.nextFrame((f) => f.type === "working");
	assert.equal(keptWorking.payload.visible, true);
	assert.equal(keptWorking.payload.message, "Sibling Judge");

	const reloadGoalResp = await harness.request("session.reload", {});
	assert.equal(reloadGoalResp.payload.ok, true);
	assert.equal(siblingJudge.signal.aborted, true);
	const clearedWorking = await harness.nextFrame((f) => f.type === "working" && f.payload.visible === false);
	assert.equal(clearedWorking.payload.visible, false);
});

test("SubagentsBridge streams incremental pi_view(agent_id, after) without consuming delivery receipts", async (t) => {
	const viewCalls = [];
	const answerCalls = [];
	const interruptCalls = [];
	let receiptsConsumed = 0;

	const harness = await createBridgeHarness(t);
	const subagentsBridge = new SubagentsBridge({
		viewAgent: async (agentId, after) => {
			viewCalls.push({ agentId, after });
			if (after === undefined) {
				return { cursor: "c-1", entries: [{ id: 1, text: "started" }, { id: 2, text: "reading" }] };
			}
			return { cursor: "c-2", entries: [{ id: 3, text: "finished" }] };
		},
		answerAgent: async (req) => {
			answerCalls.push(req);
			return { delivered: true };
		},
		interruptAgent: async (agentId) => {
			interruptCalls.push(agentId);
			return { interrupted: true };
		},
	});
	harness.server.bridges.register(subagentsBridge);

	subagentsBridge.updateSnapshot({
		agents: [
			{ id: "ag-1", name: "worker-alpha", state: "running", active_tools: ["read"], tool_uses: 3, total_tokens: 1200 },
			{ id: "ag-2", name: "worker-beta", state: "needs_input", tool_uses: 1, total_tokens: 400 },
		],
		notices: [
			{
				notificationId: "n-1",
				runId: "r-1",
				agentId: "ag-2",
				name: "worker-beta",
				event: "needs_input",
				state: "needs_input",
				uiRequestId: "ui-req-9",
			},
		],
		unconfirmedDeliveries: 2,
	});

	const widgetFrame = await harness.nextFrame(
		(f) => f.type === "widget" && f.payload.key === SUBAGENTS_WIDGET_KEY,
	);
	assert.ok(widgetFrame.payload.lines.some((line) => line.includes("worker-beta")));
	const statusFrame = await harness.nextFrame(
		(f) => f.type === "status" && f.payload.key === SUBAGENTS_RECOVERY_STATUS_KEY,
	);
	assert.ok(statusFrame.payload.text.includes("2 subagent deliveries unconfirmed"));

	await subagentsBridge.open();
	const openView = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === SUBAGENTS_VIEW_ID);
	assert.equal(openView.payload.state.readDoesNotConsume, true);
	assert.equal(openView.payload.state.agents.length, 2);

	const inspectResp = await harness.request("action", {
		target: SUBAGENTS_VIEW_ID,
		kind: "inspect",
		payload: { agentId: "ag-1" },
	});
	assert.equal(inspectResp.payload.ok, true);
	assert.equal(inspectResp.payload.result.inspection.cursor, "c-1");
	assert.equal(inspectResp.payload.result.inspection.entries.length, 2);
	assert.equal(inspectResp.payload.result.inspection.readDoesNotConsume, true);

	const pollResp = await harness.request("action", {
		target: SUBAGENTS_VIEW_ID,
		kind: "poll_inspect",
		payload: { agentId: "ag-1" },
	});
	assert.equal(pollResp.payload.ok, true);
	assert.deepEqual(viewCalls, [
		{ agentId: "ag-1", after: undefined },
		{ agentId: "ag-1", after: "c-1" },
	]);
	assert.equal(pollResp.payload.result.inspection.cursor, "c-2");
	assert.equal(pollResp.payload.result.inspection.entries.length, 3);
	assert.equal(receiptsConsumed, 0);

	const answerResp = await harness.request("action", {
		target: SUBAGENTS_VIEW_ID,
		kind: "answer",
		payload: { agentId: "ag-2", uiRequestId: "ui-req-9", answer: "approve" },
	});
	assert.equal(answerResp.payload.ok, true);
	assert.deepEqual(answerCalls[0], { agentId: "ag-2", uiRequestId: "ui-req-9", answer: "approve" });

	const intResp = await harness.request("action", {
		target: SUBAGENTS_VIEW_ID,
		kind: "interrupt",
		payload: { agentId: "ag-1" },
	});
	assert.equal(intResp.payload.ok, true);
	assert.deepEqual(interruptCalls, ["ag-1"]);

	const closeResp = await harness.request("action", { target: SUBAGENTS_VIEW_ID, kind: "close" });
	assert.equal(closeResp.payload.ok, true);
	await harness.nextFrame((f) => f.type === "view.close" && f.payload.viewId === SUBAGENTS_VIEW_ID);
});

test("Workspace panel bridges cover Condense form, UTF-8/Abort completions, and /mcp panel", async (t) => {
	const harness = await createBridgeHarness(t);

	let savedConfig = null;
	let appliedConfig = null;
	const cancelFormPending = openCondenseSettingsForm(harness.ui, {
		config: DEFAULT_CONFIG,
		availableModels: [{ id: "gpt-5.4-mini", provider: "openai", name: "GPT-5.4 Mini" }],
		applyConfig: (cfg) => {
			appliedConfig = cfg;
		},
		save: async (cfg) => {
			savedConfig = cfg;
		},
	});
	const cancelFormOpen = await harness.nextFrame((f) => f.type === "decision.open" && f.payload.kind === "form");
	assert.equal(cancelFormOpen.payload.title, "Pruner Settings");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "form-cancel",
		type: "decision.reply",
		payload: { requestId: cancelFormOpen.payload.requestId, cancelled: true },
	});
	const cancelFormRes = await cancelFormPending;
	assert.equal(cancelFormRes.applied, false);
	assert.equal(savedConfig, null);
	assert.equal(appliedConfig, null);

	const submitFormPending = openCondenseSettingsForm(harness.ui, {
		config: DEFAULT_CONFIG,
		availableModels: [{ id: "gpt-5.4-mini", provider: "openai", name: "GPT-5.4 Mini" }],
		applyConfig: (cfg) => {
			appliedConfig = cfg;
		},
		save: async (cfg) => {
			savedConfig = cfg;
		},
	});
	const submitFormOpen = await harness.nextFrame((f) => f.type === "decision.open" && f.payload.kind === "form");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "form-submit",
		type: "decision.reply",
		payload: {
			requestId: submitFormOpen.payload.requestId,
			cancelled: false,
			values: {
				enabled: "off",
				summarizerModel: "openai/gpt-5.4-mini",
				protectedTools: "read, grep",
				protectedPaths: "src/**, docs/**",
				minBatchChars: "not-a-valid-number",
			},
		},
	});
	const submitFormRes = await submitFormPending;
	assert.equal(submitFormRes.applied, true);
	assert.equal(appliedConfig.enabled, false);
	assert.equal(savedConfig.summarizerModel, "openai/gpt-5.4-mini");
	assert.deepEqual(savedConfig.protectedTools, ["read", "grep"]);
	assert.deepEqual(savedConfig.protectedPaths, ["src/**", "docs/**"]);
	assert.ok(submitFormRes.invalidFields.includes("minBatchChars"));

	const completionBridge = new CompletionBridge({
		listCommands: () => [
			{
				name: "pruner",
				description: "Configure context pruning",
				getArgumentCompletions: (prefix) =>
					["on", "off", "status"].filter((v) => v.startsWith(prefix)).map((v) => ({ value: v })),
			},
			{ name: "goal", description: "Goal mode" },
		],
		listSkills: () => [
			{ name: "alpha", description: "Alpha skill" },
			{ name: "beta-review", description: "Beta reviewer" },
		],
		searchMentions: async (query, signal) => {
			if (signal.aborted) return [];
			return [{ relativePath: "src/tui-host/entry.ts", label: "entry.ts", kind: "file" }].filter((item) =>
				item.relativePath.includes(query),
			);
		},
	});
	harness.server.bridges.register(completionBridge);

	const emojiSample = "读取 🚀 ￥be";
	assert.equal(utf8ByteOffsetToUtf16(emojiSample, Buffer.byteLength(emojiSample, "utf8")), emojiSample.length);
	assert.equal(utf16ToUtf8ByteOffset(emojiSample, emojiSample.length), Buffer.byteLength(emojiSample, "utf8"));
	assert.equal(utf8ByteOffsetToUtf16("🚀a", 2), 0);
	assert.equal(utf8ByteOffsetToUtf16("🚀a", Number.NaN), 0);
	assert.equal(utf16ToUtf8ByteOffset("🚀a", Number.NaN), 0);

	const multiSkillLine = "/skill:alpha ￥be";
	const endBytes = Buffer.byteLength(multiSkillLine, "utf8");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "cmp-skill",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 7,
			trigger: "skill",
			cursor: endBytes,
			coordUnit: "utf8_byte",
			prefix: "￥be",
			lineText: multiSkillLine,
			limit: 10,
		},
	});
	const skillCmp = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "cmp-skill");
	assert.equal(skillCmp.payload.draftRev, 7);
	assert.equal(skillCmp.payload.coordUnit, "utf8_byte");
	assert.equal(skillCmp.payload.items[0].value, "￥beta-review ");
	assert.equal(skillCmp.payload.replaceStart, Buffer.byteLength("/skill:alpha ", "utf8"));
	assert.equal(skillCmp.payload.replaceEnd, endBytes);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "cmp-cmd",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 8,
			trigger: "slash",
			cursor: 9,
			coordUnit: "utf16_code_unit",
			prefix: "o",
			lineText: "/pruner o",
			limit: 10,
		},
	});
	const cmdCmp = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "cmp-cmd");
	assert.deepEqual(
		cmdCmp.payload.items.map((i) => i.value),
		["on", "off"],
	);
	assert.equal(cmdCmp.payload.replaceStart, 8);
	assert.equal(cmdCmp.payload.replaceEnd, 9);

	const mentionLine = "读取 🚀 @entry";
	const mentionEndBytes = Buffer.byteLength(mentionLine, "utf8");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "cmp-mention",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 9,
			trigger: "mention",
			cursor: mentionEndBytes,
			coordUnit: "utf8_byte",
			prefix: "entry",
			lineText: mentionLine,
			limit: 10,
		},
	});
	const mentionCmp = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "cmp-mention");
	assert.equal(mentionCmp.payload.items[0].value, "src/tui-host/entry.ts");
	assert.equal(mentionCmp.payload.replaceStart, Buffer.byteLength("读取 🚀 ", "utf8"));
	assert.equal(mentionCmp.payload.replaceEnd, mentionEndBytes);

	const pathNavResult = await completionBridge.query(
		{
			sessionEpoch: 1,
			draftRev: 10,
			trigger: "mention",
			cursor: 11,
			coordUnit: "utf16_code_unit",
			prefix: "./foo",
			lineText: "read @./foo",
			limit: 10,
		},
		new AbortController().signal,
	);
	assert.equal(pathNavResult, null);

	const abortedCtrl = new AbortController();
	abortedCtrl.abort("stale_draft");
	const abortedRes = await completionBridge.query(
		{
			sessionEpoch: 1,
			draftRev: 11,
			trigger: "mention",
			cursor: 11,
			coordUnit: "utf16_code_unit",
			prefix: "entry",
			lineText: "read @entry",
			limit: 10,
		},
		abortedCtrl.signal,
	);
	assert.equal(abortedRes, null);

	const mcpServers = [
		{ name: "github", transport: "http", status: "connected", enabled: true, toolsCount: 12, supportsAuth: true },
		{ name: "local-fs", transport: "stdio", status: "disconnected", enabled: true, toolsCount: 4, supportsAuth: false },
	];
	const mcpOps = [];
	const mcpBridge = new McpPanelBridge({
		listServers: () => mcpServers,
		getErrors: () => [],
		reconnect: async (serverName) => {
			mcpOps.push({ op: "reconnect", serverName });
			const srv = mcpServers.find((s) => s.name === serverName);
			if (srv) srv.status = "connected";
		},
		authenticate: async (serverName, mode) => {
			mcpOps.push({ op: "auth", serverName, mode });
		},
		toggle: async (serverName, enabled) => {
			mcpOps.push({ op: "toggle", serverName, enabled });
			const srv = mcpServers.find((s) => s.name === serverName);
			if (srv) srv.enabled = enabled;
		},
		reload: async () => {
			mcpOps.push({ op: "reload" });
		},
	});
	harness.server.bridges.register(mcpBridge);
	await mcpBridge.open();
	const mcpOpen = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === MCP_VIEW_ID);
	assert.equal(mcpOpen.payload.state.servers.length, 2);

	const reconnectResp = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "reconnect",
		payload: { server: "local-fs" },
	});
	assert.equal(reconnectResp.payload.ok, true);
	assert.equal(mcpServers[1].status, "connected");

	const badAuth = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "auth",
		payload: { server: "local-fs", mode: "login" },
	});
	assert.equal(badAuth.payload.ok, false);
	assert.equal(badAuth.payload.error.code, "MCP_AUTH_UNSUPPORTED");

	const okAuth = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "auth",
		payload: { server: "github", mode: "login" },
	});
	assert.equal(okAuth.payload.ok, true);

	const toggleResp = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "toggle",
		payload: { server: "github", enabled: false },
	});
	assert.equal(toggleResp.payload.ok, true);
	assert.equal(mcpServers[0].enabled, false);

	await harness.request("action", { target: MCP_VIEW_ID, kind: "close" });
	await harness.nextFrame((f) => f.type === "view.close" && f.payload.viewId === MCP_VIEW_ID);
});

test("fresh Node process: activating all Metis bridges + native-ui extensions loads ZERO @earendil-works/pi-tui", () => {
	const entryUrl = new URL("../../src/tui-host/entry.ts", import.meta.url).href;
	const appearanceUrl = new URL("../../extensions/appearance.ts", import.meta.url).href;
	const askUrl = new URL("../../extensions/ask-user-question.ts", import.meta.url).href;
	const executionUrl = new URL("../../extensions/execution.ts", import.meta.url).href;

	const script = `
		import { registerHooks } from "node:module";
		const loaded = [];
		registerHooks({
			resolve(specifier, context, nextResolve) {
				loaded.push(specifier);
				return nextResolve(specifier, context);
			},
		});
		const host = await import(${JSON.stringify(entryUrl)});
		const transport = new host.NativeHostTransport({ stdinLease: null });
		const server = new host.NativeHostServer({
			release: "0.25.0",
			transport,
			bootstrap: async () => { throw new Error("unused"); },
		});
		server.bridges.register(new host.AppearanceMetricsBridge());
		server.bridges.register(new host.QuestionnaireBridge());
		server.bridges.register(new host.BtwBridge());
		server.bridges.register(new host.GoalBridge());
		server.bridges.register(new host.SubagentsBridge());
		server.bridges.register(new host.CompletionBridge());
		server.bridges.register(new host.McpPanelBridge());

		const handlers = new Map();
		const fakePi = {
			on: (name, fn) => handlers.set(name, fn),
			registerCommand: () => {},
			registerShortcut: () => {},
			registerTool: () => {},
			getThinkingLevel: () => "medium",
			getAllTools: () => [],
			events: { on: () => () => {} },
		};
		const ctx = {
			mode: "native-ui",
			hasUI: true,
			cwd: process.cwd(),
			sessionManager: { getSessionId: () => "fresh-1", getEntries: () => [] },
			ui: server.ui,
		};
		(await import(${JSON.stringify(appearanceUrl)})).default(fakePi);
		handlers.get("session_start")?.({}, ctx);
		(await import(${JSON.stringify(askUrl)})).default(fakePi);
		(await import(${JSON.stringify(executionUrl)})).default(fakePi);
		if (!host.isNativeUiHostActive()) throw new Error("Expected NativeHostServer to activate native-ui host lease");

		await server.shutdown("probe_done");
		if (host.isNativeUiHostActive()) throw new Error("Expected shutdown() to release native-ui host lease");
		const bad = loaded.filter((s) =>
			s.includes("pi-tui") ||
			s.includes("modes/interactive") ||
			s.includes("embedded-view") ||
			s.includes("tui-entry") ||
			s.includes("host-component")
		);
		console.log(JSON.stringify({ totalResolved: loaded.length, bad }));
		if (bad.length > 0) process.exit(1);
	`;

	const childEnv = { ...process.env };
	delete childEnv.METIS_NATIVE_UI;
	const output = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
		encoding: "utf8",
		cwd: repoRoot,
		env: childEnv,
	});
	const parsed = JSON.parse(output.trim());
	assert.ok(parsed.totalResolved > 0);
	assert.deepEqual(parsed.bad, []);
});

test("fresh Node process: all guarded Metis extension entrypoints have zero Metis-level pi-tui or EmbeddedView imports", () => {
	const extensions = [
		"appearance",
		"ask-user-question",
		"btw",
		"goal",
		"subagents",
		"execution",
		"condense",
		"skill-mux",
		"neural-search",
		"action-fusion",
		"mcp",
	];
	const script = `
		import { registerHooks } from "node:module";
		const repoHits = [];
		registerHooks({
			resolve(specifier, context, nextResolve) {
				const parent = context.parentURL || "";
				const isRepoFile = !parent.includes("/node_modules/");
				if (
					isRepoFile &&
					(specifier.includes("pi-tui") ||
						specifier.includes("embedded-view") ||
						specifier.includes("tui-entry") ||
						specifier.includes("btw/view") ||
						specifier.includes("subagents/ui/viewer"))
				) {
					repoHits.push({ specifier, parent });
				}
				return nextResolve(specifier, context);
			},
		});
		for (const ext of ${JSON.stringify(extensions)}) {
			await import("./extensions/" + ext + ".ts");
		}
		console.log(JSON.stringify({ count: ${extensions.length}, repoHits }));
		if (repoHits.length > 0) process.exit(1);
	`;
	const childEnv = { ...process.env };
	delete childEnv.METIS_NATIVE_UI;
	const output = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
		encoding: "utf8",
		cwd: repoRoot,
		env: childEnv,
	});
	const parsed = JSON.parse(output.trim());
	assert.equal(parsed.count, extensions.length);
	assert.deepEqual(parsed.repoHits, []);
});

test("cross-realm Symbol.for bridge registry attaches all Metis bridges without instanceof and emits metis:telemetry", async () => {
	const registrySym = Symbol.for("metis-pi.native-bridge-registry.v1");
	const stored = new Map();
	const statuses = new Map();
	const openedViews = [];
	const actionHandlers = new Map();
	const completionProviders = [];

	const fakeHost = {
		ui: {},
		openView(kind, title, state, viewId = `${kind}-1`) {
			openedViews.push({ kind, title, state, viewId });
			return { viewId, generation: 1 };
		},
		patchView: () => 1,
		closeView: () => {},
		getViewGeneration: () => 1,
		openDecision: async () => ({ requestId: "d1", cancelled: true }),
		setStatus(key, text) {
			if (text === undefined) statuses.delete(key);
			else statuses.set(key, text);
		},
		setWidget: () => {},
		setWorking: () => {},
		notify: () => {},
		emitStreamStarted: () => {},
		emitBlockDelta: () => {},
		emitToolStarted: () => {},
		emitToolPreview: () => {},
		emitToolFinished: () => {},
		emitRunSettled: () => {},
		registerActionHandler(target, handler) {
			actionHandlers.set(target, handler);
			return () => actionHandlers.delete(target);
		},
		registerCancellableOp: () => () => {},
		registerCompletionProvider(provider) {
			completionProviders.push(provider);
			return () => {};
		},
		getSessionEpoch: () => 1,
	};

	const crossRealmRegistry = {
		get(id) {
			return stored.get(id);
		},
		register(bridge) {
			stored.set(bridge.id, bridge);
			bridge.attach(fakeHost);
			return () => stored.delete(bridge.id);
		},
	};
	const crossRealmUi = { [registrySym]: crossRealmRegistry };
	fakeHost.ui = crossRealmUi;

	const resolved = getNativeBridgeRegistry(crossRealmUi);
	assert.equal(resolved, crossRealmRegistry);

	const appearanceExt = (await import("../../extensions/appearance.ts")).default;
	const handlers = new Map();
	appearanceExt({
		on(name, fn) {
			handlers.set(name, fn);
		},
		registerCommand() {},
		getThinkingLevel: () => "high",
		getAllTools: () => [],
		events: { on: () => () => {} },
	});
	handlers.get("session_start")(
		{},
		{
			mode: "native-ui",
			hasUI: true,
			cwd: "/tmp/cross-realm",
			model: { id: "gpt-5.4", name: "GPT-5.4", provider: "openai", contextWindow: 200_000 },
			getContextUsage: () => ({ tokens: 12_000, contextWindow: 200_000, percent: 6 }),
			sessionManager: { getSessionId: () => "sess-xr-1", getEntriesMetadata: () => [] },
			ui: crossRealmUi,
		},
	);
	assert.ok(stored.get("appearance") instanceof AppearanceMetricsBridge);
	const telemetryRaw = statuses.get(APPEARANCE_TELEMETRY_STATUS_KEY);
	assert.equal(typeof telemetryRaw, "string");
	const telemetry = JSON.parse(telemetryRaw);
	assert.equal(telemetry.model?.provider, "openai");
	assert.equal(telemetry.model?.id, "gpt-5.4");
	assert.equal(telemetry.model?.thinkingLevel, "high");
	assert.equal(telemetry.contextUsage?.tokens, 12_000);
	assert.equal(telemetry.appearanceVersion, "1.1.3");

	const mcpBridge = new McpPanelBridge({
		listServers: () => [],
		getErrors: () => [],
		reconnect: async () => {},
		signIn: async () => {},
		signOut: async () => {},
	});
	const btwBridge = new BtwBridge({
		createSideSession: async () => {
			throw new Error("unused");
		},
		summarizeThread: async () => "",
		sendHandoffMessage: () => {},
		appendEntry: () => {},
	});
	const goalBridge = new GoalBridge();
	const subagentsBridge = new SubagentsBridge({
		viewAgent: async () => ({ status: "idle", lines: [], totalLines: 0 }),
	});
	const completionBridge = new CompletionBridge();
	for (const bridge of [mcpBridge, btwBridge, goalBridge, subagentsBridge, completionBridge]) {
		resolved.register(bridge);
	}

	assert.equal(resolved.get(mcpBridge.id), mcpBridge);
	assert.equal(resolved.get(btwBridge.id), btwBridge);
	assert.equal(resolved.get(goalBridge.id), goalBridge);
	assert.equal(resolved.get(subagentsBridge.id), subagentsBridge);
	assert.equal(resolved.get(completionBridge.id), completionBridge);
	assert.ok(actionHandlers.has(MCP_VIEW_ID));
	assert.ok(actionHandlers.has(BTW_VIEW_ID));
	assert.ok(actionHandlers.has(GOAL_VIEW_ID));
	assert.ok(actionHandlers.has(SUBAGENTS_VIEW_ID));
	assert.ok(completionProviders.length >= 1);
});

test("MetisBridgeRegistry isolates failing op and bridge handlers during session transitions", async (t) => {
	const harness = await createBridgeHarness(t);
	const registry = getNativeBridgeRegistry(harness.ui);
	assert.ok(registry);
	const called = [];
	registry.registerCancellableOp("op-fail", async () => {
		called.push("op-fail");
		throw new Error("boom");
	});
	registry.registerCancellableOp("op-ok", async (reason) => {
		called.push(`op-ok:${reason}`);
	});
	registry.register({
		id: "failing-bridge",
		attach() {},
		async onSessionTransition() {
			called.push("bridge-fail");
			throw new Error("bridge boom");
		},
	});
	registry.register({
		id: "healthy-bridge",
		attach() {},
		async onSessionTransition(reason) {
			called.push(`bridge-ok:${reason}`);
		},
	});

	await registry.onSessionTransition("switch");
	assert.deepEqual(called, ["op-fail", "op-ok:switch", "bridge-fail", "bridge-ok:switch"]);
});

test("BtwBridge bounds large thread state below the control credit window", async () => {
	const btw = new BtwBridge();
	const items = Array.from({ length: 40 }, (_, i) => ({
		question: `Question ${i}`,
		answer: `A${i}: ${"x".repeat(8000)}`,
		timestamp: 1000 + i,
		provider: "openai",
		model: "gpt-5.4",
		thinkingLevel: "medium",
	}));
	btw.restoreThread(items);
	const state = btw.getState();
	const bytes = Buffer.byteLength(JSON.stringify(state), "utf8");
	assert.ok(bytes < 256 * 1024, `expected bounded BTW view state < 256 KiB, got ${bytes}`);
	assert.ok(state.thread.length > 0);
	assert.equal(state.thread[state.thread.length - 1].question, "Question 39");
});

test("MCP extension wires native toggle handler to disable and re-enable servers", async (t) => {
	const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
	const tmpAgent = mkdtempSync(path.join(os.tmpdir(), "metis-mcp-toggle-test-"));
	writeFileSync(path.join(tmpAgent, "metis-pi.toml"), "[mcp]\nenabled = true\n", "utf8");
	process.env.PI_CODING_AGENT_DIR = tmpAgent;
	t.after(() => {
		if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
		rmSync(tmpAgent, { recursive: true, force: true });
	});

	const harness = await createBridgeHarness(t);
	const registry = getNativeBridgeRegistry(harness.ui);
	assert.ok(registry);
	const { default: mcpExtension } = await import("../../extensions/mcp.ts");
	const handlers = new Map();
	const commands = new Map();
	const registeredTools = new Map();
	let activeTools = [];
	const pi = {
		on(event, fn) {
			handlers.set(event, fn);
		},
		registerCommand(name, cmd) {
			commands.set(name, cmd);
		},
		registerTool(tool) {
			registeredTools.set(tool.name, tool);
		},
		getAllTools: () => [...registeredTools.values()],
		getActiveTools: () => [...activeTools],
		setActiveTools: (next) => {
			activeTools = [...next];
		},
		getMcpServers: () => [
			{
				name: "demo-srv",
				source: "test",
				config: { url: "https://mcp.example.test/sse", enabled: false },
			},
		],
	};
	mcpExtension(pi);
	const ctx = {
		cwd: process.cwd(),
		mode: "native-ui",
		isProjectTrusted: () => true,
		ui: harness.ui,
	};
	await handlers.get("session_start")?.({}, ctx);
	await commands.get("mcp")?.handler("", ctx);
	const bridge = registry.get("mcp");
	assert.ok(bridge, "MCP bridge registered");
	assert.equal(bridge.getState().servers.length, 1);
	assert.equal(bridge.getState().servers[0].enabled, false);
	const res = await registry.dispatchAction(
		{ target: MCP_VIEW_ID, generation: 0, kind: "toggle", payload: { server: "demo-srv", enabled: false } },
		new AbortController().signal,
	);
	assert.equal(res.handled, true);
	assert.equal(res.result.servers[0].enabled, false);
	assert.equal(res.result.servers[0].status, "disabled");
	const authRes = await registry.dispatchAction(
		{ target: MCP_VIEW_ID, generation: 0, kind: "auth", payload: { server: "demo-srv", mode: "login" } },
		new AbortController().signal,
	);
	assert.equal(authRes.handled, true);
	const authNotify = await harness.nextFrame((f) => f.type === "notify" && f.payload.message.includes("pi mcp login demo-srv"));
	assert.ok(authNotify);
	await handlers.get("session_shutdown")?.();
});

test("BtwBridge normalizes text/thinking deltas and filters toolcall_delta; GoalBridge persists add_note", async (t) => {
	const harness = await createBridgeHarness(t);
	const registry = getNativeBridgeRegistry(harness.ui);
	assert.ok(registry);
	let sideListener = null;
	const btw = new BtwBridge({
		createSideSession: async () => ({
			isStreaming: false,
			model: { provider: "openai", id: "gpt-5.4" },
			setActiveToolsByName() {},
			subscribe(fn) {
				sideListener = fn;
				return () => {};
			},
			async prompt() {
				sideListener?.({
					type: "message_update",
					message: {},
					assistantMessageEvent: { type: "thinking_delta", delta: "secret", contentIndex: 0 },
				});
				sideListener?.({
					type: "message_update",
					message: {},
					assistantMessageEvent: { type: "toolcall_delta", delta: '{"cmd":"ls"}', contentIndex: 1 },
				});
				sideListener?.({
					type: "message_update",
					message: {},
					assistantMessageEvent: { type: "text_delta", delta: "Answer", contentIndex: 2 },
				});
				sideListener?.({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Answer" }] } });
			},
			async abort() {},
			dispose() {},
		}),
	});
	registry.register(btw);
	await btw.open({ question: "hi" });
	await harness.nextFrame((f) => f.type === "run.settled");
	const deltas = harness.queue.filter((f) => f.type === "block.delta");
	assert.equal(deltas.some((d) => d.payload.blockKind === "thinking" && d.payload.delta === "secret"), true);
	assert.equal(deltas.some((d) => d.payload.blockKind === "text" && d.payload.delta === "Answer"), true);
	assert.equal(deltas.some((d) => d.payload.blockKind.includes("delta") || d.payload.delta.includes("cmd")), false);

	const savedNotes = [];
	const goal = new GoalBridge({
		getGoalSnapshot: () => ({ id: "g1", objective: "Ship it", status: "active", notes: [...savedNotes] }),
		getJudgeTurns: () => [],
		addNote: (note) => {
			savedNotes.push(note);
		},
	});
	registry.register(goal);
	goal.openGoalView();
	const noteRes = await registry.dispatchAction(
		{ target: GOAL_VIEW_ID, generation: 0, kind: "add_note", payload: { goalId: "g1", note: "Remember edge case" } },
		new AbortController().signal,
	);
	assert.equal(noteRes.handled, true);
	assert.deepEqual(savedNotes, ["Remember edge case"]);
	assert.deepEqual(noteRes.result.goal.notes, ["Remember edge case"]);

	const piViewCalls = [];
	const piViewResponses = [
		{
			agent: { id: "ag-pi", name: "inspector", state: "running" },
			messages: [{ id: "m-1", message: { role: "assistant", content: [{ type: "text", text: "first line" }] } }],
			next_cursor: 142,
			has_more: false,
			session_file: "/tmp/s.jsonl",
			history_pruned: true,
		},
		{
			agent: { id: "ag-pi", name: "inspector", state: "idle" },
			messages: [{ id: "m-2", message: { role: "assistant", content: [{ type: "text", text: "second line" }] } }],
			next_cursor: 284,
			has_more: false,
			session_file: "/tmp/s.jsonl",
			history_pruned: false,
		},
		{
			agent: { id: "ag-pi", name: "inspector", state: "idle" },
			messages: [],
			next_cursor: 0,
			reset: true,
			has_more: false,
			session_file: "/tmp/s.jsonl",
			history_pruned: false,
		},
	];
	const piSubagents = new SubagentsBridge({
		viewAgent: async (agentId, after) => {
			piViewCalls.push({ agentId, after });
			return mapPiViewResponse(piViewResponses.shift());
		},
		answerAgent: async () => ({}),
		interruptAgent: async () => ({}),
	});
	registry.register(piSubagents);
	const firstInspect = await piSubagents.open({ agentId: "ag-pi" });
	assert.equal(firstInspect.inspection.cursor, 142);
	assert.equal(firstInspect.inspection.truncated, true);
	assert.equal(firstInspect.inspection.entries.length, 1);
	assert.equal(firstInspect.inspection.entries[0].id, "m-1");

	const secondInspect = await piSubagents.inspect("ag-pi", { reset: false });
	assert.deepEqual(piViewCalls, [
		{ agentId: "ag-pi", after: undefined },
		{ agentId: "ag-pi", after: 142 },
	]);
	assert.equal(secondInspect.inspection.cursor, 284);
	assert.equal(secondInspect.inspection.entries.length, 2);

	const resetInspect = await piSubagents.inspect("ag-pi", { reset: false });
	assert.equal(resetInspect.inspection.cursor, undefined);
	assert.equal(resetInspect.inspection.entries.length, 0);
	assert.equal(resetInspect.inspection.truncated, false);
});

test("SubagentsBridge bounds multi-page tool output by UTF-8 bytes without dropping frames", async (t) => {
	const harness = await createBridgeHarness(t);
	let pageNum = 0;
	const bigPagesBridge = new SubagentsBridge({
		viewAgent: async (_agentId, after) => {
			pageNum += 1;
			const baseCursor = typeof after === "number" ? after : 0;
			const messages = Array.from({ length: 8 }, (_, idx) => ({
				id: `p${pageNum}-m${idx}`,
				message: {
					role: "toolResult",
					toolName: "bash",
					content: [{ type: "text", text: `page-${pageNum}-item-${idx}: ` + "x".repeat(24 * 1024) }],
				},
			}));
			return mapPiViewResponse({
				agent: { id: "ag-big", name: "heavy-worker", state: "running" },
				messages,
				next_cursor: baseCursor + 200_000,
				has_more: false,
				history_pruned: false,
			});
		},
		answerAgent: async () => ({}),
		interruptAgent: async () => ({}),
	});
	harness.server.bridges.register(bigPagesBridge);
	await bigPagesBridge.open();
	await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === SUBAGENTS_VIEW_ID);

	for (let step = 1; step <= 6; step += 1) {
		harness.send({
			v: PROTOCOL_MAJOR,
			lane: "control",
			type: "credit",
			payload: { lane: "control", bytes: 256 * 1024 },
		});
		const resp = await harness.request("action", {
			target: SUBAGENTS_VIEW_ID,
			kind: step === 1 ? "inspect" : "poll_inspect",
			payload: { agentId: "ag-big" },
		});
		assert.equal(resp.payload.ok, true);
		const patch = await harness.nextFrame(
			(f) => f.type === "view.state_patch" && f.payload.viewId === SUBAGENTS_VIEW_ID && f.payload.patch?.inspection?.loading === false,
		);
		const respBytes = Buffer.byteLength(JSON.stringify(resp), "utf8");
		const patchBytes = Buffer.byteLength(JSON.stringify(patch), "utf8");
		assert.ok(respBytes < 96 * 1024, `step ${step} action response exceeded byte budget: ${respBytes}`);
		assert.ok(patchBytes < 96 * 1024, `step ${step} view.patch exceeded byte budget: ${patchBytes}`);
		assert.equal(resp.payload.result.inspection.cursor, step * 200_000);
		assert.equal(resp.payload.result.inspection.truncated, true);
		assert.ok(resp.payload.result.inspection.entries.length > 0);
		assert.equal(resp.payload.result.inspection.entries.at(-1).id, `p${step}-m7`);
	}
});

test("patchView preserves view lifecycle generation so racing close succeeds and reopen advances generation", async (t) => {
	const harness = await createBridgeHarness(t);
	let openCount = 0;
	const mcpBridge = new McpPanelBridge({
		listServers: async () => [{ name: "srv", status: "connected", toolCount: 2, enabled: true }],
		refresh: async () => [{ name: "srv", status: "connected", toolCount: 3, enabled: true }],
	});
	harness.server.bridges.register(mcpBridge);

	await mcpBridge.open();
	const open1 = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === MCP_VIEW_ID);
	openCount += 1;
	const gen1 = open1.payload.generation;

	const refreshResp = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "refresh",
		generation: gen1,
	});
	assert.equal(refreshResp.payload.ok, true);
	const patchFrame = await harness.nextFrame((f) => f.type === "view.state_patch" && f.payload.viewId === MCP_VIEW_ID);
	assert.equal(patchFrame.payload.generation, gen1, "state patches must keep active view lifecycle generation stable");

	const closeResp = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "close",
		generation: gen1,
	});
	assert.equal(closeResp.payload.ok, true, "close racing a state patch must not fail with STALE_GENERATION");
	await harness.nextFrame((f) => f.type === "view.close" && f.payload.viewId === MCP_VIEW_ID);

	await mcpBridge.open();
	const open2 = await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === MCP_VIEW_ID);
	openCount += 1;
	assert.equal(openCount, 2);
	assert.ok(open2.payload.generation > gen1, "reopening a closed view must advance its lifecycle generation");

	const staleResp = await harness.request("action", {
		target: MCP_VIEW_ID,
		kind: "refresh",
		generation: gen1,
	});
	assert.equal(staleResp.payload.ok, false);
	assert.equal(staleResp.payload.error.code, "STALE_GENERATION");
});

test("AppearanceMetricsBridge catches throwing getContextUsage and caches periodic tick reads", () => {
	let clock = 1000;
	let usageCalls = 0;
	let shouldThrow = true;
	const bridge = new AppearanceMetricsBridge({ now: () => clock, wall: () => clock });
	bridge.onSessionStart({
		sessionId: "s-usage",
		cwd: "/tmp/demo",
		model: { id: "demo", provider: "mock", contextWindow: 100_000 },
		getContextUsage: () => {
			usageCalls += 1;
			if (shouldThrow) throw new TypeError("Cannot read properties of undefined (reading 'totalTokens')");
			return { tokens: 1234, contextWindow: 100_000, percent: 1.234 };
		},
	});
	assert.equal(bridge.getSnapshot().contextUsage, undefined);

	shouldThrow = false;
	const fresh = bridge.getSnapshot(false);
	assert.equal(fresh.contextUsage?.tokens, 1234);
	const callsAfterFresh = usageCalls;

	clock += 200;
	assert.equal(bridge.getSnapshot(true).contextUsage?.tokens, 1234);
	assert.equal(usageCalls, callsAfterFresh, "cached tick read within 1000ms must not re-scan context usage");

	clock += 1200;
	assert.equal(bridge.getSnapshot(true).contextUsage?.tokens, 1234);
	assert.equal(usageCalls, callsAfterFresh + 1, "expired cache must re-evaluate context usage");
});

test("custom-providers extension exposes only /providers and opens native CustomProvidersBridge", async (t) => {
	const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
	const tmpAgent = mkdtempSync(path.join(os.tmpdir(), "metis-custom-providers-bridge-"));
	writeFileSync(
		path.join(tmpAgent, "custom-providers.json"),
		JSON.stringify({
			providers: {
				"custom.demo": {
					baseUrl: "https://demo.test/v1",
					api: "openai-completions",
					models: [{ id: "demo-1", contextWindow: 128000, maxTokens: 8192 }],
				},
			},
		}),
		"utf8",
	);
	process.env.PI_CODING_AGENT_DIR = tmpAgent;
	t.after(() => {
		if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
		rmSync(tmpAgent, { recursive: true, force: true });
	});

	const harness = await createBridgeHarness(t);
	const registry = getNativeBridgeRegistry(harness.ui);
	assert.ok(registry);
	const { default: customProvidersExt } = await import("../../extensions/custom-providers.ts");
	const commands = new Map();
	const handlers = new Map();
	const registered = new Map();
	const pi = {
		on(event, fn) {
			handlers.set(event, fn);
		},
		registerCommand(name, cmd) {
			commands.set(name, cmd);
		},
		registerProvider(name, config) {
			if (typeof name === "string") registered.set(name, config);
		},
		unregisterProvider(name) {
			registered.delete(name);
		},
	};
	customProvidersExt(pi);
	assert.deepEqual([...commands.keys()], ["providers"]);
	assert.ok(registered.has("custom.demo"));

	const ctx = { cwd: process.cwd(), mode: "native-ui", isProjectTrusted: () => true, ui: harness.ui };
	await commands.get("providers")?.handler("", ctx);
	const openFrame = await harness.nextFrame((f) => f.type === "view.open" && f.payload.kind === "custom_providers");
	assert.equal(openFrame.payload.state.screen, "providers");
	assert.equal(openFrame.payload.state.items[0].value, "custom.demo");

	const selectRes = await registry.dispatchAction(
		{ target: "custom_providers", generation: openFrame.payload.generation, kind: "select", payload: { value: "custom.demo" } },
		new AbortController().signal,
	);
	assert.equal(selectRes.handled, true);
	const modelsPatch = await harness.nextFrame((f) => f.type === "view.state_patch" && f.payload.patch?.screen === "models");
	assert.equal(modelsPatch.payload.patch.items[0].value, "demo-1");

	await registry.dispatchAction(
		{ target: "custom_providers", generation: openFrame.payload.generation, kind: "close", payload: {} },
		new AbortController().signal,
	);
	await handlers.get("session_shutdown")?.();
});

test("usage extension exposes /usage, opens native UsageBridge, and handles view/period actions", async (t) => {
	const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
	const tmpAgent = mkdtempSync(path.join(os.tmpdir(), "metis-usage-bridge-"));
	const sessionsDir = path.join(tmpAgent, "sessions");
	mkdirSync(sessionsDir, { recursive: true });
	const nowMs = Date.now();
	writeFileSync(
		path.join(sessionsDir, "s1.jsonl"),
		`${JSON.stringify({ type: "session", id: "s1", cwd: process.cwd() })}\n${JSON.stringify({
			type: "message",
			timestamp: nowMs,
			message: {
				role: "assistant",
				provider: "openai",
				model: "gpt-5",
				timestamp: nowMs,
				usage: { input: 1000, output: 200, cacheRead: 0, cacheWrite: 0, cost: { total: 0.5 } },
			},
		})}\n`,
		"utf8",
	);
	process.env.PI_CODING_AGENT_DIR = tmpAgent;
	t.after(() => {
		if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
		rmSync(tmpAgent, { recursive: true, force: true });
	});

	const harness = await createBridgeHarness(t);
	const registry = getNativeBridgeRegistry(harness.ui);
	assert.ok(registry);
	const { default: usageExt } = await import("../../extensions/usage.ts");
	const commands = new Map();
	const handlers = new Map();
	const pi = {
		on(event, fn) {
			handlers.set(event, fn);
		},
		registerCommand(name, cmd) {
			commands.set(name, cmd);
		},
	};
	usageExt(pi);
	assert.deepEqual([...commands.keys()], ["usage"]);

	const ctx = { cwd: process.cwd(), mode: "native-ui", isProjectTrusted: () => true, ui: harness.ui };
	await commands.get("usage")?.handler("", ctx);
	const openFrame = await harness.nextFrame((f) => f.type === "view.open" && f.payload.kind === "usage");
	const readyPatch = await harness.nextFrame((f) => f.type === "view.state_patch" && f.payload.patch?.status === "ready");
	assert.equal(readyPatch.payload.patch.view, "graph");

	const res = await registry.dispatchAction(
		{ target: "usage", generation: openFrame.payload.generation, kind: "set_view", payload: { view: "table" } },
		new AbortController().signal,
	);
	assert.equal(res.handled, true);
	const tablePatch = await harness.nextFrame((f) => f.type === "view.state_patch" && f.payload.patch?.view === "table");
	assert.equal(tablePatch.payload.patch.table.rows[0].provider, "openai");

	await registry.dispatchAction(
		{ target: "usage", generation: openFrame.payload.generation, kind: "close", payload: {} },
		new AbortController().signal,
	);
	await handlers.get("session_shutdown")?.();
});

test("context-view extension exposes /context, opens native ContextViewBridge, and switches Usage/Injections tabs", async (t) => {
	const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
	const tmpAgent = mkdtempSync(path.join(os.tmpdir(), "metis-context-view-bridge-"));
	process.env.PI_CODING_AGENT_DIR = tmpAgent;
	t.after(() => {
		if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
		rmSync(tmpAgent, { recursive: true, force: true });
	});

	const harness = await createBridgeHarness(t);
	const registry = getNativeBridgeRegistry(harness.ui);
	assert.ok(registry);
	const { default: contextViewExt } = await import("../../extensions/context-view.ts");
	const commands = new Map();
	const handlers = new Map();
	const pi = {
		on(event, fn) {
			const list = handlers.get(event) ?? [];
			list.push(fn);
			handlers.set(event, list);
		},
		registerCommand(name, cmd) {
			commands.set(name, cmd);
		},
		getAllTools: () => [],
		getActiveTools: () => [],
		getCommands: () => [],
		getSettings: () => ({}),
	};
	contextViewExt(pi);
	assert.deepEqual([...commands.keys()], ["context"]);

	const ctx = {
		cwd: process.cwd(),
		mode: "native-ui",
		hasUI: true,
		model: { provider: "anthropic", api: "anthropic-messages", id: "claude-opus" },
		getSystemPrompt: () => "You are Pi.\n<cwd>\n/repo\n</cwd>",
		getSystemPromptOptions: () => ({}),
		getContextUsage: () => ({ tokens: 500, contextWindow: 100_000, percent: 0.5 }),
		sessionManager: {
			getLeafId: () => "leaf-1",
			buildSessionProjection: () => ({ messages: [{ role: "user", content: "hello", timestamp: 1 }] }),
		},
		isProjectTrusted: () => true,
		ui: harness.ui,
	};
	await commands.get("context")?.handler("", ctx);
	const openFrame = await harness.nextFrame((f) => f.type === "view.open" && f.payload.kind === "context_view");
	assert.equal(openFrame.payload.state.tab, "usage");
	assert.equal(openFrame.payload.state.sourceBadge, "Live projection");

	const toggleRes = await registry.dispatchAction(
		{ target: "context_view", generation: openFrame.payload.generation, kind: "toggle_tab", payload: {} },
		new AbortController().signal,
	);
	assert.equal(toggleRes.handled, true);
	const injPatch = await harness.nextFrame((f) => f.type === "view.state_patch" && f.payload.patch?.tab === "injections");
	assert.ok(injPatch.payload.patch.injections.rows.length >= 2);

	await registry.dispatchAction(
		{ target: "context_view", generation: openFrame.payload.generation, kind: "close", payload: {} },
		new AbortController().signal,
	);
	for (const fn of handlers.get("session_shutdown") ?? []) await fn();
});

test("GoalBridge and BtwBridge isolate session transitions, side-session teardown, and handoff epochs", async () => {
	const goalBridge = new GoalBridge();
	const ac = new AbortController();
	let cancelReason = "";
	const handle = goalBridge.beginJudgeOperation(ac, (reason) => {
		cancelReason = reason;
	});
	goalBridge.onSessionTransition("session_transition:session.switch");
	assert.equal(cancelReason, "session_transition:session.switch");
	assert.equal(handle.cancelledByUser(), false);

	let created = 0;
	let resolveAbort;
	let resolveSummary;
	const handoffs = [];
	const btw = new BtwBridge({
		getModelLabel: () => "test/m1",
		createSideSession: async () => {
			const id = ++created;
			return {
				sessionId: `side-${id}`,
				model: { provider: "test", id: "m1" },
				thinkingLevel: "off",
				isStreaming: false,
				setActiveToolsByName() {},
				subscribe: () => () => {},
				prompt: async () => {},
				abort: async () => {
					if (id === 1) await new Promise((r) => { resolveAbort = r; });
				},
				dispose() {},
			};
		},
		summarizeThread: async () => await new Promise((r) => { resolveSummary = () => r("stale summary"); }),
		sendHandoffMessage(msg) { handoffs.push(msg); },
		appendEntry() {},
	});
	await btw.runPrompt("q1");
	btw.restoreThread([{ question: "b1", answer: "a1", timestamp: 1, provider: "test", model: "m1", thinkingLevel: "off" }]);
	await btw.runPrompt("q2");
	assert.equal(created, 2, "restoreThread must detach dying side session before abort resolves");
	resolveAbort?.();

	const handoffP = btw.handoffToMain();
	await Promise.resolve();
	btw.restoreThread([{ question: "b2", answer: "a2", timestamp: 2, provider: "test", model: "m1", thinkingLevel: "off" }]);
	resolveSummary?.();
	const res = await handoffP;
	assert.equal(res.handedOff, false);
	assert.equal(handoffs.length, 0);
	assert.equal(btw.getState().thread.length, 1);
});

test("AppearanceMetricsBridge tracks live text/toolcall speed, calibrates without TTFT, pools short turns, and versions seq", () => {
	let clock = 1000;
	const bridge = new AppearanceMetricsBridge({ now: () => clock, wall: () => clock });
	bridge.onSessionStart({
		sessionId: "sess-speed-1",
		model: { id: "gpt-5.4", provider: "openai", contextWindow: 200_000 },
	});

	bridge.onAgentStart();
	bridge.onTurnStart();
	bridge.onMessageStart({ role: "assistant" });
	clock += 3000;
	bridge.onStreamDelta("text", 40);
	clock += 200;
	bridge.onStreamDelta("text", 80);
	const liveSnap1 = bridge.getSnapshot();
	assert.equal(liveSnap1.throughput?.kind, "live");
	assert.equal(liveSnap1.throughput?.seq, 0);
	assert.ok((liveSnap1.throughput?.tokensPerSecond ?? 0) >= 99 && (liveSnap1.throughput?.tokensPerSecond ?? 0) <= 101);

	bridge.onMessageEnd({
		role: "assistant",
		provider: "openai",
		api: "openai-responses",
		model: "gpt-5.4",
		stopReason: "stop",
		usage: { input: 100, output: 30, reasoning: 0 },
		content: [{ type: "text", text: "x".repeat(120) }],
	});
	const done1 = bridge.getSnapshot();
	assert.equal(done1.throughput?.kind, "calibrated");
	assert.equal(done1.throughput?.seq, 1);
	assert.equal(done1.throughput?.sampleCount, 1);
	assert.ok((done1.throughput?.tokensPerSecond ?? 0) >= 99 && (done1.throughput?.tokensPerSecond ?? 0) <= 101);

	bridge.onAgentEnd([]);
	bridge.onAgentSettled({ aborted: false });

	bridge.onAgentStart();
	bridge.onTurnStart();
	const ttftSnap = bridge.getSnapshot();
	assert.equal(ttftSnap.throughput?.seq, 1);
	assert.equal(ttftSnap.throughput?.kind, "calibrated");

	clock += 500;
	bridge.onStreamDelta("toolcall", 40);
	clock += 200;
	bridge.onStreamDelta("toolcall", 80);
	const liveToolSnap = bridge.getSnapshot();
	assert.equal(liveToolSnap.throughput?.kind, "live");
	assert.equal(liveToolSnap.throughput?.seq, 1);
	assert.ok((liveToolSnap.throughput?.tokensPerSecond ?? 0) >= 99);

	bridge.onMessageEnd({
		role: "assistant",
		provider: "openai",
		api: "openai-responses",
		model: "gpt-5.4",
		stopReason: "stop",
		usage: { input: 120, output: 30, reasoning: 0 },
		content: [{ type: "text", text: "y".repeat(120) }],
	});
	const done2 = bridge.getSnapshot();
	assert.equal(done2.throughput?.kind, "calibrated");
	assert.equal(done2.throughput?.seq, 2);
	assert.equal(done2.throughput?.sampleCount, 2);
});

test("SubagentsBridge preserves tool metadata when clamping large entries and avoids empty poll loading flashes", async (t) => {
	const harness = await createBridgeHarness(t);
	let pollCount = 0;
	const bridge = new SubagentsBridge({
		viewAgent: async (_agentId, after) => {
			pollCount += 1;
			if (after === undefined) {
				return mapPiViewResponse({
					agent: { id: "ag-rich", name: "worker", state: "running" },
					messages: [
						{
							id: "m-call",
							message: {
								role: "assistant",
								content: [
									{
										type: "toolCall",
										name: "codemode",
										arguments: {
											toolSummary: "Analyze papers",
											code: "x".repeat(20 * 1024),
										},
									},
								],
							},
						},
						{
							id: "m-res",
							message: {
								role: "toolResult",
								toolName: "codemode",
								isError: true,
								durationMs: 1250,
								details: {
									nestedCalls: {
										calls: [{ name: "read", arguments: { path: "paper.md" } }],
									},
								},
								content: [{ type: "text", text: "y".repeat(20 * 1024) }],
							},
						},
					],
					next_cursor: 42,
					has_more: false,
				});
			}
			return mapPiViewResponse({
				agent: { id: "ag-rich", name: "worker", state: "running" },
				messages: [],
				next_cursor: 42,
				has_more: false,
			});
		},
		answerAgent: async () => ({}),
		interruptAgent: async () => ({}),
	});
	harness.server.bridges.register(bridge);
	const initial = await bridge.open({ agentId: "ag-rich" });
	assert.equal(initial.inspection.entries.length, 2);
	const callBlock = initial.inspection.entries[0].message.content.find((b) => b.type === "toolCall");
	assert.equal(callBlock?.name, "codemode");
	assert.equal(callBlock?.arguments?.toolSummary, "Analyze papers");
	const resMsg = initial.inspection.entries[1].message;
	assert.equal(resMsg.role, "toolResult");
	assert.equal(resMsg.isError, true);
	assert.equal(resMsg.durationMs, 1250);
	assert.equal(resMsg.details?.nestedCalls?.calls?.[0]?.name, "read");

	await harness.nextFrame((f) => f.type === "view.open" && f.payload.viewId === SUBAGENTS_VIEW_ID);
	const patches = [];
	const origPatch = harness.server.bridges.host.patchView;
	harness.server.bridges.host.patchView = (viewId, patch) => {
		if (viewId === SUBAGENTS_VIEW_ID) patches.push(patch);
		return origPatch(viewId, patch);
	};
	await bridge.inspect("ag-rich", { reset: false });
	assert.equal(pollCount, 2);
	assert.equal(patches.length, 0, "unchanged incremental poll must not emit loading/redundant patches");
});

test("Pi 1.11.0 path completion values omit trigger @ and preserve literal path spelling", async (t) => {
	const { formatPathCompletionToken } = await import("../../src/tui-host/metis-bridges/completions.ts");
	const { HostCompletionEngine } = await import("../../src/tui-host/completions-engine.ts");

	assert.equal(formatPathCompletionToken("@types/global.d.ts", true), "@types/global.d.ts");
	assert.equal(formatPathCompletionToken("src/a b.ts", true), '"src/a b.ts"');
	assert.equal(formatPathCompletionToken("!date", true), "./!date");
	assert.equal(formatPathCompletionToken("/export", true), '"/export"');

	const dir = mkdtempSync(path.join(os.tmpdir(), "metis-at-path-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	mkdirSync(path.join(dir, "src", "my sub"), { recursive: true });
	writeFileSync(path.join(dir, "src", "lib.rs"), "");
	mkdirSync(path.join(dir, "@types"), { recursive: true });
	writeFileSync(path.join(dir, "@types", "global.d.ts"), "");
	writeFileSync(path.join(dir, "!date"), "");

	const session = { sessionManager: { getCwd: () => dir } };
	const engine = new HostCompletionEngine();
	const runQuery = async (lineText, trigger = "mention") => {
		const res = await engine.query(
			{ sessionEpoch: 1, draftRev: 1, trigger, cursor: lineText.length, coordUnit: "utf16_code_unit", prefix: "", lineText, limit: 10 },
			new AbortController().signal,
			session,
			{},
			undefined,
		);
		return res;
	};

	const plain = await runQuery("read @lib");
	assert.equal(plain.items[0].value, "src/lib.rs ");
	assert.equal(plain.lineText === undefined, true);
	const replaced = "read @lib".slice(0, plain.replaceStart) + plain.items[0].value + "read @lib".slice(plain.replaceEnd);
	assert.equal(replaced, "read src/lib.rs ");

	const scoped = await runQuery("read @@types/g");
	assert.equal(scoped.items[0].value, "@types/global.d.ts ");

	const bang = await runQuery("read @!d");
	assert.equal(bang.items[0].value, "./!date ");

	const quotedCont = await runQuery('"src/my s', "path");
	assert.equal(quotedCont.replaceStart, 0);
	assert.ok(quotedCont.items[0].value.startsWith('"src/my sub/'), JSON.stringify(quotedCont.items));
});

test("AppearanceMetricsBridge publishes billingLabel from host provider into model telemetry", () => {
	let label = "(payg)";
	const bridge = new AppearanceMetricsBridge({ now: () => 1, wall: () => 1 });
	bridge.attach({ setStatus() {}, getBillingLabel: () => label });
	bridge.onSessionStart({ sessionId: "s-billing", model: { id: "claude-opus-5-5", provider: "anthropic" } });
	assert.equal(bridge.getSnapshot().model.billingLabel, "(payg)");
	label = "(sub)";
	assert.equal(bridge.getSnapshot().model.billingLabel, "(sub)");
	label = undefined;
	assert.equal(bridge.getSnapshot().model.billingLabel, undefined);
});
