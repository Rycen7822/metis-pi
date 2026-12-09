import { loadNativeAddon, type NativeAddon } from "../native-helper/addon.ts";

export interface SessionStoreOpenOptions {
  path: string;
  create?: boolean;
  readOnly?: boolean;
  syncMode?: "normal" | "full";
  skipQuickCheck?: boolean;
}

export interface SessionStoreEntryRowMeta {
  seq: number;
  id: string;
  parentSeq: number;
  typeCode: number;
  roleCode: number;
  flags: number;
  tsMs: number;
  rawLen: number;
  storageKind: number;
  metaExtra?: Record<string, unknown>;
}

export interface SessionStoreSummary {
  headerLine: string | null;
  entryCount: number;
  messageCount?: number;
  visibleCount: number;
  maxSeq: number;
  lastTsMs: number;
  firstTsMs: number;
  firstUserSeq: number | null;
  lastSessionInfoSeq: number | null;
  hasCompaction: boolean;
}

export interface SessionStoreUsageScanBatch {
  maxSeq: number;
  rewriteGen?: number;
  headerLine: string | null;
  lines: string[];
}

export interface SessionStoreSealStats {
  blocksCreated: number;
  entriesSealed: number;
  rawBytesSealed: number;
  compressedBytesSealed: number;
  skippedOversized: number;
  sealedThroughSeq: number;
}

export interface SessionStoreCheckpointResult {
  busy: number;
  logFrames: number;
  checkpointedFrames: number;
}

export interface SessionStoreBridge {
  open(options: SessionStoreOpenOptions): number;
  close(handle: number, truncateCheckpoint?: boolean): void;
  setHeader(handle: number, headerLine: string): void;
  getHeader(handle: number): string | null;
  append(handle: number, rawLine: string): number;
  appendBatch(handle: number, rawLines: string[]): number[];
  rewrite(handle: number, headerLine: string, rawLines: string[]): number[];
  readMetaAll(handle: number): SessionStoreEntryRowMeta[];
  readMetaExtras?(handle: number, seqs: number[]): (Record<string, unknown> | null)[];
  readEntryBySeq(handle: number, seq: number, restoreAttachments?: boolean): string | null;
  readEntryById(handle: number, id: string, restoreAttachments?: boolean): string | null;
  readEntriesBySeqs(handle: number, seqs: number[], restoreAttachments?: boolean): (string | null)[];
  readTailVisible(handle: number, limit: number, restoreAttachments?: boolean): string[];
  readActiveContext(handle: number, leafId?: string, restoreAttachments?: boolean): string[];
  sealCold(handle: number, maxBlocks?: number, ignoreCompaction?: boolean): SessionStoreSealStats;
  checkpoint(handle: number, mode: "PASSIVE" | "FULL" | "RESTART" | "TRUNCATE"): SessionStoreCheckpointResult;
  walBytes(handle: number): number;
  exportJsonl(handle: number, outPath: string): number;
  quickCheckStatus(handle: number): string;
  summary(dbPath: string): SessionStoreSummary | null;
  readUsageLines(dbPath: string, afterSeq: number): SessionStoreUsageScanBatch;
  migrateJsonl(jsonlPath: string, dbPath: string, syncMode?: "normal" | "full", keepBackup?: boolean): unknown;
}

export const GLOBAL_SESSION_STORE_BRIDGE_KEY = "__metisSessionStoreBridgeV1";

function hasSessionStoreFns(addon: NativeAddon | undefined): addon is Required<NativeAddon> {
  return Boolean(
    addon
      && typeof addon.sessionStoreOpen === "function"
      && typeof addon.sessionStoreAppend === "function"
      && typeof addon.sessionStoreReadEntryBySeq === "function",
  );
}

let cachedBridge: SessionStoreBridge | null | undefined;

export function getSessionStoreBridge(): SessionStoreBridge | undefined {
  if (cachedBridge !== undefined) return cachedBridge ?? undefined;
  const addon = loadNativeAddon(false);
  if (!hasSessionStoreFns(addon)) {
    cachedBridge = null;
    return undefined;
  }
  const bridge: SessionStoreBridge = {
    open: (options) => addon.sessionStoreOpen(JSON.stringify(options)),
    close: (handle, truncateCheckpoint = false) => {
      addon.sessionStoreClose(handle, truncateCheckpoint ? 1 : 0);
    },
    setHeader: (handle, headerLine) => {
      addon.sessionStoreSetHeader(handle, headerLine);
    },
    getHeader: (handle) => addon.sessionStoreGetHeader(handle),
    append: (handle, rawLine) => addon.sessionStoreAppend(handle, rawLine),
    appendBatch: (handle, rawLines) => JSON.parse(addon.sessionStoreAppendBatch(handle, JSON.stringify(rawLines))) as number[],
    rewrite: (handle, headerLine, rawLines) =>
      JSON.parse(addon.sessionStoreRewrite(handle, headerLine, JSON.stringify(rawLines))) as number[],
    readMetaAll: (handle) => JSON.parse(addon.sessionStoreReadMetaAll(handle)) as SessionStoreEntryRowMeta[],
    ...(typeof addon.sessionStoreReadMetaExtras === "function"
      ? {
          readMetaExtras: (handle: number, seqs: number[]) =>
            JSON.parse(addon.sessionStoreReadMetaExtras!(handle, JSON.stringify(seqs))) as (Record<string, unknown> | null)[],
        }
      : {}),
    readEntryBySeq: (handle, seq, restoreAttachments = true) =>
      addon.sessionStoreReadEntryBySeq(handle, seq, restoreAttachments ? 1 : 0),
    readEntryById: (handle, id, restoreAttachments = true) =>
      addon.sessionStoreReadEntryById(handle, id, restoreAttachments ? 1 : 0),
    readEntriesBySeqs: (handle, seqs, restoreAttachments = true) =>
      JSON.parse(addon.sessionStoreReadEntriesBySeqs(handle, JSON.stringify(seqs), restoreAttachments ? 1 : 0)) as (string | null)[],
    readTailVisible: (handle, limit, restoreAttachments = true) =>
      JSON.parse(addon.sessionStoreReadTailVisible(handle, limit, restoreAttachments ? 1 : 0)) as string[],
    readActiveContext: (handle, leafId = "", restoreAttachments = true) =>
      JSON.parse(addon.sessionStoreReadActiveContext(handle, leafId, restoreAttachments ? 1 : 0)) as string[],
    sealCold: (handle, maxBlocks = 10, ignoreCompaction = false) =>
      JSON.parse(addon.sessionStoreSealCold(handle, maxBlocks, ignoreCompaction ? 1 : 0)) as SessionStoreSealStats,
    checkpoint: (handle, mode) =>
      JSON.parse(addon.sessionStoreCheckpoint(handle, mode)) as SessionStoreCheckpointResult,
    walBytes: (handle) => addon.sessionStoreWalBytes(handle),
    exportJsonl: (handle, outPath) => addon.sessionStoreExportJsonl(handle, outPath),
    quickCheckStatus: (handle) => addon.sessionStoreQuickCheckStatus(handle),
    summary: (dbPath) => {
      const raw = addon.sessionStoreSummary(dbPath);
      return raw ? (JSON.parse(raw) as SessionStoreSummary) : null;
    },
    readUsageLines: (dbPath, afterSeq) =>
      JSON.parse(addon.sessionStoreReadUsageLines(dbPath, afterSeq)) as SessionStoreUsageScanBatch,
    migrateJsonl: (jsonlPath, dbPath, syncMode = "normal", keepBackup = true) =>
      JSON.parse(addon.sessionStoreMigrateJsonl(jsonlPath, dbPath, syncMode, keepBackup ? 1 : 0)),
  };
  cachedBridge = bridge;
  return bridge;
}

export function registerGlobalSessionStoreBridge(): SessionStoreBridge | undefined {
  const bridge = getSessionStoreBridge();
  if (bridge) {
    (globalThis as Record<string, unknown>)[GLOBAL_SESSION_STORE_BRIDGE_KEY] = bridge;
  }
  return bridge;
}

export function isSqliteSessionPath(filePath: string): boolean {
  return filePath.toLowerCase().endsWith(".db");
}
