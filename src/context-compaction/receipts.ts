import type { AgentMessage } from "@earendil-works/pi-agent-core";

export const COMPACTION_TOOL_RESULT_MAX_CHARS = 2_000;
export const COMPACTION_UNMATCHED_CALLS_MAX_CHARS = 2_000;

interface CallMeta {
  readonly id: string;
  readonly name: string;
  readonly msgIndex: number;
  readonly args?: Record<string, unknown>;
}

const asRecord = (value: unknown): Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};

const isHighSurrogate = (code: number) => code >= 0xd800 && code <= 0xdbff;
const isLowSurrogate = (code: number) => code >= 0xdc00 && code <= 0xdfff;

function safeSliceStart(text: string, maxLen: number): string {
  if (maxLen <= 0) return "";
  if (text.length <= maxLen) return text;
  let end = maxLen;
  if (end > 0 && isHighSurrogate(text.charCodeAt(end - 1))) end--;
  return text.slice(0, end);
}

function safeSliceEnd(text: string, maxLen: number): string {
  if (maxLen <= 0) return "";
  if (text.length <= maxLen) return text;
  let start = text.length - maxLen;
  if (start < text.length && isLowSurrogate(text.charCodeAt(start))) start++;
  return text.slice(start);
}

export function clipTextHeadTail(text: string, maxChars: number): string {
  if (maxChars <= 0) return "";
  if (text.length <= maxChars) return text;
  const sep = "\n...[truncated]...\n";
  if (maxChars <= sep.length + 4) return safeSliceStart(text, maxChars);
  const body = maxChars - sep.length;
  const headLen = Math.ceil(body * 0.55);
  const tailLen = body - headLen;
  return safeSliceStart(text, headLen) + sep + safeSliceEnd(text, tailLen);
}

function compactSingleLine(value: string, maxChars: number): string {
  const flat = value.replace(/\s+/g, " ").trim();
  return flat.length <= maxChars ? flat : `${safeSliceStart(flat, Math.max(1, maxChars - 1))}…`;
}

function summarizeCallArgs(args: Record<string, unknown> | undefined): { command?: string; path?: string; cwd?: string } {
  if (!args) return {};
  const out: { command?: string; path?: string; cwd?: string } = {};
  if (typeof args["command"] === "string" && args["command"].trim()) {
    out.command = compactSingleLine(args["command"], 200);
  }
  if (typeof args["path"] === "string" && args["path"].trim()) {
    out.path = compactSingleLine(args["path"], 160);
  }
  if (typeof args["cwd"] === "string" && args["cwd"].trim()) {
    out.cwd = compactSingleLine(args["cwd"], 140);
  }
  return out;
}

function extractTextParts(content: unknown): { text: string; nonText: unknown[] } {
  if (typeof content === "string") return { text: content, nonText: [] };
  if (!Array.isArray(content)) return { text: "", nonText: [] };
  const texts: string[] = [];
  const nonText: unknown[] = [];
  for (const part of content) {
    if (part && typeof part === "object" && (part as { type?: unknown }).type === "text"
      && typeof (part as { text?: unknown }).text === "string") {
      texts.push((part as { text: string }).text);
    } else {
      nonText.push(part);
    }
  }
  return { text: texts.join("\n"), nonText };
}

function formatReceiptHeader(
  msg: Record<string, unknown>,
  msgIndex: number,
  matched: CallMeta | undefined,
  outputChars: number,
): string {
  const name = typeof msg["toolName"] === "string" && msg["toolName"] ? msg["toolName"] : matched?.name ?? "unknown";
  const callId = typeof msg["toolCallId"] === "string" && msg["toolCallId"] ? msg["toolCallId"] : matched?.id ?? "unknown";
  const isError = msg["isError"] === true;
  const details = asRecord(msg["details"]);
  const parts: string[] = [
    `name=${name}`,
    `call=${compactSingleLine(callId, 64)}`,
    `message=${msgIndex}`,
    matched ? `callMessage=${matched.msgIndex}` : "matchingCall=unavailable",
    `isError=${isError}`,
  ];
  const exitCode = details["exitCode"] ?? details["exit_code"];
  if (typeof exitCode === "number" && Number.isFinite(exitCode)) parts.push(`exitCode=${exitCode}`);
  if (details["timedOut"] === true || details["timed_out"] === true) parts.push("timedOut=true");
  if (details["cancelled"] === true || details["aborted"] === true) parts.push("cancelled=true");
  if (typeof details["signal"] === "string" && details["signal"]) parts.push(`signal=${compactSingleLine(details["signal"], 32)}`);
  const argInfo = summarizeCallArgs(matched?.args);
  const cmd = typeof details["command"] === "string" && details["command"].trim()
    ? compactSingleLine(details["command"], 200)
    : argInfo.command;
  const cwd = typeof details["cwd"] === "string" && details["cwd"].trim()
    ? compactSingleLine(details["cwd"], 140)
    : argInfo.cwd;
  if (cmd) parts.push(`command=${cmd}`);
  if (argInfo.path) parts.push(`path=${argInfo.path}`);
  if (cwd) parts.push(`cwd=${cwd}`);
  parts.push(`outputChars=${outputChars}`);
  return `[Tool receipt: ${parts.join("; ")}]`;
}

function formatUnmatchedBlock(calls: readonly CallMeta[]): string {
  const lines = [
    "[Unmatched tool calls in this summary interval — completion unknown:",
  ];
  for (const call of calls) {
    const info = summarizeCallArgs(call.args);
    const target = info.command ? ` command=${info.command}` : info.path ? ` path=${info.path}` : "";
    lines.push(`- ${call.name} (call=${compactSingleLine(call.id, 64)})${target}`);
  }
  lines.push(
    "Note: applies only within this summary interval. Later retained messages or current workspace state may have settled these calls; "
      + "do not assume success or that they are currently running.]",
  );
  return clipTextHeadTail(lines.join("\n"), COMPACTION_UNMATCHED_CALLS_MAX_CHARS);
}

export class ToolCallQueue<T> {
  readonly #byKey = new Map<string, T[]>();
  readonly #byId = new Map<string, T[]>();
  readonly #matched = new Set<T>();

  push(id: string, name: string, item: T): void {
    const key = `${id}\0${name}`;
    const keyQ = this.#byKey.get(key) ?? [];
    keyQ.push(item);
    this.#byKey.set(key, keyQ);
    const idQ = this.#byId.get(id) ?? [];
    idQ.push(item);
    this.#byId.set(id, idQ);
  }

  #dequeue(queue: T[] | undefined): T | undefined {
    while (queue && queue.length > 0) {
      const candidate = queue.shift()!;
      if (!this.#matched.has(candidate)) {
        this.#matched.add(candidate);
        return candidate;
      }
    }
    return undefined;
  }

  match(id: string, name: string): T | undefined {
    if (id && name) {
      const exact = this.#dequeue(this.#byKey.get(`${id}\0${name}`));
      if (exact) return exact;
    }
    return id ? this.#dequeue(this.#byId.get(id)) : undefined;
  }

  isMatched(item: T): boolean {
    return this.#matched.has(item);
  }

  *unmatched(): IterableIterator<T> {
    for (const queue of this.#byId.values()) {
      for (const item of queue) {
        if (!this.#matched.has(item)) yield item;
      }
    }
  }
}

/** Project structured tool receipts and unmatched-call disclaimers onto a shallow copy for summarization. */
export function projectCompactionReceipts<T extends AgentMessage>(
  messages: readonly T[],
  maxToolResultChars = COMPACTION_TOOL_RESULT_MAX_CHARS,
): T[] {
  const queue = new ToolCallQueue<CallMeta>();
  const matchedByResult = new Map<number, CallMeta>();
  const callsByAssistant = new Map<number, CallMeta[]>();

  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i] as unknown as Record<string, unknown>;
    if (msg["role"] === "assistant" && Array.isArray(msg["content"])) {
      for (const block of msg["content"]) {
        if (!block || typeof block !== "object") continue;
        const b = block as Record<string, unknown>;
        if (b["type"] !== "toolCall") continue;
        const id = typeof b["id"] === "string" ? b["id"] : "";
        const name = typeof b["name"] === "string" ? b["name"] : "unknown";
        if (!id) continue;
        const meta: CallMeta = { id, name, msgIndex: i, args: asRecord(b["arguments"]) };
        queue.push(id, name, meta);
        const list = callsByAssistant.get(i) ?? [];
        list.push(meta);
        callsByAssistant.set(i, list);
      }
    } else if (msg["role"] === "toolResult") {
      const id = typeof msg["toolCallId"] === "string" ? msg["toolCallId"] : "";
      const name = typeof msg["toolName"] === "string" ? msg["toolName"] : "";
      const found = queue.match(id, name);
      if (found) matchedByResult.set(i, found);
    }
  }

  return messages.map((original, i) => {
    const msg = original as unknown as Record<string, unknown>;
    if (msg["role"] === "toolResult") {
      const { text, nonText } = extractTextParts(msg["content"]);
      const header = formatReceiptHeader(msg, i, matchedByResult.get(i), text.length);
      const bodyBudget = Math.max(0, maxToolResultChars - header.length - 1);
      const body = text ? clipTextHeadTail(text, bodyBudget) : "(no text output)";
      const projectedText = bodyBudget > 0 ? `${header}\n${body}` : safeSliceStart(header, maxToolResultChars);
      return {
        ...original,
        content: [{ type: "text", text: projectedText }, ...nonText],
      } as T;
    }
    if (msg["role"] === "assistant") {
      const unmatched = (callsByAssistant.get(i) ?? []).filter(call => !queue.isMatched(call));
      if (unmatched.length > 0 && Array.isArray(msg["content"])) {
        return {
          ...original,
          content: [...msg["content"], { type: "text", text: formatUnmatchedBlock(unmatched) }],
        } as T;
      }
    }
    return original;
  });
}
