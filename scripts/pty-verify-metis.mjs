// Real-PTY tmux E2E verification for standalone `metis` + `metis-tui-host.mjs` + 32-patch Pi 1.8.0 SDK.
// Strictly isolated: private temp dirs, private tmux socket, offline mock SSE, METIS_CLIPBOARD_SINK.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { sdkPatchCount, sdkVersion } from "../src/pi-sdk/artifact.mjs";
import { ensureSDK } from "../src/pi-sdk/install.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const JOURNEYS = ["J1", "J2", "J3", "J4", "J5"];
const requested = process.argv.find((a) => a.startsWith("--journey="))?.slice("--journey=".length);
if (requested && !JOURNEYS.includes(requested)) throw new Error(`Unknown metis PTY journey: ${requested}`);
const selected = new Set(requested ? [requested] : JOURNEYS);

execFileSync("tmux", ["-V"], { stdio: "ignore" });
execFileSync("git", ["--version"], { stdio: "ignore" });

const METIS_COPY_ITEMS = [
	"package.json", "CHANGELOG.md", "metis-pi.toml", "metis-pi-config.md", "README.md", "LICENSE",
	"extensions", "src", "skills", "themes", "docs", "assets", "vendor",
];
const EXCLUDED_DIRS = new Set(["target", "evidence", "test", ".work", "node_modules", "__pycache__"]);

function findPi18NodeModules() {
	const candidates = [process.env.METIS_PI18_NODE_MODULES, path.join(REPO_ROOT, "node_modules")];
	try {
		const commonDir = execFileSync("git", ["-C", REPO_ROOT, "rev-parse", "--git-common-dir"], {
			encoding: "utf8",
		}).trim();
		const mainRoot = path.resolve(REPO_ROOT, commonDir, "..");
		candidates.push(path.join(mainRoot, "node_modules"));
		candidates.push(path.join(mainRoot, ".work", "pi-1.8.0", "slim.AFjb9w", "metis", "node_modules"));
	} catch {
		// Ignore when outside git worktree.
	}
	for (const dir of candidates.filter(Boolean)) {
		const pkgPath = path.join(dir, "@earendil-works", "pi-coding-agent", "package.json");
		if (!fs.existsSync(pkgPath)) continue;
		const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
		if (pkg.version === sdkVersion) return path.resolve(dir);
	}
	throw new Error(`Could not locate physical Pi ${sdkVersion} node_modules; set METIS_PI18_NODE_MODULES`);
}

function assertNoSymlinks(dir) {
	for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
		const full = path.join(dir, entry.name);
		if (entry.isSymbolicLink()) throw new Error(`Symlink forbidden in isolated release: ${full}`);
		if (entry.isDirectory()) assertNoSymlinks(full);
	}
}

function charDisplayWidth(ch) {
	const cp = ch.codePointAt(0) ?? 0;
	if (cp < 0x20 || cp === 0x7f) return 0;
	if (
		(cp >= 0x1100 && cp <= 0x115f) || (cp >= 0x2e80 && cp <= 0x303e) || (cp >= 0x3041 && cp <= 0x33ff) ||
		(cp >= 0x3400 && cp <= 0x4dbf) || (cp >= 0x4e00 && cp <= 0x9fff) || (cp >= 0xac00 && cp <= 0xd7a3) ||
		(cp >= 0xf900 && cp <= 0xfaff) || (cp >= 0xfe10 && cp <= 0xfe6f) || (cp >= 0xff01 && cp <= 0xff60)
	) return 2;
	return 1;
}

function displayWidth(text) {
	let width = 0;
	for (const ch of text) width += charDisplayWidth(ch);
	return width;
}

function findRunRootPids(rootMarker, exclude = new Set()) {
	if (process.platform !== "linux") return [];
	const needle = Buffer.from(rootMarker, "utf8");
	const found = [];
	for (const entry of fs.readdirSync("/proc")) {
		if (!/^\d+$/.test(entry)) continue;
		const pid = Number(entry);
		if (pid === process.pid || exclude.has(pid)) continue;
		try {
			const cmdline = fs.readFileSync(`/proc/${pid}/cmdline`).toString("utf8").replaceAll("\0", " ").trim();
			let matched = cmdline.includes(rootMarker);
			if (!matched) matched = fs.readFileSync(`/proc/${pid}/environ`).includes(needle);
			if (matched) found.push({ pid, cmdline });
		} catch {
			// Process exited or inaccessible.
		}
	}
	return found;
}

function pidAlive(pid) {
	try {
		process.kill(pid, 0);
		return true;
	} catch {
		return false;
	}
}

const ROOT = fs.mkdtempSync(path.join(os.tmpdir(), "metis-pty-"));
const SESSION = `metis-e2e-${process.pid}`;
const dirs = {
	home: path.join(ROOT, "home"),
	config: path.join(ROOT, "cfg"),
	cache: path.join(ROOT, "cac"),
	data: path.join(ROOT, "dat"),
	state: path.join(ROOT, "st"),
	runtime: path.join(ROOT, "rt"),
	tmp: path.join(ROOT, "tmp"),
	agent: path.join(ROOT, "agent"),
	sessions: path.join(ROOT, "sessions"),
	managed: path.join(ROOT, "managed"),
};
for (const dir of Object.values(dirs)) fs.mkdirSync(dir, { recursive: true });

const CLIPBOARD_SINK = path.join(ROOT, "clipboard-sink.txt");
const MODULE_AUDIT_LOG = path.join(ROOT, "module-audit.jsonl");
const MODULE_AUDIT_HOOK = path.join(ROOT, "module-audit-hook.mjs");
fs.writeFileSync(
	MODULE_AUDIT_HOOK,
	`import { appendFileSync } from "node:fs";
import module from "node:module";
const log = process.env.METIS_MODULE_AUDIT_LOG;
const isHost = process.argv.some((a) => String(a).includes("metis-tui-host.mjs"));
if (log && isHost) {
  appendFileSync(log, JSON.stringify({ kind: "host_boot", pid: process.pid }) + "\\n");
}
const check = (kind, id, parent) => {
  if (!log || !isHost) return;
  const s = String(id ?? "");
  if (s.includes("@earendil-works/pi-tui") || s.includes("/pi-tui/") || s.includes("modes/interactive")) {
    appendFileSync(log, JSON.stringify({ kind, id: s, parent: String(parent ?? ""), pid: process.pid }) + "\\n");
  }
};
module.registerHooks({
  resolve(specifier, ctx, next) {
    check("esm_resolve_spec", specifier, ctx.parentURL);
    const res = next(specifier, ctx);
    check("esm_resolve_url", res.url, ctx.parentURL);
    return res;
  },
  load(url, ctx, next) {
    check("esm_load", url, ctx.format);
    return next(url, ctx);
  },
});
const origLoad = module.Module?._load;
if (origLoad) {
  module.Module._load = function (request, parent, isMain) {
    check("cjs_load", request, parent?.filename);
    return origLoad.apply(this, arguments);
  };
}
`,
	"utf8",
);

// Stage physical managed Pi 1.8.0 release and let real `ensureSDK` patch + materialize `metis`.
const srcNodeModules = findPi18NodeModules();
const seedReleaseDir = path.join(dirs.managed, "releases", "1.8.0-seed");
fs.mkdirSync(path.join(seedReleaseDir, "node_modules"), { recursive: true });
fs.cpSync(srcNodeModules, path.join(seedReleaseDir, "node_modules"), { recursive: true, dereference: true });
fs.writeFileSync(
	path.join(dirs.managed, "managed-install.json"),
	JSON.stringify({ kind: "pi-managed-install", schemaVersion: 1, layout: "releases-v1" }, null, 2) + "\n",
);
fs.writeFileSync(path.join(dirs.managed, "current-version"), "1.8.0-seed\n", { mode: 0o600 });

const sdkResult = await ensureSDK({ managedRoot: dirs.managed });
assert.equal(sdkResult.status, "installed", "ensureSDK should install isolated managed Pi 1.8.0 + metis release");
assert.equal(sdkResult.patches, sdkPatchCount, `expected ${sdkPatchCount} SDK patches`);
const RELEASE_DIR = path.dirname(path.dirname(path.dirname(sdkResult.metisBin)));
const PI_BIN = path.join(RELEASE_DIR, "node_modules", ".bin", "pi");
const METIS_BIN = sdkResult.metisBin;
const METIS_PKG_DIR = path.join(RELEASE_DIR, "metis-pkg");
fs.mkdirSync(METIS_PKG_DIR, { recursive: true });
for (const item of METIS_COPY_ITEMS) {
	const src = path.join(REPO_ROOT, item);
	const dst = path.join(METIS_PKG_DIR, item);
	if (fs.lstatSync(src).isDirectory()) {
		fs.cpSync(src, dst, { recursive: true, dereference: true, filter: (f) => !EXCLUDED_DIRS.has(path.basename(f)) });
	} else {
		fs.cpSync(src, dst, { dereference: true });
	}
}
assertNoSymlinks(RELEASE_DIR);

// Queue-driven offline loopback OpenAI-compatible SSE mock server.
const toolCall = (id, name, args, index = 0) => ({
	index, id, type: "function", function: { name, arguments: JSON.stringify(args) },
});
const messageText = (msg) =>
	typeof msg?.content === "string" ? msg.content : (msg?.content ?? []).map((p) => p?.text ?? "").join("\n");
let lastRequest;
const responses = [];
const unexpectedRequests = [];
const lastUserText = () => messageText(lastRequest?.messages?.findLast((m) => m?.role === "user"));
const server = http.createServer((req, res) => {
	if (req.method === "GET" && req.url?.startsWith("/v1/models")) {
		res.writeHead(200, { "content-type": "application/json" });
		res.end(JSON.stringify({
			object: "list",
			data: [
				{ id: "metis-mock-model", object: "model" },
				{ id: "metis-mock-model-alt", object: "model" },
			],
		}));
		return;
	}
	if (req.method !== "POST" || !req.url?.startsWith("/v1/chat/completions")) {
		res.writeHead(404).end("{}");
		return;
	}
	let body = "";
	req.on("data", (chunk) => { body += chunk; });
	req.on("end", async () => {
		let parsed = {};
		try { parsed = JSON.parse(body); } catch { /* ignore */ }
		lastRequest = parsed;
		const planned = responses.shift();
		if (!planned) {
			unexpectedRequests.push(parsed);
			res.writeHead(500, { "content-type": "application/json" });
			res.end(JSON.stringify({ error: { message: "Unexpected metis PTY provider request" } }));
			return;
		}
		let closed = false;
		res.on("close", () => { if (!res.writableEnded) closed = true; });
		res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
		const base = {
			id: "chatcmpl-metis-pty", object: "chat.completion.chunk", created: 1,
			model: parsed.model || "metis-mock-model",
		};
		const usage = {
			prompt_tokens: 1200, completion_tokens: 80, total_tokens: 1280,
			prompt_tokens_details: { cached_tokens: 1000 },
		};
		const send = (obj) => { if (!closed && !res.writableEnded) res.write(`data: ${JSON.stringify(obj)}\n\n`); };
		const chunk = (delta, finish_reason = null) => send({ ...base, choices: [{ index: 0, delta, finish_reason }] });
		const finish = (reason) => {
			if (closed || res.writableEnded) return;
			chunk({}, reason);
			send({ ...base, choices: [], usage });
			res.end("data: [DONE]\n\n");
		};
		const streamField = async (field, text, size, interval) => {
			for (let off = 0; off < text.length; off += size) {
				if (closed) return;
				if (interval > 0) await delay(interval);
				if (closed) return;
				chunk({ [field]: text.slice(off, off + size) });
			}
		};
		if (planned.reasoning) {
			await streamField("reasoning_content", planned.reasoning, planned.reasoningChunkSize ?? 64, 40);
		}
		if (planned.calls) {
			chunk({ role: "assistant", tool_calls: planned.calls });
			await delay(100);
			finish("tool_calls");
			return;
		}
		chunk({ role: "assistant", content: "" });
		const size = planned.chunkSize ?? (planned.streamed ? 4 : Math.max(1, planned.text.length));
		const interval = planned.intervalMs ?? (planned.streamed ? 80 : 0);
		await streamField("content", planned.text, size, interval);
		await delay(80);
		finish("stop");
	});
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const PORT = server.address().port;

const mockModelDef = (id, name) => ({
	id, name, reasoning: true, input: ["text"], contextWindow: 1_000_000, maxTokens: 8192,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	compat: { supportsDeveloperRole: false, supportsReasoningEffort: false, thinkingFormat: "deepseek" },
});
fs.writeFileSync(path.join(dirs.agent, "models.json"), JSON.stringify({
	providers: {
		"metis-mock": {
			name: "Metis Mock",
			baseUrl: `http://127.0.0.1:${PORT}/v1`,
			api: "openai-completions",
			apiKey: "metis-offline-dummy-key",
			models: [
				mockModelDef("metis-mock-model", "Metis Mock Model"),
				mockModelDef("metis-mock-model-alt", "Metis Mock Alt Model"),
			],
		},
	},
}, null, 2) + "\n");
fs.writeFileSync(path.join(dirs.agent, "settings.json"), JSON.stringify({
	defaultProvider: "metis-mock",
	defaultModel: "metis-mock-model",
	defaultThinkingLevel: "high",
	quietStartup: true,
	packages: [METIS_PKG_DIR],
	extensions: ["-builtin:tool-search"],
}, null, 2) + "\n");
fs.writeFileSync(path.join(dirs.agent, "metis-pi.toml"), [
	"[execution.ui]", 'backgroundShellPrevShortcut = "alt+u"', "",
	"[contextPrune]", "enabled = false", "opportunisticCompaction = false",
	"showPruneStatusLine = false", "showOccStatusLine = false", "",
	"[sessionRecall]", "backgroundIndex = false", "",
	"[mcp]", "enabled = true", "",
].join("\n"));

const TMUX_ENV = { PATH: "/usr/local/bin:/usr/bin:/bin", HOME: dirs.home, TMUX_TMPDIR: dirs.tmp };
const tmux = (args, opts = {}) => execFileSync("tmux", ["-L", SESSION, ...args], { env: TMUX_ENV, ...opts });
const capture = (styled = false) => {
	try {
		return tmux(["capture-pane", "-p", ...(styled ? ["-e"] : []), "-t", SESSION], { encoding: "utf8" });
	} catch {
		return "";
	}
};
const paneRows = (frame) => (frame.endsWith("\n") ? frame.slice(0, -1) : frame).split("\n");
const sendKeys = (keys) => tmux(["send-keys", "-t", SESSION, ...keys]);
const typeText = (text) => sendKeys(["-l", text]);
// Pause past PasteBurst's 120ms unbracketed-paste window before Enter so fast send-keys submits.
const submit = async (text) => {
	typeText(text);
	await delay(180);
	sendKeys(["Enter"]);
};
const hexBytes = (str) => [...Buffer.from(str, "utf8")].map((b) => b.toString(16).padStart(2, "0"));
const sendRaw = (seq) => sendKeys(["-H", ...hexBytes(seq)]);
const sgrMouse = (button, x, y, release = false) => `\x1b[<${button};${x};${y}${release ? "m" : "M"}`;
const wheelUp = (col, row1) => sendRaw(sgrMouse(64, col, row1, false));
const cellOf = (rowText, needle, offset = 0) => {
	const at = rowText.indexOf(needle);
	assert.ok(at >= 0, `expected ${JSON.stringify(needle)} in row ${JSON.stringify(rowText)}`);
	return displayWidth(rowText.slice(0, at + offset)) + 1;
};

const waitUntil = async (check, timeoutMs, label, intervalMs = 150) => {
	const start = Date.now();
	for (;;) {
		const frame = capture();
		const res = check(frame);
		if (res !== undefined) return res;
		if (Date.now() - start > timeoutMs) assert.fail(`timeout waiting for ${label}:\n${frame}`);
		await delay(intervalMs);
	}
};
const waitFor = (pattern, timeoutMs, label) =>
	waitUntil((f) => (pattern.test(f) ? f : undefined), timeoutMs, label);
const waitGone = (pattern, timeoutMs, label) =>
	waitUntil((f) => (!pattern.test(f) ? f : undefined), timeoutMs, `${label} to disappear`);
const waitForSink = async (timeoutMs = 10_000) => {
	const end = Date.now() + timeoutMs;
	while (Date.now() < end) {
		if (fs.existsSync(CLIPBOARD_SINK)) return fs.readFileSync(CLIPBOARD_SINK, "utf8");
		await delay(100);
	}
	assert.fail(`timeout waiting for METIS_CLIPBOARD_SINK (${CLIPBOARD_SINK})`);
};

const NODE_BIN_DIR = path.dirname(process.execPath);
const shellQuote = (v) => `'${String(v).replaceAll("'", "'\\''")}'`;
let sessionStarted = false;
function launchMetis(workspace, extraArgs = []) {
	if (sessionStarted) {
		try { tmux(["kill-session", "-t", SESSION], { stdio: "pipe" }); } catch { /* ignore */ }
	}
	tmux(["new-session", "-d", "-s", SESSION, "-x", "120", "-y", "35", "-c", workspace, "/bin/sh"]);
	tmux(["set-option", "-s", "exit-empty", "off"]);
	tmux(["set-option", "-g", "mouse", "on"]);
	tmux(["set-option", "-g", "extended-keys", "on"]);
	tmux(["set-option", "-g", "set-clipboard", "off"]);
	tmux(["set-option", "-g", "allow-passthrough", "off"]);
	sessionStarted = true;
	const envPairs = [
		`PATH=${NODE_BIN_DIR}:/usr/local/bin:/usr/bin:/bin`,
		"LC_ALL=C.UTF-8", "LANG=C.UTF-8", "TERM=xterm-256color", "COLORTERM=truecolor", "FORCE_COLOR=3",
		`HOME=${dirs.home}`, `XDG_CONFIG_HOME=${dirs.config}`, `XDG_CACHE_HOME=${dirs.cache}`,
		`XDG_DATA_HOME=${dirs.data}`, `XDG_STATE_HOME=${dirs.state}`, `XDG_RUNTIME_DIR=${dirs.runtime}`,
		`TMPDIR=${dirs.tmp}`, `TEMP=${dirs.tmp}`, `TMP=${dirs.tmp}`,
		`PI_CODING_AGENT_DIR=${dirs.agent}`, `PI_MANAGED_INSTALL_ROOT=${dirs.managed}`,
		"PI_OFFLINE=1", "PI_SKIP_VERSION_CHECK=1", "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null",
		`METIS_NODE_BIN=${process.execPath}`, `METIS_CLIPBOARD_SINK=${CLIPBOARD_SINK}`,
		`METIS_MODULE_AUDIT_LOG=${MODULE_AUDIT_LOG}`, `NODE_OPTIONS=--import=${MODULE_AUDIT_HOOK}`,
	];
	const cmd = [
		"env", "-i", ...envPairs.map(shellQuote),
		shellQuote(METIS_BIN), "--session-dir", shellQuote(dirs.sessions),
		...extraArgs.map(shellQuote),
	].join(" ");
	typeText(cmd);
	sendKeys(["Enter"]);
}

async function waitForMetisReady(label) {
	return waitUntil(
		(f) =>
			f.includes("metis-mock-model") && f.includes("Message Metis") &&
			!f.includes("[bootstrapping") && !f.includes("[connecting") && !f.includes("Trust project folder")
				? f : undefined,
		30_000,
		`${label} ready`,
	);
}

async function quitCleanly(method = "slash") {
	const panePid = Number(tmux(["display-message", "-p", "-t", SESSION, "#{pane_pid}"], { encoding: "utf8" }).trim());
	const beforePids = findRunRootPids(ROOT, new Set([panePid])).filter((p) => !p.cmdline.includes("tmux"));
	assert.ok(
		beforePids.some((p) => p.cmdline.includes("metis-tui-host.mjs")),
		`expected live metis-tui-host.mjs before exit (${method})`,
	);
	if (method === "double-ctrl-c") {
		sendKeys(["C-c"]);
		await waitFor(/Press Ctrl\+C again to exit/, 5_000, "double Ctrl+C warning");
		sendKeys(["C-c"]);
	} else {
		await submit("/quit");
	}
	const end = Date.now() + 15_000;
	while (Date.now() < end) {
		const live = beforePids.filter((p) => pidAlive(p.pid));
		if (live.length === 0) break;
		await delay(100);
	}
	const survivors = beforePids.filter((p) => pidAlive(p.pid));
	assert.deepEqual(survivors, [], `metis/host processes must exit cleanly (${method})`);
	const altOn = tmux(["display-message", "-p", "-t", SESSION, "#{alternate_on}"], { encoding: "utf8" }).trim();
	assert.equal(altOn, "0", `alt-screen must be exited after clean teardown (${method})`);
}

function readAuditEntries() {
	if (!fs.existsSync(MODULE_AUDIT_LOG)) return [];
	return fs.readFileSync(MODULE_AUDIT_LOG, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

function makeWorkspace(name) {
	const ws = path.join(ROOT, `ws-${name}`);
	fs.mkdirSync(ws, { recursive: true });
	return ws;
}

const summary = [];
try {
	if (selected.has("J1")) {
		const cleanEnv = {
			PATH: `${NODE_BIN_DIR}:/usr/bin:/bin`, HOME: dirs.home, METIS_NODE_BIN: process.execPath,
			PI_CODING_AGENT_DIR: dirs.agent, PI_OFFLINE: "1", PI_SKIP_VERSION_CHECK: "1",
		};
		const piVer = execFileSync(PI_BIN, ["--version"], { env: cleanEnv, encoding: "utf8" });
		assert.equal(piVer.trim(), sdkVersion, "classic pi --version must stay untouched");
		const metisVer = execFileSync(METIS_BIN, ["--version"], { env: cleanEnv, encoding: "utf8" });
		assert.equal(metisVer.trim(), sdkVersion, "metis --version must passthrough Pi version");
		assert.ok(!/\x1b/.test(metisVer), `metis --version must emit 0 ANSI bytes: ${JSON.stringify(metisVer)}`);

		// Untrusted project with a probe extension that writes a marker file only if trusted.
		const ws = makeWorkspace("J1");
		const gitEnv = { PATH: "/usr/bin:/bin", HOME: dirs.home, GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null" };
		execFileSync("git", ["-c", "init.defaultBranch=main", "init", "-q"], { cwd: ws, env: gitEnv });
		fs.writeFileSync(path.join(ws, "tracked.txt"), "alpha\nbeta\n");
		execFileSync("git", ["add", "-A"], { cwd: ws, env: gitEnv });
		execFileSync("git", ["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init"], { cwd: ws, env: gitEnv });

		const trustMarker = path.join(ROOT, "j1-project-ext-loaded");
		fs.mkdirSync(path.join(ws, ".pi", "extensions"), { recursive: true });
		fs.writeFileSync(path.join(ws, ".pi", "settings.json"), "{}\n");
		fs.writeFileSync(
			path.join(ws, ".pi", "extensions", "trust-probe.ts"),
			`import { writeFileSync } from "node:fs";
export default function trustProbe(pi) {
  pi.on("session_start", () => writeFileSync(${JSON.stringify(trustMarker)}, "trusted"));
}
`,
		);

		// 1a. Reject untrusted project fail-closed via Escape.
		launchMetis(ws);
		const trustModal = await waitFor(/Trust project folder/, 30_000, "J1 trust modal (reject)");
		assert.match(trustModal, /Untrusted project resources require explicit approval/);
		assert.match(trustModal, /1\. Trust/);
		sendKeys(["Escape"]);
		const rejected = await waitFor(/\[untrusted\]/, 30_000, "J1 untrusted footer badge");
		assert.doesNotMatch(rejected, /Trust project folder/, "trust modal dismissed after Esc");
		assert.ok(!fs.existsSync(trustMarker), "untrusted project extension must NOT execute after reject");
		await quitCleanly("slash");

		// 1b. Relaunch and explicitly approve trust via Enter (option 1: Trust).
		launchMetis(ws);
		await waitFor(/Trust project folder/, 30_000, "J1 trust modal (approve)");
		sendKeys(["Enter"]);
		const ready = await waitForMetisReady("J1 approved");
		assert.doesNotMatch(ready, /\[untrusted\]/, "approved workspace must not show [untrusted]");
		assert.ok(fs.existsSync(trustMarker), "approved project extension must load and execute");

		// Verify Codex header, composer, and footer layout.
		assert.match(ready, /Pi 1\.8\.0 · metis-pi 0\.25\.0/, "Codex header shows Pi + metis-pi versions");
		assert.match(ready, /metis-mock-model · high/, "header/footer show model and thinking level");
		assert.match(ready, /\(main\)/, "header shows git branch");
		assert.match(ready, /› Message Metis…/, "composer prompt and placeholder rendered");
		assert.match(ready, /ctx 0\/1\.0M · 0%/, "footer shows live context usage");
		assert.match(ready, /▶/, "footer shows location disclosure control");
		assert.ok(
			ready.indexOf("Message Metis…") < ready.lastIndexOf("metis-mock-model"),
			"footer must render below the composer",
		);

		const audit = readAuditEntries();
		assert.ok(audit.some((e) => e.kind === "host_boot"), "module audit hook must record host boot");
		const piTuiHits = audit.filter((e) => e.kind !== "host_boot");
		assert.deepEqual(piTuiHits, [], `Node host loaded forbidden pi-tui modules: ${JSON.stringify(piTuiHits)}`);
		await quitCleanly("slash");
		summary.push("J1(version+trust+chrome+0-pi-tui)");
	}

	if (selected.has("J2")) {
		const ws = makeWorkspace("J2");
		launchMetis(ws, ["--approve"]);
		await waitForMetisReady("J2");

		const bashLines = Array.from({ length: 8 }, (_, i) => `TOOL_LINE_0${i + 1}`).join("\\n");
		responses.push(
			{ calls: [toolCall("call_j2_bash", "bash", { command: `printf '${bashLines}\\n'` })] },
			{ text: "J2_STREAM_ACK_ALPHA J2_STREAM_ACK_OMEGA", streamed: true, chunkSize: 6, intervalMs: 50 },
			{ text: "J2_ABORT_PREFIX " + Array.from({ length: 50 }, (_, i) => `slow_${i}`).join(" "), streamed: true, chunkSize: 8, intervalMs: 220 },
			{ text: "J2_POST_ABORT_OK" },
		);

		await submit("run J2 tool check");
		const settled = await waitUntil(
			(f) => (f.includes("J2_STREAM_ACK_OMEGA") && !f.includes("esc to interrupt") ? f : undefined),
			30_000,
			"J2 tool turn settle",
		);
		const toolMsg = lastRequest.messages.find((m) => m.role === "tool" && m.tool_call_id === "call_j2_bash");
		assert.equal(lastUserText(), "run J2 tool check");
		assert.ok(messageText(toolMsg).includes("TOOL_LINE_01") && messageText(toolMsg).includes("TOOL_LINE_08"));
		assert.match(settled, /↑/, "footer updates input usage");
		assert.match(settled, /↓/, "footer updates output usage");
		assert.match(settled, /tok\/s/, "footer updates output speed");
		assert.match(settled, /metis-mock-model/, "footer retains active model");

		// Tool card starts collapsed (last 5 lines visible, first 3 lines hidden behind Ctrl+O hint).
		assert.match(settled, /… 3 earlier lines \(Ctrl\+O to expand\)/, "tool card starts collapsed");
		assert.ok(!settled.includes("TOOL_LINE_01"), "collapsed tool card hides earlier lines");
		sendKeys(["C-o"]);
		const expanded = await waitFor(/Tool outputs expanded/, 8_000, "J2 Ctrl+O expand");
		assert.ok(expanded.includes("TOOL_LINE_01"), "Ctrl+O expands hidden tool output lines");
		sendKeys(["C-o"]);
		const recollapsed = await waitFor(/Tool outputs collapsed/, 8_000, "J2 Ctrl+O collapse");
		assert.ok(!recollapsed.includes("TOOL_LINE_01"), "second Ctrl+O collapses tool output again");

		// Mid-stream Esc abort returns cleanly to idle and allows follow-up prompts.
		await submit("start slow J2 stream");
		await waitUntil(
			(f) => (f.includes("J2_ABORT_PREFIX") && f.includes("esc to interrupt") ? f : undefined),
			15_000,
			"J2 live streaming before Esc",
		);
		sendKeys(["Escape"]);
		await waitUntil(
			(f) => (!f.includes("esc to interrupt") && !f.includes("Stopping run") ? f : undefined),
			15_000,
			"J2 clean settle after Esc abort",
		);
		await submit("verify responsive after abort");
		await waitFor(/J2_POST_ABORT_OK/, 20_000, "J2 post-abort prompt");
		assert.equal(lastUserText(), "verify responsive after abort");
		await quitCleanly("slash");
		summary.push("J2(stream+tool+usage+Ctrl+O+Esc)");
	}

	if (selected.has("J3")) {
		const ws = makeWorkspace("J3");
		launchMetis(ws, ["--approve"]);
		await waitForMetisReady("J3");

		const scrollFiller = Array.from({ length: 34 }, (_, i) => `SCROLL_LINE_${String(i).padStart(2, "0")}`).join("\n\n");
		responses.push(
			{
				reasoning: "THINK_HEAD_ALPHA\nTHINK_MID_BETA\nTHINK_TAIL_GAMMA",
				text: "J3_THINK_REPLY_OK",
			},
			{ text: `SEARCH_NEEDLE_77\n\n${scrollFiller}\n\nSCROLL_TAIL_BOTTOM` },
		);

		await submit("check J3 thinking");
		const thinkSettled = await waitUntil(
			(f) => (f.includes("J3_THINK_REPLY_OK") && !f.includes("esc to interrupt") ? f : undefined),
			25_000,
			"J3 thinking reply",
		);
		assert.match(thinkSettled, /▸ Thinking.*Ctrl\+T to peek/, "collapsed thinking summary rendered");
		assert.ok(!thinkSettled.includes("THINK_HEAD_ALPHA") && !thinkSettled.includes("THINK_TAIL_GAMMA"),
			"thinking starts hidden");
		sendKeys(["C-t"]);
		const peek = await waitFor(/Thinking peek \(last lines\)/, 8_000, "J3 Ctrl+T peek");
		assert.ok(peek.includes("THINK_HEAD_ALPHA") && peek.includes("THINK_MID_BETA"),
			"peek mode shows 2-line thinking preview");
		assert.ok(!peek.includes("THINK_TAIL_GAMMA"), "peek mode clips lines beyond peek window");
		sendKeys(["C-t"]);
		const fullThink = await waitFor(/Thinking expanded/, 8_000, "J3 Ctrl+T expanded");
		assert.ok(fullThink.includes("THINK_HEAD_ALPHA") && fullThink.includes("THINK_TAIL_GAMMA"),
			"expanded mode shows full thinking block");
		sendKeys(["C-t"]);
		const hiddenAgain = await waitFor(/Thinking hidden/, 8_000, "J3 Ctrl+T hidden");
		assert.ok(!hiddenAgain.includes("THINK_HEAD_ALPHA") && !hiddenAgain.includes("THINK_TAIL_GAMMA"),
			"hidden mode collapses thinking again");

		// Long scrollback -> SGR wheel up -> Ctrl+Shift+F search overlay.
		await submit("check J3 scroll and search");
		const atTail = await waitUntil(
			(f) => (f.includes("SCROLL_TAIL_BOTTOM") && !f.includes("esc to interrupt") ? f : undefined),
			25_000,
			"J3 long reply at tail",
		);
		assert.ok(!atTail.includes("SEARCH_NEEDLE_77"), "top needle starts scrolled above viewport");
		const beforeRows = paneRows(atTail).slice(0, 20).join("\n");
		for (let i = 0; i < 6; i++) {
			wheelUp(40, 10);
			await delay(40);
		}
		const scrolled = await waitUntil(
			(f) => {
				const top = paneRows(f).slice(0, 20).join("\n");
				return top !== beforeRows && !f.includes("SCROLL_TAIL_BOTTOM") ? f : undefined;
			},
			8_000,
			"J3 wheel-up disengages follow_tail",
		);
		assert.ok(scrolled.includes("SCROLL_LINE_"), "wheel-up reveals older transcript rows");

		// Open search overlay via CSI-u Ctrl+Shift+F and jump to SEARCH_NEEDLE_77.
		sendRaw("\x1b[102;6u");
		await waitFor(/Find:/, 5_000, "J3 search overlay open");
		typeText("SEARCH_NEEDLE_77");
		const matched = await waitUntil(
			(f) => (f.includes("Find: SEARCH_NEEDLE_77") && f.includes("1/1") ? f : undefined),
			8_000,
			"J3 search match 1/1",
		);
		assert.ok(matched.includes("SCROLL_LINE_00"), "search jumps viewport to matched entry");
		sendKeys(["Escape"]);
		await waitGone(/Find: SEARCH_NEEDLE_77/, 5_000, "J3 search overlay close");
		await quitCleanly("double-ctrl-c");
		summary.push("J3(Ctrl+T+wheel+Ctrl+Shift+F+2xCtrl+C)");
	}

	if (selected.has("J4")) {
		const ws = makeWorkspace("J4");
		launchMetis(ws, ["--approve"]);
		await waitForMetisReady("J4");

		// Single long logical paragraph (>140 display cols) that genuinely soft-wraps across 2+ rows at 120 cols.
		const selectReply =
			"COPY_BEGIN_MARK 这一段很长的中文回答会在终端宽度下软折行显示成多个屏幕行，复制时应当保持为一行逻辑文本，" +
			"不添加多余的换行或空格。 copy alpha beta gamma delta epsilon zeta COPY_END_MARK";
		responses.push(
			{ calls: [toolCall("call_j4_bash", "bash", { command: "echo J4_CARD_BORDER_GUARD" })] },
			{ text: selectReply },
			{ text: "J4_DRAFT_SUBMITTED_OK" },
		);

		await submit("prepare J4 copy reply");
		const readyCopy = await waitUntil(
			(f) => (f.includes("COPY_END_MARK") && !f.includes("esc to interrupt") ? f : undefined),
			25_000,
			"J4 selectable reply settled",
		);

		// Keep an unsent draft in the composer while copying.
		typeText("DRAFT_MUST_STAY");
		await waitFor(/DRAFT_MUST_STAY/, 5_000, "J4 draft in composer");
		const rows = paneRows(capture());
		const beginRow = rows.findIndex((r) => r.includes("COPY_BEGIN_MARK"));
		const endRow = rows.findIndex((r) => r.includes("COPY_END_MARK"));
		assert.ok(beginRow >= 0 && endRow > beginRow, `expected COPY_BEGIN/END markers visible:\n${rows.join("\n")}`);
		const startX = cellOf(rows[beginRow], "COPY_BEGIN_MARK", 0);
		const endX = cellOf(rows[endRow], "COPY_END_MARK", "COPY_END_MARK".length);

		fs.rmSync(CLIPBOARD_SINK, { force: true });
		sendRaw(sgrMouse(0, startX, beginRow + 1, false));
		sendRaw(sgrMouse(32, endX, endRow + 1, false));
		sendRaw(sgrMouse(0, endX, endRow + 1, true));
		await delay(150);
		sendKeys(["C-c"]);

		const draggedText = await waitForSink(8_000);
		assert.equal(draggedText, selectReply, "mouse selection + Ctrl+C must write exact logical text without borders");
		assert.ok(!/[│─█╭╮╰╯]/.test(draggedText), "copied text must have zero border/scrollbar leakage");
		assert.ok(capture().includes("DRAFT_MUST_STAY"), "Ctrl+C selection copy must preserve composer draft");

		// Also verify Ctrl+X copies latest assistant message cleanly while preserving draft.
		fs.rmSync(CLIPBOARD_SINK, { force: true });
		sendKeys(["C-x"]);
		const ctrlXText = await waitForSink(8_000);
		assert.equal(ctrlXText, selectReply, "Ctrl+X must write exact logical assistant message to sink");
		assert.ok(capture().includes("DRAFT_MUST_STAY"), "Ctrl+X copy must preserve composer draft");

		// Submit the preserved draft to prove composer stayed intact.
		await delay(180);
		sendKeys(["Enter"]);
		await waitFor(/J4_DRAFT_SUBMITTED_OK/, 20_000, "J4 preserved draft submitted");
		assert.equal(lastUserText(), "DRAFT_MUST_STAY", "preserved draft submitted verbatim");
		assert.ok(readyCopy.length > 0);
		await quitCleanly("slash");
		summary.push("J4(drag+Ctrl+C+Ctrl+X+sink+draft)");
	}

	if (selected.has("J5")) {
		const ws = makeWorkspace("J5");
		launchMetis(ws, ["--approve"]);
		await waitForMetisReady("J5");

		// 1. /model selector populated from real Pi 1.8.0 ModelRuntime & switches model.
		await submit("/model");
		const modelModal = await waitUntil(
			(f) => (f.includes("Select Model") && f.includes("metis-mock-model-alt") ? f : undefined),
			10_000,
			"J5 /model selector populated",
		);
		assert.match(modelModal, /2\/2 models/, "/model must list both configured mock models");
		sendKeys(["Down"]);
		await delay(100);
		sendKeys(["Enter"]);
		await waitGone(/Select Model/, 5_000, "J5 /model selector close");
		await waitFor(/metis-mock-model-alt/, 10_000, "J5 footer updates to selected model");

		// 2. /mcp native panel opens & closes cleanly (with zero control-op error toast).
		await submit("/mcp");
		const mcpModal = await waitFor(/MCP Servers \(\/mcp\)/, 8_000, "J5 /mcp panel open");
		assert.ok(!mcpModal.includes("Unsupported native-host"), `/mcp emitted host error:\n${mcpModal}`);
		sendKeys(["Escape"]);
		await waitGone(/MCP Servers \(\/mcp\)/, 5_000, "J5 /mcp panel close");
		await delay(250);
		const afterMcp = capture();
		assert.ok(!afterMcp.includes("Unsupported native-host"), `/mcp close emitted host error:\n${afterMcp}`);

		// 3. Native ask_user_question QuestionnaireModal triggered via deferred tool_search + tool call.
		responses.push(
			{
				calls: [toolCall("call_j5_search", "tool_search", {
					action: "describe",
					name: "ask_user_question",
				})],
			},
			{
				calls: [toolCall("call_j5_ask", "ask_user_question", {
					questions: [{
						question: "Choose verification lane?",
						header: "Lane",
						options: [
							{ label: "Rust TUI", description: "Standalone native binary" },
							{ label: "Classic Pi", description: "Legacy JS TUI" },
						],
						multiSelect: false,
					}],
				})],
			},
			{ text: "J5_QUESTION_SETTLED_OK" },
		);
		await submit("ask me a J5 question");
		await waitFor(/Choose verification lane\?/, 20_000, "J5 ask_user_question modal");
		sendKeys(["Enter"]);
		await waitFor(/J5_QUESTION_SETTLED_OK/, 20_000, "J5 questionnaire turn settled");
		const askToolMsg = lastRequest.messages.find((m) => m.role === "tool" && m.tool_call_id === "call_j5_ask");
		assert.ok(messageText(askToolMsg).includes("Rust TUI"), "provider received selected questionnaire option");

		// 4. /btw native panel opens & closes cleanly without Unsupported native-host error.
		await submit("/btw");
		const btwModal = await waitFor(/BTW side chat/, 8_000, "J5 /btw panel open");
		assert.match(btwModal, /\[read-only\]/, "/btw panel renders access toggle");
		assert.ok(!btwModal.includes("Unsupported native-host"), `/btw open emitted host error:\n${btwModal}`);
		sendKeys(["Escape"]);
		await waitGone(/BTW side chat/, 5_000, "J5 /btw panel close");
		await delay(250);
		const afterBtw = capture();
		assert.ok(!afterBtw.includes("Unsupported native-host"), `/btw close emitted host error:\n${afterBtw}`);

		// 4. Clean teardown via /quit: both metis + metis-tui-host.mjs exit & alt-screen restored.
		const hostProcs = findRunRootPids(ROOT).filter((p) => p.cmdline.includes("metis-tui-host.mjs"));
		assert.ok(hostProcs.length >= 1, "expected live metis-tui-host.mjs process before /quit");
		await quitCleanly("slash");
		typeText("echo METIS_TEARDOWN_OK");
		sendKeys(["Enter"]);
		await waitFor(/METIS_TEARDOWN_OK/, 5_000, "shell usable after terminal restoration");
		summary.push("J5(/model+/mcp+/btw+ask_user_question+teardown)");
	}

	assert.equal(responses.length, 0, "all planned mock responses must be consumed");
	assert.deepEqual(unexpectedRequests, [], "no unexpected provider requests allowed");
	const finalAudit = readAuditEntries();
	const finalViolations = finalAudit.filter((e) => e.kind !== "host_boot");
	assert.deepEqual(finalViolations, [], `zero pi-tui imports across all journeys: ${JSON.stringify(finalViolations)}`);
	console.log(`PASS: ${summary.join(", ")}`);
} finally {
	try { tmux(["kill-server"], { stdio: "pipe" }); } catch { /* ignore */ }
	server.close();
	await delay(200);
	for (const proc of findRunRootPids(ROOT)) {
		try { process.kill(proc.pid, "SIGTERM"); } catch { /* ignore */ }
	}
	await delay(200);
	for (const proc of findRunRootPids(ROOT)) {
		try { process.kill(proc.pid, "SIGKILL"); } catch { /* ignore */ }
	}
	fs.rmSync(ROOT, { recursive: true, force: true });
}
