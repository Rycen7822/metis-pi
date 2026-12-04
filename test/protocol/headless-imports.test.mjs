import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { sdkPatchCount, sdkUpstreamCommit, sdkVersion } from "../../src/pi-sdk/artifact.mjs";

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
