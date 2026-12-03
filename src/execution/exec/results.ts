import { Type } from "typebox";
export const EXEC_OUTPUT_SCHEMA = Type.Object({
  output: Type.String(), chunk_id: Type.String(), wall_time_seconds: Type.Number(),
  session_id: Type.Optional(Type.Number()), exit_code: Type.Optional(Type.Number()),
  original_token_count: Type.Optional(Type.Number()), interrupted: Type.Optional(Type.Boolean()),
  outputOmitted: Type.Optional(Type.String()),
  fullOutputPath: Type.Optional(Type.String()), fullOutputBytes: Type.Optional(Type.Number()),
  fullOutputComplete: Type.Optional(Type.Boolean()), fullOutputAppendOnly: Type.Optional(Type.Boolean()),
  fullOutputError: Type.Optional(Type.String()),
});
import type { ExecSessionSnapshot, UnifiedExecResult } from "./session-manager.ts";
import { formatUnifiedExecResult } from "./format.ts";
import {
  consumeOutput, generateChunkId, peekOutputSince, peekUnconsumedOutput, type ExecOutputDelivery, type ExecOutputSessionState,
} from "./output.ts";

export interface ExecResultSessionState extends ExecOutputSessionState {
	id: number;
	command: string;
	posixShell?: boolean;
	exitCode: number | null | undefined;
	startedAt: number;
	updatedAt: number;
	terminating: boolean;
	outputError?: string | undefined;
	process: { readonly usesNativeArchive: boolean };
}

function fromSnapshot(
  session: ExecResultSessionState,
  waitMs: number,
  snapshot: ExecOutputDelivery,
  originalChars: number,
): UnifiedExecResult {
  const result: UnifiedExecResult = {
    chunk_id: generateChunkId(),
    wall_time_seconds: waitMs / 1000,
    ...snapshot,
  };
  if (session.posixShell) result.posixShell = true;
  if (session.exitCode === undefined || session.exitCode === null) result.session_id = session.id;
  else result.exit_code = session.exitCode;
  if (snapshot.output.length < originalChars) session.buffer.archive?.preserve();
  Object.assign(result, session.buffer.archive?.info());
  if (session.outputError || (result.outputOmitted && !result.fullOutputPath && !session.process.usesNativeArchive)) {
    result.fullOutputComplete = false;
    result.fullOutputError ??= session.outputError ?? "Full output archive unavailable";
  }
  return result;
}

export function makeExecResult(
  session: ExecResultSessionState,
  waitMs: number,
  maxOutputTokens: number | undefined,
): UnifiedExecResult {
  const originalChars = session.buffer.endOffset - session.emittedOffset;
  return fromSnapshot(session, waitMs, consumeOutput(session, maxOutputTokens), originalChars);
}

export function snapshotSession(session: ExecResultSessionState, maxOutputChars = 8_000): ExecSessionSnapshot {
  return {
    id: session.id,
    command: session.command,
    running: session.exitCode === undefined || session.exitCode === null,
    exitCode: session.exitCode ?? undefined,
    startedAt: session.startedAt,
    updatedAt: session.updatedAt,
    // slice(-0) would mean slice(0) and materialize all retained output; a zero
    // character tail must not read the buffer (or its spool) at all.
    outputTail: maxOutputChars === 0 ? "" : session.buffer.slice(-maxOutputChars),
    terminating: session.terminating,
  };
}

export function makeSnapshotResult(
  session: ExecResultSessionState,
  waitMs: number,
  maxOutputTokens?: number,
  unconsumedOnly = false,
): UnifiedExecResult {
  const start = unconsumedOnly ? session.emittedOffset
    : session.buffer.fallbackStartOffset === undefined ? session.buffer.startOffset : 0;
  const snapshot = unconsumedOnly ? peekUnconsumedOutput(session, maxOutputTokens) : peekOutputSince(session, start, maxOutputTokens);
  return fromSnapshot(session, waitMs, snapshot, session.buffer.endOffset - start);
}

export function makeSnapshotSince(
  session: ExecResultSessionState,
  waitMs: number,
  baselineOffset: number,
  maxOutputTokens?: number,
): UnifiedExecResult {
  return fromSnapshot(
    session,
    waitMs,
    peekOutputSince(session, baselineOffset, maxOutputTokens),
    session.buffer.endOffset - baselineOffset,
  );
}

export function isUnifiedExecResult(details: unknown): details is UnifiedExecResult {
	return typeof details === "object" && details !== null && typeof (details as { output?: unknown }).output === "string";
}

/** Preserve the same evidence in model text, renderer details and codemode output. */
export function execToolResult(result: UnifiedExecResult, command: string) {
	return { content: [{ type: "text" as const, text: formatUnifiedExecResult(result, command) }],
		details: result, structuredContent: execStructuredContent(result) };
}

export function execStructuredContent(result: UnifiedExecResult): Record<string, string | number | boolean> {
  return Object.fromEntries(Object.entries(result).filter(([key, value]) => key !== "posixShell" && value !== undefined));
}
