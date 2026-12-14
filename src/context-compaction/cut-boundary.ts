import type { AgentMessage } from "@earendil-works/pi-agent-core";
import { ToolCallQueue } from "./receipts.ts";

export interface CutEntryLike {
  readonly messages: readonly AgentMessage[];
}

interface PendingCall {
  readonly entryIndex: number;
}

function startsWithToolResult(messages: readonly AgentMessage[]): boolean {
  for (const msg of messages) {
    if (msg.role === "system") continue;
    return msg.role === "toolResult";
  }
  return false;
}

/** Find a cut index >= 1 that never splits a toolCall from its matching toolResult. */
export function findSafeCompactionCut(entries: readonly CutEntryLike[], preferredCut: number): number {
  const n = entries.length;
  if (n < 2) return -1;

  const diff = new Int32Array(n + 1);
  const queue = new ToolCallQueue<PendingCall>();

  for (let i = 0; i < n; i++) {
    for (const raw of entries[i]!.messages) {
      const msg = raw as unknown as Record<string, unknown>;
      if (msg["role"] === "assistant" && Array.isArray(msg["content"])) {
        for (const block of msg["content"]) {
          if (!block || typeof block !== "object") continue;
          const b = block as Record<string, unknown>;
          if (b["type"] !== "toolCall") continue;
          const id = typeof b["id"] === "string" ? b["id"] : "";
          const name = typeof b["name"] === "string" ? b["name"] : "";
          if (!id) continue;
          queue.push(id, name, { entryIndex: i });
        }
      } else if (msg["role"] === "toolResult") {
        const id = typeof msg["toolCallId"] === "string" ? msg["toolCallId"] : "";
        const name = typeof msg["toolName"] === "string" ? msg["toolName"] : "";
        const found = queue.match(id, name);
        if (found && found.entryIndex < i) {
          diff[found.entryIndex + 1]! += 1;
          diff[i + 1]! -= 1;
        }
      }
    }
  }

  for (const pending of queue.unmatched()) {
    if (pending.entryIndex + 1 < n) {
      diff[pending.entryIndex + 1]! += 1;
      diff[n]! -= 1;
    }
  }

  const safe: boolean[] = new Array(n).fill(false);
  let active = 0;
  for (let i = 0; i < n; i++) {
    active += diff[i]!;
    if (i >= 1 && active === 0 && !startsWithToolResult(entries[i]!.messages)) {
      safe[i] = true;
    }
  }

  const clamped = Math.max(1, Math.min(n - 1, preferredCut));
  if (safe[clamped]) return clamped;
  for (let offset = 1; offset < n; offset++) {
    const earlier = clamped - offset;
    if (earlier >= 1 && safe[earlier]) return earlier;
    const later = clamped + offset;
    if (later < n && safe[later]) return later;
  }
  return -1;
}
