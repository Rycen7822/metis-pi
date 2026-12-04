#!/usr/bin/env node
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const PINNED_COMMIT = "867444aa64f64a5dd69efe74a620530fa5fd37ea";
const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, "..", "..");
const basePatchDir = path.join(repoRoot, "sdk-patches", "pi-1.8.0");
const nextPatchDir = scriptDir;

function resolvePiReferenceRepo() {
	if (process.argv[2]) return path.resolve(process.argv[2]);
	const localRef = path.join(repoRoot, "references", "pi");
	if (existsSync(path.join(localRef, ".git"))) return localRef;
	// Support running inside a git worktree whose main checkout owns references/pi.
	try {
		const commonDir = execFileSync("git", ["-C", repoRoot, "rev-parse", "--git-common-dir"], {
			encoding: "utf8",
		}).trim();
		const mainRoot = path.resolve(repoRoot, commonDir, "..");
		const mainRef = path.join(mainRoot, "references", "pi");
		if (existsSync(path.join(mainRef, ".git"))) return mainRef;
	} catch {
		// Fall through to explicit error below.
	}
	throw new Error("Could not locate references/pi; pass its path as argv[2]");
}

function listPatches(dir) {
	return readdirSync(dir)
		.filter((name) => name.endsWith(".patch"))
		.sort()
		.map((name) => path.join(dir, name));
}

function assertZeroStaticPiTuiImports(codingAgentSrcRoot, entryRelPaths) {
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
				violations.push([...chain, path.relative(codingAgentSrcRoot, file), spec].join(" -> "));
				continue;
			}
			if (spec.startsWith(".")) {
				walk(path.resolve(path.dirname(file), spec), [...chain, path.relative(codingAgentSrcRoot, file)]);
			}
		}
	}

	for (const rel of entryRelPaths) {
		walk(path.join(codingAgentSrcRoot, rel), []);
	}
	assert.deepEqual(
		violations,
		[],
		`Headless Pi entry points must have zero static pi-tui/interactive imports:\n${violations.join("\n")}`,
	);
	return visited.size;
}

const piRepo = resolvePiReferenceRepo();
const resolvedCommit = execFileSync("git", ["-C", piRepo, "rev-parse", `${PINNED_COMMIT}^{commit}`], {
	encoding: "utf8",
}).trim();
assert.equal(resolvedCommit, PINNED_COMMIT, "Pinned Pi v1.8.0 commit must exist in references/pi");

const basePatches = listPatches(basePatchDir);
const nextPatches = listPatches(nextPatchDir);
assert.equal(basePatches.length, 29, `Expected 29 base patches in ${basePatchDir}, found ${basePatches.length}`);
assert.equal(nextPatches.length, 3, `Expected 3 native-host patches in ${nextPatchDir}, found ${nextPatches.length}`);

const tempRoot = mkdtempSync(path.join(os.tmpdir(), "metis-pi-native-host-verify-"));
const archivePath = path.join(tempRoot, "pi-1.8.0.tar");
const checkoutDir = path.join(tempRoot, "src");
try {
	mkdirSync(checkoutDir, { recursive: true });
	execFileSync("git", ["-C", piRepo, "archive", `--output=${archivePath}`, PINNED_COMMIT]);
	execFileSync("tar", ["-xf", archivePath, "-C", checkoutDir]);
	execFileSync("git", ["init", "-q", checkoutDir]);

	for (const patch of [...basePatches, ...nextPatches]) {
		execFileSync("git", ["-C", checkoutDir, "apply", "--check", patch], { stdio: "pipe" });
		execFileSync("git", ["-C", checkoutDir, "apply", patch], { stdio: "pipe" });
	}

	const visited = assertZeroStaticPiTuiImports(path.join(checkoutDir, "packages", "coding-agent", "src"), [
		"headless.ts",
		"modes/native-host/index.ts",
		"migrations.ts",
		"extensions/index.ts",
	]);
	console.log(
		`OK: ${PINNED_COMMIT.slice(0, 12)} + ${basePatches.length} base patches + ${nextPatches.length} native-host patches ` +
			`applied cleanly (${visited} headless files audited, 0 pi-tui/interactive imports)`,
	);
} finally {
	rmSync(tempRoot, { recursive: true, force: true });
}
