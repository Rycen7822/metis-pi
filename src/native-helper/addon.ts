import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { resolveNativeBinary } from "../native-bin/resolve.mjs";

export interface NativeAddon {
	jsonEscapedLength(text: string): number;
	countTokensJson(reqJson: string): string;
	compareTokensJson(reqJson: string): string;
	writeDiffFileJson(reqJson: string): string;
	condenseWriteBlob?: (targetPath: string, text: string, previewMaxBytes: number, toolName: string) => string;
	sessionStoreOpen?: (reqJson: string) => number;
	sessionStoreClose?: (handle: number, truncateCheckpoint: number) => number;
	sessionStoreSetHeader?: (handle: number, headerLine: string) => number;
	sessionStoreGetHeader?: (handle: number) => string | null;
	sessionStoreAppend?: (handle: number, rawLine: string) => number;
	sessionStoreAppendBatch?: (handle: number, rawLinesJson: string) => string;
	sessionStoreRewrite?: (handle: number, headerLine: string, rawLinesJson: string) => string;
	sessionStoreReadMetaAll?: (handle: number) => string;
	sessionStoreReadMetaExtras?: (handle: number, seqsJson: string) => string;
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

function resolveAddonPath(): string | undefined {
	if (process.env["METIS_DISABLE_NATIVE_ADDON"] === "1") return undefined;
	const override = process.env["METIS_NATIVE_ADDON_PATH"];
	const binDir = process.env["METIS_NATIVE_BIN_DIR"];
	const envKey = `${override ?? "__default__"}|${binDir ?? ""}`;
	if (cachedEnvKey === envKey) return cachedResolvedPath;
	cachedEnvKey = envKey;
	if (override !== undefined) {
		const trimmed = override.trim();
		cachedResolvedPath = trimmed && existsSync(trimmed) ? trimmed : undefined;
		return cachedResolvedPath;
	}
	cachedResolvedPath = resolveNativeBinary("metis_native.node", { fromUrl: import.meta.url });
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
		if (
			typeof loaded.jsonEscapedLength === "function" &&
			typeof loaded.countTokensJson === "function" &&
			typeof loaded.compareTokensJson === "function" &&
			typeof loaded.writeDiffFileJson === "function" &&
			typeof loaded.sessionStoreOpen === "function"
		) {
			cachedAddon = loaded as NativeAddon;
			return cachedAddon;
		}
	} catch {}
	cachedAddon = null;
	return undefined;
}
