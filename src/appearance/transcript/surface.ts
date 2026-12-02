import type { AgentSessionEvent } from "@earendil-works/pi-coding-agent";
import type { ColorLevel } from "../../presentation/palette.ts";
import type { WriteDiff } from "../../file-changes/diff.ts";
import { resolveNativeMutationPath } from "../../file-changes/path.ts";
import { asRecord, isExplorationTool } from "../../presentation/tool-names.ts";
import { OWNED_NEURAL_SEARCH_ENTRY } from "../../extension-paths.ts";
import { CodemodeViewStore } from "./codemode-view.ts";
import { WriteDiffTracker } from "./write-tracker.ts";
import { TranscriptState, toTranscriptMessage, type TranscriptEvent } from "./state.ts";

const MAX_WRITE_CHANGES = 64;
const MAX_WRITE_CHANGE_BYTES = 4 * 1024 * 1024;

function writeDiffBytes(change: WriteDiff): number {
  if (!change.rows) return 64;
  let bytes = 64;
  for (const row of change.rows) bytes += row.content.length * 2 + 48;
  return bytes;
}

/** Main and embedded transcripts share the event rules, never their state. */
export function createTranscriptSurface(
  colorLevel: ColorLevel,
  sourceInfoFor: (name: string) => unknown,
  onWriteChange?: (toolCallId: string) => void,
) {
  const transcript = new TranscriptState();
  const tracker = new WriteDiffTracker();
  const codemodeViews = new CodemodeViewStore();
  const writeChangeSizes = new Map<string, number>();
  let writeChangeTotalBytes = 0;
  let sessionGeneration = 0;
  const session = { colorLevel, writeChanges: new Map<string, WriteDiff>(), transcript };

  function recordWriteChange(toolCallId: string, change: WriteDiff): void {
    const prevBytes = writeChangeSizes.get(toolCallId);
    if (prevBytes !== undefined) {
      writeChangeTotalBytes -= prevBytes;
      session.writeChanges.delete(toolCallId);
      writeChangeSizes.delete(toolCallId);
    }
    const bytes = writeDiffBytes(change);
    session.writeChanges.set(toolCallId, change);
    writeChangeSizes.set(toolCallId, bytes);
    writeChangeTotalBytes += bytes;
    while (session.writeChanges.size > MAX_WRITE_CHANGES
      || (session.writeChanges.size > 1 && writeChangeTotalBytes > MAX_WRITE_CHANGE_BYTES)) {
      const oldest = session.writeChanges.keys().next().value;
      if (oldest === undefined) break;
      session.writeChanges.delete(oldest);
      writeChangeTotalBytes -= writeChangeSizes.get(oldest) ?? 0;
      writeChangeSizes.delete(oldest);
    }
  }

  function observe(event: AgentSessionEvent, cwd: string): TranscriptEvent["message"] {
    switch (event.type) {
      case "message_start":
      case "message_update":
      case "message_end": {
        if (event.type === "message_end") codemodeViews.recordMessage(event.message);
        const message = toTranscriptMessage(event.message);
        transcript.apply({ type: event.type, message }, event.message);
        return message;
      }
      case "tool_execution_start": {
        const info = sourceInfoFor(event.toolName);
        const source = asRecord(info);
        codemodeViews.start(event, event.toolName === "codemode" && source.source === "builtin" && source.path === "builtin:codemode");
        tracker.trackStart(event.toolCallId, event.toolName, event.args, info, path => resolveNativeMutationPath(cwd, path));
        if (!event.parentToolCallId) transcript.apply({
          type: event.type, toolCallId: event.toolCallId, toolName: event.toolName,
          exploration: event.toolName === "neural_search"
            ? typeof source.source === "string" && source.path === OWNED_NEURAL_SEARCH_ENTRY && isExplorationTool(event.toolName, event.args)
            : undefined,
        });
        break;
      }
      case "tool_execution_end": {
        codemodeViews.finish(event);
        const gen = sessionGeneration;
        const change = tracker.trackEnd(
          event.toolCallId,
          event.toolName,
          sourceInfoFor(event.toolName),
          event.isError,
          asyncChange => {
            if (gen === sessionGeneration) {
              recordWriteChange(event.toolCallId, asyncChange);
              onWriteChange?.(event.toolCallId);
            }
          },
        );
        if (change) recordWriteChange(event.toolCallId, change);
        if (!event.parentToolCallId) transcript.apply({
          type: event.type, toolCallId: event.toolCallId, toolName: event.toolName,
          isError: event.isError === true, imageCount: imageCount(event.result),
        });
        break;
      }
    }
  }

  function reset(): void {
    sessionGeneration++;
    session.writeChanges.clear();
    writeChangeSizes.clear();
    writeChangeTotalBytes = 0;
    tracker.clear();
    codemodeViews.clear();
    transcript.resetSession();
  }

  return { transcript, codemodeViews, session, observe, reset };
}

export type TranscriptSurface = ReturnType<typeof createTranscriptSurface>;

function imageCount(result: unknown): number {
  try {
    const content = asRecord(result).content;
    return Array.isArray(content) ? content.filter(block => asRecord(block).type === "image").length : 0;
  } catch {
    return 0;
  }
}
