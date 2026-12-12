import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import {
	createAgentSession,
	DefaultResourceLoader,
	ModelRuntime,
	SessionManager,
	SettingsManager,
	createCodemodeExtension,
} from "@earendil-works/pi-coding-agent";
import { createAssistantMessageEventStream } from "@earendil-works/pi-ai";
import { disableNetwork } from "../helpers/native-provider.mjs";
import { createExecSessionManager } from "../../src/execution/exec/session-manager.ts";
import { createEnhancedShellTool } from "../../src/execution/shell-tool.ts";
import { getBundledToolBinaryPath } from "../../src/execution/native/binary.ts";

test.beforeEach(disableNetwork);
const root = fileURLToPath(new URL("../../", import.meta.url));
const bridgeBinary = process.env.METIS_TEST_EXEC_BRIDGE ?? getBundledToolBinaryPath("metis_exec_bridge") ?? "";
const hasNativeBridge = ["linux", "win32"].includes(process.platform) && process.arch === "x64" && Boolean(bridgeBinary) && fs.existsSync(bridgeBinary);

test("execution wraps builtin bash, retires exec_command/write_stdin, and runs through codemode", {
	skip: !hasNativeBridge,
}, async (t) => {
	const dir = mkdtempSync(join(tmpdir(), "metis-execution-"));
	const previous = process.env.PI_CODING_AGENT_DIR;
	process.env.PI_CODING_AGENT_DIR = dir;
	const settingsManager = SettingsManager.inMemory({ compaction: { enabled: false }, retry: { enabled: false } });
	const modelRuntime = await ModelRuntime.create({
		authPath: join(dir, "auth.json"),
		modelsPath: null,
		modelsStorePath: join(dir, "models-cache.json"),
		refreshOnCreate: false,
	});
	const native = modelRuntime.getRegisteredNativeProvider("openai");
	const loader = new DefaultResourceLoader({
		cwd: dir,
		agentDir: dir,
		settingsManager,
		additionalExtensionPaths: [join(root, "extensions/execution.ts")],
		extensionFactories: [createCodemodeExtension({ models: false })],
		noSkills: true,
		noThemes: true,
		noPromptTemplates: true,
		noContextFiles: true,
		systemPrompt: "NATIVE_PROMPT_SENTINEL",
	});
	await loader.reload();
	const model = {
		id: "local",
		name: "local",
		provider: "execution-proof",
		api: "openai-completions",
		baseUrl: "http://invalid",
		reasoning: false,
		input: ["text"],
		contextWindow: 100000,
		maxTokens: 1000,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	};
	const calls = [];
	const usage = {
		input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	};
	modelRuntime.registerProvider(model.provider, {
		api: model.api,
		apiKey: "offline",
		models: [model],
		streamSimple: (m, context) => {
			calls.push(context);
			const stream = createAssistantMessageEventStream();
			const content =
				calls.length === 1
					? [{
							type: "toolCall",
							id: "native-script",
							name: "codemode",
							arguments: {
								code: 'const r = await tools.bash({command:"printf native-proof-$PI_MODEL",timeout:5}); text(r);',
							},
						}]
					: [{ type: "text", text: "Done" }];
			const message = {
				role: "assistant", api: m.api, provider: m.provider, model: m.id,
				content, stopReason: calls.length === 1 ? "toolUse" : "stop", timestamp: Date.now(), usage,
			};
			stream.push({ type: "done", reason: message.stopReason, message });
			stream.end(message);
			return stream;
		},
	});
	const loaded = await createAgentSession({
		cwd: dir, agentDir: dir, settingsManager, modelRuntime,
		resourceLoader: loader, sessionManager: SessionManager.create(dir, dir), model,
	});
	t.after(async () => {
		try {
			await loaded.session.extensionRunner.emit({ type: "session_shutdown" });
		} finally {
			loaded.session.dispose();
			if (previous === undefined) delete process.env.PI_CODING_AGENT_DIR;
			else process.env.PI_CODING_AGENT_DIR = previous;
			rmSync(dir, { recursive: true, force: true });
		}
	});
	assert.deepEqual(loaded.extensionsResult.errors, []);
	const children = [];
	loaded.session.subscribe((event) => {
		if (event.type === "tool_execution_end" && event.parentToolCallId) children.push(event);
	});
	const errors = [];
	await loaded.session.bindExtensions({ onError: (e) => errors.push(e) });
	assert.equal(modelRuntime.getRegisteredNativeProvider("openai"), native);
	const allNames = loaded.session.getAllTools().map((tool) => tool.name);
	assert.ok(allNames.includes("bash"));
	assert.ok(!allNames.includes("exec_command"), "exec_command must be retired");
	assert.ok(!allNames.includes("write_stdin"), "write_stdin must be retired");
	const initial = loaded.session.getActiveToolNames();
	for (const name of ["read", "bash", "write"]) assert.ok(initial.includes(name), name);
	loaded.session.setActiveToolsByName([...initial, "codemode"]);
	await loaded.session.prompt("Run the proof");
	await loaded.session.waitForIdle();
	assert.deepEqual(errors, []);
	assert.match(JSON.stringify(calls[0]), /NATIVE_PROMPT_SENTINEL/);
	const result = loaded.session.state.messages.find((m) => m.role === "toolResult" && m.toolCallId === "native-script");
	assert.equal(result.isError, false, JSON.stringify(result));
	assert.match(JSON.stringify(result.content), /native-proof-local/);
	const child = children.find((call) => call.toolName === "bash");
	assert.equal(child.result.structuredContent.output, "native-proof-local");
	assert.equal(child.result.structuredContent.exit_code, 0);
	assert.equal(child.result.structuredContent.truncated, false);
});

test("enhanced bash supports timeout yield to background, poll, kill, and tty stdin interaction", {
	timeout: 20_000,
	skip: !hasNativeBridge,
}, async (t) => {
	const dir = mkdtempSync(join(tmpdir(), "metis-bash-enhanced-"));
	const manager = createExecSessionManager({ bridgeBinaryPath: () => bridgeBinary });
	t.after(async () => {
		await manager.shutdown();
		rmSync(dir, { recursive: true, force: true });
	});
	const tool = createEnhancedShellTool("bash", dir, manager, { toolSummaryEnabled: false, hasBridgeBinary: () => true });
	const ctx = {
		cwd: dir,
		isProjectTrusted: () => true,
		sessionManager: SessionManager.inMemory(dir),
		model: { provider: "openai", id: "gpt-test" },
	};

	// 1. Plain fast-path command (no timeout, no tty)
	const fast = await tool.execute("fast", { command: "printf fast-ok" }, undefined, undefined, ctx);
	assert.equal(fast.structuredContent.output, "fast-ok");
	assert.equal(fast.structuredContent.exit_code, 0);
	assert.equal(fast.structuredContent.truncated, false);

	// 2. Timeout yields to background without killing, then poll observes output, then kill stops it cleanly
	const nodeExe = process.platform === "win32" ? process.execPath.replaceAll("\\", "/") : process.execPath;
	const bgScript = `"${nodeExe}" -e "let n=0; console.log('boot'); setInterval(() => console.log('beat-' + (++n)), 120);"`;
	const yielded = await tool.execute("bg", { command: bgScript, timeout: 0.6 }, undefined, undefined, ctx);
	assert.equal(yielded.isError, undefined);
	assert.equal(yielded.details.running, true);
	assert.equal(yielded.structuredContent.running, true);
	assert.equal(yielded.structuredContent.truncated, false);
	assert.equal(typeof yielded.details.session_id, "number");
	const sid = yielded.details.session_id;

	let sawBeat = /beat-/.test(yielded.structuredContent.output);
	for (let attempt = 0; attempt < 5 && !sawBeat; attempt++) {
		const polled = await tool.execute(`poll-${attempt}`, { session_id: sid, timeout: 0.6 }, undefined, undefined, ctx);
		assert.equal(polled.details.running, true);
		if (/beat-/.test(polled.structuredContent.output)) sawBeat = true;
	}
	assert.equal(sawBeat, true, "background poll must observe incremental output");

	const stopped = await tool.execute("stop", { session_id: sid, kill: true }, undefined, undefined, ctx);
	assert.equal(stopped.isError, undefined, "intentional kill must not be marked isError");
	assert.equal(stopped.details.terminated, true);
	assert.equal(stopped.structuredContent.terminated, true);
	assert.ok(stopped.structuredContent.exit_code > 0, "kill exit_code must be positive signal/status, never -1");
	assert.equal(manager.hasSession(sid), false);
	const replayed = await tool.execute("replay", { session_id: sid }, undefined, undefined, ctx);
	assert.equal(replayed.isError, undefined, "replaying a killed session must stay non-error");
	assert.equal(replayed.details.terminated, true);

	// 3. tty: true interactive session accepts stdin and exits cleanly
	const ttyScript = `"${nodeExe}" -e "process.stdout.write('READY\\n'); process.stdin.on('data', d => { const s = d.toString().trim(); if (s) { process.stdout.write('ECHO:' + s + '\\n'); process.exit(0); } });"`;
	const ttyStart = await tool.execute("tty-start", { command: ttyScript, tty: true, timeout: 1.5 }, undefined, undefined, ctx);
	assert.equal(ttyStart.details.running, true);
	let sawReady = /READY/.test(ttyStart.structuredContent.output);
	for (let attempt = 0; attempt < 4 && !sawReady; attempt++) {
		const p = await tool.execute(`tty-poll-${attempt}`, { session_id: ttyStart.details.session_id, timeout: 0.6 }, undefined, undefined, ctx);
		if (/READY/.test(p.structuredContent.output)) sawReady = true;
	}
	assert.equal(sawReady, true, "tty session must emit READY prompt");
	const ttyDone = await tool.execute("tty-send", { session_id: ttyStart.details.session_id, stdin: "ping\n", timeout: 3 }, undefined, undefined, ctx);
	assert.match(ttyDone.structuredContent.output, /ECHO:ping/);
	assert.equal(ttyDone.structuredContent.exit_code, 0);
	assert.equal(ttyDone.structuredContent.truncated, false);

	// Replaying a short completed session (output length % 4 !== 0) must keep truncated: false
	const shortRun = await tool.execute("short-5", { command: "printf hello", timeout: 3 }, undefined, undefined, ctx);
	assert.equal(shortRun.structuredContent.output, "hello");
	assert.equal(shortRun.structuredContent.truncated, false);
	const shortBg = await tool.execute("short-bg", { command: "sleep 0.4; printf hello", timeout: 0.1 }, undefined, undefined, ctx);
	assert.equal(shortBg.details.running, true);
	const sid5 = shortBg.details.session_id;
	const firstDone = await tool.execute("short-bg-done", { session_id: sid5, timeout: 2 }, undefined, undefined, ctx);
	assert.equal(firstDone.structuredContent.output, "hello");
	assert.equal(firstDone.structuredContent.truncated, false);
	const replay5 = await tool.execute("short-bg-replay", { session_id: sid5 }, undefined, undefined, ctx);
	assert.equal(replay5.structuredContent.output, "hello");
	assert.equal(replay5.structuredContent.truncated, false, "completed replay must not overestimate length from token count");

	// Concurrent write() waiter must wake promptly when kill() deletes the session instead of stalling for its timeout
	const killRace = await tool.execute("kill-race", { command: "sleep 10", timeout: 0.1 }, undefined, undefined, ctx);
	assert.equal(killRace.details.running, true);
	const raceWait = manager.write({ session_id: killRace.details.session_id, chars: "", yield_time_ms: 15_000, exact_wait: true });
	await new Promise((r) => setTimeout(r, 40));
	const raceT0 = Date.now();
	const raceKilled = await tool.execute("kill-race-stop", { session_id: killRace.details.session_id, kill: true }, undefined, undefined, ctx);
	assert.equal(raceKilled.details.terminated, true);
	const racePolled = await raceWait;
	assert.ok(Date.now() - raceT0 < 4000, "concurrent waiter must wake promptly on kill()");
	assert.equal(racePolled.session_id, undefined, "concurrent waiter must receive completed result, not dead session_id");

	// In-flight write() must reject promptly on shutdown instead of falling through onto a disposed session
	const sdManager = createExecSessionManager({ bridgeBinaryPath: () => bridgeBinary });
	const sdTool = createEnhancedShellTool("bash", dir, sdManager, { toolSummaryEnabled: false });
	const sdStarted = await sdTool.execute("sd-start", { command: "sleep 5", timeout: 0.1 }, undefined, undefined, ctx);
	assert.equal(sdStarted.details.running, true);
	const pendingWrite = sdManager.write({ session_id: sdStarted.details.session_id, chars: "", yield_time_ms: 5000, exact_wait: true });
	const writeDone = assert.rejects(() => pendingWrite, /shut down/);
	await new Promise((r) => setTimeout(r, 40));
	const t0 = Date.now();
	await sdManager.shutdown();
	await writeDone;
	assert.ok(Date.now() - t0 < 2000, "shutdown must wake in-flight waiter promptly");
});

test("enhanced bash channel parity, abort guard, PI_* env scrubbing, bare poll bounds, and shellPath normalization", async (t) => {
	const dir = mkdtempSync(join(tmpdir(), "metis-bash-mock-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	let execCalls = 0;
	let lastInput;
	let lastWrite;
	const mockSessions = {
		async exec(input, _cwd, _signal, onUpdate) {
			execCalls += 1;
			lastInput = input;
			onUpdate?.({
				chunk_id: "p1",
				wall_time_seconds: 0.2,
				output: "partial-line",
				session_id: 9,
			});
			return {
				chunk_id: "c1",
				wall_time_seconds: 0.5,
				output: "final-tail",
				truncated: true,
				outputOmitted: "100 bytes omitted",
				fullOutputPath: "/tmp/exec-1.log",
				fullOutputComplete: false,
				exit_code: 2,
			};
		},
		async write(input) {
			lastWrite = input;
			return { chunk_id: "w1", wall_time_seconds: 0.1, output: "tick\n", session_id: input.session_id };
		},
		async kill() { throw new Error("unexpected kill"); },
		hasSession: () => false,
		listSessions: () => [],
		onSessionChange: () => () => {},
		shutdown: async () => {},
	};
	const tool = createEnhancedShellTool("bash", dir, mockSessions, {
		toolSummaryEnabled: false,
		hasBridgeBinary: () => true,
		getSettings: () => ({ shellPath: undefined, shellCommandPrefix: undefined }),
	});
	const ctx = { cwd: dir, isProjectTrusted: () => true, sessionManager: SessionManager.inMemory(dir) };

	// Bare poll must bound hard wait alongside idle wait so chatty processes cannot stall 30s..30m
	await tool.execute("bare-poll", { session_id: 9 }, undefined, undefined, ctx);
	assert.equal(lastWrite.idle_time_ms, 2000);
	assert.equal(lastWrite.yield_time_ms, 10_000);
	assert.equal(lastWrite.exact_wait, true);

	// Tilde shellPath from in-memory getSettings() must be normalized like SettingsManager.getShellPath()
	const tildeTool = createEnhancedShellTool("bash", dir, mockSessions, {
		toolSummaryEnabled: false,
		hasBridgeBinary: () => true,
		getSettings: () => ({ shellPath: "~/__nonexistent_metis_shell__", shellCommandPrefix: undefined }),
	});
	await assert.rejects(
		() => tildeTool.execute("tilde", { command: "echo hi", timeout: 1 }, undefined, undefined, ctx),
		(err) => err instanceof Error && !err.message.includes("~/__nonexistent_metis_shell__"),
	);

	const aborted = new AbortController();
	aborted.abort();
	await assert.rejects(() => tool.execute("ab", { command: "echo nope", timeout: 2 }, aborted.signal, undefined, ctx), /Command aborted/);
	assert.equal(execCalls, 0, "pre-aborted signal must not spawn enhanced shell");

	const partials = [];
	const prevFile = process.env.PI_SESSION_FILE;
	process.env.PI_SESSION_FILE = "/leaked/parent.jsonl";
	try {
		const res = await tool.execute("err", { command: "exit 2", timeout: 2 }, undefined, (u) => partials.push(u), ctx);
		assert.equal(partials.length, 1);
		assert.equal(partials[0].isError, undefined, "partial updates must never set isError");
		assert.equal(partials[0].details.running, true);
		assert.doesNotMatch(partials[0].content[0].text, /still running in background/);
		assert.equal(res.isError, true);
		assert.equal(res.details.exit_code, 2);
		assert.equal(res.structuredContent.exit_code, 2);
		assert.equal(res.structuredContent.truncated, true);
		assert.equal(res.structuredContent.full_output_path, "/tmp/exec-1.log");
		assert.match(res.content[0].text, /\(incomplete\)/);
		assert.match(res.content[0].text, /Command exited with code 2/);
		assert.equal(lastInput.env.PI_SESSION_FILE, undefined, "inherited PI_SESSION_FILE must be scrubbed to undefined");
		assert.ok("PI_SESSION_FILE" in lastInput.env, "scrubbed PI_* keys must stay explicitly undefined to override baseEnv");
	} finally {
		if (prevFile === undefined) delete process.env.PI_SESSION_FILE;
		else process.env.PI_SESSION_FILE = prevFile;
	}
});

test("enhanced bash validates mutually exclusive params and degrades cleanly without bridge binary", async (t) => {
	const dir = mkdtempSync(join(tmpdir(), "metis-bash-fallback-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	const tool = createEnhancedShellTool("bash", dir, {}, { toolSummaryEnabled: false, hasBridgeBinary: () => false });
	const ctx = { cwd: dir, isProjectTrusted: () => true, sessionManager: SessionManager.inMemory(dir) };

	await assert.rejects(() => tool.execute("e1", {}, undefined, undefined, ctx), /Specify either 'command' or 'session_id'/);
	await assert.rejects(() => tool.execute("e2", { command: "echo hi", session_id: 1 }, undefined, undefined, ctx), /Specify either/);
	await assert.rejects(() => tool.execute("e3", { command: "echo hi", kill: true }, undefined, undefined, ctx), /require 'session_id'/);
	await assert.rejects(() => tool.execute("e4", { session_id: 1, tty: true }, undefined, undefined, ctx), /only valid when starting/);
	await assert.rejects(() => tool.execute("e5", { session_id: 1, stdin: "x", kill: true }, undefined, undefined, ctx), /cannot be combined/);

	// Plain bash still succeeds even without metis_exec_bridge
	const ok = await tool.execute("ok", { command: "printf fallback-ok" }, undefined, undefined, ctx);
	assert.equal(ok.structuredContent.output, "fallback-ok");
	assert.equal(ok.structuredContent.exit_code, 0);
	// Enhanced features give a clear platform error
	await assert.rejects(() => tool.execute("no-bridge", { command: "echo hi", tty: true }, undefined, undefined, ctx), /metis_exec_bridge/);
});
