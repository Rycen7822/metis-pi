import { readFileSync } from "node:fs";
import { mkdir, open, readdir, readFile, rename, stat, unlink, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, dirname, isAbsolute, join, resolve } from "node:path";
import { isMetisConfigTable, readMetisConfigSection } from "../configuration/store.ts";
import { getSessionStoreBridge, isSqliteSessionPath } from "../session-store/index.ts";
import {
  computeInsights,
  INSIGHT_CTX_HIGH_THRESHOLD,
  INSIGHT_CTX_LOW_THRESHOLD,
  MISS_MAX_CACHE_READ,
  MISS_MIN_PREV_CONTEXT,
  projectLabelFromCwd,
  TTL_GAP_MS,
} from "./insights.ts";
import {
  AUXILIARY_MODEL,
  AUXILIARY_PROVIDER,
  AUXILIARY_THINKING_LEVEL,
  makeHourlyKey,
  TAB_ORDER,
  type BaseStats,
  type CachedFileState,
  type ChildToolUsage,
  type CollectProgress,
  type CollectUsageOptions,
  type HourlyCell,
  type HourlyKey,
  type ModelStats,
  type ParsedSessionFile,
  type PeriodBounds,
  type PeriodRawData,
  type ProviderStats,
  type SessionMessage,
  type TabName,
  type TimeFilteredStats,
  type TokenStats,
  type ToolUsageRecord,
  type TrendInfo,
  type UsageAmount,
  type UsageData,
  type UsagePersistedState,
  type UsageSettings,
  type UsageViewMode,
  VIEW_ORDER,
} from "./types.ts";

const NEWLINE = 0x0a;
const HOUR_MS = 3_600_000;
const DAY_MS = 24 * HOUR_MS;
const DIR_CONCURRENCY = 8;
const STAT_CONCURRENCY = 16;
const DEFAULT_PARSE_CONCURRENCY = 4;
const PARSE_YIELD_EVERY_LINES = 2000;
const AGGREGATE_YIELD_EVERY_FILES = 200;
const PROGRESS_REPORT_EVERY = 100;
const LARGE_TOOL_RESULT_BYTES = 64 * 1024;
const CACHE_VERSION = 1;
const EXCLUDED_PROVIDERS = new Set(["faux-provider", "fake-provider"]);

const PAT_ASSISTANT_C = Buffer.from('"role":"assistant"');
const PAT_ASSISTANT_S = Buffer.from('"role": "assistant"');
const PAT_TOOL_RESULT_C = Buffer.from('"role":"toolResult"');
const PAT_TOOL_RESULT_S = Buffer.from('"role": "toolResult"');
const PAT_USAGE_C = Buffer.from('"usage":{');
const PAT_USAGE_S = Buffer.from('"usage": {');
const PAT_SESSION_C = Buffer.from('"type":"session"');
const PAT_SESSION_S = Buffer.from('"type": "session"');
const PAT_THINKING_C = Buffer.from('"type":"thinking_level_change"');
const PAT_THINKING_S = Buffer.from('"type": "thinking_level_change"');
const PAT_COMPACTION_C = Buffer.from('"type":"compaction"');
const PAT_COMPACTION_S = Buffer.from('"type": "compaction"');
const PAT_CTX_EDIT_C = Buffer.from('"type":"context_edit"');
const PAT_CTX_EDIT_S = Buffer.from('"type": "context_edit"');
const PAT_BRANCH_SUM_C = Buffer.from('"type":"branch_summary"');
const PAT_BRANCH_SUM_S = Buffer.from('"type": "branch_summary"');
const PAT_SUBAGENT_C = Buffer.from('"toolName":"subagent"');
const PAT_SUBAGENT_S = Buffer.from('"toolName": "subagent"');
const PAT_SUBAGENT_WAIT_C = Buffer.from('"toolName":"subagent_wait"');
const PAT_SUBAGENT_WAIT_S = Buffer.from('"toolName": "subagent_wait"');

const PROP_ID = Buffer.from('"id":');
const PROP_TIMESTAMP = Buffer.from('"timestamp":');
const PROP_MESSAGE = Buffer.from('"message":');
const PROP_TOOL_NAME = Buffer.from('"toolName":');
const PROP_DETAILS = Buffer.from('"details":');
const PROP_USAGE = Buffer.from('"usage":');
const DIRECT_CHILD_PROPS = new Set(["usage", "sessionFile"]);

export function getAgentDir(): string {
  return process.env.PI_CODING_AGENT_DIR || join(homedir(), ".pi", "agent");
}

export function readUsageSettings(agentDir: string): UsageSettings {
  const { value } = readMetisConfigSection(agentDir, "usage");
  if (!isMetisConfigTable(value)) {
    return { enabled: true, rememberView: false, rememberPeriod: false, exportDir: "" };
  }
  return {
    enabled: typeof value.enabled === "boolean" ? value.enabled : true,
    rememberView: typeof value.rememberView === "boolean" ? value.rememberView : false,
    rememberPeriod: typeof value.rememberPeriod === "boolean" ? value.rememberPeriod : false,
    exportDir: typeof value.exportDir === "string" ? value.exportDir.trim() : "",
  };
}

export function getUsageStatePath(agentDir: string): string {
  return join(agentDir, "usage-state.json");
}

export function getDefaultCachePath(agentDir = getAgentDir()): string {
  return join(agentDir, "usage-cache.json");
}

export async function loadUsageState(agentDir: string, settings: UsageSettings): Promise<UsagePersistedState> {
  if (!settings.rememberView && !settings.rememberPeriod) return {};
  try {
    const raw = JSON.parse(await readFile(getUsageStatePath(agentDir), "utf8")) as Record<string, unknown>;
    const out: UsagePersistedState = {};
    if (settings.rememberView && typeof raw.view === "string" && (VIEW_ORDER as readonly string[]).includes(raw.view)) {
      out.view = raw.view as UsageViewMode;
    }
    if (settings.rememberPeriod && typeof raw.period === "string" && (TAB_ORDER as readonly string[]).includes(raw.period)) {
      out.period = raw.period as TabName;
    }
    return out;
  } catch {
    return {};
  }
}

export async function saveUsageState(agentDir: string, settings: UsageSettings, state: UsagePersistedState): Promise<void> {
  const statePath = getUsageStatePath(agentDir);
  if (!settings.rememberView && !settings.rememberPeriod) {
    await unlink(statePath).catch(() => {});
    return;
  }
  const payload: UsagePersistedState = {};
  if (settings.rememberView && state.view) payload.view = state.view;
  if (settings.rememberPeriod && state.period) payload.period = state.period;
  const tmp = join(agentDir, `.usage-state-${process.pid}-${Date.now()}.tmp`);
  await mkdir(agentDir, { recursive: true });
  await writeFile(tmp, `${JSON.stringify(payload)}\n`, "utf8");
  await rename(tmp, statePath);
}

function sessionDirSetting(settingsPath: string): string | undefined {
  try {
    const parsed = JSON.parse(readFileSync(settingsPath, "utf8")) as Record<string, unknown>;
    return typeof parsed.sessionDir === "string" && parsed.sessionDir.trim() ? parsed.sessionDir.trim() : undefined;
  } catch {
    return undefined;
  }
}

export function getSessionsDir(agentDir = getAgentDir(), cwd = process.cwd()): string {
  const flag = process.argv.lastIndexOf("--session-dir");
  const configured = (flag >= 0 ? process.argv[flag + 1] : undefined)
    || process.env.PI_CODING_AGENT_SESSION_DIR
    || sessionDirSetting(join(cwd, ".pi", "settings.json"))
    || sessionDirSetting(join(agentDir, "settings.json"));
  return configured ? resolve(configured.replace(/^~(?=\/|$)/, homedir())) : join(agentDir, "sessions");
}

async function getAllSessionFiles(sessionsDir: string, signal?: AbortSignal): Promise<string[]> {
  const files: string[] = [];
  const queue: string[] = [sessionsDir];
  let active = 0;

  await new Promise<void>((resolveAll) => {
    const pump = () => {
      if (signal?.aborted) {
        if (active === 0) resolveAll();
        return;
      }
      while (active < DIR_CONCURRENCY && queue.length > 0) {
        const dir = queue.pop()!;
        active++;
        readdir(dir, { withFileTypes: true })
          .then((entries) => {
            if (signal?.aborted) return;
            for (const entry of entries) {
              const entryPath = join(dir, entry.name);
              if (entry.isDirectory()) queue.push(entryPath);
              else if (entry.isFile() && (entry.name.endsWith(".jsonl") || entry.name.endsWith(".db"))) {
                files.push(entryPath);
              }
            }
          })
          .catch(() => {})
          .finally(() => {
            active--;
            if (queue.length > 0 && !signal?.aborted) pump();
            else if (active === 0) resolveAll();
          });
      }
      if (active === 0) resolveAll();
    };
    pump();
  });

  files.sort();
  return files;
}

const finiteNum = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) ? v : 0);

function parseUsageAmount(value: unknown): UsageAmount | null {
  if (!value || typeof value !== "object") return null;
  const p = value as Record<string, unknown>;
  const costVal = p.cost;
  const cost = typeof costVal === "number"
    ? finiteNum(costVal)
    : costVal && typeof costVal === "object"
      ? finiteNum((costVal as Record<string, unknown>).total)
      : 0;
  const usage: UsageAmount = {
    cost,
    input: finiteNum(p.input),
    output: finiteNum(p.output),
    cacheRead: finiteNum(p.cacheRead),
    cacheWrite: finiteNum(p.cacheWrite),
    reasoning: finiteNum(p.reasoning),
  };
  return usage.cost === 0 && usage.input === 0 && usage.output === 0 && usage.cacheRead === 0 && usage.cacheWrite === 0 ? null : usage;
}

function parsedTimestamp(messageTs: unknown, entryTs: unknown): number {
  const parsed = typeof messageTs === "number" ? messageTs : new Date(String(messageTs ?? entryTs ?? "")).getTime();
  return Number.isFinite(parsed) ? parsed : 0;
}

function auxiliaryMessage(usage: UsageAmount, timestamp: number, sourceId: string): SessionMessage {
  return {
    provider: AUXILIARY_PROVIDER,
    model: AUXILIARY_MODEL,
    thinkingLevel: AUXILIARY_THINKING_LEVEL,
    source: "auxiliary",
    sourceId,
    ...usage,
    timestamp,
    afterContextChange: false,
  };
}

function buildToolUsageRecord(
  toolName: unknown,
  detailsValue: unknown,
  reportedValue: unknown,
  sourceIdValue: unknown,
  messageTs: unknown,
  entryTs: unknown,
): ToolUsageRecord | null {
  const reportedUsage = parseUsageAmount(reportedValue);
  const details = detailsValue && typeof detailsValue === "object" ? (detailsValue as Record<string, unknown>) : null;
  const totalChildUsage = parseUsageAmount(details?.totalChildUsage);
  const knownNested = toolName === "subagent" || toolName === "subagent_wait";
  const children: ChildToolUsage[] = [];
  if (details && Array.isArray(details.results)) {
    for (let i = 0; i < details.results.length; i++) {
      const result = details.results[i];
      if (!result || typeof result !== "object") continue;
      const child = result as Record<string, unknown>;
      const usage = parseUsageAmount(child.usage);
      const sessionFile = typeof child.sessionFile === "string" ? child.sessionFile : "";
      if (usage && (knownNested || totalChildUsage || (reportedUsage && sessionFile))) {
        children.push({ resultIndex: i, sessionFile, usage });
      }
    }
  }
  if (!reportedUsage && children.length === 0) return null;
  return {
    sourceId: typeof sourceIdValue === "string" ? sourceIdValue : "",
    timestamp: parsedTimestamp(messageTs, entryTs),
    reportedUsage,
    runId: details && typeof details.runId === "string" ? details.runId : "",
    children,
  };
}

function skipWs(buf: Buffer, offset: number, limit: number): number {
  while (offset < limit && (buf[offset] === 0x20 || buf[offset] === 0x09 || buf[offset] === 0x0a || buf[offset] === 0x0d)) offset++;
  return offset;
}

function jsonValueEnd(buf: Buffer, offset: number, limit: number): number {
  offset = skipWs(buf, offset, limit);
  if (offset >= limit) return offset;
  const first = buf[offset];
  if (first === 0x22) {
    let escaped = false;
    for (let i = offset + 1; i < limit; i++) {
      const b = buf[i];
      if (escaped) escaped = false;
      else if (b === 0x5c) escaped = true;
      else if (b === 0x22) return i + 1;
    }
    return limit;
  }
  if (first === 0x7b || first === 0x5b) {
    let depth = 0;
    let inStr = false;
    let escaped = false;
    for (let i = offset; i < limit; i++) {
      const b = buf[i];
      if (inStr) {
        if (escaped) escaped = false;
        else if (b === 0x5c) escaped = true;
        else if (b === 0x22) inStr = false;
        continue;
      }
      if (b === 0x22) inStr = true;
      else if (b === 0x7b || b === 0x5b) depth++;
      else if (b === 0x7d || b === 0x5d) {
        depth--;
        if (depth === 0) return i + 1;
      }
    }
    return limit;
  }
  let end = offset;
  while (end < limit && buf[end] !== 0x2c && buf[end] !== 0x5d && buf[end] !== 0x7d) end++;
  return end;
}

function parseJsonRange(buf: Buffer, start: number, end: number): unknown {
  if (end <= start) return undefined;
  try {
    return JSON.parse(buf.toString("utf8", start, end));
  } catch {
    return undefined;
  }
}

function parsePropValue(buf: Buffer, prop: Buffer, from: number, to: number, last = false): unknown {
  const idx = last ? buf.lastIndexOf(prop, to - 1) : buf.indexOf(prop, from);
  if (idx < from || idx >= to) return undefined;
  const start = skipWs(buf, idx + prop.length, to);
  return parseJsonRange(buf, start, jsonValueEnd(buf, start, to));
}

function scanDirectProps(buf: Buffer, objectStart: number, limit: number, wanted: Set<string>): {
  end: number;
  values: Map<string, [number, number]>;
} {
  const values = new Map<string, [number, number]>();
  let cursor = objectStart + 1;
  while (cursor < limit) {
    cursor = skipWs(buf, cursor, limit);
    if (buf[cursor] === 0x7d) return { end: cursor + 1, values };
    if (buf[cursor] === 0x2c) { cursor++; continue; }
    if (buf[cursor] !== 0x22) return { end: jsonValueEnd(buf, objectStart, limit), values };
    const keyEnd = jsonValueEnd(buf, cursor, limit);
    const colon = skipWs(buf, keyEnd, limit);
    if (buf[colon] !== 0x3a) return { end: jsonValueEnd(buf, objectStart, limit), values };
    const valStart = skipWs(buf, colon + 1, limit);
    const valEnd = jsonValueEnd(buf, valStart, limit);
    const key = buf.toString("utf8", cursor + 1, keyEnd - 1);
    if (wanted.has(key)) values.set(key, [valStart, valEnd]);
    if (valEnd <= valStart) return { end: limit, values };
    cursor = valEnd;
  }
  return { end: limit, values };
}

function scanChildResults(buf: Buffer, arrayStart: number, limit: number): { end: number; results: Record<string, unknown>[] } {
  const results: Record<string, unknown>[] = [];
  let cursor = arrayStart + 1;
  while (cursor < limit) {
    cursor = skipWs(buf, cursor, limit);
    if (buf[cursor] === 0x5d) return { end: cursor + 1, results };
    if (buf[cursor] === 0x2c) { cursor++; continue; }
    if (buf[cursor] === 0x7b) {
      const scanned = scanDirectProps(buf, cursor, limit, DIRECT_CHILD_PROPS);
      const u = scanned.values.get("usage");
      const sf = scanned.values.get("sessionFile");
      results.push({
        usage: u ? parseJsonRange(buf, u[0], u[1]) : undefined,
        sessionFile: sf ? parseJsonRange(buf, sf[0], sf[1]) : undefined,
      });
      if (scanned.end <= cursor) return { end: limit, results };
      cursor = scanned.end;
      continue;
    }
    const valEnd = jsonValueEnd(buf, cursor, limit);
    if (valEnd <= cursor) return { end: limit, results };
    cursor = valEnd;
  }
  return { end: limit, results };
}

function scanLargeDetails(buf: Buffer, objectStart: number, limit: number): { end: number; details: Record<string, unknown> } {
  const details: Record<string, unknown> = { results: [] };
  let cursor = objectStart + 1;
  while (cursor < limit) {
    cursor = skipWs(buf, cursor, limit);
    if (buf[cursor] === 0x7d) return { end: cursor + 1, details };
    if (buf[cursor] === 0x2c) { cursor++; continue; }
    if (buf[cursor] !== 0x22) return { end: jsonValueEnd(buf, objectStart, limit), details };
    const keyEnd = jsonValueEnd(buf, cursor, limit);
    const colon = skipWs(buf, keyEnd, limit);
    if (buf[colon] !== 0x3a) return { end: jsonValueEnd(buf, objectStart, limit), details };
    const valStart = skipWs(buf, colon + 1, limit);
    const key = buf.toString("utf8", cursor + 1, keyEnd - 1);
    let valEnd: number;
    if (key === "results" && buf[valStart] === 0x5b) {
      const scanned = scanChildResults(buf, valStart, limit);
      details.results = scanned.results;
      valEnd = scanned.end;
    } else {
      valEnd = jsonValueEnd(buf, valStart, limit);
      if (key === "runId" || key === "totalChildUsage") details[key] = parseJsonRange(buf, valStart, valEnd);
    }
    if (valEnd <= valStart) return { end: limit, details };
    cursor = valEnd;
  }
  return { end: limit, details };
}

function parseLargeToolResultLine(line: Buffer): ToolUsageRecord | null {
  const msgOffset = line.indexOf(PROP_MESSAGE);
  if (msgOffset < 0) return null;
  const detailsOffset = line.indexOf(PROP_DETAILS, msgOffset);
  let detailsEnd = -1;
  let details: Record<string, unknown> | null = null;
  if (detailsOffset >= 0) {
    const start = skipWs(line, detailsOffset + PROP_DETAILS.length, line.length);
    if (line[start] === 0x7b) {
      const scanned = scanLargeDetails(line, start, line.length);
      detailsEnd = scanned.end;
      details = scanned.details;
    }
  }
  const reportedUsage = detailsEnd >= 0
    ? parsePropValue(line, PROP_USAGE, detailsEnd, line.length)
    : parsePropValue(line, PROP_USAGE, msgOffset, line.length, true);
  const sourceId = parsePropValue(line, PROP_ID, 0, msgOffset);
  const entryTs = parsePropValue(line, PROP_TIMESTAMP, 0, msgOffset);
  const msgTs = parsePropValue(line, PROP_TIMESTAMP, msgOffset, line.length, true);
  const toolName = parsePropValue(line, PROP_TOOL_NAME, msgOffset, detailsOffset >= 0 ? detailsOffset : line.length);
  return buildToolUsageRecord(toolName, details, reportedUsage, sourceId, msgTs, entryTs);
}

function lineMightBeRelevant(line: Buffer): boolean {
  const head = line.length > 1024 ? line.subarray(0, 1024) : line;
  if (head.includes(PAT_ASSISTANT_C) || head.includes(PAT_ASSISTANT_S)) return true;
  if (head.includes(PAT_TOOL_RESULT_C) || head.includes(PAT_TOOL_RESULT_S)) {
    if (head.includes(PAT_SUBAGENT_C) || head.includes(PAT_SUBAGENT_S)
      || head.includes(PAT_SUBAGENT_WAIT_C) || head.includes(PAT_SUBAGENT_WAIT_S)) return true;
    const tail = line.length > 4096 ? line.subarray(line.length - 4096) : line;
    return tail.includes(PAT_USAGE_C) || tail.includes(PAT_USAGE_S);
  }
  return head.includes(PAT_SESSION_C) || head.includes(PAT_THINKING_C) || head.includes(PAT_COMPACTION_C)
    || head.includes(PAT_CTX_EDIT_C) || head.includes(PAT_BRANCH_SUM_C) || head.includes(PAT_SESSION_S)
    || head.includes(PAT_THINKING_S) || head.includes(PAT_COMPACTION_S) || head.includes(PAT_CTX_EDIT_S)
    || head.includes(PAT_BRANCH_SUM_S);
}

export async function parseSessionBuffer(
  buffer: Buffer,
  signal?: AbortSignal,
  seed?: { sessionId: string; cwd: string; thinkingLevel: string; contextChangePending: boolean },
): Promise<ParsedSessionFile> {
  const messages: SessionMessage[] = [];
  const toolUsages: ToolUsageRecord[] = [];
  let sessionId = seed?.sessionId ?? "";
  let cwd = seed?.cwd ?? "";
  let thinkingLevel = seed?.thinkingLevel ?? "";
  let contextChangePending = seed?.contextChangePending ?? false;
  let start = 0;
  let lineNumber = 0;

  while (start < buffer.length) {
    let end = buffer.indexOf(NEWLINE, start);
    if (end === -1) end = buffer.length;
    lineNumber++;
    if (lineNumber % PARSE_YIELD_EVERY_LINES === 0) {
      await new Promise<void>((r) => setImmediate(r));
      if (signal?.aborted) {
        return { sessionId, cwd, messages, toolUsages, tailThinkingLevel: thinkingLevel, tailContextChangePending: contextChangePending };
      }
    }
    const lineBuf = buffer.subarray(start, end);
    if (end > start && lineMightBeRelevant(lineBuf)) {
      const head = lineBuf.subarray(0, Math.min(1024, lineBuf.length));
      if (lineBuf.length > LARGE_TOOL_RESULT_BYTES && head.includes(PAT_TOOL_RESULT_C)) {
        const toolUsage = parseLargeToolResultLine(lineBuf);
        if (toolUsage) toolUsages.push(toolUsage);
        start = end + 1;
        continue;
      }
      try {
        const entry = JSON.parse(buffer.toString("utf8", start, end)) as Record<string, unknown>;
        if (entry.type === "session") {
          if (typeof entry.id === "string") sessionId = entry.id;
          if (typeof entry.cwd === "string") cwd = entry.cwd;
        } else if (entry.type === "thinking_level_change") {
          if (typeof entry.thinkingLevel === "string") thinkingLevel = entry.thinkingLevel;
        } else if (entry.type === "compaction") {
          const usage = parseUsageAmount(entry.usage);
          const sid = typeof entry.id === "string" ? entry.id : "";
          if (usage) messages.push(auxiliaryMessage(usage, parsedTimestamp(undefined, entry.timestamp), sid));
          contextChangePending = true;
        } else if (entry.type === "context_edit") {
          contextChangePending = true;
        } else if (entry.type === "branch_summary") {
          const usage = parseUsageAmount(entry.usage);
          const sid = typeof entry.id === "string" ? entry.id : "";
          if (usage) messages.push(auxiliaryMessage(usage, parsedTimestamp(undefined, entry.timestamp), sid));
        } else if (entry.type === "message" && entry.message && typeof entry.message === "object") {
          const msg = entry.message as Record<string, unknown>;
          if (msg.role === "assistant" && msg.usage && typeof msg.usage === "object"
            && typeof msg.provider === "string" && typeof msg.model === "string") {
            const u = msg.usage as Record<string, unknown>;
            const costObj = u.cost && typeof u.cost === "object" ? (u.cost as Record<string, unknown>) : null;
            messages.push({
              provider: msg.provider,
              model: msg.model,
              thinkingLevel,
              source: "assistant",
              sourceId: "",
              cost: typeof u.cost === "number" ? finiteNum(u.cost) : finiteNum(costObj?.total),
              input: finiteNum(u.input),
              output: finiteNum(u.output),
              cacheRead: finiteNum(u.cacheRead),
              cacheWrite: finiteNum(u.cacheWrite),
              reasoning: finiteNum(u.reasoning),
              timestamp: parsedTimestamp(msg.timestamp, entry.timestamp),
              afterContextChange: contextChangePending,
            });
            contextChangePending = false;
          } else if (msg.role === "toolResult") {
            const tu = buildToolUsageRecord(msg.toolName, msg.details, msg.usage, entry.id, msg.timestamp, entry.timestamp);
            if (tu) toolUsages.push(tu);
          }
        }
      } catch {}
    }
    start = end + 1;
  }

  return { sessionId, cwd, messages, toolUsages, tailThinkingLevel: thinkingLevel, tailContextChangePending: contextChangePending };
}

function extractHeaderSessionId(headerLine: string | null | undefined): string {
  if (!headerLine) return "";
  try {
    const parsed = JSON.parse(headerLine) as { type?: unknown; id?: unknown };
    return parsed.type === "session" && typeof parsed.id === "string" ? parsed.id : "";
  } catch {
    return "";
  }
}

async function parseSqliteSessionFile(
  filePath: string,
  size: number,
  cached: CachedFileState | undefined,
  signal?: AbortSignal,
): Promise<ParsedSessionFile | null> {
  const bridge = getSessionStoreBridge();
  if (!bridge) return null;
  try {
    const canIncrement = cached !== undefined
      && cached.sqliteMaxSeq !== undefined
      && cached.sqliteMaxSeq > 0
      && cached.sqliteRewriteGen !== undefined
      && cached.parsed.sessionId.length > 0
      && size >= cached.size;
    if (canIncrement) {
      const batch = bridge.readUsageLines(filePath, cached.sqliteMaxSeq!);
      if (signal?.aborted) return null;
      const headerId = extractHeaderSessionId(batch.headerLine);
      const rewriteMatches = batch.rewriteGen !== undefined && batch.rewriteGen === cached.sqliteRewriteGen;
      if (rewriteMatches && batch.maxSeq >= cached.sqliteMaxSeq! && (!headerId || headerId === cached.parsed.sessionId)) {
        if (batch.lines.length === 0) {
          return { ...cached.parsed, sqliteMaxSeq: batch.maxSeq, sqliteRewriteGen: batch.rewriteGen };
        }
        const delta = await parseSessionBuffer(Buffer.from(`${batch.lines.join("\n")}\n`, "utf8"), signal, {
          sessionId: cached.parsed.sessionId,
          cwd: cached.parsed.cwd,
          thinkingLevel: cached.parsed.tailThinkingLevel,
          contextChangePending: cached.parsed.tailContextChangePending,
        });
        if (signal?.aborted) return null;
        return {
          sessionId: delta.sessionId || cached.parsed.sessionId,
          cwd: delta.cwd || cached.parsed.cwd,
          messages: delta.messages.length ? [...cached.parsed.messages, ...delta.messages] : cached.parsed.messages,
          toolUsages: delta.toolUsages.length ? [...cached.parsed.toolUsages, ...delta.toolUsages] : cached.parsed.toolUsages,
          tailThinkingLevel: delta.tailThinkingLevel,
          tailContextChangePending: delta.tailContextChangePending,
          sqliteMaxSeq: batch.maxSeq,
          sqliteRewriteGen: batch.rewriteGen,
        };
      }
    }
    const batch = bridge.readUsageLines(filePath, 0);
    if (signal?.aborted) return null;
    const parts: string[] = [];
    if (batch.headerLine) parts.push(batch.headerLine);
    for (const line of batch.lines) parts.push(line);
    if (parts.length === 0) return null;
    const parsed = await parseSessionBuffer(Buffer.from(`${parts.join("\n")}\n`, "utf8"), signal);
    return signal?.aborted
      ? null
      : {
          ...parsed,
          sqliteMaxSeq: batch.maxSeq,
          ...(batch.rewriteGen !== undefined ? { sqliteRewriteGen: batch.rewriteGen } : {}),
        };
  } catch {
    return null;
  }
}

async function parseFileIncremental(
  filePath: string,
  size: number,
  cached: CachedFileState | undefined,
  signal?: AbortSignal,
): Promise<ParsedSessionFile | null> {
  if (isSqliteSessionPath(filePath)) {
    return parseSqliteSessionFile(filePath, size, cached, signal);
  }
  if (cached && cached.size > 0 && size > cached.size && cached.parsed.sessionId) {
    let fh;
    try {
      fh = await open(filePath, "r");
      const deltaLen = size - cached.size;
      const probeBuf = Buffer.allocUnsafe(deltaLen + 1);
      const { bytesRead } = await fh.read(probeBuf, 0, deltaLen + 1, cached.size - 1);
      if (bytesRead === deltaLen + 1 && probeBuf[0] === NEWLINE) {
        const delta = await parseSessionBuffer(probeBuf.subarray(1), signal, {
          sessionId: cached.parsed.sessionId,
          cwd: cached.parsed.cwd,
          thinkingLevel: cached.parsed.tailThinkingLevel,
          contextChangePending: cached.parsed.tailContextChangePending,
        });
        if (signal?.aborted) return null;
        return {
          sessionId: delta.sessionId || cached.parsed.sessionId,
          cwd: delta.cwd || cached.parsed.cwd,
          messages: delta.messages.length ? [...cached.parsed.messages, ...delta.messages] : cached.parsed.messages,
          toolUsages: delta.toolUsages.length ? [...cached.parsed.toolUsages, ...delta.toolUsages] : cached.parsed.toolUsages,
          tailThinkingLevel: delta.tailThinkingLevel,
          tailContextChangePending: delta.tailContextChangePending,
        };
      }
    } catch {
      // Fall through to full read.
    } finally {
      await fh?.close().catch(() => {});
    }
  }
  let buffer: Buffer;
  try {
    buffer = await readFile(filePath);
  } catch {
    return null;
  }
  const parsed = await parseSessionBuffer(buffer, signal);
  return signal?.aborted ? null : parsed;
}

type CachedUsageTuple = [number, number, number, number, number, number];
type CachedMsgTuple = [number, number, number, number, number, number, number, number, number, number, 0 | 1, 0 | 1, number];
type CachedChildTuple = [number, number, CachedUsageTuple];
type CachedToolTuple = [number, number, CachedUsageTuple | null, number, CachedChildTuple[]];

interface CacheFileEntry {
  size: number;
  mtimeMs: number;
  walSize?: number;
  walMtimeMs?: number;
  sqliteMaxSeq?: number;
  sqliteRewriteGen?: number;
  sessionId: string;
  cwd: string;
  tailThinkingLevel: string;
  tailContextChangePending: 0 | 1;
  messages: CachedMsgTuple[];
  toolUsages: CachedToolTuple[];
}

function unpackUsage(v: unknown): UsageAmount | null {
  if (!Array.isArray(v) || v.length !== 6 || v.some((x) => typeof x !== "number" || !Number.isFinite(x))) return null;
  return { cost: v[0], input: v[1], output: v[2], cacheRead: v[3], cacheWrite: v[4], reasoning: v[5] };
}

const packUsage = (u: UsageAmount): CachedUsageTuple => [u.cost, u.input, u.output, u.cacheRead, u.cacheWrite, u.reasoning];

export async function loadUsageCache(cachePath: string): Promise<Map<string, CachedFileState>> {
  const result = new Map<string, CachedFileState>();
  let raw: { version?: unknown; names?: unknown; files?: unknown };
  try {
    raw = JSON.parse(await readFile(cachePath, "utf8")) as { version?: unknown; names?: unknown; files?: unknown };
  } catch {
    return result;
  }
  if (!raw || raw.version !== CACHE_VERSION || !Array.isArray(raw.names) || typeof raw.files !== "object" || !raw.files) {
    return result;
  }
  const names = raw.names as unknown[];
  for (const [filePath, entry] of Object.entries(raw.files as Record<string, CacheFileEntry>)) {
    if (!entry || typeof entry.size !== "number" || typeof entry.mtimeMs !== "number"
      || typeof entry.sessionId !== "string" || typeof entry.cwd !== "string"
      || !Array.isArray(entry.messages) || !Array.isArray(entry.toolUsages)) continue;
    const messages: SessionMessage[] = [];
    let valid = true;
    for (const t of entry.messages) {
      if (!Array.isArray(t) || t.length !== 13) { valid = false; break; }
      const provider = names[t[0]];
      const model = names[t[1]];
      const thinkingLevel = names[t[8]];
      const sourceId = names[t[12]];
      if (typeof provider !== "string" || typeof model !== "string" || typeof thinkingLevel !== "string"
        || typeof sourceId !== "string" || (t[11] !== 0 && t[11] !== 1)) { valid = false; break; }
      messages.push({
        provider,
        model,
        thinkingLevel,
        source: t[11] === 1 ? "auxiliary" : "assistant",
        sourceId,
        cost: Number(t[2]) || 0,
        input: Number(t[3]) || 0,
        output: Number(t[4]) || 0,
        cacheRead: Number(t[5]) || 0,
        cacheWrite: Number(t[6]) || 0,
        timestamp: Number(t[7]) || 0,
        reasoning: Number(t[9]) || 0,
        afterContextChange: t[10] === 1,
      });
    }
    if (!valid) continue;
    const toolUsages: ToolUsageRecord[] = [];
    for (const t of entry.toolUsages) {
      if (!Array.isArray(t) || t.length !== 5 || !Array.isArray(t[4])) { valid = false; break; }
      const sourceId = names[t[0]];
      const runId = names[t[3]];
      const reportedUsage = unpackUsage(t[2]);
      if (typeof sourceId !== "string" || typeof runId !== "string" || (t[2] !== null && !reportedUsage)) { valid = false; break; }
      const children: ChildToolUsage[] = [];
      for (const ct of t[4]) {
        if (!Array.isArray(ct) || ct.length !== 3) { valid = false; break; }
        const sf = names[ct[1]];
        const u = unpackUsage(ct[2]);
        if (typeof ct[0] !== "number" || typeof sf !== "string" || !u) { valid = false; break; }
        children.push({ resultIndex: ct[0], sessionFile: sf, usage: u });
      }
      if (!valid) break;
      toolUsages.push({ sourceId, timestamp: Number(t[1]) || 0, reportedUsage, runId, children });
    }
    if (!valid) continue;
    result.set(filePath, {
      size: entry.size,
      mtimeMs: entry.mtimeMs,
      ...(typeof entry.walSize === "number" && typeof entry.walMtimeMs === "number"
        ? { walSize: entry.walSize, walMtimeMs: entry.walMtimeMs }
        : {}),
      ...(typeof entry.sqliteMaxSeq === "number" && Number.isFinite(entry.sqliteMaxSeq)
        ? { sqliteMaxSeq: entry.sqliteMaxSeq }
        : {}),
      ...(typeof entry.sqliteRewriteGen === "number" && Number.isFinite(entry.sqliteRewriteGen)
        ? { sqliteRewriteGen: entry.sqliteRewriteGen }
        : {}),
      parsed: {
        sessionId: entry.sessionId,
        cwd: entry.cwd,
        messages,
        toolUsages,
        tailThinkingLevel: typeof entry.tailThinkingLevel === "string" ? entry.tailThinkingLevel : "",
        tailContextChangePending: entry.tailContextChangePending === 1,
      },
    });
  }
  return result;
}

export async function saveUsageCache(cachePath: string, states: Map<string, CachedFileState>): Promise<void> {
  const names: string[] = [];
  const idxMap = new Map<string, number>();
  const intern = (s: string): number => {
    let idx = idxMap.get(s);
    if (idx === undefined) { idx = names.length; names.push(s); idxMap.set(s, idx); }
    return idx;
  };
  const files: Record<string, CacheFileEntry> = {};
  for (const [filePath, state] of states) {
    files[filePath] = {
      size: state.size,
      mtimeMs: state.mtimeMs,
      ...(state.walSize !== undefined && state.walMtimeMs !== undefined
        ? { walSize: state.walSize, walMtimeMs: state.walMtimeMs }
        : {}),
      ...(state.sqliteMaxSeq !== undefined ? { sqliteMaxSeq: state.sqliteMaxSeq } : {}),
      ...(state.sqliteRewriteGen !== undefined ? { sqliteRewriteGen: state.sqliteRewriteGen } : {}),
      sessionId: state.parsed.sessionId,
      cwd: state.parsed.cwd,
      tailThinkingLevel: state.parsed.tailThinkingLevel,
      tailContextChangePending: state.parsed.tailContextChangePending ? 1 : 0,
      messages: state.parsed.messages.map((m): CachedMsgTuple => [
        intern(m.provider), intern(m.model), m.cost, m.input, m.output, m.cacheRead, m.cacheWrite, m.timestamp,
        intern(m.thinkingLevel), m.reasoning, m.afterContextChange ? 1 : 0, m.source === "auxiliary" ? 1 : 0,
        intern(m.source === "auxiliary" ? m.sourceId : ""),
      ]),
      toolUsages: state.parsed.toolUsages.map((tu): CachedToolTuple => [
        intern(tu.sourceId), tu.timestamp, tu.reportedUsage ? packUsage(tu.reportedUsage) : null, intern(tu.runId),
        tu.children.map((c): CachedChildTuple => [c.resultIndex, intern(c.sessionFile), packUsage(c.usage)]),
      ]),
    };
  }
  await mkdir(dirname(cachePath), { recursive: true });
  const tmpPath = join(dirname(cachePath), `.usage-cache-${process.pid}-${Date.now()}.tmp`);
  await writeFile(tmpPath, JSON.stringify({ version: CACHE_VERSION, names, files }), "utf8");
  await rename(tmpPath, cachePath);
}

interface ScannedSessionIndex {
  paths: Set<string>;
  fileCountByDir: Map<string, number>;
}

function buildScannedSessionIndex(states: Map<string, CachedFileState>): ScannedSessionIndex {
  const paths = new Set<string>();
  const fileCountByDir = new Map<string, number>();
  for (const [filePath, state] of states) {
    if (!state.parsed.sessionId) continue;
    const resolved = resolve(filePath);
    paths.add(resolved);
    const dir = dirname(resolved);
    fileCountByDir.set(dir, (fileCountByDir.get(dir) ?? 0) + 1);
  }
  return { paths, fileCountByDir };
}

function childSessionScanned(parentPath: string, tool: ToolUsageRecord, child: ChildToolUsage, index: ScannedSessionIndex): boolean {
  if (child.sessionFile) {
    const explicit = isAbsolute(child.sessionFile) ? resolve(child.sessionFile) : resolve(dirname(parentPath), child.sessionFile);
    if (index.paths.has(explicit)) return true;
  }
  if (tool.runId) {
    const stem = parentPath.endsWith(".db") ? basename(parentPath, ".db") : basename(parentPath, ".jsonl");
    const runDir = resolve(dirname(parentPath), stem, tool.runId, `run-${child.resultIndex}`);
    if (index.paths.has(join(runDir, "session.jsonl")) || index.paths.has(join(runDir, "session.db"))
      || index.fileCountByDir.get(runDir) === 1) return true;
  }
  return false;
}

const toolChildId = (tool: ToolUsageRecord, child: ChildToolUsage): string => {
  const sum = child.usage.input + child.usage.output + child.usage.cacheRead + child.usage.cacheWrite;
  return `${tool.sourceId}:${tool.timestamp}:${child.resultIndex}:${sum}`;
};

function resolvedToolChildIds(states: Map<string, CachedFileState>, index: ScannedSessionIndex): Set<string> {
  const resolved = new Set<string>();
  for (const [filePath, state] of states) {
    for (const tool of state.parsed.toolUsages) {
      if (!tool.sourceId) continue;
      for (const child of tool.children) {
        if (childSessionScanned(filePath, tool, child, index)) resolved.add(toolChildId(tool, child));
      }
    }
  }
  return resolved;
}

function toolUsageMessages(
  parentPath: string,
  tool: ToolUsageRecord,
  index: ScannedSessionIndex,
  resolvedChildren: Set<string>,
): SessionMessage[] {
  const isScanned = (c: ChildToolUsage) =>
    childSessionScanned(parentPath, tool, c, index) || (tool.sourceId !== "" && resolvedChildren.has(toolChildId(tool, c)));
  if (tool.reportedUsage) {
    return tool.children.length > 0 && tool.children.every(isScanned)
      ? []
      : [auxiliaryMessage(tool.reportedUsage, tool.timestamp, tool.sourceId)];
  }
  return tool.children
    .filter((c) => !isScanned(c))
    .map((c) => auxiliaryMessage(c.usage, tool.timestamp, tool.sourceId ? `${tool.sourceId}:child:${c.resultIndex}` : ""));
}

const emptyTokens = (): TokenStats => ({ total: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0 });
const emptyModelStats = (): ModelStats => ({ sessions: new Set(), messages: 0, cost: 0, tokens: emptyTokens() });
const emptyProviderStats = (): ProviderStats => ({ sessions: new Set(), messages: 0, cost: 0, tokens: emptyTokens(), models: new Map() });
const emptyFiltered = (): TimeFilteredStats => ({
  providers: new Map(),
  totals: { sessions: 0, messages: 0, cost: 0, tokens: emptyTokens() },
  insights: { insights: [] },
});
const emptyRaw = (): PeriodRawData => ({
  totalCost: 0, assistantCost: 0, auxiliaryCost: 0,
  ctxHigh: { cost: 0, messages: 0 }, ctxLow: { cost: 0, messages: 0 },
  projectCosts: new Map(), sessionCosts: new Map(),
  upfrontCost: 0, ttlMissCost: 0, modelSwitchMissCost: 0, prefixMissCost: 0,
  reasoningTokens: 0, outputTokens: 0, cacheReadTokens: 0, freshTokens: 0,
});

function accumulate(target: BaseStats, cost: number, tokens: TokenStats, countMessage: boolean): void {
  if (countMessage) target.messages++;
  target.cost += cost;
  target.tokens.total += tokens.total;
  target.tokens.input += tokens.input;
  target.tokens.output += tokens.output;
  target.tokens.cacheRead += tokens.cacheRead;
  target.tokens.cacheWrite += tokens.cacheWrite;
}

function addToHourly(hourly: Map<number, Map<HourlyKey, HourlyCell>>, msg: SessionMessage): void {
  if (msg.timestamp <= 0) return;
  const hour = Math.floor(msg.timestamp / HOUR_MS) * HOUR_MS;
  let bucket = hourly.get(hour);
  if (!bucket) { bucket = new Map(); hourly.set(hour, bucket); }
  const key = makeHourlyKey(msg.provider, msg.model, msg.thinkingLevel);
  let cell = bucket.get(key);
  if (!cell) {
    cell = { messages: 0, cost: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 };
    bucket.set(key, cell);
  }
  if (msg.source === "assistant") cell.messages++;
  cell.cost += msg.cost;
  cell.input += msg.input;
  cell.output += msg.output;
  cell.cacheRead += msg.cacheRead;
  cell.cacheWrite += msg.cacheWrite;
  cell.reasoning += msg.reasoning;
}

function periodsForTs(ts: number, b: PeriodBounds): TabName[] {
  const periods: TabName[] = ["allTime"];
  if (ts >= b.todayMs) periods.push("today");
  if (ts >= b.weekStartMs) periods.push("thisWeek");
  else if (ts >= b.lastWeekStartMs) periods.push("lastWeek");
  if (ts >= b.thisMonthStartMs) periods.push("thisMonth");
  if (ts >= b.last30DaysStartMs) periods.push("last30Days");
  return periods;
}

interface MessageMeta {
  gapMs: number;
  prevCtx: number;
  modelSwitched: boolean;
  isSessionStart: boolean;
}

function computePeriodBounds(now: Date): PeriodBounds {
  const startOfToday = new Date(now);
  startOfToday.setHours(0, 0, 0, 0);
  const startOfWeek = new Date(now);
  const dow = startOfWeek.getDay();
  startOfWeek.setDate(startOfWeek.getDate() - (dow === 0 ? 6 : dow - 1));
  startOfWeek.setHours(0, 0, 0, 0);
  const startOfLastWeek = new Date(startOfWeek);
  startOfLastWeek.setDate(startOfLastWeek.getDate() - 7);
  const startOfMonth = new Date(now);
  startOfMonth.setDate(1);
  startOfMonth.setHours(0, 0, 0, 0);
  const startOf30d = new Date(startOfToday);
  startOf30d.setDate(startOf30d.getDate() - 29);
  return {
    todayMs: startOfToday.getTime(),
    weekStartMs: startOfWeek.getTime(),
    lastWeekStartMs: startOfLastWeek.getTime(),
    thisMonthStartMs: startOfMonth.getTime(),
    last30DaysStartMs: startOf30d.getTime(),
    nowMs: now.getTime(),
  };
}

async function runPool<T>(
  items: readonly T[],
  concurrency: number,
  signal: AbortSignal | undefined,
  fn: (item: T) => Promise<void>,
): Promise<void> {
  let next = 0;
  await Promise.all(Array.from({ length: concurrency }, async () => {
    while (next < items.length) {
      if (signal?.aborted) return;
      await fn(items[next++]!);
    }
  }));
}

export async function collectUsageData(options: CollectUsageOptions = {}): Promise<UsageData | null> {
  const signal = options.signal;
  const now = options.now ?? new Date();
  const agentDir = options.agentDir ?? getAgentDir();
  const sessionsDir = options.sessionsDir ?? getSessionsDir(agentDir, options.cwd);
  const cachePath = options.cachePath === undefined ? getDefaultCachePath(agentDir) : options.cachePath;
  const parseConcurrency = Math.max(1, options.parseConcurrency ?? DEFAULT_PARSE_CONCURRENCY);
  const bounds = computePeriodBounds(now);

  const cachePromise = Promise.all([
    cachePath ? stat(cachePath).then(() => true, () => false) : Promise.resolve(false),
    cachePath ? loadUsageCache(cachePath) : Promise.resolve(new Map<string, CachedFileState>()),
  ]);
  const filePaths = await getAllSessionFiles(sessionsDir, signal);
  if (signal?.aborted) return null;

  const fileStats = new Map<string, { size: number; mtimeMs: number; walSize?: number; walMtimeMs?: number }>();
  await runPool(filePaths, STAT_CONCURRENCY, signal, async (fp) => {
    try {
      const st = await stat(fp);
      if (isSqliteSessionPath(fp)) {
        const walSt = await stat(`${fp}-wal`).catch(() => null);
        fileStats.set(fp, {
          size: st.size,
          mtimeMs: st.mtimeMs,
          walSize: walSt?.size ?? 0,
          walMtimeMs: walSt?.mtimeMs ?? 0,
        });
      } else {
        fileStats.set(fp, { size: st.size, mtimeMs: st.mtimeMs });
      }
    } catch {}
  });
  if (signal?.aborted) return null;

  const [cacheExists, previous] = await cachePromise;
  if (signal?.aborted) return null;

  const current = new Map<string, CachedFileState>();
  const toParse: string[] = [];
  for (const fp of filePaths) {
    const st = fileStats.get(fp);
    if (!st) continue;
    const cached = previous.get(fp);
    const walMatches = st.walSize === undefined
      || (cached?.walSize === st.walSize && cached?.walMtimeMs === st.walMtimeMs);
    if (cached && cached.size === st.size && cached.mtimeMs === st.mtimeMs && walMatches) current.set(fp, cached);
    else toParse.push(fp);
  }
  let dirty = toParse.length > 0;
  if (!dirty) {
    for (const fp of previous.keys()) if (!fileStats.has(fp)) { dirty = true; break; }
  }

  const mode: CollectProgress["mode"] = previous.size > 0 ? "update" : cacheExists ? "rebuild" : "first-run";
  let sinceMs: number | null = null;
  if (mode === "update") {
    for (const state of previous.values()) if (state.mtimeMs > (sinceMs ?? 0)) sinceMs = state.mtimeMs;
  }
  let filesParsed = 0;
  const report = () => options.onProgress?.({ mode, filesToParse: toParse.length, filesParsed, sinceMs });
  report();

  await runPool(toParse, parseConcurrency, signal, async (fp) => {
    const st = fileStats.get(fp)!;
    const parsed = await parseFileIncremental(fp, st.size, previous.get(fp), signal);
    if (signal?.aborted) return;
    if (parsed) {
      current.set(fp, {
        size: st.size,
        mtimeMs: st.mtimeMs,
        ...(st.walSize !== undefined && st.walMtimeMs !== undefined
          ? { walSize: st.walSize, walMtimeMs: st.walMtimeMs }
          : {}),
        ...(parsed.sqliteMaxSeq !== undefined ? { sqliteMaxSeq: parsed.sqliteMaxSeq } : {}),
        ...(parsed.sqliteRewriteGen !== undefined ? { sqliteRewriteGen: parsed.sqliteRewriteGen } : {}),
        parsed,
      });
    }
    filesParsed++;
    if (filesParsed % PROGRESS_REPORT_EVERY === 0 || filesParsed === toParse.length) report();
  });

  if (signal?.aborted) {
    if (cachePath && dirty && current.size > 0) {
      const merged = new Map(previous);
      for (const [fp, st] of current) merged.set(fp, st);
      await saveUsageCache(cachePath, merged).catch(() => {});
    }
    return null;
  }
  if (cachePath && dirty) await saveUsageCache(cachePath, current).catch(() => {});

  const data: UsageData = {
    today: emptyFiltered(), thisWeek: emptyFiltered(), lastWeek: emptyFiltered(),
    thisMonth: emptyFiltered(), last30Days: emptyFiltered(), allTime: emptyFiltered(),
    hourly: new Map(), bounds,
  };
  const rawByPeriod: Record<TabName, PeriodRawData> = {
    today: emptyRaw(), thisWeek: emptyRaw(), lastWeek: emptyRaw(),
    thisMonth: emptyRaw(), last30Days: emptyRaw(), allTime: emptyRaw(),
  };
  const costByDayIdx = new Map<number, number>();
  const seenSessions = new Set<string>();
  const seenHashes = new Set<string>();
  const scannedSessions = buildScannedSessionIndex(current);
  const resolvedChildren = resolvedToolChildIds(current, scannedSessions);

  let processed = 0;
  for (const fp of filePaths) {
    const state = current.get(fp);
    if (!state || !state.parsed.sessionId) continue;
    if (++processed % AGGREGATE_YIELD_EVERY_FILES === 0) {
      await new Promise<void>((r) => setImmediate(r));
      if (signal?.aborted) return null;
    }

    const toolMsgs = state.parsed.toolUsages.flatMap((t) => toolUsageMessages(fp, t, scannedSessions, resolvedChildren));
    const rawMsgs = toolMsgs.length ? [...state.parsed.messages, ...toolMsgs] : state.parsed.messages;
    const deduped: SessionMessage[] = [];
    const meta: MessageMeta[] = [];
    let prevAssistant: SessionMessage | null = null;

    for (const m of rawMsgs) {
      if (EXCLUDED_PROVIDERS.has(m.provider)) continue;
      const prev = m.source === "assistant" ? prevAssistant : null;
      if (m.source === "assistant") prevAssistant = m;
      const fpSum = m.input + m.output + m.cacheRead + m.cacheWrite;
      const hash = m.source === "auxiliary" && m.sourceId
        ? `auxiliary:${m.sourceId}:${m.timestamp}:${fpSum}`
        : `${m.source}:${m.timestamp}:${fpSum}`;
      if (seenHashes.has(hash)) continue;
      seenHashes.add(hash);
      deduped.push(m);
      meta.push({
        gapMs: prev && prev.timestamp > 0 && m.timestamp > 0 ? m.timestamp - prev.timestamp : -1,
        prevCtx: prev ? prev.input + prev.cacheRead + prev.cacheWrite : 0,
        modelSwitched: prev !== null && (prev.provider !== m.provider || prev.model !== m.model),
        isSessionStart: false,
      });
    }
    if (!deduped.length) continue;

    const firstIdx = deduped.findIndex((m) => m.source === "assistant");
    if (firstIdx !== -1 && !seenSessions.has(state.parsed.sessionId)) {
      seenSessions.add(state.parsed.sessionId);
      meta[firstIdx]!.isSessionStart = true;
    }

    const project = projectLabelFromCwd(state.parsed.cwd);
    const contributed: Record<TabName, boolean> = {
      today: false, thisWeek: false, lastWeek: false, thisMonth: false, last30Days: false, allTime: false,
    };

    for (let i = 0; i < deduped.length; i++) {
      const msg = deduped[i]!;
      const mm = meta[i]!;
      if (EXCLUDED_PROVIDERS.has(msg.provider)) continue;
      if (msg.timestamp > 0) {
        const dayIdx = Math.floor((msg.timestamp - bounds.todayMs) / DAY_MS);
        costByDayIdx.set(dayIdx, (costByDayIdx.get(dayIdx) ?? 0) + msg.cost);
      }
      addToHourly(data.hourly, msg);
      const tokens: TokenStats = {
        total: msg.input + msg.output + msg.cacheWrite,
        input: msg.input, output: msg.output, cacheRead: msg.cacheRead, cacheWrite: msg.cacheWrite,
      };
      const isAssistant = msg.source === "assistant";
      for (const period of periodsForTs(msg.timestamp, bounds)) {
        const stats = data[period];
        let pStats = stats.providers.get(msg.provider);
        if (!pStats) { pStats = emptyProviderStats(); stats.providers.set(msg.provider, pStats); }
        let mStats = pStats.models.get(msg.model);
        if (!mStats) { mStats = emptyModelStats(); pStats.models.set(msg.model, mStats); }
        mStats.sessions.add(state.parsed.sessionId);
        accumulate(mStats, msg.cost, tokens, isAssistant);
        pStats.sessions.add(state.parsed.sessionId);
        accumulate(pStats, msg.cost, tokens, isAssistant);
        accumulate(stats.totals, msg.cost, tokens, isAssistant);
        contributed[period] = true;

        const raw = rawByPeriod[period];
        raw.totalCost += msg.cost;
        raw.projectCosts.set(project, (raw.projectCosts.get(project) ?? 0) + msg.cost);
        raw.sessionCosts.set(state.parsed.sessionId, (raw.sessionCosts.get(state.parsed.sessionId) ?? 0) + msg.cost);
        if (!isAssistant) { raw.auxiliaryCost += msg.cost; continue; }
        raw.assistantCost += msg.cost;
        const ctx = msg.input + msg.cacheRead + msg.cacheWrite;
        if (ctx >= INSIGHT_CTX_HIGH_THRESHOLD) { raw.ctxHigh.cost += msg.cost; raw.ctxHigh.messages++; }
        else if (ctx < INSIGHT_CTX_LOW_THRESHOLD) { raw.ctxLow.cost += msg.cost; raw.ctxLow.messages++; }
        if (mm.isSessionStart) raw.upfrontCost += msg.cost;
        if (!msg.afterContextChange && mm.prevCtx >= MISS_MIN_PREV_CONTEXT
          && msg.cacheRead < Math.min(MISS_MAX_CACHE_READ, 0.3 * mm.prevCtx)) {
          if (mm.gapMs > TTL_GAP_MS) raw.ttlMissCost += msg.cost;
          else if (mm.gapMs >= 0 && mm.modelSwitched) raw.modelSwitchMissCost += msg.cost;
          else if (mm.gapMs >= 0) raw.prefixMissCost += msg.cost;
        }
        raw.reasoningTokens += msg.reasoning;
        raw.outputTokens += msg.output;
        raw.cacheReadTokens += msg.cacheRead;
        raw.freshTokens += msg.input + msg.cacheWrite;
      }
    }
    for (const period of TAB_ORDER) if (contributed[period]) data[period].totals.sessions++;
  }

  let last7 = 0;
  let prior28 = 0;
  for (const [idx, c] of costByDayIdx) {
    if (idx >= -6) last7 += c;
    else if (idx >= -34) prior28 += c;
  }
  const trend: TrendInfo | null = prior28 > 0 ? { last7Cost: last7, priorWeeklyPace: prior28 / 4 } : null;
  for (const period of TAB_ORDER) data[period].insights = computeInsights(rawByPeriod[period], trend);

  return data;
}
