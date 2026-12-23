import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { sdkPatchCount, sdkUpstreamCommit, sdkVersion } from "../../src/pi-sdk/artifact.mjs";
import { adaptRuntimeToAdapter, createBootPrompter } from "../../src/tui-host/cli.ts";
import {
	encodeJsonLine,
	KNOWN_BLOCKED_KINDS,
	NativeHostServer,
	NativeHostTransport,
	WireStreamDecoder,
} from "../../src/tui-host/entry.ts";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const codingAgentDir = path.join(repoRoot, "node_modules", "@earendil-works", "pi-coding-agent");
const codingAgentDist = path.join(codingAgentDir, "dist");
const patchDir = path.join(repoRoot, "sdk-patches", `pi-${sdkVersion}`);

function assertZeroStaticPiTuiImports(rootDir, entryRelPaths) {
	const visited = new Set();
	const violations = [];
	const importRe = /^\s*(?:import|export)\s+(?!type\b)(?:[\s\S]*?from\s+)?["']([^"']+)["']/gm;

	function walk(file, chain) {
		if (visited.has(file) || !existsSync(file)) return;
		visited.add(file);
		const src = readFileSync(file, "utf8");
		for (const match of src.matchAll(importRe)) {
			const spec = match[1];
			if (spec === "@earendil-works/pi-tui" || spec.includes("modes/interactive")) {
				violations.push([...chain, path.relative(rootDir, file), spec].join(" -> "));
				continue;
			}
			if (spec.startsWith(".")) {
				walk(path.resolve(path.dirname(file), spec), [...chain, path.relative(rootDir, file)]);
			}
		}
	}

	for (const rel of entryRelPaths) {
		const target = path.join(rootDir, rel);
		assert.ok(existsSync(target), `Missing headless entrypoint: ${target}`);
		walk(target, []);
	}
	assert.deepEqual(
		violations,
		[],
		`Headless Pi entrypoints must have zero static pi-tui/interactive imports:\n${violations.join("\n")}`,
	);
	return visited.size;
}

function resolvePiReferenceRepo() {
	const localRef = path.join(repoRoot, "references", "pi");
	if (existsSync(path.join(localRef, ".git"))) return localRef;
	try {
		const commonDir = execFileSync("git", ["-C", repoRoot, "rev-parse", "--git-common-dir"], {
			encoding: "utf8",
		}).trim();
		const mainRef = path.join(path.resolve(repoRoot, commonDir, ".."), "references", "pi");
		if (existsSync(path.join(mainRef, ".git"))) return mainRef;
	} catch {
		return undefined;
	}
	return undefined;
}

test("prepared coding-agent headless and native-host dist entrypoints have zero static pi-tui imports", () => {
	const manifest = JSON.parse(readFileSync(path.join(codingAgentDir, "package.json"), "utf8"));
	assert.equal(manifest.exports?.["./headless"]?.import, "./dist/headless.js");
	assert.equal(manifest.exports?.["./native-host"]?.import, "./dist/modes/native-host/index.js");

	const visited = assertZeroStaticPiTuiImports(codingAgentDist, [
		"headless.js",
		"modes/native-host/index.js",
		"migrations.js",
		"extensions/index.js",
	]);
	assert.ok(visited >= 4, `Expected headless graph to visit compiled modules (visited ${visited})`);
});

test("runtime import of @earendil-works/pi-coding-agent/{headless,native-host} never loads pi-tui", () => {
	const hookSource = `
		export async function resolve(specifier, context, nextResolve) {
			if (specifier === "@earendil-works/pi-tui" || specifier.startsWith("@earendil-works/pi-tui/") ||
				specifier.includes("modes/interactive")) {
				throw new Error("FORBIDDEN_PI_TUI_LOAD: " + specifier + " from " + (context.parentURL ?? "<root>"));
			}
			return nextResolve(specifier, context);
		}
	`;
	const script = `
		import { register } from "node:module";
		register("data:text/javascript," + encodeURIComponent(${JSON.stringify(hookSource)}));
		const headless = await import("@earendil-works/pi-coding-agent/headless");
		const nativeHost = await import("@earendil-works/pi-coding-agent/native-host");
		if (typeof headless.bootstrapNativeHostRuntime !== "function") throw new Error("missing headless export");
		if (typeof nativeHost.bootstrapNativeHostRuntime !== "function") throw new Error("missing native-host export");
		console.log("HEADLESS_ZERO_PI_TUI_OK");
	`;
	const output = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
		cwd: repoRoot,
		encoding: "utf8",
	});
	assert.equal(output.trim(), "HEADLESS_ZERO_PI_TUI_OK");
});

test("bundled metis-tui-host.mjs boots real Pi native-host runtime over IPC with zero pi-tui loaded", async (t) => {
	const hostBundle = path.join(repoRoot, "src", "tui-host", "dist", "metis-tui-host.mjs");
	assert.ok(existsSync(hostBundle), "Run npm run build:tui-host to materialize src/tui-host/dist/metis-tui-host.mjs");

	const tempRoot = mkdtempSync(path.join(os.tmpdir(), "metis-host-bundle-e2e-"));
	t.after(() => rmSync(tempRoot, { recursive: true, force: true }));
	const agentDir = path.join(tempRoot, "agent");
	const cwd = path.join(tempRoot, "workspace");
	mkdirSync(agentDir, { recursive: true });
	mkdirSync(cwd, { recursive: true });
	const endpoint =
		process.platform === "win32"
			? `\\\\.\\pipe\\metis-host-bundle-${process.pid}-${Date.now()}`
			: path.join(tempRoot, "host.sock");

	const hookSource = `
		export async function resolve(specifier, context, nextResolve) {
			if (specifier === "@earendil-works/pi-tui" || specifier.startsWith("@earendil-works/pi-tui/") ||
				specifier.includes("modes/interactive")) {
				throw new Error("FORBIDDEN_PI_TUI_LOAD: " + specifier + " from " + (context.parentURL ?? "<root>"));
			}
			return nextResolve(specifier, context);
		}
	`;
	const preload = "data:text/javascript," + encodeURIComponent(
		`import { register } from "node:module"; register(${JSON.stringify("data:text/javascript," + encodeURIComponent(hookSource))});`,
	);
	const child = spawn(
		process.execPath,
		[
			`--import=${preload}`,
			hostBundle,
			process.platform === "win32" ? "--pipe" : "--socket",
			endpoint,
			"--release",
			"test-bundle",
			"--",
			"--agent-dir",
			agentDir,
			"--no-session",
			"--no-extensions",
			"--no-skills",
			"--no-prompt-templates",
			"--offline",
		],
		{ cwd, stdio: ["pipe", "pipe", "pipe"], env: { ...process.env, PI_CODING_AGENT_DIR: agentDir } },
	);
	let stderr = "";
	child.stderr.on("data", (d) => { stderr += d.toString(); });
	t.after(() => { if (child.exitCode === null) child.kill("SIGTERM"); });

	const socket = await new Promise((resolve, reject) => {
		const deadline = Date.now() + 8000;
		const attempt = () => {
			if (child.exitCode !== null) {
				reject(new Error(`metis-tui-host exited early (${child.exitCode}): ${stderr}`));
				return;
			}
			const sock = net.createConnection(endpoint);
			sock.once("connect", () => resolve(sock));
			sock.once("error", () => {
				sock.destroy();
				if (Date.now() >= deadline) reject(new Error(`Timed out connecting to metis-tui-host: ${stderr}`));
				else setTimeout(attempt, 30);
			});
		};
		attempt();
	});
	t.after(() => socket.destroy());

	const decoder = new WireStreamDecoder();
	const received = [];
	const waiters = [];
	socket.on("data", (chunk) => {
		for (const frame of decoder.push(chunk)) {
			if (frame.kind !== "json") continue;
			received.push(frame.envelope);
			while (waiters.length > 0) waiters.shift()();
		}
	});
	const waitForType = async (type, timeoutMs = 8000) => {
		const deadline = Date.now() + timeoutMs;
		for (;;) {
			const match = received.find((e) => e.type === type);
			if (match) return match;
			if (Date.now() >= deadline) throw new Error(`Timed out waiting for ${type}; got=${received.map((e) => e.type)}; stderr=${stderr}`);
			await new Promise((r) => {
				const timer = setTimeout(r, 100);
				waiters.push(() => { clearTimeout(timer); r(); });
			});
		}
	};

	socket.write(encodeJsonLine({
		v: 1,
		lane: "control",
		id: "h1",
		type: "hello",
		payload: { major: 1, minor: 0, release: "test-bundle", clientName: "headless-test", capabilities: ["dialogs", "views"] },
	}));
	const negotiated = await waitForType("negotiated");
	assert.equal(negotiated.payload.mode, "native-ui");
	const ready = await waitForType("host.ready");
	assert.equal(typeof ready.payload.snapshot.sessionId, "string");

	child.stdin.end();
	const exitCode = await new Promise((resolve) => {
		if (child.exitCode !== null) resolve(child.exitCode);
		else child.once("exit", (code) => resolve(code));
	});
	assert.equal(exitCode, 0, `metis-tui-host should exit cleanly on stdin EOF; stderr=${stderr}`);
	assert.equal(stderr.includes("FORBIDDEN_PI_TUI_LOAD"), false, stderr);
});

test(`all ${sdkPatchCount} Pi ${sdkVersion} patches replay cleanly on pinned upstream source with zero headless pi-tui imports`, (t) => {
	const piRepo = resolvePiReferenceRepo();
	if (!piRepo) {
		t.skip("local references/pi mirror not present");
		return;
	}
	const patches = readdirSync(patchDir)
		.filter((name) => name.endsWith(".patch"))
		.sort()
		.map((name) => path.join(patchDir, name));
	assert.equal(patches.length, sdkPatchCount);

	const tempRoot = mkdtempSync(path.join(os.tmpdir(), "metis-pi-headless-audit-"));
	const archivePath = path.join(tempRoot, "pi-1.11.0.tar");
	const checkoutDir = path.join(tempRoot, "src");
	try {
		mkdirSync(checkoutDir, { recursive: true });
		execFileSync("git", ["-C", piRepo, "archive", `--output=${archivePath}`, sdkUpstreamCommit]);
		execFileSync("tar", ["-xf", archivePath, "-C", checkoutDir]);
		execFileSync("git", ["init", "-q", checkoutDir]);
		for (const patch of patches) {
			execFileSync("git", ["-C", checkoutDir, "apply", "--check", patch], { stdio: "pipe" });
			execFileSync("git", ["-C", checkoutDir, "apply", patch], { stdio: "pipe" });
		}
		const visited = assertZeroStaticPiTuiImports(path.join(checkoutDir, "packages", "coding-agent", "src"), [
			"headless.ts",
			"modes/native-host/index.ts",
			"migrations.ts",
			"extensions/index.ts",
		]);
		assert.ok(visited >= 4);
	} finally {
		rmSync(tempRoot, { recursive: true, force: true });
	}
});

test("cli host adapter: permission blockedKind, prompt error/attachments/steer, session.new rebind, and unsupported op error", async (t) => {
	const bootRequests = [];
	const prompter = createBootPrompter({
		bootId: "b1",
		connectionId: "c1",
		uiContext: { notify() {} },
		async requestBootDecision(req) {
			bootRequests.push(req);
			return { accepted: true, choiceId: req.options[0]?.id, cancelled: false, timedOut: false };
		},
	});
	const trustCtx = prompter.createProjectTrustContext({ cwd: "/tmp/proj" });
	await trustCtx.ui.select("Trust?", ["Allow", "Deny"]);
	await trustCtx.ui.confirm("Trust?", "Allow project?");
	assert.equal(bootRequests.length, 2);
	for (const req of bootRequests) {
		assert.equal(req.blockedKind, "permission");
		assert.ok(KNOWN_BLOCKED_KINDS.includes(req.blockedKind));
	}

	const tempRoot = mkdtempSync(path.join(os.tmpdir(), "metis-cli-adapter-"));
	t.after(() => rmSync(tempRoot, { recursive: true, force: true }));
	const imgPath = path.join(tempRoot, "clip.png");
	const imgBytes = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
	writeFileSync(imgPath, imgBytes);

	const makeSession = (sessionId) => {
		let disposed = false;
		let bindCount = 0;
		let unsubscribed = false;
		const evListeners = new Set();
		const appendListeners = new Set();
		const promptCalls = [];
		const steerCalls = [];
		const sm = {
			getSessionId: () => sessionId,
			getLeafId: () => null,
			getEntryMetadata: () => undefined,
			getEntriesMetadata: () => [],
			getBranchMetadata: () => [],
			onEntryAppended(fn) {
				appendListeners.add(fn);
				return () => appendListeners.delete(fn);
			},
			emitAppend(id) {
				for (const fn of appendListeners) {
					fn({ entry: { id, parentId: null, type: "message" }, durability: "written" });
				}
			},
		};
		const session = {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5" },
			isStreaming: false,
			failNextPrompt: false,
			subscribe(fn) {
				evListeners.add(fn);
				return () => {
					unsubscribed = true;
					evListeners.delete(fn);
				};
			},
			async bindExtensions() {
				if (disposed) throw new Error(`bindExtensions on disposed ${sessionId}`);
				bindCount += 1;
			},
			async prompt(text, options) {
				if (disposed) throw new Error(`prompt on disposed ${sessionId}`);
				promptCalls.push({ text, options });
				if (session.failNextPrompt) {
					session.failNextPrompt = false;
					throw new Error("no active model configured");
				}
				if (session.isStreaming && options?.streamingBehavior === "steer") {
					await session.steer(text, options.images);
					options.preflightResult?.("queued");
					return;
				}
				options?.preflightResult?.("started");
				for (const fn of evListeners) fn({ type: "agent_start" });
				for (const fn of evListeners) fn({ type: "agent_end", aborted: false });
				for (const fn of evListeners) fn({ type: "agent_settled", aborted: false });
			},
			async steer(text, images) {
				if (disposed) throw new Error(`steer on disposed ${sessionId}`);
				steerCalls.push({ text, images });
			},
			async abort() {},
			markDisposed() { disposed = true; },
			stats: () => ({ disposed, bindCount, unsubscribed, promptCalls, steerCalls, evListeners: evListeners.size }),
		};
		return session;
	};

	const s1 = makeSession("sess-1");
	const s2 = makeSession("sess-2");
	let active = s1;
	let rebindHook;
	const fakeRuntime = {
		get session() { return active; },
		services: { settingsManager: { isProjectTrusted: () => true } },
		setRebindSession(fn) { rebindHook = fn; },
		async newSession() {
			s1.markDisposed();
			active = s2;
			if (rebindHook) await rebindHook(s2);
			return { cancelled: false };
		},
		async dispose() {},
	};

	const endpoint =
		process.platform === "win32"
			? `\\\\.\\pipe\\metis-cli-adapter-${process.pid}-${Date.now()}`
			: path.join(tempRoot, "a.sock");
	const transport = new NativeHostTransport();
	const server = new NativeHostServer({
		release: "test-adapter",
		transport,
		bootstrap: async () => adaptRuntimeToAdapter(fakeRuntime, []),
	});
	await transport.listen(endpoint);
	const sock = await new Promise((resolve, reject) => {
		const s = net.createConnection(endpoint);
		s.once("connect", () => resolve(s));
		s.once("error", reject);
	});
	t.after(async () => {
		sock.destroy();
		await server.shutdown("test_done");
	});

	const decoder = new WireStreamDecoder();
	const frames = [];
	const waiters = [];
	sock.on("data", (chunk) => {
		for (const f of decoder.push(chunk)) {
			if (f.kind !== "json") continue;
			frames.push(f.envelope);
			while (waiters.length) waiters.shift()();
		}
	});
	const waitFor = async (pred, label) => {
		const end = Date.now() + 4000;
		for (;;) {
			const idx = frames.findIndex(pred);
			if (idx >= 0) return frames.splice(idx, 1)[0];
			if (Date.now() >= end) throw new Error(`Timed out waiting for ${label}; got=${frames.map((f) => f.type)}`);
			await new Promise((r) => { const tm = setTimeout(r, 50); waiters.push(() => { clearTimeout(tm); r(); }); });
		}
	};
	const send = (env) => sock.write(encodeJsonLine(env));

	send({ v: 1, lane: "control", id: "h1", type: "hello", payload: { major: 1, minor: 0, release: "test-adapter", clientName: "t" } });
	await waitFor((f) => f.type === "host.ready", "host.ready");
	assert.equal(s1.stats().bindCount, 1);

	s1.failNextPrompt = true;
	send({
		v: 1,
		lane: "control",
		id: "p-fail",
		type: "turn.prompt",
		payload: { text: "hello with image", images: [{ id: "img-1", mimeType: "image/png", byteLen: imgBytes.length, path: imgPath }] },
	});
	const ack = await waitFor((f) => f.type === "turn.ack" && f.id === "p-fail", "turn.ack");
	assert.equal(ack.payload.disposition, "error");
	assert.match(ack.payload.error, /no active model configured/);
	assert.equal(s1.stats().promptCalls[0].options.images[0].data, imgBytes.toString("base64"));
	assert.equal(s1.stats().promptCalls[0].options.images[0].mimeType, "image/png");

	s1.isStreaming = true;
	send({
		v: 1,
		lane: "control",
		id: "p-steer",
		type: "turn.prompt",
		payload: { text: "steer now", mode: "steer", images: [{ id: "img-2", mimeType: "image/png", byteLen: imgBytes.length, path: imgPath }] },
	});
	const steerAck = await waitFor((f) => f.type === "turn.ack" && f.id === "p-steer", "steer ack");
	assert.equal(steerAck.payload.disposition, "queued");
	assert.equal(s1.stats().steerCalls.length, 1);
	assert.equal(s1.stats().steerCalls[0].images[0].data, imgBytes.toString("base64"));
	s1.isStreaming = false;

	send({ v: 1, lane: "control", id: "sn1", type: "session.new", payload: {} });
	const replaced = await waitFor((f) => f.type === "session.replaced", "session.replaced");
	assert.equal(replaced.payload.previousSessionId, "sess-1");
	assert.equal(replaced.payload.snapshot.sessionId, "sess-2");
	assert.equal(replaced.payload.reason, "session.new");
	const snResp = await waitFor((f) => f.type === "response" && f.payload.requestId === "sn1", "session.new response");
	assert.equal(snResp.payload.ok, true);
	assert.equal(s1.stats().unsubscribed, true);
	assert.equal(s2.stats().bindCount, 1, "new session must bindExtensions exactly once");

	send({ v: 1, lane: "control", id: "p-s2", type: "turn.prompt", payload: { text: "after new" } });
	const s2Ack = await waitFor((f) => f.type === "turn.ack" && f.id === "p-s2", "s2 ack");
	await waitFor((f) => f.type === "run.settled" && f.payload.runId === s2Ack.payload.runId, "s2 settled");
	assert.equal(s2.stats().promptCalls.length, 1);
	s2.sessionManager.emitAppend("entry-s2-1");
	const link = await waitFor((f) => f.type === "entry.link" && f.payload.entryId === "entry-s2-1", "s2 entry.link");
	assert.equal(link.payload.entryId, "entry-s2-1");

	send({ v: 1, lane: "control", id: "bad-op", type: "session.unknown_op", payload: {} });
	const badResp = await waitFor((f) => f.type === "response" && f.payload.requestId === "bad-op", "unsupported response");
	assert.equal(badResp.payload.ok, false);
	assert.equal(badResp.payload.error.code, "UNSUPPORTED_MESSAGE");
});

test("real SDK exportToJsonl exports only active branch and re-openable in-memory sessions", async (t) => {
	const headlessUrl = pathToFileURL(path.join(codingAgentDist, "headless.js")).href;
	const mod = await import(headlessUrl);
	const tmp = mkdtempSync(path.join(os.tmpdir(), "metis-sdk-export-jsonl-"));
	t.after(() => rmSync(tmp, { recursive: true, force: true }));

	const makeSession = async (sessionManager) => {
		const { session } = await mod.createAgentSession({
			cwd: tmp,
			agentDir: path.join(tmp, "agent"),
			sessionManager,
			settingsManager: mod.SettingsManager.inMemory(),
		});
		return session;
	};

	const sm = mod.SessionManager.create(tmp, path.join(tmp, "sessions"));
	const rootId = sm.appendMessage({ role: "user", content: "root prompt", timestamp: 1 });
	sm.appendMessage({ role: "assistant", content: [{ type: "text", text: "discarded branch" }], timestamp: 2 });
	sm.branch(rootId);
	sm.appendMessage({ role: "assistant", content: [{ type: "text", text: "active branch" }], timestamp: 3 });

	const branchExportPath = path.join(tmp, "branch-only.jsonl");
	const branchSession = await makeSession(sm);
	const branchAdapter = adaptRuntimeToAdapter({
		session: branchSession,
		services: { settingsManager: {} },
		dispose: async () => branchSession.dispose(),
	});
	t.after(() => branchSession.dispose());
	const res = await branchAdapter.handleControlOp(
		"session.export_jsonl",
		{ params: { path: branchExportPath } },
		new AbortController().signal,
	);
	assert.equal(res.path, branchExportPath);
	const reopened = mod.SessionManager.open(branchExportPath, path.join(tmp, "sessions"));
	const texts = reopened.getBranch().map((e) => JSON.stringify(e));
	assert.ok(texts.some((s) => s.includes("active branch")));
	assert.equal(texts.some((s) => s.includes("discarded branch")), false);

	const mem = mod.SessionManager.inMemory(tmp);
	mem.appendMessage({ role: "user", content: "mem hello", timestamp: 10 });
	const memOut = path.join(tmp, "mem-export.jsonl");
	const memSession = await makeSession(mem);
	t.after(() => memSession.dispose());
	const memAdapter = adaptRuntimeToAdapter({
		session: memSession,
		services: { settingsManager: {} },
		dispose: async () => memSession.dispose(),
	});
	const memRes = await memAdapter.handleControlOp(
		"session.export_jsonl",
		{ params: { path: memOut } },
		new AbortController().signal,
	);
	assert.equal(memRes.path, memOut);
	const reopenedMem = mod.SessionManager.open(memOut, path.join(tmp, "sessions"));
	assert.ok(reopenedMem.getBranch().some((e) => JSON.stringify(e).includes("mem hello")));
});

test("live metis-tui-host.mjs with all 28 jiti extensions loads zero pi-tui, emits telemetry, and serves models.list", async (t) => {
	const hostBundle = path.join(repoRoot, "src", "tui-host", "dist", "metis-tui-host.mjs");
	assert.ok(existsSync(hostBundle), "Run npm run build:tui-host to materialize src/tui-host/dist/metis-tui-host.mjs");

	const tempRoot = mkdtempSync(path.join(os.tmpdir(), "metis-host-26ext-e2e-"));
	t.after(() => rmSync(tempRoot, { recursive: true, force: true }));
	const agentDir = path.join(tempRoot, "agent");
	const cwd = path.join(tempRoot, "workspace");
	mkdirSync(agentDir, { recursive: true });
	mkdirSync(cwd, { recursive: true });
	writeFileSync(
		path.join(agentDir, "models.json"),
		JSON.stringify({
			providers: {
				"offline-test": {
					baseUrl: "http://127.0.0.1:1/v1",
					apiKey: "offline-dummy-key",
					api: "openai-completions",
					models: [
						{
							id: "offline-alpha",
							name: "Offline Alpha",
							reasoning: true,
							input: ["text"],
							cost: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0 },
							contextWindow: 128_000,
							maxTokens: 4096,
						},
						{
							id: "offline-beta",
							name: "Offline Beta",
							reasoning: false,
							input: ["text"],
							cost: { input: 0.5, output: 1, cacheRead: 0, cacheWrite: 0 },
							contextWindow: 64_000,
							maxTokens: 4096,
						},
					],
				},
			},
		}),
	);
	writeFileSync(
		path.join(agentDir, "settings.json"),
		JSON.stringify({
			defaultProvider: "offline-test",
			defaultModel: "offline-alpha",
			defaultThinkingLevel: "medium",
		}),
	);

	const endpoint =
		process.platform === "win32"
			? `\\\\.\\pipe\\metis-host-26ext-${process.pid}-${Date.now()}`
			: path.join(tempRoot, "host.sock");

	const preloadFile = path.join(tempRoot, "preload-hooks.mjs");
	const reportFile = path.join(tempRoot, "pi-tui-report.json");
	writeFileSync(
		preloadFile,
		`import { writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
const piTuiHits = [];
const codingAgentHits = [];
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (
			specifier === "@earendil-works/pi-tui" ||
			specifier.startsWith("@earendil-works/pi-tui/") ||
			specifier.includes("/pi-tui/") ||
			specifier.includes("modes/interactive")
		) {
			piTuiHits.push({ phase: "resolve", specifier, parent: context.parentURL ?? "" });
			throw new Error("FORBIDDEN_PI_TUI_LOAD: " + specifier + " from " + (context.parentURL ?? "<root>"));
		}
		if (specifier.includes("pi-coding-agent")) {
			codingAgentHits.push({ specifier, parent: context.parentURL ?? "" });
		}
		const res = nextResolve(specifier, context);
		if (res?.url && (res.url.includes("/pi-tui/") || res.url.includes("modes/interactive"))) {
			piTuiHits.push({ phase: "resolved", specifier, url: res.url, parent: context.parentURL ?? "" });
			throw new Error("FORBIDDEN_PI_TUI_URL: " + res.url + " from " + (context.parentURL ?? "<root>"));
		}
		return res;
	},
	load(url, context, nextLoad) {
		if (url.includes("/pi-tui/") || url.includes("modes/interactive")) {
			piTuiHits.push({ phase: "load", url });
			throw new Error("FORBIDDEN_PI_TUI_LOAD_URL: " + url);
		}
		return nextLoad(url, context);
	},
});
process.on("exit", () => {
	writeFileSync(${JSON.stringify(reportFile)}, JSON.stringify({ piTuiHits, codingAgentHits }));
});
`,
	);

	const extFiles = readdirSync(path.join(repoRoot, "extensions"))
		.filter((name) => name.endsWith(".ts"))
		.sort();
	assert.equal(extFiles.length, 28, `Expected 28 Metis extensions, found ${extFiles.length}`);

	const fakeHome = path.join(tempRoot, "home");
	mkdirSync(fakeHome, { recursive: true });
	const child = spawn(
		process.execPath,
		[
			`--import=${pathToFileURL(preloadFile).href}`,
			hostBundle,
			process.platform === "win32" ? "--pipe" : "--socket",
			endpoint,
			"--release",
			"0.25.0",
			"--",
			"--agent-dir",
			agentDir,
			"--session-dir",
			path.join(tempRoot, "sessions"),
			"--no-skills",
			"--no-prompt-templates",
			"--offline",
			"-e",
			repoRoot,
		],
		{
			cwd,
			stdio: ["pipe", "pipe", "pipe"],
			env: {
				...process.env,
				HOME: fakeHome,
				XDG_CONFIG_HOME: path.join(fakeHome, ".config"),
				XDG_CACHE_HOME: path.join(fakeHome, ".cache"),
				XDG_DATA_HOME: path.join(fakeHome, ".local", "share"),
				XDG_STATE_HOME: path.join(fakeHome, ".local", "state"),
				PI_CODING_AGENT_DIR: agentDir,
				PI_OFFLINE: "1",
			},
		},
	);
	let stderr = "";
	child.stderr.on("data", (d) => {
		stderr += d.toString();
	});
	t.after(() => {
		if (child.exitCode === null) child.kill("SIGTERM");
	});

	const socket = await new Promise((resolve, reject) => {
		const deadline = Date.now() + 30000;
		const attempt = () => {
			if (child.exitCode !== null) {
				reject(new Error(`metis-tui-host exited early (${child.exitCode}): ${stderr}`));
				return;
			}
			const sock = net.createConnection(endpoint);
			sock.once("connect", () => resolve(sock));
			sock.once("error", () => {
				sock.destroy();
				if (Date.now() >= deadline) reject(new Error(`Timed out connecting to metis-tui-host: ${stderr}`));
				else setTimeout(attempt, 30);
			});
		};
		attempt();
	});
	t.after(() => socket.destroy());

	const decoder = new WireStreamDecoder();
	const received = [];
	const waiters = [];
	socket.on("data", (chunk) => {
		for (const frame of decoder.push(chunk)) {
			if (frame.kind !== "json") continue;
			received.push(frame.envelope);
			while (waiters.length > 0) waiters.shift()();
		}
	});
	const waitFor = async (pred, label, timeoutMs = 30000) => {
		const deadline = Date.now() + timeoutMs;
		for (;;) {
			const match = received.find(pred);
			if (match) return match;
			if (child.exitCode !== null) {
				throw new Error(`metis-tui-host exited (${child.exitCode}) while waiting for ${label}; stderr=${stderr}`);
			}
			if (Date.now() >= deadline) {
				throw new Error(`Timed out waiting for ${label}; got=${received.map((e) => e.type)}; stderr=${stderr}`);
			}
			await new Promise((r) => {
				const timer = setTimeout(r, 100);
				waiters.push(() => {
					clearTimeout(timer);
					r();
				});
			});
		}
	};

	socket.write(
		encodeJsonLine({
			v: 1,
			lane: "control",
			id: "h1",
			type: "hello",
			payload: {
				major: 1,
				minor: 0,
				release: "0.25.0",
				clientName: "headless-26ext-test",
				capabilities: ["dialogs", "views", "actions", "completions", "forms"],
			},
		}),
	);

	const ready = await waitFor((e) => e.type === "host.ready", "host.ready");
	const extErrors = (ready.payload.diagnostics ?? []).filter(
		(d) => d.level === "error" && String(d.message).includes("Failed to load extension"),
	);
	assert.deepEqual(extErrors, [], `All 28 extensions must load cleanly; diagnostics=${JSON.stringify(ready.payload.diagnostics)}`);

	const telemetryFrame = await waitFor(
		(e) => e.type === "status" && e.payload?.key === "metis:telemetry" && typeof e.payload?.text === "string",
		"metis:telemetry status",
	);
	const telemetry = JSON.parse(telemetryFrame.payload.text);
	assert.equal(telemetry.model?.provider, "offline-test");
	assert.equal(telemetry.model?.id, "offline-alpha");
	assert.equal(telemetry.model?.thinkingLevel, "medium");
	assert.equal(telemetry.appearanceVersion, "1.1.3");

	socket.write(encodeJsonLine({ v: 1, lane: "control", id: "ml1", type: "models.list", payload: {} }));
	const listResp = await waitFor((e) => e.type === "response" && e.payload?.requestId === "ml1", "models.list response");
	assert.equal(listResp.payload.ok, true);
	const listed = listResp.payload.result.models;
	assert.ok(listed.some((m) => m.provider === "offline-test" && m.modelId === "offline-alpha" && m.isCurrent === true));
	assert.ok(listed.some((m) => m.provider === "offline-test" && m.modelId === "offline-beta" && m.contextWindow === 64_000));

	socket.write(
		encodeJsonLine({
			v: 1,
			lane: "control",
			id: "ms1",
			type: "model.set",
			payload: { provider: "offline-test", modelId: "offline-beta" },
		}),
	);
	const setResp = await waitFor((e) => e.type === "response" && e.payload?.requestId === "ms1", "model.set response");
	assert.equal(setResp.payload.ok, true);
	assert.equal(setResp.payload.result.modelId, "offline-beta");

	socket.write(encodeJsonLine({ v: 1, lane: "control", id: "tr-off", type: "trust.set", payload: { trusted: false, remember: true } }));
	const trOff = await waitFor((e) => e.type === "response" && e.payload?.requestId === "tr-off", "trust.set false");
	assert.equal(trOff.payload.ok, true);
	assert.equal(trOff.payload.result.trusted, false);

	socket.write(encodeJsonLine({ v: 1, lane: "control", id: "sn-tr", type: "session.new", payload: {} }));
	await waitFor((e) => e.type === "session.replaced", "session.replaced after session.new");
	await waitFor((e) => e.type === "response" && e.payload?.requestId === "sn-tr", "session.new after revoke");
	socket.write(encodeJsonLine({ v: 1, lane: "control", id: "tr-chk", type: "trust.get", payload: {} }));
	const trChk = await waitFor((e) => e.type === "response" && e.payload?.requestId === "tr-chk", "trust.get after session.new");
	assert.equal(trChk.payload.ok, true);
	assert.equal(trChk.payload.result.trusted, false);

	socket.write(
		encodeJsonLine({
			v: 1,
			lane: "control",
			id: "cmp-live",
			type: "completion.query",
			payload: {
				sessionEpoch: 2,
				draftRev: 1,
				trigger: "slash",
				cursor: 4,
				coordUnit: "utf16_code_unit",
				prefix: "mod",
				lineText: "/mod",
			},
		}),
	);
	const cmpLive = await waitFor((e) => e.type === "completion.result" && e.id === "cmp-live", "live completion.result");
	assert.ok(cmpLive.payload.items.some((item) => item.value === "/model "));

	const liveExportPath = path.join(tempRoot, "live-export.jsonl");
	socket.write(
		encodeJsonLine({
			v: 1,
			lane: "control",
			id: "exp-live",
			type: "session.export_jsonl",
			payload: { params: { path: liveExportPath } },
		}),
	);
	const expLive = await waitFor((e) => e.type === "response" && e.payload?.requestId === "exp-live", "live export_jsonl");
	assert.equal(expLive.payload.ok, true);
	assert.ok(existsSync(liveExportPath));

	socket.write(
		encodeJsonLine({
			v: 1,
			lane: "control",
			id: "imp-live",
			type: "session.import_jsonl",
			payload: { params: { path: liveExportPath } },
		}),
	);
	const impLive = await waitFor((e) => e.type === "response" && e.payload?.requestId === "imp-live", "live import_jsonl");
	assert.equal(impLive.payload.ok, true, `live import_jsonl failed: ${JSON.stringify(impLive.payload)}`);

	child.stdin.end();
	const exitCode = await new Promise((resolve) => {
		if (child.exitCode !== null) resolve(child.exitCode);
		else child.once("exit", (code) => resolve(code));
	});
	assert.equal(exitCode, 0, `metis-tui-host should exit cleanly on stdin EOF; stderr=${stderr}`);
	assert.equal(stderr.includes("FORBIDDEN_PI_TUI"), false, stderr);
	const report = JSON.parse(readFileSync(reportFile, "utf8"));
	assert.deepEqual(report.piTuiHits, [], `Expected 0 pi-tui loads across all 28 extensions: ${JSON.stringify(report.piTuiHits)}`);
	assert.equal(
		report.codingAgentHits.some((h) => h.specifier.endsWith("/dist/index.js")),
		false,
		`Must resolve headless.js, never dist/index.js: ${JSON.stringify(report.codingAgentHits)}`,
	);
});
