import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { cp, lstat, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import * as tar from "tar";
import { buildInstallBundles } from "../../src/pi-sdk/build-install-bundles.mjs";
import {
	hasBundledJs,
	hasPlatformNativeAssets,
	hydrateReleaseAssets,
	parseSha256Sums,
	resolveNativeChannel,
	resolveReleaseBaseUrl,
} from "../../src/pi-sdk/hydrate-release-assets.mjs";
import { buildLocalNativeGroups, selectChangedGroups } from "../../src/pi-sdk/local-native-build.mjs";
import { buildNativeManifest } from "../../scripts/native-release-manifest.mjs";
import { nativeExeName, nativePlatformKey } from "../../src/native-bin/resolve.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const VERSION = "1.1.1";
const PLATFORM_KEY = nativePlatformKey(process.platform, process.arch) ?? "linux-x64";
const PLATFORM = PLATFORM_KEY.startsWith("win32") ? "win32" : "linux";
const ARCH = "x64";
const METIS_BIN = nativeExeName("metis", PLATFORM);

const sha256 = (buf) => createHash("sha256").update(buf).digest("hex");

async function makeTempDir(t, prefix) {
	const work = path.join(root, ".work");
	await mkdir(work, { recursive: true });
	const dir = await mkdtemp(path.join(work, prefix));
	t.after(() => rm(dir, { recursive: true, force: true }));
	return dir;
}

async function createTarball(dir, archiveName, entries) {
	const stage = path.join(dir, `stage-${archiveName.replace(/[^a-z0-9]/gi, "_")}`);
	await mkdir(stage, { recursive: true });
	const topEntries = new Set();
	for (const [rel, spec] of Object.entries(entries)) {
		const full = path.join(stage, rel);
		await mkdir(path.dirname(full), { recursive: true });
		if (spec && typeof spec === "object" && spec.symlink) {
			await symlink(spec.symlink, full);
		} else {
			await writeFile(full, spec);
		}
		topEntries.add(rel.split("/")[0]);
	}
	const outPath = path.join(dir, archiveName);
	await tar.c({ file: outPath, cwd: stage, gzip: true, portable: true }, [...topEntries]);
	return await readFile(outPath);
}

async function createMockReleaseServer(t, assets) {
	const hits = [];
	const server = createServer((req, res) => {
		const name = (req.url ?? "/").replace(/^\/+/, "");
		hits.push(name);
		const body = assets.get(name);
		if (!body) {
			res.writeHead(404);
			res.end("not found");
			return;
		}
		res.writeHead(200, { "content-type": name === "SHA256SUMS" ? "text/plain" : "application/gzip" });
		res.end(body);
	});
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	t.after(() => new Promise((resolve) => server.close(resolve)));
	const { port } = server.address();
	return { baseUrl: `http://127.0.0.1:${port}`, hits };
}

async function makeBareCheckout(dir) {
	const pkgRoot = path.join(dir, "repo");
	await mkdir(path.join(pkgRoot, "src/pi-sdk"), { recursive: true });
	await mkdir(path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`), { recursive: true });
	await writeFile(
		path.join(pkgRoot, "package.json"),
		JSON.stringify({ name: "@rycen7822/metis-pi", version: VERSION, repository: { url: "git+https://github.com/Rycen7822/metis-pi.git" } }),
	);
	await writeFile(
		path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`, "package.json"),
		JSON.stringify({ name: `@rycen7822/metis-native-${PLATFORM_KEY}`, version: VERSION }),
	);
	return pkgRoot;
}

const NATIVE_ENTRIES = {
	[`package/bin/${METIS_BIN}`]: "#!/bin/sh\necho metis\n",
	"package/manifest.json": JSON.stringify({ binaries: { [METIS_BIN]: { bytes: 21, sha256: "0".repeat(64) } } }),
	"package/THIRD_PARTY_NOTICES.txt": "MIT\n",
	"package/package.json": JSON.stringify({ name: `@rycen7822/metis-native-${PLATFORM_KEY}`, version: VERSION }),
};

test("hydrates missing platform native binaries, caches verified tarballs, and skips network when present or offline-cached", async (t) => {
	const dir = await makeTempDir(t, "hydrate-ok-");
	const pkgRoot = await makeBareCheckout(dir);
	const cacheDir = path.join(dir, "cache");
	const nativeName = `rycen7822-metis-native-${PLATFORM_KEY}-${VERSION}.tgz`;
	const nativeBuf = await createTarball(dir, nativeName, NATIVE_ENTRIES);
	const sums = `${sha256(nativeBuf)}  ${nativeName}\n`;
	const server = await createMockReleaseServer(t, new Map([
		["SHA256SUMS", Buffer.from(sums)],
		[nativeName, nativeBuf],
	]));

	assert.equal(await hasPlatformNativeAssets(pkgRoot, { platform: PLATFORM, arch: ARCH }), false);

	const first = await hydrateReleaseAssets({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		cacheDir,
		baseUrl: server.baseUrl,
		env: {},
		logger: { log() {} },
	});
	assert.equal(first.status, "hydrated");
	assert.deepEqual(first.hydrated, [`native:${PLATFORM_KEY}`]);
	assert.deepEqual(first.fromCache, []);
	assert.equal(await hasPlatformNativeAssets(pkgRoot, { platform: PLATFORM, arch: ARCH }), true);
	if (process.platform !== "win32" && PLATFORM !== "win32") {
		const binStat = await lstat(path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`, "bin", METIS_BIN));
		assert.notEqual(binStat.mode & 0o111, 0, "native binary must be executable on POSIX");
	}

	// Already hydrated: zero network calls.
	const hitsBefore = server.hits.length;
	const second = await hydrateReleaseAssets({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		cacheDir,
		baseUrl: server.baseUrl,
		env: {},
		logger: { log() {} },
	});
	assert.equal(second.status, "present");
	assert.equal(server.hits.length, hitsBefore);

	// Re-hydrate from cache offline after wiping native bin/.
	await rm(path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`, "bin"), { recursive: true, force: true });
	const third = await hydrateReleaseAssets({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		cacheDir,
		baseUrl: server.baseUrl,
		env: { PI_OFFLINE: "1" },
		logger: { log() {} },
	});
	assert.equal(third.status, "hydrated");
	assert.deepEqual(third.fromCache, [`native:${PLATFORM_KEY}`]);
	assert.equal(server.hits.length, hitsBefore, "offline cached re-hydration must not touch network");
});

test("rejects SHA-256 mismatch, symlinks in native archives, unsafe URLs, and uncached offline mode", async (t) => {
	const dir = await makeTempDir(t, "hydrate-sec-");
	const pkgRoot = await makeBareCheckout(dir);
	const cacheDir = path.join(dir, "cache");
	const nativeName = `rycen7822-metis-native-${PLATFORM_KEY}-${VERSION}.tgz`;
	const nativeBuf = await createTarball(dir, nativeName, NATIVE_ENTRIES);
	const badSums = `${"0".repeat(64)}  ${nativeName}\n`;
	const server = await createMockReleaseServer(t, new Map([
		["SHA256SUMS", Buffer.from(badSums)],
		[nativeName, nativeBuf],
	]));

	await assert.rejects(
		hydrateReleaseAssets({
			packageRoot: pkgRoot,
			platform: PLATFORM,
			arch: ARCH,
			cacheDir,
			baseUrl: server.baseUrl,
			env: {},
			logger: { log() {} },
		}),
		/SHA-256 mismatch/,
	);
	assert.equal(await hasPlatformNativeAssets(pkgRoot, { platform: PLATFORM, arch: ARCH }), false);

	if (process.platform !== "win32") {
		const symlinkBuf = await createTarball(dir, "symlink-native.tgz", {
			...NATIVE_ENTRIES,
			"package/bin/evil-link": { symlink: "/etc/passwd" },
		});
		const symlinkServer = await createMockReleaseServer(t, new Map([
			["SHA256SUMS", Buffer.from(`${sha256(symlinkBuf)}  ${nativeName}\n`)],
			[nativeName, symlinkBuf],
		]));
		await assert.rejects(
			hydrateReleaseAssets({
				packageRoot: pkgRoot,
				platform: PLATFORM,
				arch: ARCH,
				cacheDir: path.join(dir, "cache-symlink"),
				baseUrl: symlinkServer.baseUrl,
				env: {},
				logger: { log() {} },
			}),
			/Disallowed archive entry type/,
		);
		assert.equal(await hasPlatformNativeAssets(pkgRoot, { platform: PLATFORM, arch: ARCH }), false);
	}

	await assert.rejects(
		hydrateReleaseAssets({
			packageRoot: pkgRoot,
			platform: PLATFORM,
			arch: ARCH,
			cacheDir: path.join(dir, "empty-cache"),
			baseUrl: server.baseUrl,
			env: { PI_OFFLINE: "1" },
			logger: { log() {} },
		}),
		/PI_OFFLINE/,
	);

	assert.throws(
		() => resolveReleaseBaseUrl({
			packageJson: { version: VERSION },
			env: { METIS_RELEASE_BASE_URL: "http://example.com/release" },
		}),
		/Unsupported release asset URL scheme/,
	);
	assert.throws(() => parseSha256Sums("not-a-hash  file.tgz\n"), /Invalid SHA256SUMS/);
});

async function makeGitCheckout(dir) {
	const pkgRoot = await makeBareCheckout(dir);
	await mkdir(path.join(pkgRoot, "scripts"), { recursive: true });
	await writeFile(path.join(pkgRoot, "scripts/build-native-package.mjs"), "// git checkout marker\n");
	await mkdir(path.join(pkgRoot, "native/tui/src"), { recursive: true });
	await writeFile(path.join(pkgRoot, "native/tui/src/main.rs"), "fn main() {}\n");
	return pkgRoot;
}

// Serves the same metis-native.json the CI publish job writes, so the writer/reader contract stays covered.
async function publishRollingRelease(pkgRoot, releaseDir, archiveName, body) {
	await rm(releaseDir, { recursive: true, force: true });
	await mkdir(releaseDir, { recursive: true });
	for (const key of ["linux-x64", "win32-x64"]) {
		await writeFile(path.join(releaseDir, archiveName.replace(PLATFORM_KEY, key)), body);
	}
	return JSON.stringify(buildNativeManifest({ root: pkgRoot, dir: releaseDir, commit: "0123456789ab" }));
}

test("rolling native-main installs source-matched binaries, switches on manifest updates, and keeps local on failures", async (t) => {
	const dir = await makeTempDir(t, "hydrate-rolling-");
	const pkgRoot = await makeGitCheckout(dir);
	assert.equal(resolveNativeChannel({ packageRoot: pkgRoot, env: {} }), "main");
	assert.equal(resolveNativeChannel({ packageRoot: dir, env: {} }), "release");
	assert.equal(
		resolveReleaseBaseUrl({ packageJson: { version: VERSION }, channel: "main", env: {} }),
		"https://github.com/Rycen7822/metis-pi/releases/download/native-main",
	);

	const cacheDir = path.join(dir, "cache");
	const nameV1 = `rycen7822-metis-native-${PLATFORM_KEY}-main-aaaaaaaaaaaa.tgz`;
	const nameV2 = `rycen7822-metis-native-${PLATFORM_KEY}-main-bbbbbbbbbbbb.tgz`;
	const bufV1 = await createTarball(dir, "rolling-v1.tgz", { ...NATIVE_ENTRIES, [`package/bin/${METIS_BIN}`]: "echo metis-v1\n" });
	const bufV2 = await createTarball(dir, "rolling-v2.tgz", { ...NATIVE_ENTRIES, [`package/bin/${METIS_BIN}`]: "echo metis-v2\n" });
	const assets = new Map();
	let manifestStatus = 200;
	const server = createServer((req, res) => {
		const name = (req.url ?? "/").replace(/^\/+/, "");
		const body = name === "metis-native.json" && manifestStatus !== 200 ? undefined : assets.get(name);
		res.writeHead(body ? 200 : name === "metis-native.json" ? manifestStatus : 404);
		res.end(body ?? "unavailable");
	});
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	t.after(() => new Promise((resolve) => server.close(resolve)));
	const baseUrl = `http://127.0.0.1:${server.address().port}`;
	const binPath = path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`, "bin", METIS_BIN);
	const warnings = [];
	const run = () => hydrateReleaseAssets({
		packageRoot: pkgRoot, platform: PLATFORM, arch: ARCH, cacheDir, baseUrl, channel: "main", env: {},
		logger: { log() {}, warn: (message) => warnings.push(message) },
	});

	assets.set("metis-native.json", await publishRollingRelease(pkgRoot, path.join(dir, "rel"), nameV1, bufV1));
	assets.set(nameV1, bufV1);
	const first = await run();
	assert.equal(first.status, "hydrated");
	assert.equal(first.channel, "main");
	assert.match(await readFile(binPath, "utf8"), /metis-v1/);
	assert.equal((await run()).status, "present", "unchanged manifest must not re-download");

	// Pointer switch to a uniquely named v2 archive re-hydrates and prunes the superseded cached archive.
	assets.set("metis-native.json", await publishRollingRelease(pkgRoot, path.join(dir, "rel"), nameV2, bufV2));
	assets.set(nameV2, bufV2);
	assert.equal((await run()).status, "hydrated");
	assert.match(await readFile(binPath, "utf8"), /metis-v2/);
	assert.equal(existsSync(path.join(cacheDir, "native-main", nameV1)), false);

	// Manifest unavailable, or manifest ahead of a not-yet-uploaded archive: keep working local binaries.
	manifestStatus = 500;
	assert.equal((await run()).status, "present");
	manifestStatus = 200;
	assets.set("metis-native.json", await publishRollingRelease(pkgRoot, path.join(dir, "rel"), nameV1, bufV1));
	assets.delete(nameV1);
	assert.equal((await run()).status, "present");
	assert.match(warnings.at(-1), /unable to download native-main/);
	assert.match(await readFile(binPath, "utf8"), /metis-v2/);

	// Corrupt replacement archive (manifest lists missing binary): rollback restores both bin/ and manifest.json intact.
	const manifestPath = path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`, "manifest.json");
	const manifestBefore = await readFile(manifestPath, "utf8");
	const nameBad = `rycen7822-metis-native-${PLATFORM_KEY}-main-cccccccccccc.tgz`;
	const bufBad = await createTarball(dir, "rolling-bad.tgz", {
		...NATIVE_ENTRIES,
		[`package/bin/${METIS_BIN}`]: "echo metis-broken\n",
		"package/manifest.json": JSON.stringify({ binaries: { [METIS_BIN]: {}, missing_bin: {} } }),
	});
	assets.set("metis-native.json", await publishRollingRelease(pkgRoot, path.join(dir, "rel"), nameBad, bufBad));
	assets.set(nameBad, bufBad);
	assert.equal((await run()).status, "present");
	assert.match(await readFile(binPath, "utf8"), /metis-v2/);
	assert.equal(await readFile(manifestPath, "utf8"), manifestBefore);

	// Checkout native sources moved past native-main: keep local binaries instead of installing mismatched ones.
	assets.set("metis-native.json", await publishRollingRelease(pkgRoot, path.join(dir, "rel"), nameV1, bufV1));
	assets.set(nameV1, bufV1);
	await writeFile(path.join(pkgRoot, "native/tui/src/main.rs"), "fn main() { println!(\"next\"); }\n");
	assert.equal((await run()).status, "present");
	assert.match(warnings.at(-1), /different native sources.*METIS_BUILD_NATIVE=auto/);
	assert.match(await readFile(binPath, "utf8"), /metis-v2/);
});

test("rolling native-main falls back to the versioned release on 404 or source mismatch, and never replaces local builds", async (t) => {
	const dir = await makeTempDir(t, "hydrate-fallback-main-");
	const versionedName = `rycen7822-metis-native-${PLATFORM_KEY}-${VERSION}.tgz`;
	const nativeBuf = await createTarball(dir, versionedName, NATIVE_ENTRIES);
	const sums = `${sha256(nativeBuf)}  ${versionedName}\n`;
	const requested = [];
	let mainManifest;
	let mainArchiveBuf;
	let versionedManifest;
	let serveVersionedArchive = true;
	const mainArchiveName = `rycen7822-metis-native-${PLATFORM_KEY}-main-dddddddddddd.tgz`;
	const mockFetch = async (url) => {
		requested.push(url);
		const routes = new Map([
			["/native-main/metis-native.json", mainManifest],
			[`/native-main/${mainArchiveName}`, mainArchiveBuf],
			[`/v${VERSION}/metis-native.json`, versionedManifest],
			[`/v${VERSION}/SHA256SUMS`, sums],
			[`/v${VERSION}/${versionedName}`, serveVersionedArchive ? nativeBuf : undefined],
		]);
		const hit = [...routes].find(([suffix, body]) => body !== undefined && url.endsWith(suffix));
		return hit ? new Response(hit[1], { status: 200 }) : new Response("not found", { status: 404 });
	};
	const hydrate = (pkgRoot, env = {}) => hydrateReleaseAssets({
		packageRoot: pkgRoot, platform: PLATFORM, arch: ARCH, cacheDir: path.join(dir, "cache"), env, fetchFn: mockFetch,
		logger: { log() {}, warn() {} },
	});

	// native-main absent: legacy versioned SHA256SUMS release.
	const fresh = await makeGitCheckout(path.join(dir, "a"));
	const res = await hydrate(fresh);
	assert.equal(res.status, "hydrated");
	assert.equal(res.channel, "release");
	assert.ok(requested.some((u) => u.includes("/native-main/metis-native.json")));

	// native-main built from other sources, tagged release built from these: prefer the exact match.
	const tagged = await makeGitCheckout(path.join(dir, "b"));
	const releaseDir = path.join(dir, "versioned");
	await mkdir(releaseDir, { recursive: true });
	for (const key of ["linux-x64", "win32-x64"]) {
		await writeFile(path.join(releaseDir, versionedName.replace(PLATFORM_KEY, key)), nativeBuf);
	}
	versionedManifest = JSON.stringify(buildNativeManifest({ root: tagged, dir: releaseDir }));
	const stale = JSON.parse(versionedManifest);
	stale.platforms[PLATFORM_KEY] = { ...stale.platforms[PLATFORM_KEY], sources: { tui: "f".repeat(64) } };
	mainManifest = JSON.stringify(stale);
	const matched = await hydrate(tagged);
	assert.equal(matched.status, "hydrated");
	assert.equal(matched.channel, "release");

	// When preserving an existing install and the matched archive fails to download, never fall back to a mismatched one.
	const staleArchiveBuf = await createTarball(dir, "stale-main.tgz", {
		...NATIVE_ENTRIES,
		[`package/bin/${METIS_BIN}`]: "echo stale-mismatched\n",
	});
	mainArchiveBuf = staleArchiveBuf;
	stale.platforms[PLATFORM_KEY] = {
		archive: mainArchiveName,
		sha256: sha256(staleArchiveBuf),
		sources: { tui: "f".repeat(64) },
	};
	mainManifest = JSON.stringify(stale);
	const altVersioned = JSON.parse(versionedManifest);
	altVersioned.platforms[PLATFORM_KEY] = {
		...altVersioned.platforms[PLATFORM_KEY],
		sha256: "e".repeat(64),
	};
	versionedManifest = JSON.stringify(altVersioned);
	serveVersionedArchive = false;
	requested.length = 0;
	assert.equal((await hydrate(tagged)).status, "present");
	assert.equal(requested.some((u) => u.includes(mainArchiveName)), false);
	assert.doesNotMatch(
		await readFile(path.join(tagged, "packages", `metis-native-${PLATFORM_KEY}`, "bin", METIS_BIN), "utf8"),
		/stale-mismatched/,
	);
	versionedManifest = JSON.stringify(buildNativeManifest({ root: tagged, dir: releaseDir }));
	serveVersionedArchive = true;

	// Locally compiled bin/ (per-group build manifests) is never replaced unless METIS_NATIVE_REFRESH is set.
	const manifests = path.join(tagged, "packages", `metis-native-${PLATFORM_KEY}`, "bin", ".manifests");
	await writeFile(path.join(manifests, "tui.json"), "{}\n");
	await writeFile(path.join(tagged, "packages", `metis-native-${PLATFORM_KEY}`, "bin", METIS_BIN), "LOCAL-DEV-BUILD");
	requested.length = 0;
	assert.equal((await hydrate(tagged)).status, "present");
	assert.deepEqual(requested, []);
	assert.equal((await hydrate(tagged, { METIS_NATIVE_REFRESH: "1" })).status, "hydrated");
	const replaced = await readFile(path.join(tagged, "packages", `metis-native-${PLATFORM_KEY}`, "bin", METIS_BIN), "utf8");
	assert.notEqual(replaced, "LOCAL-DEV-BUILD");
});

test("METIS_BUILD_NATIVE rebuilds only changed Rust groups and falls back cleanly in auto mode when toolchains are missing", async (t) => {
	const dir = await makeTempDir(t, "local-native-build-");
	const pkgRoot = await makeBareCheckout(dir);
	await mkdir(path.join(pkgRoot, "scripts"), { recursive: true });
	await mkdir(path.join(pkgRoot, "native/tui/src"), { recursive: true });
	await mkdir(path.join(pkgRoot, "native/core/src"), { recursive: true });
	await writeFile(path.join(pkgRoot, "scripts/build-native-package.mjs"), "// builder\n");
	await writeFile(path.join(pkgRoot, "native/tui/src/main.rs"), "fn main() {}\n");
	await writeFile(path.join(pkgRoot, "native/core/src/lib.rs"), "pub fn a() {}\n");

	// Missing toolchains: auto falls back, explicit force throws.
	const autoFallback = buildLocalNativeGroups({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		mode: "auto",
		agentDir: path.join(dir, "agent"),
		env: {},
		logger: { log() {} },
		hasCommandFn: () => false,
	});
	assert.equal(autoFallback.status, "fallback");
	assert.ok(autoFallback.missing.includes("cargo"));

	assert.throws(
		() => buildLocalNativeGroups({
			packageRoot: pkgRoot,
			platform: PLATFORM,
			arch: ARCH,
			mode: "force",
			agentDir: path.join(dir, "agent"),
			env: {},
			logger: { log() {} },
			hasCommandFn: () => false,
		}),
		/Missing native build toolchain \(cargo/,
	);

	// Linux recall requires Rust 1.94.0: mismatch must fall back in auto mode and throw in force mode before building.
	const wrongRustcInvocations = [];
	const rustcFallback = buildLocalNativeGroups({
		packageRoot: pkgRoot,
		platform: "linux",
		arch: "x64",
		mode: "auto",
		agentDir: path.join(dir, "agent"),
		env: {},
		logger: { log() {} },
		hasCommandFn: () => true,
		rustcVersionFn: () => "rustc 1.93.0 (old)",
		runBuildFn: (call) => wrongRustcInvocations.push(call),
	});
	assert.equal(rustcFallback.status, "fallback");
	assert.ok(rustcFallback.missing.some((item) => item.includes("rustc 1.94.0")));
	assert.equal(wrongRustcInvocations.length, 0);
	assert.throws(
		() => buildLocalNativeGroups({
			packageRoot: pkgRoot,
			platform: "linux",
			arch: "x64",
			mode: "force",
			agentDir: path.join(dir, "agent"),
			env: {},
			logger: { log() {} },
			hasCommandFn: () => true,
			rustcVersionFn: () => "rustc 1.93.0 (old)",
			runBuildFn: (call) => wrongRustcInvocations.push(call),
		}),
		/rustc 1\.94\.0/,
	);
	assert.equal(wrongRustcInvocations.length, 0);

	// Mocked full build stages all group binaries; repeat run skips; editing only native/tui rebuilds ONLY ["tui"].
	const invocations = [];
	const stageBinariesFor = async () => {
		const binDir = path.join(pkgRoot, "packages", `metis-native-${PLATFORM_KEY}`, "bin");
		await mkdir(binDir, { recursive: true });
		for (const stem of [
			"metis", "metis_exec_bridge", "metis_serve_ipc", "metis_condense",
			"metis_native.node", "metis_subagent_bridge", "metis_web_worker",
			"metis_search_daemon", ...(PLATFORM === "linux" ? ["metis_session_recall"] : []),
		]) {
			await writeFile(path.join(binDir, nativeExeName(stem, PLATFORM)), "bin");
		}
	};
	await stageBinariesFor();

	const firstBuild = buildLocalNativeGroups({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		mode: "force",
		agentDir: path.join(dir, "agent"),
		env: {},
		logger: { log() {} },
		hasCommandFn: () => true,
		rustcVersionFn: () => "rustc 1.94.0 (test)",
		runBuildFn: (call) => invocations.push(call),
	});
	assert.equal(firstBuild.status, "built");
	assert.equal(invocations.length, 1);
	assert.equal(selectChangedGroups({ packageRoot: pkgRoot, platform: PLATFORM, arch: ARCH }).changedGroups.length, 0);

	// Unchanged sources: zero builds.
	const secondBuild = buildLocalNativeGroups({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		mode: "force",
		agentDir: path.join(dir, "agent"),
		env: {},
		logger: { log() {} },
		hasCommandFn: () => true,
		rustcVersionFn: () => "rustc 1.94.0 (test)",
		runBuildFn: (call) => invocations.push(call),
	});
	assert.equal(secondBuild.status, "present");
	assert.equal(invocations.length, 1);

	// Modify only native/tui/src/main.rs -> rebuilds ONLY ["tui"].
	await writeFile(path.join(pkgRoot, "native/tui/src/main.rs"), "fn main() { println!(\"v2\"); }\n");
	const thirdBuild = buildLocalNativeGroups({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		mode: "force",
		agentDir: path.join(dir, "agent"),
		env: {},
		logger: { log() {} },
		hasCommandFn: () => true,
		rustcVersionFn: () => "rustc 1.94.0 (test)",
		runBuildFn: (call) => invocations.push(call),
	});
	assert.equal(thirdBuild.status, "built");
	assert.deepEqual(thirdBuild.builtGroups, ["tui"]);
	assert.equal(invocations.length, 2);
	assert.ok(invocations[1].args.includes("tui"));
});

test("buildInstallBundles skips when prebuilt npm outputs exist without scripts and fails when both are absent", async (t) => {
	const dir = await makeTempDir(t, "local-build-npm-");
	const pkgRoot = path.join(dir, "pkg");
	await mkdir(pkgRoot, { recursive: true });
	assert.throws(
		() => buildInstallBundles({ packageRoot: pkgRoot, phase: "all", env: {}, logger: { log() {} } }),
		/Missing prebuilt Metis JS bundles/,
	);

	for (const rel of [
		"src/tui-host/dist/metis-tui-host.mjs",
		"src/subagents/backend/tools.json",
		"src/pi-web-access/dist/index.js",
		"src/pi-web-access/dist/mcp-cli.js",
		"src/extensions-bundle/dist/metis-extensions.mjs",
	]) {
		const full = path.join(pkgRoot, rel);
		await mkdir(path.dirname(full), { recursive: true });
		await writeFile(full, "export {};\n");
	}
	const res = buildInstallBundles({ packageRoot: pkgRoot, phase: "all", env: {}, logger: { log() {} } });
	assert.equal(res.status, "present");
	assert.equal(await hasBundledJs(pkgRoot), true);
});

test("buildInstallBundles compiles a production git install without devDependencies using the managed Pi host", { timeout: 90_000 }, async (t) => {
	// Place installRoot under os.tmpdir() so Node cannot walk up into the developer repo's node_modules.
	const installContainer = await mkdtemp(path.join(os.tmpdir(), "metis-prod-git-"));
	t.after(() => rm(installContainer, { recursive: true, force: true }));
	const installRoot = path.join(installContainer, "git-install");
	const dir = await makeTempDir(t, "local-build-host-");
	const managedRoot = path.join(dir, "agent", "install");
	const releaseNm = path.join(managedRoot, "releases", "metis-1.10.0-test", "node_modules");
	await mkdir(installRoot, { recursive: true });
	await mkdir(releaseNm, { recursive: true });

	for (const file of ["package.json", "metis-pi.toml", "metis-pi-config.md"]) {
		await cp(path.join(root, file), path.join(installRoot, file));
	}
	for (const sub of ["config", "extensions", "scripts"]) {
		await cp(path.join(root, sub), path.join(installRoot, sub), { recursive: true });
	}
	await cp(path.join(root, "src"), path.join(installRoot, "src"), {
		recursive: true,
		filter: (src) => {
			const rel = path.relative(root, src).split(path.sep).join("/");
			return (
				!rel.startsWith("src/extensions-bundle/dist") &&
				!rel.startsWith("src/tui-host/dist") &&
				!rel.startsWith("src/pi-web-access/dist") &&
				!rel.startsWith("src/neural-search/engine") &&
				!rel.startsWith("src/neural-search/semantic") &&
				!rel.startsWith("src/local-embedding") &&
				!rel.startsWith("src/pi-session-recall/native") &&
				!rel.includes("/test/") &&
				rel !== "src/subagents/backend/tools.json"
			);
		},
	});

	// Populate installRoot/node_modules with production runtime packages only (no devDependencies,
	// no typebox, no @earendil-works/pi-{coding-agent,ai,tui,agent-core}).
	const { packages } = JSON.parse(await readFile(path.join(root, "package-lock.json"), "utf8"));
	const hostOnlyRe = /(?:^|\/)node_modules\/(?:typebox|@earendil-works\/pi-(?:coding-agent|ai|tui|agent-core))(?:\/|$)/;
	for (const [pkgPath, entry] of Object.entries(packages)) {
		if (!pkgPath || entry.dev || hostOnlyRe.test(pkgPath)) continue;
		const source = path.join(root, pkgPath);
		if ((entry.optional || entry.devOptional || entry.peer) && !existsSync(source)) continue;
		if (!existsSync(source)) continue;
		const target = path.join(installRoot, pkgPath);
		await mkdir(path.dirname(target), { recursive: true });
		await cp(source, target, {
			recursive: true,
			dereference: true,
			filter: (p) => !path.relative(source, p).split(path.sep).includes("node_modules"),
		});
	}

	// Populate managed Pi host release node_modules with the Pi host peer packages.
	for (const hostPkg of [
		"typebox",
		"@earendil-works/pi-coding-agent",
		"@earendil-works/pi-ai",
		"@earendil-works/pi-tui",
		"@earendil-works/pi-agent-core",
		"@earendil-works/pi-schema",
	]) {
		const source = path.join(root, "node_modules", hostPkg);
		if (!existsSync(source)) continue;
		const target = path.join(releaseNm, hostPkg);
		await mkdir(path.dirname(target), { recursive: true });
		await cp(source, target, { recursive: true, dereference: true });
	}
	await writeFile(path.join(managedRoot, "current-version"), "metis-1.10.0-test\n");

	assert.equal(existsSync(path.join(installRoot, "node_modules/typebox")), false);
	assert.equal(await hasBundledJs(installRoot), false);

	const built = buildInstallBundles({
		packageRoot: installRoot,
		phase: "all",
		env: {
			...process.env,
			PI_MANAGED_INSTALL_ROOT: managedRoot,
			PI_CODING_AGENT_DIR: path.join(dir, "agent"),
		},
		logger: { log() {} },
	});
	assert.equal(built.status, "built");
	assert.equal(await hasBundledJs(installRoot), true);

	// Verify the built bundle executes web_access describe in the production install directory
	// using only pi.host-modules.v1 (no local typebox or @earendil-works/pi-*).
	const probe = spawnSync(
		process.execPath,
		["--input-type=module", "-e", `
			const { resolveHostSpecifierUrl } = await import(${JSON.stringify(pathToFileURL(path.join(installRoot, "scripts/lib/host-modules.mjs")).href)});
			const hostOpts = { hostNodeModules: ${JSON.stringify(releaseNm)} };
			const codingAgent = await import(resolveHostSpecifierUrl("@earendil-works/pi-coding-agent", hostOpts));
			const piAi = await import(resolveHostSpecifierUrl("@earendil-works/pi-ai", hostOpts));
			const piAgentCore = await import(resolveHostSpecifierUrl("@earendil-works/pi-agent-core", hostOpts));
			const piTui = await import(resolveHostSpecifierUrl("@earendil-works/pi-tui", hostOpts));
			const typebox = await import(resolveHostSpecifierUrl("typebox", hostOpts));
			const { sdkVersion } = await import(${JSON.stringify(pathToFileURL(path.join(installRoot, "src/pi-sdk/artifact.mjs")).href)});
			if (typeof codingAgent.SessionManager?.prototype?.getBranchMetadata !== "function") {
				codingAgent.SessionManager.prototype.getBranchMetadata = function () { return []; };
			}
			const compatCodingAgent = { ...codingAgent, VERSION: sdkVersion };
			globalThis[Symbol.for("pi.host-modules.v1")] = {
				"@earendil-works/pi-coding-agent": compatCodingAgent,
				"@earendil-works/pi-coding-agent/headless": compatCodingAgent,
				"@earendil-works/pi-agent-core": piAgentCore,
				"@earendil-works/pi-ai": { ...piAi, Type: typebox.Type },
				"@earendil-works/pi-ai/compat": { ...piAi, Type: typebox.Type },
				"@earendil-works/pi-tui": piTui,
				typebox,
			};
			const mod = await import(${JSON.stringify(pathToFileURL(path.join(installRoot, "src/extensions-bundle/dist/metis-extensions.mjs")).href)});
			const webEntry = mod.bundledExtensions.find((e) => e.relativePath === "extensions/web-access.ts");
			const tools = new Map();
			const handlers = new Map();
			webEntry.factory({
				on(ev, fn) { handlers.set(ev, [...(handlers.get(ev) ?? []), fn]); return () => {}; },
				registerTool(tool) { tools.set(tool.name, tool); },
				registerCommand() {},
				registerShortcut() {},
				registerMessageRenderer() {},
				appendEntry() {},
				sendMessage() {},
			});
			const ctx = {
				cwd: ${JSON.stringify(installRoot)},
				hasUI: true,
				sessionManager: { getBranchMetadata: () => [], getSessionId: () => "git-prod" },
				ui: { notify() {}, setStatus() {}, setWidget() {} },
			};
			const res = await tools.get("web_access").execute("w1", { action: "describe", target: "fetch" }, undefined, undefined, ctx);
			for (const fn of handlers.get("session_shutdown") ?? []) await fn({ type: "session_shutdown" }, ctx);
			process.stdout.write(JSON.stringify(res.structuredContent.parameters.properties.mode.enum));
		`],
		{
			cwd: installRoot,
			encoding: "utf8",
			timeout: 30_000,
			env: { ...process.env, PI_CODING_AGENT_DIR: path.join(dir, "agent") },
		},
	);
	assert.equal(probe.status, 0, `prod probe failed:\nstdout:\n${probe.stdout}\nstderr:\n${probe.stderr}`);
	assert.deepEqual(JSON.parse(probe.stdout), ["readable", "raw", "answer"]);
});
