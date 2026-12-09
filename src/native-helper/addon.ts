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
	sessionStoreOpen?: (reqJson: string) => number;
	sessionStoreClose?: (handle: number, truncateCheckpoint: number) => number;
	sessionStoreSetHeader?: (handle: number, headerLine: string) => number;
	sessionStoreGetHeader?: (handle: number) => string | null;
	sessionStoreAppend?: (handle: number, rawLine: string) => number;
	sessionStoreAppendBatch?: (handle: number, rawLinesJson: string) => string;
	sessionStoreRewrite?: (handle: number, headerLine: string, rawLinesJson: string) => string;
	sessionStoreReadMetaAll?: (handle: number) => string;
	sessionStoreReadEntryBySeq?: (handle: number, seq: number, restoreAttachments: number) => string | null;
	sessionStoreReadEntryById?: (handle: number, id: string, restoreAttachments: number) => string | null;
	sessionStoreReadEntriesBySeqs?: (handle: number, seqsJson: string, restoreAttachments: number) => string;
	sessionStoreReadTailVisible?: (handle: number, limit: number, restoreAttachments: number) => string;
	sessionStoreReadActiveContext?: (handle: number, leafId: string, restoreAttachments: number) => string;
	sessionStoreSealCold?: (handle: number, maxBlocks: number, ignoreCompaction: number) => string;
	sessionStoreCheckpoint?: (handle: number, mode: string) => string;
	sessionStoreWalBytes?: (handle: number) => number;
	sessionStoreExportJsonl?: (handle: number, outPath: string) => number;
	sessionStoreQuickCheckStatus?: (handle: number) => string;
	sessionStoreSummary?: (dbPath: string) => string | null;
	sessionStoreReadUsageLines?: (dbPath: string, afterSeq: number) => string;
	sessionStoreMigrateJsonl?: (jsonlPath: string, dbPath: string, syncMode: string, keepBackup: number) => string;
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
