#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { chmod, copyFile, lstat, mkdir, readFile, realpath, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { digest } from "./artifact.mjs";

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
	if (platform === "linux" && arch === "x64") {
		return {
			binName: "metis",
			assetPath: fileURLToPath(new URL("../../assets/native-tools/tui/linux-x64/metis", import.meta.url)),
		};
	}
	if (platform === "win32" && arch === "x64") {
		return {
			binName: "metis.exe",
			assetPath: fileURLToPath(new URL("../../assets/native-tools/tui/win32-x64/metis.exe", import.meta.url)),
		};
	}
	return undefined;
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

/**
 * Compute deterministic identity hash for the release-paired `metis` launcher & host payload
 * on the target platform so binary/host updates trigger a fresh managed release.
 */
export async function metisReleasePayloadHash({ platform = process.platform, arch = process.arch } = {}) {
	const hostPath = packagedHostEntryPath();
	await assertPhysicalFile(hostPath, "Metis headless host bundle");
	const hostHash = digest(await readFile(hostPath));
	const asset = packagedMetisAsset(platform, arch);
	if (!asset) {
		return digest(JSON.stringify({ platform, arch, supported: false, hostHash }));
	}
	await assertPhysicalFile(asset.assetPath, "Metis native binary");
	const binHash = digest(await readFile(asset.assetPath));
	return digest(JSON.stringify({ platform, arch, supported: true, binHash, hostHash }));
}

/**
 * Materialize standalone physical `metis` (or `metis.exe`) and paired `metis-tui-host.mjs`
 * inside `<releaseDir>/node_modules/.bin/` without modifying `pi` or `pi.cmd`.
 * Unsupported platforms receive an explicit fail-closed error stub (never silently running JS TUI).
 */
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
			env: { ...process.env, METIS_NODE_BIN: process.env.METIS_NODE_BIN || process.execPath },
		});
		if (result.error) throw result.error;
		process.exitCode = result.status ?? 1;
	} catch (error) {
		process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
		process.exitCode = 1;
	}
}
