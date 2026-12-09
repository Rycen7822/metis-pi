import { accessSync, constants, statSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const SUPPORTED_PLATFORMS = new Set(["linux-x64", "win32-x64"]);

export function nativePlatformKey(platform = process.platform, arch = process.arch) {
	const key = `${platform}-${arch}`;
	return SUPPORTED_PLATFORMS.has(key) ? key : undefined;
}

export function nativePackageName(platform = process.platform, arch = process.arch) {
	const key = nativePlatformKey(platform, arch);
	return key ? `@rycen7822/metis-native-${key}` : undefined;
}

export function nativeExeName(stem, platform = process.platform) {
	if (stem.endsWith(".node") || stem.endsWith(".exe")) return stem;
	return platform === "win32" ? `${stem}.exe` : stem;
}

function isUsableFile(filePath, executable, platform) {
	try {
		if (!statSync(filePath).isFile()) return false;
		if (executable && platform !== "win32") accessSync(filePath, constants.X_OK);
		return true;
	} catch {
		return false;
	}
}

function ancestorDirs(startDir, maxLevels = 7) {
	const dirs = [];
	let cur = resolve(startDir);
	for (let i = 0; i < maxLevels; i++) {
		dirs.push(cur);
		const parent = dirname(cur);
		if (parent === cur) break;
		cur = parent;
	}
	return dirs;
}

function findInNativePackage({ platform, arch, fromUrl, subParts, checkFile, executable = false }) {
	const key = nativePlatformKey(platform, arch);
	if (!key) return undefined;
	const pkgName = `@rycen7822/metis-native-${key}`;
	const check = (dir) => {
		const target = subParts.length ? join(dir, ...subParts) : dir;
		const probe = checkFile ? join(dir, checkFile) : target;
		return isUsableFile(probe, executable, platform) ? target : undefined;
	};

	try {
		const req = createRequire(fromUrl);
		const found = check(dirname(req.resolve(`${pkgName}/package.json`)));
		if (found) return found;
	} catch {}

	const startDir = dirname(fileURLToPath(fromUrl));
	const relNodeModules = join("node_modules", "@rycen7822", `metis-native-${key}`);
	const relLocal = join("packages", `metis-native-${key}`);
	for (const base of ancestorDirs(startDir, 7)) {
		const found = check(join(base, relNodeModules)) ?? check(join(base, relLocal));
		if (found) return found;
	}
	return undefined;
}

export function resolveNativePackageRoot({
	platform = process.platform,
	arch = process.arch,
	fromUrl = import.meta.url,
} = {}) {
	return findInNativePackage({ platform, arch, fromUrl, subParts: [], checkFile: "package.json" });
}

export function resolveNativeBinary(
	stemOrFile,
	{
		platform = process.platform,
		arch = process.arch,
		fromUrl = import.meta.url,
		executable = false,
	} = {},
) {
	const fileName = nativeExeName(stemOrFile, platform);
	const envDir = process.env["METIS_NATIVE_BIN_DIR"]?.trim();
	if (envDir) {
		const candidate = join(resolve(envDir), fileName);
		if (isUsableFile(candidate, executable, platform)) return candidate;
	}
	return findInNativePackage({ platform, arch, fromUrl, subParts: ["bin", fileName], executable });
}

export function resolveNativeManifestPath({
	platform = process.platform,
	arch = process.arch,
	fromUrl = import.meta.url,
} = {}) {
	const pkgRoot = resolveNativePackageRoot({ platform, arch, fromUrl });
	if (!pkgRoot) return undefined;
	const candidate = join(pkgRoot, "manifest.json");
	return isUsableFile(candidate, false, platform) ? candidate : undefined;
}
