import { createHash, randomUUID } from "node:crypto";
import fs from "node:fs";
import { chmod, lstat, mkdir, mkdtemp, readdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { pipeline } from "node:stream/promises";
import { fileURLToPath, pathToFileURL } from "node:url";
import * as tar from "tar";
import { nativePlatformKey, resolveNativeManifestPath } from "../native-bin/resolve.mjs";
import { buildLocalNativeGroups, parseLocalNativeBuildMode } from "./local-native-build.mjs";

const DOWNLOAD_TIMEOUT_MS = 180_000;
const SUMS_TIMEOUT_MS = 30_000;
const MAX_SUMS_BYTES = 64 * 1024;
const MAX_ARCHIVE_BYTES = 128 * 1024 * 1024;
const MAX_NATIVE_UNPACKED_BYTES = 128 * 1024 * 1024;
const DEFAULT_REPO = "Rycen7822/metis-pi";
const ROLLING_TAG = "native-main";

const REQUIRED_BUNDLE_FILES = [
	"src/tui-host/dist/metis-tui-host.mjs",
	"src/extensions-bundle/dist/metis-extensions.mjs",
	"src/pi-web-access/dist/index.js",
	"src/pi-web-access/dist/mcp-cli.js",
	"src/subagents/backend/tools.json",
];

const NATIVE_ROOT_FILES = new Set(["manifest.json", "THIRD_PARTY_NOTICES.txt"]);

const isTruthy = (value) => /^(1|true|yes|on)$/i.test((value ?? "").trim());
const isOffline = (env) => isTruthy(env.PI_OFFLINE);

function agentDirectory(env = process.env) {
	const raw = env.PI_CODING_AGENT_DIR || path.join(homedir(), ".pi", "agent");
	return path.resolve(raw === "~" ? homedir() : raw.startsWith("~/") ? path.join(homedir(), raw.slice(2)) : raw);
}

function repoSlugFromPackage(pkg) {
	const raw = typeof pkg?.repository === "string" ? pkg.repository : pkg?.repository?.url;
	if (typeof raw !== "string") return DEFAULT_REPO;
	const match = raw.match(/github\.com[:/]([A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+?)(?:\.git)?$/i);
	return match ? match[1] : DEFAULT_REPO;
}

export function resolveNativeChannel({ packageRoot, baseUrl, env = process.env } = {}) {
	if (baseUrl || (env.METIS_RELEASE_BASE_URL ?? "").trim()) return "custom";
	const explicit = (env.METIS_NATIVE_CHANNEL ?? "").trim().toLowerCase();
	if (explicit) {
		if (explicit !== "main" && explicit !== "release") {
			throw new Error(`Unsupported METIS_NATIVE_CHANNEL="${env.METIS_NATIVE_CHANNEL}"; expected main or release.`);
		}
		return explicit;
	}
	if (packageRoot && fs.existsSync(path.join(packageRoot, "scripts/build-native-package.mjs"))) {
		return "main";
	}
	return "release";
}

export function resolveReleaseBaseUrl({ packageJson, channel = "release", env = process.env }) {
	const raw = (env.METIS_RELEASE_BASE_URL ?? "").trim();
	let target = raw;
	if (!target) {
		const slug = repoSlugFromPackage(packageJson);
		if (channel === "main") {
			target = `https://github.com/${slug}/releases/download/${ROLLING_TAG}`;
		} else {
			const version = packageJson?.version;
			if (typeof version !== "string" || !/^[0-9A-Za-z._+-]+$/.test(version)) {
				throw new Error("Invalid package.json version for release hydration");
			}
			target = `https://github.com/${slug}/releases/download/v${version}`;
		}
	}
	const url = new URL(target);
	const isLocalHttp = url.protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname);
	if (url.protocol !== "https:" && !isLocalHttp) {
		throw new Error(`Unsupported release asset URL scheme: ${url.protocol}`);
	}
	return url.href.replace(/\/+$/, "");
}

export function parseSha256Sums(text) {
	const sums = new Map();
	for (const rawLine of text.split(/\r?\n/)) {
		const line = rawLine.trim();
		if (!line) continue;
		const match = line.match(/^([a-f0-9]{64})  ([A-Za-z0-9._-]+)$/);
		if (!match) throw new Error(`Invalid SHA256SUMS line: ${line.slice(0, 80)}`);
		const [, sha256, name] = match;
		if (sums.has(name)) throw new Error(`Duplicate SHA256SUMS entry: ${name}`);
		sums.set(name, sha256);
	}
	if (sums.size === 0) throw new Error("Empty SHA256SUMS manifest");
	return sums;
}

async function isPhysicalFile(filePath) {
	try {
		const stat = await lstat(filePath);
		return stat.isFile() && !stat.isSymbolicLink();
	} catch (error) {
		if (error.code === "ENOENT") return false;
		throw error;
	}
}

export async function hasBundledJs(packageRoot) {
	for (const rel of REQUIRED_BUNDLE_FILES) {
		if (!(await isPhysicalFile(path.join(packageRoot, rel)))) return false;
	}
	return true;
}

export async function hasPlatformNativeAssets(packageRoot, { platform = process.platform, arch = process.arch } = {}) {
	if (!nativePlatformKey(platform, arch)) return true;
	const fromUrl = pathToFileURL(path.join(packageRoot, "src/pi-sdk/hydrate-release-assets.mjs")).href;
	const manifestPath = resolveNativeManifestPath({ platform, arch, fromUrl });
	if (!manifestPath) return false;
	try {
		const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
		const binaries = manifest?.binaries && typeof manifest.binaries === "object" ? Object.keys(manifest.binaries) : [];
		if (binaries.length === 0) return false;
		const binDir = path.join(path.dirname(manifestPath), "bin");
		for (const name of binaries) {
			if (!(await isPhysicalFile(path.join(binDir, name)))) return false;
		}
		return true;
	} catch {
		return false;
	}
}

function hydratedStampPath(packageRoot, platformKey) {
	return path.join(packageRoot, "packages", `metis-native-${platformKey}`, "bin", ".manifests", "hydrated.json");
}

async function readHydratedStamp(packageRoot, platformKey) {
	try {
		return JSON.parse(await readFile(hydratedStampPath(packageRoot, platformKey), "utf8"));
	} catch {
		return undefined;
	}
}

function safeRelativePath(rawName) {
	const normalized = rawName.replace(/^\.\//, "").replace(/\/+$/, "");
	if (!normalized || normalized.includes("\\")) return undefined;
	const parts = normalized.split("/");
	for (const part of parts) {
		if (!part || part === "." || part === "..") return undefined;
		if (/[:*?"<>|]/.test(part) || /[. ]$/.test(part)) return undefined;
		if (/^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)/i.test(part)) return undefined;
	}
	return normalized;
}

async function sha256File(filePath) {
	const hash = createHash("sha256");
	await pipeline(fs.createReadStream(filePath), async function* (source) {
		for await (const chunk of source) hash.update(chunk);
	});
	return hash.digest("hex");
}

async function createHttpFetcher(fetchFn) {
	if (fetchFn) return fetchFn;
	const { fetch, EnvHttpProxyAgent, RetryAgent } = await import("undici");
	const dispatcher = new RetryAgent(new EnvHttpProxyAgent(), { maxRetries: 2, minTimeout: 250, maxTimeout: 1000 });
	return (url, opts = {}) => fetch(url, { ...opts, dispatcher });
}

async function fetchText(fetcher, url, maxBytes, timeoutMs) {
	const res = await fetcher(url, { signal: AbortSignal.timeout(timeoutMs) });
	if (!res.ok || !res.body) {
		await res.body?.cancel?.();
		const err = new Error(`HTTP ${res.status} fetching ${url}`);
		err.httpStatus = res.status;
		throw err;
	}
	const chunks = [];
	let total = 0;
	for await (const chunk of res.body) {
		total += chunk.length;
		if (total > maxBytes) throw new Error(`Response exceeds ${maxBytes} bytes: ${url}`);
		chunks.push(chunk);
	}
	return Buffer.concat(chunks).toString("utf8");
}

async function downloadVerifiedFile(fetcher, url, destPath, expectedSha256) {
	await mkdir(path.dirname(destPath), { recursive: true });
	const tmpPath = `${destPath}.${randomUUID()}.tmp`;
	try {
		const res = await fetcher(url, { signal: AbortSignal.timeout(DOWNLOAD_TIMEOUT_MS) });
		if (!res.ok || !res.body) {
			await res.body?.cancel?.();
			throw new Error(`HTTP ${res.status} downloading ${url}`);
		}
		const hash = createHash("sha256");
		let bytes = 0;
		await pipeline(
			res.body,
			async function* (source) {
				for await (const chunk of source) {
					bytes += chunk.length;
					if (bytes > MAX_ARCHIVE_BYTES) throw new Error(`Download exceeds ${MAX_ARCHIVE_BYTES} bytes: ${url}`);
					hash.update(chunk);
					yield chunk;
				}
			},
			fs.createWriteStream(tmpPath, { flags: "wx", mode: 0o600 }),
			{ signal: AbortSignal.timeout(DOWNLOAD_TIMEOUT_MS) },
		);
		const actual = hash.digest("hex");
		if (actual !== expectedSha256) {
			throw new Error(`SHA-256 mismatch for ${path.basename(destPath)} (expected ${expectedSha256}, got ${actual})`);
		}
		await rename(tmpPath, destPath);
	} catch (error) {
		await rm(tmpPath, { force: true });
		throw error;
	}
}

async function obtainTarball({ filename, expectedSha256, cacheDir, baseUrl, fetcher, env }) {
	const cachedPath = path.join(cacheDir, filename);
	if (await isPhysicalFile(cachedPath)) {
		if ((await sha256File(cachedPath)) === expectedSha256) {
			return { filePath: cachedPath, fromCache: true };
		}
	}
	if (isOffline(env)) {
		throw new Error(`Release asset ${filename} is not cached and PI_OFFLINE prevents download`);
	}
	await downloadVerifiedFile(fetcher, `${baseUrl}/${filename}`, cachedPath, expectedSha256);
	return { filePath: cachedPath, fromCache: false };
}

async function extractValidatedTar({ archivePath, stagingDir, stripPrefix, allowEntry, maxUnpackedBytes, rejectUnmatched }) {
	let problem;
	let unpackedBytes = 0;
	let matchedFiles = 0;
	const seen = new Set();
	await tar.x({
		file: archivePath,
		cwd: stagingDir,
		strict: true,
		preservePaths: false,
		strip: stripPrefix ? 1 : 0,
		filter(rawName, entry) {
			if (problem) return false;
			const safe = safeRelativePath(rawName);
			if (!safe) {
				problem = new Error(`Unsafe archive path: ${rawName}`);
				return false;
			}
			let rel = safe;
			if (stripPrefix) {
				if (safe === stripPrefix) return false;
				if (!safe.startsWith(`${stripPrefix}/`)) {
					if (rejectUnmatched) problem = new Error(`Unexpected archive prefix: ${rawName}`);
					return false;
				}
				rel = safe.slice(stripPrefix.length + 1);
			}
			if (!allowEntry(rel, entry.type)) {
				if (rejectUnmatched) problem = new Error(`Disallowed archive entry: ${rawName}`);
				return false;
			}
			if (!["File", "Directory"].includes(entry.type)) {
				problem = new Error(`Disallowed archive entry type (${entry.type}): ${rawName}`);
				return false;
			}
			const key = rel.toLowerCase();
			if (seen.has(key)) {
				problem = new Error(`Duplicate archive entry: ${rawName}`);
				return false;
			}
			seen.add(key);
			if (entry.type === "File") {
				unpackedBytes += entry.size;
				matchedFiles++;
				if (unpackedBytes > maxUnpackedBytes) {
					problem = new Error(`Unpacked archive exceeds ${maxUnpackedBytes} byte budget`);
					return false;
				}
			}
			return true;
		},
	});
	if (problem) throw problem;
	if (matchedFiles === 0) throw new Error(`No expected files extracted from ${path.basename(archivePath)}`);
}

async function replacePathAtomically(sourcePath, targetPath) {
	await mkdir(path.dirname(targetPath), { recursive: true });
	const backupPath = `${targetPath}.bak-${randomUUID().slice(0, 8)}`;
	let movedOld = false;
	try {
		try {
			await lstat(targetPath);
			await rename(targetPath, backupPath);
			movedOld = true;
		} catch (error) {
			if (error.code !== "ENOENT") throw error;
		}
		await rename(sourcePath, targetPath);
		if (movedOld) await rm(backupPath, { recursive: true, force: true });
	} catch (error) {
		if (movedOld) {
			await rm(targetPath, { recursive: true, force: true }).catch(() => {});
			await rename(backupPath, targetPath).catch(() => {});
		}
		throw error;
	}
}

async function hydrateNativePackage({ packageRoot, archivePath, platformKey, platform, stamp }) {
	const staging = await mkdtemp(path.join(packageRoot, ".metis-hydrate-native-"));
	try {
		await extractValidatedTar({
			archivePath,
			stagingDir: staging,
			stripPrefix: "package",
			allowEntry: (rel, type) => {
				if (rel === "bin") return type === "Directory";
				if (rel.startsWith("bin/")) return !rel.slice(4).includes("/") && !rel.startsWith("bin/.manifests");
				return NATIVE_ROOT_FILES.has(rel) || rel === "package.json";
			},
			maxUnpackedBytes: MAX_NATIVE_UNPACKED_BYTES,
			rejectUnmatched: true,
		});
		const pkgDir = path.join(packageRoot, "packages", `metis-native-${platformKey}`);
		await mkdir(pkgDir, { recursive: true });
		if (!(await isPhysicalFile(path.join(staging, "manifest.json")))) {
			throw new Error(`Native archive missing manifest.json for ${platformKey}`);
		}
		if (platform !== "win32") {
			for (const entry of await readdir(path.join(staging, "bin"))) {
				await chmod(path.join(staging, "bin", entry), 0o755);
			}
		}
		if (stamp) {
			const manifestsDir = path.join(staging, "bin", ".manifests");
			await mkdir(manifestsDir, { recursive: true });
			await writeFile(path.join(manifestsDir, "hydrated.json"), JSON.stringify(stamp, null, 2) + "\n");
		}
		await replacePathAtomically(path.join(staging, "bin"), path.join(pkgDir, "bin"));
		await replacePathAtomically(path.join(staging, "manifest.json"), path.join(pkgDir, "manifest.json"));
		if (await isPhysicalFile(path.join(staging, "THIRD_PARTY_NOTICES.txt"))) {
			await replacePathAtomically(
				path.join(staging, "THIRD_PARTY_NOTICES.txt"),
				path.join(pkgDir, "THIRD_PARTY_NOTICES.txt"),
			);
		}
		if (!(await isPhysicalFile(path.join(pkgDir, "package.json"))) && (await isPhysicalFile(path.join(staging, "package.json")))) {
			await replacePathAtomically(path.join(staging, "package.json"), path.join(pkgDir, "package.json"));
		}
	} finally {
		await rm(staging, { recursive: true, force: true });
	}
}

function selectNativeArchiveName(sums, platformKey, version) {
	const rolling = `rycen7822-metis-native-${platformKey}.tgz`;
	if (sums.has(rolling)) return rolling;
	const versioned = `rycen7822-metis-native-${platformKey}-${version}.tgz`;
	if (sums.has(versioned)) return versioned;
	return undefined;
}

async function fetchChannelSums({ fetcher, packageJson, channel, baseUrl, cacheDir, env, allowFallback }) {
	const tryChannel = async (currentChannel, currentBaseUrl, currentCacheDir) => {
		const sumsCachePath = path.join(currentCacheDir, "SHA256SUMS");
		if (isOffline(env)) {
			try {
				return {
					channel: currentChannel,
					baseUrl: currentBaseUrl,
					cacheDir: currentCacheDir,
					sums: parseSha256Sums(await readFile(sumsCachePath, "utf8")),
				};
			} catch {
				const err = new Error("Missing prebuilt Metis release assets and PI_OFFLINE prohibits downloading from GitHub Releases");
				err.offlineMiss = true;
				throw err;
			}
		}
		const sumsText = await fetchText(fetcher, `${currentBaseUrl}/SHA256SUMS`, MAX_SUMS_BYTES, SUMS_TIMEOUT_MS);
		await mkdir(currentCacheDir, { recursive: true });
		const tmpSums = `${sumsCachePath}.${randomUUID()}.tmp`;
		await writeFile(tmpSums, sumsText, { mode: 0o600 });
		await rename(tmpSums, sumsCachePath);
		return {
			channel: currentChannel,
			baseUrl: currentBaseUrl,
			cacheDir: currentCacheDir,
			sums: parseSha256Sums(sumsText),
		};
	};

	const agentDir = agentDirectory(env);
	const primaryBase = baseUrl ? baseUrl.replace(/\/+$/, "") : resolveReleaseBaseUrl({ packageJson, channel, env });
	const primaryCache = cacheDir ?? path.join(agentDir, "cache", "metis-release", channel === "main" ? ROLLING_TAG : `v${packageJson.version}`);
	try {
		return await tryChannel(channel, primaryBase, primaryCache);
	} catch (error) {
		if (allowFallback && channel === "main" && (error.httpStatus === 404 || error.offlineMiss)) {
			const fallbackBase = resolveReleaseBaseUrl({ packageJson, channel: "release", env });
			const fallbackCache = cacheDir ?? path.join(agentDir, "cache", "metis-release", `v${packageJson.version}`);
			return await tryChannel("release", fallbackBase, fallbackCache);
		}
		throw error;
	}
}

export async function hydrateReleaseAssets({
	packageRoot = fileURLToPath(new URL("../..", import.meta.url)),
	platform = process.platform,
	arch = process.arch,
	cacheDir,
	baseUrl,
	channel,
	refresh,
	env = process.env,
	fetchFn,
	logger = console,
	localBuildOptions,
} = {}) {
	if (isTruthy(env.METIS_SKIP_RELEASE_HYDRATE)) {
		return { status: "skipped", hydrated: [], fromCache: [] };
	}
	const platformKey = nativePlatformKey(platform, arch);
	if (!platformKey) {
		return { status: "present", hydrated: [], fromCache: [] };
	}

	const localMode = parseLocalNativeBuildMode(env);
	if (localMode !== "off") {
		const local = buildLocalNativeGroups({
			packageRoot,
			platform,
			arch,
			mode: localMode,
			agentDir: agentDirectory(env),
			env,
			logger,
			...localBuildOptions,
		});
		if (local.status === "present") {
			return { status: "present", hydrated: [], fromCache: [] };
		}
		if (local.status === "built") {
			return { status: "built", hydrated: [`native:${platformKey}`], builtGroups: local.builtGroups, fromCache: [] };
		}
	}

	const resolvedChannel = channel ?? resolveNativeChannel({ packageRoot, baseUrl, env });
	const hasLocal = await hasPlatformNativeAssets(packageRoot, { platform, arch });
	const shouldCheckRemote = refresh ?? resolvedChannel === "main";
	if (hasLocal && (!shouldCheckRemote || isOffline(env))) {
		return { status: "present", hydrated: [], fromCache: [] };
	}

	const packageJson = JSON.parse(await readFile(path.join(packageRoot, "package.json"), "utf8"));
	const version = packageJson.version;
	const fetcher = isOffline(env) ? undefined : await createHttpFetcher(fetchFn);
	const allowFallback = !baseUrl && !(env.METIS_RELEASE_BASE_URL ?? "").trim() && !(env.METIS_NATIVE_CHANNEL ?? "").trim();

	let resolved;
	try {
		resolved = await fetchChannelSums({
			fetcher,
			packageJson,
			channel: resolvedChannel,
			baseUrl,
			cacheDir,
			env,
			allowFallback,
		});
	} catch (error) {
		if (hasLocal && resolvedChannel === "main") {
			logger?.warn?.(`Metis release assets: unable to check ${ROLLING_TAG} (${error.message}); keeping existing native binaries.`);
			return { status: "present", hydrated: [], fromCache: [] };
		}
		throw error;
	}

	const nativeName = selectNativeArchiveName(resolved.sums, platformKey, version);
	if (!nativeName) {
		throw new Error(`SHA256SUMS (${resolved.channel}) does not list native archive for ${platformKey}`);
	}
	const expectedSha256 = resolved.sums.get(nativeName);
	if (hasLocal) {
		const stamp = await readHydratedStamp(packageRoot, platformKey);
		if (stamp?.archiveSha256 === expectedSha256) {
			return { status: "present", channel: resolved.channel, hydrated: [], fromCache: [] };
		}
	}

	const fetched = await obtainTarball({
		filename: nativeName,
		expectedSha256,
		cacheDir: resolved.cacheDir,
		baseUrl: resolved.baseUrl,
		fetcher,
		env,
	});
	await hydrateNativePackage({
		packageRoot,
		archivePath: fetched.filePath,
		platformKey,
		platform,
		stamp: {
			schemaVersion: 1,
			channel: resolved.channel,
			filename: nativeName,
			archiveSha256: expectedSha256,
		},
	});
	if (!(await hasPlatformNativeAssets(packageRoot, { platform, arch }))) {
		throw new Error(`Hydrated native package for ${platformKey} failed verification`);
	}
	const label = resolved.channel === "main" ? ROLLING_TAG : `v${version}`;
	logger?.log?.(
		`Metis release assets: hydrated ${platformKey} native binaries (${label}, ${fetched.fromCache ? "cache" : nativeName}).`,
	);
	return {
		status: "hydrated",
		channel: resolved.channel,
		hydrated: [`native:${platformKey}`],
		fromCache: fetched.fromCache ? [`native:${platformKey}`] : [],
	};
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
	try {
		await hydrateReleaseAssets();
	} catch (error) {
		console.error(`Metis release asset hydration failed: ${error.message}`);
		process.exitCode = 1;
	}
}
