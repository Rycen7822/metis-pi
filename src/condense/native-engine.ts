import { createRequire } from "node:module";
import { getSharedHelperClient, resolveHelperBinary } from "../native-helper/client.ts";
import type { ChainCompressionEntry, SummaryToolCallRef, ToolCallRecord } from "./types.ts";

const HELPER_IDLE_MS = 60_000;
const require = createRequire(import.meta.url);
let o200kEncoderPath: string | undefined;

function getO200kEncoderPath(): string {
  o200kEncoderPath ??= require.resolve("tiktoken/encoders/o200k_base.json");
  return o200kEncoderPath;
}

export interface CompactRecordSnapshot {
  key: string;
  toolCallId: string;
  resultTimestamp?: number;
  archiveOnly?: boolean;
  contentHash?: string;
  toolName: string;
  parentToolCallId?: string;
  isError: boolean;
  metadataUnavailable?: boolean;
  spillPath?: string;
  spillBytes?: number;
  archiveComplete?: boolean;
  archiveSource?: ToolCallRecord["archiveSource"];
  argumentPath?: string;
  argsPreview: string;
  entryId: string;
  position: number;
  resultPreview?: string;
  coldPreview: boolean;
  dedupSource: boolean;
}

export interface SummaryBodySnapshot {
  toolCallIds: string[];
  text: string;
}

export interface CondenseSyncJsonlResponse {
  bytesRead: number;
  totalOffset: number;
  entriesTailed: number;
  skippedLines: number;
  branchEntries: number;
  branchComplete: boolean;
  hasUnindexedLegacyAliases: boolean;
  records?: CompactRecordSnapshot[];
  refs?: SummaryToolCallRef[];
  chains?: ChainCompressionEntry[];
  summaryBodies?: SummaryBodySnapshot[];
  seenSummaryEntryIds?: string[];
}

export interface CondenseDedupMatch {
  hash: string;
  originalKey?: string;
}

export interface RewriteCandidateInput {
  id: string;
  beforeTexts: string[];
  afterTexts: string[];
  piBefore: number;
  piAfter: number;
}

export interface RewriteCandidatePlan {
  id: string;
  piDelta: number;
  proxyBefore: number;
  proxyAfter: number;
  proxyDelta: number;
  coldCost: number;
  forecastSavings: number;
  netSavings: number;
  admitted: boolean;
}

function getHelper() {
  const bin = resolveHelperBinary();
  return bin ? getSharedHelperClient(bin, HELPER_IDLE_MS) : undefined;
}

export async function syncCondenseJsonl(params: {
  sessionKey: string;
  jsonlPath: string;
  leafId?: string;
  reset?: boolean;
  includeSnapshot?: boolean;
}): Promise<CondenseSyncJsonlResponse | null> {
  const client = getHelper();
  if (!client) return null;
  try {
    return await client.request<CondenseSyncJsonlResponse>("condense_sync_jsonl", {
      sessionKey: params.sessionKey,
      jsonlPath: params.jsonlPath,
      ...(params.leafId ? { leafId: params.leafId } : {}),
      reset: Boolean(params.reset),
      includeSnapshot: Boolean(params.includeSnapshot),
    });
  } catch {
    return null;
  }
}

export async function lookupCondenseSummaries(params: {
  sessionKey: string;
  mode: "list" | "text" | "owned" | "has_any";
  toolCallIds: string[];
}): Promise<unknown> {
  const client = getHelper();
  if (!client) return undefined;
  try {
    return await client.request("condense_summary_lookup", {
      sessionKey: params.sessionKey,
      mode: params.mode,
      toolCallIds: params.toolCallIds,
    });
  } catch {
    return undefined;
  }
}

export async function dedupCondenseBatch(
  sessionKey: string,
  items: Array<{ toolName: string; resultText: string }>,
): Promise<CondenseDedupMatch[] | null> {
  const client = getHelper();
  if (!client) return null;
  try {
    return await client.request<CondenseDedupMatch[]>("condense_dedup_lookup", {
      sessionKey,
      items,
    });
  } catch {
    return null;
  }
}

export async function planCondenseRewrite(params: {
  candidates: RewriteCandidateInput[];
  currentTokens: number;
  prefixTokens: number;
  prices: { input: number; cacheRead: number; cacheWrite?: number };
  forecastRequests?: number;
  minGainTokens?: number;
  minGainFraction?: number;
  signal?: AbortSignal;
}): Promise<RewriteCandidatePlan[] | null> {
  const client = getHelper();
  if (!client) return null;
  try {
    const res = await client.request<{ plans: RewriteCandidatePlan[] }>(
      "condense_plan_rewrite",
      {
        encoderPath: getO200kEncoderPath(),
        candidates: params.candidates,
        currentTokens: params.currentTokens,
        prefixTokens: params.prefixTokens,
        prices: params.prices,
        ...(params.forecastRequests !== undefined ? { forecastRequests: params.forecastRequests } : {}),
        ...(params.minGainTokens !== undefined ? { minGainTokens: params.minGainTokens } : {}),
        ...(params.minGainFraction !== undefined ? { minGainFraction: params.minGainFraction } : {}),
      },
      params.signal,
    );
    return res?.plans ?? null;
  } catch {
    return null;
  }
}

export async function closeCondenseSession(sessionKey: string): Promise<void> {
  const client = getHelper();
  if (!client) return;
  try {
    await client.request("condense_close_session", { sessionKey });
  } catch {
    // best-effort daemon state release
  }
}
