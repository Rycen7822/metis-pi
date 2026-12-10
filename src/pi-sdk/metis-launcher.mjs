#!/usr/bin/env node
import { randomUUID } from "node:crypto";
import { spawnSync } from "node:child_process";
import { chmod, copyFile, lstat, mkdir, readFile, realpath, rename, rm, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { digest } from "./artifact.mjs";
import { resolveNativeBinary, resolveNativeManifestPath } from "../native-bin/resolve.mjs";

export const METIS_LAUNCHER_MARKER = "metis-managed-launcher-v1";
export const metisVersion = "1.1.0";
export const formatMetisVersion = (piVersion) => `metis ${metisVersion} (pi ${piVersion})`;
const MAX_LAUNCHER_BYTES = 4096;

export const validRelease = (value) =>
	typeof value === "string" && /^[a-zA-Z0-9][a-zA-Z0-9._+-]{0,127}$/.test(value);

export function releaseMetisBinName(platform = process.platform, arch = process.arch) {
	if (platform === "win32") return arch === "x64" ? "metis.exe" : "metis.cmd";
	return "metis";
}

export function unsupportedPlatformMessage(platform = process.platform, arch = process.arch) {
	return `metis: standalone native TUI is only supported on linux-x64 and win32-x64 (current: ${platform}-${arch}); use 'pi' instead.`;
}

export function packagedMetisAsset(platform = process.platform, arch = process.arch) {
	if (arch !== "x64" || (platform !== "linux" && platform !== "win32")) return undefined;
	const binName = platform === "win32" ? "metis.exe" : "metis";
	const assetPath = resolveNativeBinary(binName, { platform, arch, fromUrl: import.meta.url });
	return assetPath ? { binName, assetPath } : undefined;
}

export function packagedMetisRoot() {
	return fileURLToPath(new URL("../..", import.meta.url));
}

export function packagedHostEntryPath() {
	return fileURLToPath(new URL("../tui-host/dist/metis-tui-host.mjs", import.meta.url));
}

async function assertPhysicalFile(filePath, label) {
	const stat = await lstat(filePath);
	if (!stat.isFile() || stat.isSymbolicLink()) {
		throw new Error(`${label} must be a physical regular file: ${filePath}`);
	}
	return stat;
}

export async function metisReleasePayloadHash({ platform = process.platform, arch = process.arch } = {}) {
	const hostPath = packagedHostEntryPath();
	await assertPhysicalFile(hostPath, "Metis headless host bundle");
	const hostHash = digest(await readFile(hostPath));
	const asset = packagedMetisAsset(platform, arch);
	if (!asset) {
		return digest(JSON.stringify({ platform, arch, supported: false, hostHash }));
	}
	const stat = await assertPhysicalFile(asset.assetPath, "Metis native binary");
	let binHash;
	try {
		const manifestPath = resolveNativeManifestPath({ platform, arch, fromUrl: import.meta.url });
		if (manifestPath) {
			const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
			const entry = manifest?.binaries?.[asset.binName] ?? manifest?.asset;
			if (entry?.bytes === stat.size && typeof entry?.sha256 === "string") {
				binHash = entry.sha256;
			}
		}
	} catch {}
	binHash ??= digest(await readFile(asset.assetPath));
	return digest(JSON.stringify({ platform, arch, supported: true, binHash, hostHash }));
}

export async function syncMetisPackageRoot(releaseDir) {
	const binDir = path.join(releaseDir, "node_modules", ".bin");
	await mkdir(binDir, { recursive: true });
	const expected = `${packagedMetisRoot()}\n`;
	const target = path.join(binDir, "metis-package-root.txt");
	try {
		if ((await readFile(target, "utf8")) === expected) return;
	} catch {}
	await writeFile(target, expected);
}

export async function materializeMetisReleaseBin(
	releaseDir,
	{ platform = process.platform, arch = process.arch } = {},
) {
	const binDir = path.join(releaseDir, "node_modules", ".bin");
	await mkdir(binDir, { recursive: true });

	const hostSource = packagedHostEntryPath();
	await assertPhysicalFile(hostSource, "Metis headless host bundle");
	const hostTarget = path.join(binDir, "metis-tui-host.mjs");
	await copyFile(hostSource, hostTarget);
	if (platform !== "win32") await chmod(hostTarget, 0o755);
	await syncMetisPackageRoot(releaseDir);

	const asset = packagedMetisAsset(platform, arch);
	if (asset) {
		await assertPhysicalFile(asset.assetPath, "Metis native binary");
		const metisTarget = path.join(binDir, asset.binName);
		await copyFile(asset.assetPath, metisTarget);
		if (platform !== "win32") await chmod(metisTarget, 0o755);
		return { supported: true, metisBin: metisTarget, hostEntry: hostTarget };
	}

	const message = unsupportedPlatformMessage(platform, arch);
	if (platform === "win32") {
		const cmdPath = path.join(binDir, "metis.cmd");
		await writeFile(cmdPath, `@echo off\r\necho ${message} 1>&2\r\nexit /b 1\r\n`);
		return { supported: false, metisBin: cmdPath, hostEntry: hostTarget };
	}
	const shPath = path.join(binDir, "metis");
	const escaped = message.replaceAll("'", "'\\''");
	await writeFile(shPath, `#!/bin/sh\nprintf '%s\\n' '${escaped}' >&2\nexit 1\n`, { mode: 0o755 });
	return { supported: false, metisBin: shPath, hostEntry: hostTarget };
}

function renderPosixLauncher(managedRoot, { binName = "metis", win32 = false } = {}) {
	const defaultRoot = (win32 ? managedRoot.replaceAll("\\", "/") : managedRoot).replaceAll("'", "'\\''");
	const nodePathSnippet = win32
		? [
				'if [ -n "${LOCALAPPDATA:-}" ]; then',
				'  if command -v cygpath >/dev/null 2>&1; then',
				'    pi_node_dir=$(cygpath -u "$LOCALAPPDATA")/pi-node/current',
				"  else",
				'    pi_node_dir=$(printf \'%s\' "$LOCALAPPDATA" | sed -e \'s|\\\\|/|g\' -e \'s|^\\([A-Za-z]\\):|/\\1|\')/pi-node/current',
				"  fi",
				'  if [ -x "$pi_node_dir/node.exe" ]; then',
				'    PATH="$pi_node_dir:$PATH"',
				"    export PATH",
				"  fi",
				"fi",
			]
		: [
				'pi_node_bin=${XDG_DATA_HOME:-$HOME/.local/share}/pi-node/current/bin',
				'if [ -x "$pi_node_bin/node" ]; then',
				"  PATH=$pi_node_bin:$PATH",
				"  export PATH",
				"fi",
			];
	return [
		"#!/bin/sh",
		`# ${METIS_LAUNCHER_MARKER}`,
		`metis_root='${defaultRoot}'`,
		'if [ -n "${PI_MANAGED_INSTALL_ROOT:-}" ]; then metis_root=$PI_MANAGED_INSTALL_ROOT; fi',
		"metis_current_file=$metis_root/current-version",
		"metis_current_version=",
		'if ! IFS= read -r metis_current_version < "$metis_current_file" && [ -z "$metis_current_version" ]; then',
		"  printf 'Could not read managed Pi version from %s.\\n' \"$metis_current_file\" >&2",
		"  exit 1",
		"fi",
		...(win32 ? ['cr=$(printf "\\r")', 'metis_current_version=${metis_current_version%"$cr"}'] : []),
		'case "$metis_current_version" in',
		'  ""|.|..|*[!0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz._+-]*)',
		"    printf 'Managed Pi version file is invalid: %s\\n' \"$metis_current_file\" >&2",
		"    exit 1",
		"    ;;",
		"esac",
		`metis_release_bin=$metis_root/releases/$metis_current_version/node_modules/.bin/${binName}`,
		'if [ ! -x "$metis_release_bin" ]; then',
		"  printf 'Managed Metis executable is missing: %s\\n' \"$metis_release_bin\" >&2",
		"  printf 'Run \"pi update --extensions\" to install Metis for this Pi release.\\n' >&2",
		"  exit 1",
		"fi",
		...nodePathSnippet,
		"PI_MANAGED_INSTALL_ROOT=$metis_root",
		"export PI_MANAGED_INSTALL_ROOT",
		'exec "$metis_release_bin" "$@"',
		"",
	].join("\n");
}

function renderWindowsCmdLauncher(managedRoot, binName) {
	const invoke = binName.endsWith(".cmd") ? 'call "%METIS_RELEASE_BIN%" %*' : '"%METIS_RELEASE_BIN%" %*';
	const alnum = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
	return [
		"@echo off",
		`:: ${METIS_LAUNCHER_MARKER}`,
		"setlocal DisableDelayedExpansion",
		'set "METIS_ROOT=%PI_MANAGED_INSTALL_ROOT%"',
		`if not defined METIS_ROOT set "METIS_ROOT=${managedRoot.replaceAll("%", "%%")}"`,
		'set "METIS_CURRENT_FILE=%METIS_ROOT%\\current-version"',
		'set "METIS_CURRENT_VERSION="',
		'if exist "%METIS_CURRENT_FILE%" set /p "METIS_CURRENT_VERSION="<"%METIS_CURRENT_FILE%"',
		"setlocal EnableDelayedExpansion",
		'if not exist "!METIS_CURRENT_FILE!" (',
		'  echo Could not read managed Pi version from "!METIS_CURRENT_FILE!". 1>&2',
		"  exit /b 1",
		")",
		'set "METIS_VER_BAD="',
		'if not defined METIS_CURRENT_VERSION set "METIS_VER_BAD=1"',
		"if not defined METIS_VER_BAD (",
		'  set "METIS_NOQ=!METIS_CURRENT_VERSION:"=!"',
		'  if not "!METIS_NOQ!"=="!METIS_CURRENT_VERSION!" set "METIS_VER_BAD=1"',
		")",
		"if not defined METIS_VER_BAD (",
		'  if not "!METIS_CURRENT_VERSION!"=="!METIS_CURRENT_VERSION:..=!" set "METIS_VER_BAD=1"',
		'  if not "!METIS_CURRENT_VERSION:~128!"=="" set "METIS_VER_BAD=1"',
		'  set "METIS_FIRST=!METIS_CURRENT_VERSION:~0,1!"',
		`  for /f "eol=a delims=${alnum}" %%x in ("0!METIS_FIRST!") do set "METIS_VER_BAD=1"`,
		`  for /f "eol=a delims=${alnum}._+-" %%x in ("0!METIS_CURRENT_VERSION!") do set "METIS_VER_BAD=1"`,
		")",
		"if defined METIS_VER_BAD (",
		'  echo Managed Pi version file is invalid: "!METIS_CURRENT_FILE!" 1>&2',
		"  exit /b 1",
		")",
		`set "METIS_RELEASE_BIN=!METIS_ROOT!\\releases\\!METIS_CURRENT_VERSION!\\node_modules\\.bin\\${binName}"`,
		'if not exist "!METIS_RELEASE_BIN!" (',
		'  echo Managed Metis executable is missing: "!METIS_RELEASE_BIN!" 1>&2',
		'  echo Run "pi update --extensions" to install Metis for this Pi release. 1>&2',
		"  exit /b 1",
		")",
		"endlocal",
		`set "METIS_RELEASE_BIN=%METIS_ROOT%\\releases\\%METIS_CURRENT_VERSION%\\node_modules\\.bin\\${binName}"`,
		'if defined LOCALAPPDATA if exist "%LOCALAPPDATA%\\pi-node\\current\\node.exe" set "PATH=%LOCALAPPDATA%\\pi-node\\current;%PATH%"',
		'set "PI_MANAGED_INSTALL_ROOT=%METIS_ROOT%"',
		invoke,
		"exit /b %ERRORLEVEL%",
		"",
	].join("\r\n");
}

const canonicalDir = (dir) => realpath(dir).catch(() => path.resolve(dir));

async function resolveLauncherDirs({ managedRoot, entrypointPath, platform }) {
	const primary = path.join(path.dirname(managedRoot), "bin");
	if (platform !== process.platform || typeof entrypointPath !== "string") return [primary];
	const trimmed = entrypointPath.trim();
	const absolute = platform === "win32" ? /^(?:[A-Za-z]:\\|\\\\)/.test(trimmed) : trimmed.startsWith("/");
	if (!absolute || !(await lstat(trimmed).catch(() => undefined))) return [primary];
	const sibling = path.dirname(trimmed);
	const [primaryKey, siblingKey] = await Promise.all([canonicalDir(primary), canonicalDir(sibling)]);
	const same = platform === "win32" ? primaryKey.toLowerCase() === siblingKey.toLowerCase() : primaryKey === siblingKey;
	return same ? [primary] : [primary, sibling];
}

async function writeManagedLauncherFile(targetPath, content, { executable }) {
	try {
		const stat = await lstat(targetPath);
		const ownedByMetis = !stat.isSymbolicLink() && stat.isFile() && stat.size <= MAX_LAUNCHER_BYTES;
		const existing = ownedByMetis ? await readFile(targetPath, "utf8") : "";
		if (!existing.includes(METIS_LAUNCHER_MARKER)) {
			return { status: "skipped", warning: `Preserved existing non-Metis command at ${targetPath}.` };
		}
		if (existing === content && (!executable || (stat.mode & 0o111) === 0o111)) return { status: "current" };
	} catch (error) {
		if (error.code !== "ENOENT") throw error;
	}

	const temporary = path.join(path.dirname(targetPath), `.metis-launcher-${randomUUID()}.tmp`);
	let owned = false;
	try {
		await writeFile(temporary, content, { encoding: "utf8", flag: "wx", mode: executable ? 0o755 : 0o644 });
		owned = true;
		if (executable) await chmod(temporary, 0o755);
		await rename(temporary, targetPath);
		owned = false;
		return { status: "installed" };
	} finally {
		if (owned) await rm(temporary, { force: true }).catch(() => {});
	}
}

export async function syncMetisCommandLaunchers({
	managedRoot,
	entrypointPath,
	platform = process.platform,
	arch = process.arch,
}) {
	const binName = releaseMetisBinName(platform, arch);
	const files = platform === "win32"
		? [
				{ name: "metis.cmd", content: renderWindowsCmdLauncher(managedRoot, binName), executable: false, primary: true },
				{ name: "metis", content: renderPosixLauncher(managedRoot, { binName, win32: true }), executable: false, primary: false },
			]
		: [{ name: "metis", content: renderPosixLauncher(managedRoot, { binName }), executable: true, primary: true }];

	const dirs = await resolveLauncherDirs({ managedRoot, entrypointPath, platform });
	const launchers = [];
	const warnings = [];
	for (const dir of dirs) {
		try {
			await mkdir(dir, { recursive: true });
			for (const entry of files) {
				const targetPath = path.join(dir, entry.name);
				const result = await writeManagedLauncherFile(targetPath, entry.content, { executable: entry.executable });
				if (result.warning) warnings.push(result.warning);
				else if (entry.primary) launchers.push(targetPath);
			}
		} catch (error) {
			warnings.push(`Could not register 'metis' command in ${dir}: ${error.message}`);
		}
	}
	return { launchers, warnings };
}

export async function resolveManagedMetisBin({
	managedRoot,
	platform = process.platform,
	arch = process.arch,
} = {}) {
	const asset = packagedMetisAsset(platform, arch);
	if (!asset) throw new Error(unsupportedPlatformMessage(platform, arch));
	const root = path.resolve(
		managedRoot ??
			process.env.PI_MANAGED_INSTALL_ROOT ??
			path.join(process.env.PI_CODING_AGENT_DIR || path.join(homedir(), ".pi", "agent"), "install"),
	);
	const canonical = await realpath(root);
	const name = (await readFile(path.join(canonical, "current-version"), "utf8")).trim();
	if (!validRelease(name)) throw new Error("Invalid managed Pi current-version pointer");
	const metisBin = path.join(canonical, "releases", name, "node_modules", ".bin", asset.binName);
	await assertPhysicalFile(metisBin, "Managed Metis executable");
	return metisBin;
}

async function isMainModule(entryArg, moduleUrl) {
	if (!entryArg) return false;
	const target = fileURLToPath(moduleUrl);
	try {
		return (await realpath(entryArg)) === (await realpath(target));
	} catch {
		return path.resolve(entryArg) === path.resolve(target);
	}
}

if (await isMainModule(process.argv[1], import.meta.url)) {
	try {
		const bin = await resolveManagedMetisBin();
		const result = spawnSync(bin, process.argv.slice(2), {
			stdio: "inherit",
			env: {
				...process.env,
				METIS_NODE_BIN: process.env.METIS_NODE_BIN || process.execPath,
				METIS_PACKAGE_ROOT: process.env.METIS_PACKAGE_ROOT || packagedMetisRoot(),
			},
		});
		if (result.error) throw result.error;
		process.exitCode = result.status ?? 1;
	} catch (error) {
		process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
		process.exitCode = 1;
	}
}
