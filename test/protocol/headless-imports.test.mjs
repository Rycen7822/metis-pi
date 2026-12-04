import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { sdkPatchCount, sdkUpstreamCommit, sdkVersion } from "../../src/pi-sdk/artifact.mjs";
import { encodeJsonLine, WireStreamDecoder } from "../../src/tui-host/entry.ts";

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

test("all 32 Pi 1.8.0 patches replay cleanly on pinned upstream source with zero headless pi-tui imports", (t) => {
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
	const archivePath = path.join(tempRoot, "pi-1.8.0.tar");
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
