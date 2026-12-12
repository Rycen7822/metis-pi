import { randomUUID } from "node:crypto";
import { join } from "node:path";
import { ExecOutputArchive } from "./output-archive.ts";
import { normalizePipeOutput, truncateOutput, truncateToTail } from "./output.ts";
import type { BridgeArchiveResponse } from "./bridge-client.ts";
import {
  createBridgeSessionRuntime,
  type BridgeExecProcess,
  type BridgeOutputMeta,
} from "./bridge-session.ts";
import {
  DEFAULT_EXEC_YIELD_TIME_MS,
  DEFAULT_MAX_EMPTY_WRITE_YIELD_TIME_MS,
  DEFAULT_WRITE_YIELD_TIME_MS,
  clampExecYieldTime,
  clampWriteYieldTime,
  normalizeMinEmptyWriteYieldTime,
  normalizeMinNonInteractiveExecYieldTime,
  resolveExecution,
  resolveWorkdir,
} from "./shell.ts";
import { registerAbortHandler, waitForExitOrInactivity } from "./wait.ts";
import { makeExecResult, makeSnapshotResult, makeSnapshotSince, snapshotSession } from "./results.ts";
import { ExecOutputBuffer } from "./output-buffer.ts";

export interface UnifiedExecResult {
	fullOutputPath?: string | undefined;
	fullOutputError?: string | undefined;
	fullOutputBytes?: number | undefined;
	fullOutputComplete?: boolean | undefined;
	fullOutputAppendOnly?: boolean | undefined;
	chunk_id: string;
	wall_time_seconds: number;
	output: string;
	truncated?: boolean | undefined;
	outputOmitted?: string | undefined;
	exit_code?: number | undefined;
	session_id?: number | undefined;
	terminated?: boolean | undefined;
	original_token_count?: number | undefined;
}

export interface ExecSessionSnapshot {
	id: number;
	command: string;
	running: boolean;
	exitCode?: number | undefined;
	startedAt: number;
	updatedAt: number;
	outputTail: string;
	terminating: boolean;
}

export type ExecSessionChangeReason = "start" | "output" | "exit" | "terminate";

export interface ExecCommandInput {
	/** Host-owned archive directory, never a model argument. */
	archiveDirectory?: string | undefined;
	cmd: string;
	workdir?: string | undefined;
	shell?: string | undefined;
	defaultShell?: string | undefined;
	env?: NodeJS.ProcessEnv | undefined;
	tty?: boolean | undefined;
	yield_time_ms?: number | undefined;
	idle_time_ms?: number | undefined;
	max_yield_time_ms?: number | undefined;
	exact_wait?: boolean | undefined;
	max_output_tokens?: number | undefined;
	login?: boolean | undefined;
}

export interface WriteStdinInput {
	session_id: number;
	chars?: string | undefined;
	yield_time_ms?: number | undefined;
	idle_time_ms?: number | undefined;
	exact_wait?: boolean | undefined;
	max_output_tokens?: number | undefined;
}

export interface KillSessionInput {
	session_id: number;
	grace_ms?: number | undefined;
	max_output_tokens?: number | undefined;
}

interface ExecSession {
  id: number;
  process: BridgeExecProcess;
  command: string;
  tty: boolean;
  buffer: ExecOutputBuffer;
  emittedOffset: number;
  outputVersion: number;
  listeners: Set<() => void>;
  nextEmptyPollYieldMs?: number | undefined;
  startedAt: number;
  updatedAt: number;
  finalized: boolean;
  exposed: boolean;
  nativeArchivePreserved: boolean;
  finishQueue: Promise<unknown>;
  readonly exitCode: number | undefined;
  readonly terminating: boolean;
  readonly outputError: string | undefined;
  readonly isClosed: boolean;
}

export type ExecSessionUpdateCallback = (result: UnifiedExecResult) => void;

export interface ExecSessionManager {
	exec(input: ExecCommandInput, cwd: string, signal?: AbortSignal, onUpdate?: ExecSessionUpdateCallback): Promise<UnifiedExecResult>;
	write(input: WriteStdinInput, signal?: AbortSignal, onUpdate?: ExecSessionUpdateCallback): Promise<UnifiedExecResult>;
	kill(input: KillSessionInput, signal?: AbortSignal): Promise<UnifiedExecResult>;
	hasSession(sessionId: number): boolean;
	listSessions(maxOutputChars?: number): ExecSessionSnapshot[];
	onSessionChange(listener: (reason: ExecSessionChangeReason) => void): () => void;
	shutdown(): Promise<void>;
}

export interface ExecSessionManagerOptions {
	env?: NodeJS.ProcessEnv | undefined;
	bridgeBinaryPath?: (() => string | undefined) | undefined;
	defaultExecYieldTimeMs?: number | undefined;
	defaultWriteYieldTimeMs?: number | undefined;
	minNonInteractiveExecYieldTimeMs?: number | undefined;
	minEmptyWriteYieldTimeMs?: number | undefined;
	maxEmptyWriteYieldTimeMs?: number | undefined;
	maxSessionBufferChars?: number | undefined;
}

const MAX_COMPLETED_SESSION_HISTORY = 32;
const MAX_COMPLETED_SESSION_OUTPUT_CHARS = 64 * 1024;
const MAX_COMPLETED_SESSION_OUTPUT_TOKENS = MAX_COMPLETED_SESSION_OUTPUT_CHARS / 4;
const DEFAULT_MAX_TTY_SESSION_BUFFER_CHARS = 1024 * 1024;
const DEFAULT_MAX_PIPE_SESSION_BUFFER_CHARS = 256 * 1024 * 1024;
const TERMINATE_ESCALATE_MS = 2_000;

export function createExecSessionManager(options: ExecSessionManagerOptions = {}): ExecSessionManager {
  let nextSessionId = 1;
  const sessions = new Map<number, ExecSession>();
  const completedResults = new Map<number, UnifiedExecResult>();
  const changeListeners = new Set<(reason: ExecSessionChangeReason) => void>();
  const bridgeSessions = createBridgeSessionRuntime(options.bridgeBinaryPath);
  let shuttingDown = false;
  let shutdownPromise: Promise<void> | undefined;
  const baseEnv: NodeJS.ProcessEnv = { ...(options.env ?? process.env) };
  const defaultExecYieldTimeMs = options.defaultExecYieldTimeMs ?? DEFAULT_EXEC_YIELD_TIME_MS;
  const defaultWriteYieldTimeMs = options.defaultWriteYieldTimeMs ?? DEFAULT_WRITE_YIELD_TIME_MS;
  const minNonInteractiveExecYieldTimeMs = normalizeMinNonInteractiveExecYieldTime(
    options.minNonInteractiveExecYieldTimeMs,
  );
  const minEmptyWriteYieldTimeMs = normalizeMinEmptyWriteYieldTime(options.minEmptyWriteYieldTimeMs);
  const maxEmptyWriteYieldTimeMs = Math.max(
    minEmptyWriteYieldTimeMs,
    options.maxEmptyWriteYieldTimeMs ?? DEFAULT_MAX_EMPTY_WRITE_YIELD_TIME_MS,
  );
  const configuredMaxSessionBufferChars =
    options.maxSessionBufferChars === undefined ? undefined : Math.max(1024, options.maxSessionBufferChars);

  function rememberCompletedResult(sessionId: number, result: UnifiedExecResult): void {
    const bounded = truncateToTail(result.output, MAX_COMPLETED_SESSION_OUTPUT_CHARS);
    completedResults.set(sessionId, {
      ...result,
      output: bounded.removed > 0 ? `[Earlier completed output omitted]\n${bounded.output}` : bounded.output,
    });
    if (completedResults.size <= MAX_COMPLETED_SESSION_HISTORY) return;
    const oldest = completedResults.keys().next().value;
    if (oldest !== undefined) completedResults.delete(oldest);
  }

  function replayCompletedResult(result: UnifiedExecResult, maxOutputTokens?: number): UnifiedExecResult {
    const originalCharCount =
      result.original_token_count === undefined ? result.output.length : result.original_token_count * 4;
    const delivery = truncateOutput(result.output, maxOutputTokens, originalCharCount);
    const truncated = Boolean(result.truncated || result.outputOmitted || delivery.output.length < result.output.length);
    return { ...result, ...delivery, ...(truncated ? { truncated: true } : {}) };
  }

  function archiveInfoFromNative(resp: BridgeArchiveResponse | undefined) {
    if (!resp) return undefined;
    const error = resp.error ?? undefined;
    if (!resp.path) return error ? { fullOutputComplete: false, fullOutputError: error } : undefined;
    return {
      fullOutputPath: resp.path,
      fullOutputBytes: resp.bytes,
      fullOutputComplete: resp.complete && !error,
      fullOutputAppendOnly: true,
      ...(error ? { fullOutputError: error } : {}),
    };
  }

  function applyArchiveInfo(
    target: UnifiedExecResult,
    archive: ReturnType<ExecOutputArchive["info"]>,
    outputError: string | undefined,
  ): void {
    if (!archive) return;
    if ("fullOutputPath" in archive && archive.fullOutputPath && archive.fullOutputComplete && !outputError) {
      delete target.fullOutputError;
    }
    Object.assign(target, archive);
    if (outputError) {
      target.fullOutputComplete = false;
      target.fullOutputError ??= outputError;
    }
  }

  function uncertainNativeArchive(session: ExecSession): BridgeArchiveResponse {
    return {
      ...session.process.cachedArchive,
      bytes: session.process.cachedArchive?.bytes ?? 0,
      complete: false,
      error: session.process.cachedArchive?.error ?? "Could not confirm the full output archive",
    };
  }

  async function preserveNativeArchive(session: ExecSession) {
    session.nativeArchivePreserved = true;
    const receipt = await session.process.preserveArchive(session.outputError).catch(() => uncertainNativeArchive(session));
    return archiveInfoFromNative(receipt ?? session.process.cachedArchive);
  }

  function finishResult(
    session: ExecSession,
    waitMs: number,
    maxOutputTokens?: number,
    options?: { forceTerminate?: boolean },
  ): Promise<UnifiedExecResult> {
    const run = session.finishQueue
      .catch(() => {})
      .then(() => finishResultSerialized(session, waitMs, maxOutputTokens, options));
    session.finishQueue = run.catch(() => {});
    return run;
  }

  async function finalizeCompletedResult(
    session: ExecSession,
    result: UnifiedExecResult,
    totalChars: number,
    maxOutputTokens: number | undefined,
    allowLocalArchive: boolean,
    options?: { terminated?: boolean; forceFinalize?: boolean },
  ): Promise<UnifiedExecResult> {
    const usesNativeArchive = session.process.usesNativeArchive;
    const replaySnapshot = {
      ...result,
      ...truncateOutput(result.output, MAX_COMPLETED_SESSION_OUTPUT_TOKENS, totalChars),
    };
    const delivery = truncateOutput(result.output, maxOutputTokens, totalChars);
    if (delivery.output.length < result.output.length) {
      delivery.output = Buffer.from(delivery.output, "utf16le").toString("utf16le");
    }
    Object.assign(result, delivery);
    // Keep the bounded replay independent of a possibly much larger delivery string.
    replaySnapshot.output = Buffer.from(replaySnapshot.output, "utf16le").toString("utf16le");
    const deliveryTruncated = result.output.length < totalChars || Boolean(result.outputOmitted);
    const replayTruncated = replaySnapshot.output.length < totalChars || Boolean(replaySnapshot.outputOmitted);
    if (deliveryTruncated) result.truncated = true;
    else delete result.truncated;
    if (replayTruncated) replaySnapshot.truncated = true;
    else delete replaySnapshot.truncated;
    if (options?.terminated) {
      result.terminated = true;
      replaySnapshot.terminated = true;
    }
    const truncated = deliveryTruncated || replayTruncated;
    const localArchive = (allowLocalArchive || options?.forceFinalize) && !usesNativeArchive ? session.buffer.archive : undefined;
    if (truncated) localArchive?.preserve();
    if (!options?.forceFinalize && allowLocalArchive && session.emittedOffset !== session.buffer.endOffset) {
      if (usesNativeArchive && truncated) {
        const archive = await preserveNativeArchive(session);
        if (shuttingDown) throw new Error("exec manager is shut down");
        applyArchiveInfo(result, archive, session.outputError);
      }
      return result;
    }

    const archiveAction = truncated || session.nativeArchivePreserved ? "preserve" : "close";
    const receipt = usesNativeArchive
      ? await session.process.finalizeArchive(archiveAction, session.outputError).catch(() => uncertainNativeArchive(session))
      : undefined;
    if (shuttingDown) throw new Error("exec manager is shut down");
    // Close the local archive before reading its receipt; publish replay only after cleanup.
    deleteSession(session);
    const archive = usesNativeArchive ? archiveInfoFromNative(receipt) : localArchive?.info();
    applyArchiveInfo(result, archive, session.outputError);
    applyArchiveInfo(replaySnapshot, archive, session.outputError);
    rememberCompletedResult(session.id, replaySnapshot);
    return result;
  }

  async function settleProcessAfterWait(session: ExecSession, signal?: AbortSignal): Promise<void> {
    await session.process.waitForStartup(signal);
    if (session.process.started && !session.finalized) await session.process.poll(0);
  }

  async function finishResultSerialized(
    session: ExecSession,
    waitMs: number,
    maxOutputTokens?: number,
    options?: { forceTerminate?: boolean },
  ): Promise<UnifiedExecResult> {
    if (shuttingDown) throw new Error("exec manager is shut down");
    if (!sessions.has(session.id)) {
      const completed = completedResults.get(session.id);
      if (completed) {
        const replayed = replayCompletedResult(completed, maxOutputTokens);
        return options?.forceTerminate ? { ...replayed, terminated: true } : replayed;
      }
      throw new Error(`Unknown session_id ${session.id}`);
    }
    const forceTerminate = options?.forceTerminate === true;
    const completed = session.exitCode !== undefined;
    const originalChars = session.buffer.endOffset - session.emittedOffset;
    const result = makeExecResult(session, waitMs, completed || forceTerminate
      ? Math.max(maxOutputTokens ?? 0, MAX_COMPLETED_SESSION_OUTPUT_TOKENS)
      : maxOutputTokens);
    const usesNativeArchive = session.process.usesNativeArchive;
    if (!completed) {
      if (forceTerminate) {
        await session.process.terminate().catch(() => {});
        if (shuttingDown) throw new Error("exec manager is shut down");
        if (!sessions.has(session.id)) throw new Error(`Unknown session_id ${session.id}`);
        const tailChars = session.buffer.endOffset - session.emittedOffset;
        if (tailChars > 0) {
          const tail = makeExecResult(session, waitMs, Math.max(maxOutputTokens ?? 0, MAX_COMPLETED_SESSION_OUTPUT_TOKENS));
          result.output += tail.output;
        }
        result.exit_code = session.exitCode ?? 137;
        delete result.session_id;
        notify(session, "terminate");
        return finalizeCompletedResult(session, result, originalChars + Math.max(0, tailChars), maxOutputTokens, false, {
          terminated: true,
          forceFinalize: true,
        });
      }
      const liveTruncated = result.output.length < originalChars;
      if (usesNativeArchive && (liveTruncated || session.nativeArchivePreserved || session.process.cachedArchive?.path)) {
        const archive = liveTruncated ? await preserveNativeArchive(session) : archiveInfoFromNative(session.process.cachedArchive);
        if (shuttingDown) throw new Error("exec manager is shut down");
        if (!sessions.has(session.id)) throw new Error(`Unknown session_id ${session.id}`);
        applyArchiveInfo(result, archive, session.outputError);
      }
      if (session.exitCode === undefined) {
        exposeSession(session);
        return result;
      }
      // Process exited while preserveNativeArchive awaited: finalize and clean up instead of leaking an unexposed session.
      result.exit_code = session.exitCode;
      delete result.session_id;
      const tailChars = session.buffer.endOffset - session.emittedOffset;
      if (tailChars > 0) {
        const tail = makeExecResult(session, waitMs, Math.max(maxOutputTokens ?? 0, MAX_COMPLETED_SESSION_OUTPUT_TOKENS));
        result.output += tail.output;
      }
      return finalizeCompletedResult(session, result, originalChars + Math.max(0, tailChars), maxOutputTokens, false);
    }
    return finalizeCompletedResult(session, result, originalChars, maxOutputTokens, true,
      forceTerminate ? { terminated: true, forceFinalize: true } : undefined);
  }

  function deleteSession(session: ExecSession): void {
    sessions.delete(session.id);
    for (const listener of [...session.listeners]) listener();
    if (session.process.usesNativeArchive) {
      void session.process.finalizeArchive("close", session.outputError).catch(() => {});
    }
    session.buffer.dispose();
  }

  function notify(session: ExecSession, reason: ExecSessionChangeReason = "output"): void {
    session.updatedAt = Date.now();
    for (const listener of session.listeners) {
      listener();
    }
    if (session.exposed) notifyChanged(reason);
  }

  function notifyChanged(reason: ExecSessionChangeReason): void {
    for (const listener of changeListeners) {
      listener(reason);
    }
  }

  function finalizeSession(session: ExecSession, reason: ExecSessionChangeReason = "exit"): void {
    if (session.finalized) return;
    if (session.outputError) session.buffer.archive?.markIncomplete(session.outputError);
    session.finalized = true;
    notify(session, reason);
  }

  function exposeSession(session: ExecSession): void {
    if (session.exposed || session.exitCode !== undefined) return;
    session.exposed = true;
    notifyChanged("start");
  }

  function appendOutput(session: ExecSession, text: string, meta?: BridgeOutputMeta): void {
    if (session.outputError && !meta?.nativeArchive) session.buffer.archive?.markIncomplete(session.outputError);
    if (text.length === 0) return;
    if (!meta?.nativeArchive) session.buffer.archive?.append(text);
    const output = session.tty || meta?.sanitized ? text : normalizePipeOutput(text);
    session.buffer.append(output);
    session.outputVersion += 1;
    notify(session);
  }

  return {
    exec: async (input, cwd, signal, onUpdate) => {
      if (shuttingDown) throw new Error("exec manager is shut down");
      if (signal?.aborted) throw new Error("Command aborted");
      const requestedShell = input.shell ?? input.defaultShell;
      const execution = resolveExecution(requestedShell, input.cmd, input.env, baseEnv);
      const workdir = resolveWorkdir(cwd, input.workdir);
      const id = nextSessionId++;
      const startedAt = Date.now();
      const archiveThreshold = Math.min(32768, Math.max(256, (input.max_output_tokens ?? 10000) * 4));
      const archivePath = input.archiveDirectory
        ? join(input.archiveDirectory, `exec-${randomUUID()}.log`)
        : undefined;
      const buffer = new ExecOutputBuffer(
        configuredMaxSessionBufferChars ??
          (input.tty ? DEFAULT_MAX_TTY_SESSION_BUFFER_CHARS : DEFAULT_MAX_PIPE_SESSION_BUFFER_CHARS),
        input.archiveDirectory ? new ExecOutputArchive(input.archiveDirectory, archiveThreshold) : undefined,
        Boolean(archivePath && !input.tty),
      );
      const processHandle = bridgeSessions.create({
        processId: `pi-${id}`,
        input: {
          executionCommand: execution.command,
          executionEnv: execution.env,
          ...(input.tty === undefined ? {} : { tty: input.tty }),
          ...(input.login === undefined ? {} : { login: input.login }),
          sanitizePipe: !input.tty,
          ...(archivePath ? { archivePath, archiveThresholdBytes: archiveThreshold } : {}),
          ...(buffer.nativeDirectory ? { delivery: buffer.nativeDirectory } : {}),
        },
        workdir,
        shell: execution.shell,
        ...(signal ? { signal } : {}),
        hooks: {
          isOwned: () => !shuttingDown && sessions.get(id)?.process === processHandle,
          onOutput: (text, meta) => {
            const session = sessions.get(id);
            if (session) appendOutput(session, text, meta);
          },
          onDelivery: (view) => {
            const session = sessions.get(id);
            if (!session) return;
            session.buffer.adoptNativeView(view);
            session.outputVersion++;
            notify(session);
          },
          onExit: () => {
            const session = sessions.get(id);
            if (session) finalizeSession(session);
          },
        },
      });
      const session: ExecSession = {
        id,
        process: processHandle,
        command: input.cmd,
        tty: Boolean(input.tty),
        buffer,
        emittedOffset: 0,
        outputVersion: 0,
        listeners: new Set(),
        startedAt,
        updatedAt: startedAt,
        finalized: false,
        exposed: false,
        nativeArchivePreserved: false,
        finishQueue: Promise.resolve(),
        get exitCode() { return processHandle.exitCode; },
        get terminating() { return processHandle.terminating; },
        get outputError() { return processHandle.outputError; },
        get isClosed() { return shuttingDown || !sessions.has(id); },
      };
      sessions.set(session.id, session);
      const abortCleanup = registerAbortHandler(signal, () => {
        if (session.exitCode === undefined) {
          void session.process.terminate().catch(() => {});
        }
      });

      try {
        onUpdate?.(makeSnapshotResult(session, 0, input.max_output_tokens, true));
        const execYieldMs = input.exact_wait
          ? Math.max(100, input.idle_time_ms ?? input.yield_time_ms ?? defaultExecYieldTimeMs)
          : clampExecYieldTime(
              input.yield_time_ms,
              defaultExecYieldTimeMs,
              session.tty,
              minNonInteractiveExecYieldTimeMs,
              input.max_yield_time_ms,
            );
        const maxExecWaitMs = input.exact_wait
          ? Math.max(execYieldMs, input.max_yield_time_ms ?? input.yield_time_ms ?? execYieldMs)
          : Math.max(execYieldMs, input.max_yield_time_ms ?? execYieldMs);
        const waitedMs = await waitForExitOrInactivity(
          session,
          execYieldMs,
          maxExecWaitMs,
          signal,
          onUpdate ? (elapsed) => onUpdate(makeSnapshotResult(session, elapsed, input.max_output_tokens)) : undefined,
        );
        if (signal?.aborted) {
          throw signal.reason instanceof Error ? signal.reason : new Error("Command aborted");
        }
        if (shuttingDown) throw new Error("exec manager is shut down");
        await settleProcessAfterWait(session, signal);
        if (signal?.aborted) {
          throw signal.reason instanceof Error ? signal.reason : new Error("Command aborted");
        }
        if (shuttingDown) throw new Error("exec manager is shut down");
        if (session.exitCode === undefined)
          session.nextEmptyPollYieldMs = growEmptyPollYield(Math.max(execYieldMs, waitedMs), maxEmptyWriteYieldTimeMs);
        const finished = await finishResult(session, waitedMs, input.max_output_tokens);
        if (signal?.aborted) {
          throw signal.reason instanceof Error ? signal.reason : new Error("Command aborted");
        }
        return finished;
      } catch (error) {
        if (!signal?.aborted) void session.process.terminate().catch(() => {});
        else completedResults.delete(session.id);
        try { deleteSession(session); } catch { /* Preserve the execution failure if cleanup also fails. */ }
        throw error;
      } finally {
        abortCleanup();
      }
    },
    write: async (input, signal, onUpdate) => {
      if (shuttingDown) throw new Error("exec manager is shut down");
      if (signal?.aborted) {
        throw new Error("Command aborted");
      }
      const session = sessions.get(input.session_id);
      if (!session) {
        const completed = completedResults.get(input.session_id);
        if (completed) {
          if ((input.chars ?? "").length > 0) {
            throw new Error(
              `Session ${input.session_id} already exited with code ${completed.exit_code}; cannot write stdin`,
            );
          }
          return replayCompletedResult(completed, input.max_output_tokens);
        }
        throw new Error(`Unknown session_id ${input.session_id}`);
      }
      const updateBaseline = session.buffer.endOffset;
      const chars = input.chars ?? "";
      const isEmptyPoll = chars.length === 0;
      if (!isEmptyPoll) {
        if (!session.tty) {
          throw new Error("stdin is closed for this session; rerun with tty: true to keep stdin open");
        }
        await session.process.write(chars);
        if (signal?.aborted) throw new Error("Command aborted");
        if (shuttingDown) throw new Error("exec manager is shut down");
        if (!sessions.has(session.id)) return await finishResult(session, 0, input.max_output_tokens);
        session.nextEmptyPollYieldMs = undefined;
      }
      onUpdate?.(makeSnapshotSince(session, 0, updateBaseline, input.max_output_tokens));
      const requestedYieldMs = input.exact_wait && input.yield_time_ms !== undefined
        ? Math.max(100, input.yield_time_ms)
        : clampWriteYieldTime(
            input.yield_time_ms,
            defaultWriteYieldTimeMs,
            isEmptyPoll,
            minEmptyWriteYieldTimeMs,
            maxEmptyWriteYieldTimeMs,
          );
      const effectiveYieldMs = isEmptyPoll && !(input.exact_wait && input.yield_time_ms !== undefined)
        ? Math.max(requestedYieldMs, session.nextEmptyPollYieldMs ?? 0)
        : requestedYieldMs;
      const hasUnread = isEmptyPoll && input.idle_time_ms !== undefined && session.buffer.endOffset > session.emittedOffset;
      const idleWaitMs = isEmptyPoll && input.idle_time_ms !== undefined
        ? Math.min(Math.max(100, input.idle_time_ms), effectiveYieldMs)
        : effectiveYieldMs;
      const waitedMs =
        session.exitCode === undefined && !hasUnread
          ? await waitForExitOrInactivity(
              session,
              idleWaitMs,
              effectiveYieldMs,
              signal,
              onUpdate
                ? (elapsedMs) =>
                    onUpdate(makeSnapshotSince(session, elapsedMs, updateBaseline, input.max_output_tokens))
                : undefined,
            )
          : 0;
      if (signal?.aborted) throw new Error("Command aborted");
      if (shuttingDown) throw new Error("exec manager is shut down");
      if (!sessions.has(session.id)) return await finishResult(session, waitedMs, input.max_output_tokens);
      await settleProcessAfterWait(session, signal);
      if (signal?.aborted) throw new Error("Command aborted");
      if (shuttingDown) throw new Error("exec manager is shut down");
      if (!sessions.has(session.id)) return await finishResult(session, waitedMs, input.max_output_tokens);
      if (isEmptyPoll && session.exitCode === undefined && !hasUnread && session.buffer.endOffset === updateBaseline)
        session.nextEmptyPollYieldMs = growEmptyPollYield(effectiveYieldMs, maxEmptyWriteYieldTimeMs);
      return await finishResult(session, waitedMs, input.max_output_tokens);
    },
    kill: async (input, signal) => {
      if (shuttingDown) throw new Error("exec manager is shut down");
      if (signal?.aborted) throw new Error("Command aborted");
      const session = sessions.get(input.session_id);
      if (!session) {
        const completed = completedResults.get(input.session_id);
        if (completed) return { ...replayCompletedResult(completed, input.max_output_tokens), terminated: true };
        throw new Error(`Unknown session_id ${input.session_id}`);
      }
      const graceMs = Math.max(100, input.grace_ms ?? TERMINATE_ESCALATE_MS);
      let waitedMs = 0;
      if (session.exitCode === undefined) {
        await session.process.terminate(signal).catch(() => {});
        if (signal?.aborted) throw new Error("Command aborted");
        const escalate = setTimeout(() => {
          if (!shuttingDown && session.exitCode === undefined) void session.process.terminate().catch(() => {});
        }, graceMs);
        escalate.unref?.();
        try {
          const waitBudget = graceMs + 1_500;
          waitedMs = await waitForExitOrInactivity(session, waitBudget, waitBudget, signal);
        } finally {
          clearTimeout(escalate);
        }
        if (signal?.aborted) throw new Error("Command aborted");
        if (shuttingDown) throw new Error("exec manager is shut down");
        await settleProcessAfterWait(session, signal).catch(() => {});
        if (signal?.aborted) throw new Error("Command aborted");
        if (shuttingDown) throw new Error("exec manager is shut down");
      }
      return await finishResult(session, waitedMs, input.max_output_tokens, { forceTerminate: true });
    },
    hasSession: (sessionId) => sessions.has(sessionId),
    listSessions: (maxOutputChars) => {
      const snapshots: ExecSessionSnapshot[] = [];
      for (const session of sessions.values()) {
        if (!session.exposed) continue;
        if (session.exitCode !== undefined) continue;
        snapshots.push(snapshotSession(session, maxOutputChars));
      }
      return snapshots;
    },
    onSessionChange: (listener) => {
      changeListeners.add(listener);
      return () => changeListeners.delete(listener);
    },
    shutdown: () =>
      (shutdownPromise ??= (async () => {
        shuttingDown = true;
        for (const session of sessions.values()) {
          for (const listener of [...session.listeners]) listener();
        }
        const failures: unknown[] = [];
        try {
          await bridgeSessions.shutdown();
        } catch (error) {
          failures.push(error);
        }
        // A single failed spool removal must not retain other sessions' fds,
        // callbacks or output. Report cleanup failures after releasing all owners.
        for (const session of sessions.values()) {
          try {
            session.buffer.dispose();
          } catch (error) {
            failures.push(error);
          }
        }
        sessions.clear();
        completedResults.clear();
        changeListeners.clear();
        if (failures.length > 0) throw new AggregateError(failures, "Exec session shutdown failed");
      })()),
  };
}

function growEmptyPollYield(currentMs: number, maximumMs: number): number {
	return Math.min(maximumMs, currentMs * 2);
}
