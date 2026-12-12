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

test("execution wraps builtin bash, retires exec_command/write_stdin, and runs through codemode", async (t) => {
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

	// 2. Timeout yields to background without killing, then poll observes output, then kill stops it cleanly
	const nodeExe = process.platform === "win32" ? process.execPath.replaceAll("\\", "/") : process.execPath;
	const bgScript = `"${nodeExe}" -e "let n=0; console.log('boot'); setInterval(() => console.log('beat-' + (++n)), 150);"`;
	const yielded = await tool.execute("bg", { command: bgScript, timeout: 0.4 }, undefined, undefined, ctx);
	assert.equal(yielded.isError, undefined);
	assert.equal(yielded.details.running, true);
	assert.equal(yielded.structuredContent.running, true);
	assert.equal(typeof yielded.details.session_id, "number");
	const sid = yielded.details.session_id;

	const polled = await tool.execute("poll", { session_id: sid, timeout: 0.4 }, undefined, undefined, ctx);
	assert.match(polled.structuredContent.output, /beat-/);
	assert.equal(polled.details.running, true);

	const stopped = await tool.execute("stop", { session_id: sid, kill: true }, undefined, undefined, ctx);
	assert.equal(stopped.isError, undefined, "intentional kill must not be marked isError");
	assert.equal(stopped.details.terminated, true);
	assert.equal(stopped.structuredContent.terminated, true);
	assert.equal(typeof stopped.structuredContent.exit_code, "number");
	assert.equal(manager.hasSession(sid), false);

	// 3. tty: true interactive session accepts stdin and exits cleanly
	const ttyScript = `"${nodeExe}" -e "process.stdout.write('READY\\n'); process.stdin.on('data', d => { const s = d.toString().trim(); if (s) { process.stdout.write('ECHO:' + s + '\\n'); process.exit(0); } });"`;
	const ttyStart = await tool.execute("tty-start", { command: ttyScript, tty: true, timeout: 0.8 }, undefined, undefined, ctx);
	assert.equal(ttyStart.details.running, true);
	assert.match(ttyStart.structuredContent.output, /READY/);
	const ttyDone = await tool.execute("tty-send", { session_id: ttyStart.details.session_id, stdin: "ping\n", timeout: 3 }, undefined, undefined, ctx);
	assert.match(ttyDone.structuredContent.output, /ECHO:ping/);
	assert.equal(ttyDone.structuredContent.exit_code, 0);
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
