import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { lstat, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import * as tar from "tar";
import {
	hasBundledJs,
	hasPlatformNativeAssets,
	hydrateReleaseAssets,
	parseSha256Sums,
	resolveReleaseBaseUrl,
} from "../../src/pi-sdk/hydrate-release-assets.mjs";
import { nativeExeName, nativePlatformKey } from "../../src/native-bin/resolve.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const VERSION = "1.1.0";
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

const BUNDLE_ENTRIES = {
	"src/tui-host/dist/metis-tui-host.mjs": "#!/usr/bin/env node\nconsole.log('host');\n",
	"src/extensions-bundle/dist/metis-extensions.mjs": "export default {};\n",
	"src/extensions-bundle/dist/chunk-abc.mjs": "export const x = 1;\n",
	"src/pi-web-access/dist/index.js": "export const web = 1;\n",
	"src/pi-web-access/dist/mcp-cli.js": "#!/usr/bin/env node\n",
	"src/subagents/backend/tools.json": '{"tools":[]}\n',
};

const NATIVE_ENTRIES = {
	[`package/bin/${METIS_BIN}`]: "#!/bin/sh\necho metis\n",
	"package/manifest.json": JSON.stringify({ binaries: { [METIS_BIN]: { bytes: 21, sha256: "0".repeat(64) } } }),
	"package/THIRD_PARTY_NOTICES.txt": "MIT\n",
	"package/package.json": JSON.stringify({ name: `@rycen7822/metis-native-${PLATFORM_KEY}`, version: VERSION }),
};

test("hydrates bare git checkout, caches verified tarballs, and skips network when present or offline-cached", async (t) => {
	const dir = await makeTempDir(t, "hydrate-ok-");
	const pkgRoot = await makeBareCheckout(dir);
	const cacheDir = path.join(dir, "cache");
	const bundlesName = `rycen7822-metis-bundles-${VERSION}.tgz`;
	const nativeName = `rycen7822-metis-native-${PLATFORM_KEY}-${VERSION}.tgz`;
	const bundlesBuf = await createTarball(dir, bundlesName, BUNDLE_ENTRIES);
	const nativeBuf = await createTarball(dir, nativeName, NATIVE_ENTRIES);
	const sums = `${sha256(bundlesBuf)}  ${bundlesName}\n${sha256(nativeBuf)}  ${nativeName}\n`;
	const server = await createMockReleaseServer(t, new Map([
		["SHA256SUMS", Buffer.from(sums)],
		[bundlesName, bundlesBuf],
		[nativeName, nativeBuf],
	]));

	assert.equal(await hasBundledJs(pkgRoot), false);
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
	assert.deepEqual(first.hydrated, ["bundles", `native:${PLATFORM_KEY}`]);
	assert.deepEqual(first.fromCache, []);
	assert.equal(await hasBundledJs(pkgRoot), true);
	assert.equal(await hasPlatformNativeAssets(pkgRoot, { platform: PLATFORM, arch: ARCH }), true);
	assert.equal(await readFile(path.join(pkgRoot, "src/extensions-bundle/dist/chunk-abc.mjs"), "utf8"), "export const x = 1;\n");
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

	// Simulate git clean -fdx wiping dist/ and native bin/, then re-hydrate from cache offline.
	await rm(path.join(pkgRoot, "src/tui-host/dist"), { recursive: true, force: true });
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
	assert.deepEqual(third.fromCache, ["bundles", `native:${PLATFORM_KEY}`]);
	assert.equal(server.hits.length, hitsBefore, "offline cached re-hydration must not touch network");
});

test("falls back to extracting allowlisted bundle paths from full tarball when bundles tarball is absent", async (t) => {
	const dir = await makeTempDir(t, "hydrate-fallback-");
	const pkgRoot = await makeBareCheckout(dir);
	const cacheDir = path.join(dir, "cache");
	const fullName = `rycen7822-metis-pi-${VERSION}.tgz`;
	const nativeName = `rycen7822-metis-native-${PLATFORM_KEY}-${VERSION}.tgz`;
	const fullEntries = {
		"package/README.md": "should not overwrite checkout README\n",
		...Object.fromEntries(Object.entries(BUNDLE_ENTRIES).map(([k, v]) => [`package/${k}`, v])),
	};
	const fullBuf = await createTarball(dir, fullName, fullEntries);
	const nativeBuf = await createTarball(dir, nativeName, NATIVE_ENTRIES);
	const sums = `${sha256(fullBuf)}  ${fullName}\n${sha256(nativeBuf)}  ${nativeName}\n`;
	const server = await createMockReleaseServer(t, new Map([
		["SHA256SUMS", Buffer.from(sums)],
		[fullName, fullBuf],
		[nativeName, nativeBuf],
	]));

	await writeFile(path.join(pkgRoot, "README.md"), "original-readme\n");
	const res = await hydrateReleaseAssets({
		packageRoot: pkgRoot,
		platform: PLATFORM,
		arch: ARCH,
		cacheDir,
		baseUrl: server.baseUrl,
		env: {},
		logger: { log() {} },
	});
	assert.equal(res.status, "hydrated");
	assert.equal(await hasBundledJs(pkgRoot), true);
	assert.equal(await readFile(path.join(pkgRoot, "README.md"), "utf8"), "original-readme\n");
});

test("rejects SHA-256 mismatch, symlinks in archives, unsafe URLs, and uncached offline mode", async (t) => {
	const dir = await makeTempDir(t, "hydrate-sec-");
	const pkgRoot = await makeBareCheckout(dir);
	const cacheDir = path.join(dir, "cache");
	const bundlesName = `rycen7822-metis-bundles-${VERSION}.tgz`;
	const bundlesBuf = await createTarball(dir, bundlesName, BUNDLE_ENTRIES);
	const badSums = `${"0".repeat(64)}  ${bundlesName}\n`;
	const server = await createMockReleaseServer(t, new Map([
		["SHA256SUMS", Buffer.from(badSums)],
		[bundlesName, bundlesBuf],
	]));

	await assert.rejects(
		hydrateReleaseAssets({
			packageRoot: pkgRoot,
			platform: "darwin",
			arch: "arm64",
			cacheDir,
			baseUrl: server.baseUrl,
			env: {},
			logger: { log() {} },
		}),
		/SHA-256 mismatch/,
	);
	assert.equal(await hasBundledJs(pkgRoot), false);

	if (process.platform !== "win32") {
		const symlinkBuf = await createTarball(dir, "symlink-bundles.tgz", {
			...BUNDLE_ENTRIES,
			"src/tui-host/dist/evil-link": { symlink: "/etc/passwd" },
		});
		const symlinkServer = await createMockReleaseServer(t, new Map([
			["SHA256SUMS", Buffer.from(`${sha256(symlinkBuf)}  ${bundlesName}\n`)],
			[bundlesName, symlinkBuf],
		]));
		await assert.rejects(
			hydrateReleaseAssets({
				packageRoot: pkgRoot,
				platform: "darwin",
				arch: "arm64",
				cacheDir: path.join(dir, "cache-symlink"),
				baseUrl: symlinkServer.baseUrl,
				env: {},
				logger: { log() {} },
			}),
			/Disallowed archive entry type/,
		);
		assert.equal(await hasBundledJs(pkgRoot), false);
	}

	await assert.rejects(
		hydrateReleaseAssets({
			packageRoot: pkgRoot,
			platform: "darwin",
			arch: "arm64",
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
