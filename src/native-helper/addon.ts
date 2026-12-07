import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

export interface NativeAddon {
	parseBashPlainCommands(script: string): string | null;
	jsonEscapedLength(text: string): number;
	hashToolResult(toolName: string, resultText: string): string;
	countTokensJson(reqJson: string): string;
	compareTokensJson(reqJson: string): string;
	writeDiffRowsJson(before: string, after: string): string;
	writeDiffFileJson(reqJson: string): string;
}

const require = createRequire(import.meta.url);
let cachedPath: string | undefined;
let cachedAddon: NativeAddon | null = null;
let cachedEnvKey: string | undefined;
let cachedResolvedPath: string | undefined;
const BUNDLED_ADDON_PATH = fileURLToPath(
	new URL(`../../assets/native-tools/addon/${process.platform}-${process.arch}/metis_native.node`, import.meta.url),
);

function resolveAddonPath(): string | undefined {
	if (process.env["METIS_DISABLE_NATIVE_ADDON"] === "1") return undefined;
	const override = process.env["METIS_NATIVE_ADDON_PATH"];
	const envKey = override === undefined ? "__default__" : `override:${override}`;
	if (cachedEnvKey === envKey) return cachedResolvedPath;
	cachedEnvKey = envKey;
	if (override !== undefined) {
		const trimmed = override.trim();
		cachedResolvedPath = trimmed && existsSync(trimmed) ? trimmed : undefined;
		return cachedResolvedPath;
	}
	cachedResolvedPath = existsSync(BUNDLED_ADDON_PATH) ? BUNDLED_ADDON_PATH : undefined;
	return cachedResolvedPath;
}

export function loadNativeAddon(respectHelperOverride = true): NativeAddon | undefined {
	if (respectHelperOverride && process.env["METIS_SERVE_IPC_BIN"] !== undefined) return undefined;
	const path = resolveAddonPath();
	if (!path) return undefined;
	if (cachedPath === path) return cachedAddon ?? undefined;
	cachedPath = path;
	try {
		const loaded = require(path) as Partial<NativeAddon>;
		if (typeof loaded.parseBashPlainCommands === "function" && typeof loaded.jsonEscapedLength === "function") {
			cachedAddon = loaded as NativeAddon;
			return cachedAddon;
		}
	} catch {}
	cachedAddon = null;
	return undefined;
}
