import { spawn, spawnSync } from "node:child_process";
import type { GoalGate, GoalGateMode } from "./state.ts";

export const DEFAULT_GATE_TIMEOUT_MS = 60_000;
export const DEFAULT_GATE_MAX_RETRIES = 3;
export const GATE_OUTPUT_TAIL_BYTES = 3 * 1024;

export interface GateRunResult {
  readonly gate: GoalGate;
  readonly passed: boolean;
  readonly exitCode: number | null;
  readonly timedOut: boolean;
  readonly aborted: boolean;
  readonly durationMs: number;
  readonly outputTail: string;
}

export interface QualityGatesRun {
  readonly passed: boolean;
  readonly aborted: boolean;
  readonly results: readonly GateRunResult[];
}

function appendTail(current: Buffer, chunk: Buffer, limitBytes: number): Buffer {
  const combined = current.length ? Buffer.concat([current, chunk]) : chunk;
  return combined.length > limitBytes ? combined.subarray(combined.length - limitBytes) : combined;
}

function terminateProcess(pid: number | undefined, signal: NodeJS.Signals): void {
  if (!pid) return;
  if (process.platform === "win32") {
    spawnSync("taskkill", ["/pid", String(pid), "/t", "/f"], {
      stdio: "ignore",
      timeout: 2_000,
      windowsHide: true,
    });
    try { process.kill(pid, "SIGKILL"); } catch { /* Process tree already terminated. */ }
    return;
  }
  try {
    process.kill(-pid, signal);
  } catch {
    try { process.kill(pid, signal); } catch { /* Process already exited. */ }
  }
}

function isProcessGroupAlive(pid: number): boolean {
  try {
    process.kill(-pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException)?.code === "EPERM";
  }
}

function waitForProcessGroupExit(pid: number, deadlineMs: number): Promise<void> {
  if (!isProcessGroupAlive(pid)) return Promise.resolve();
  return new Promise<void>(resolve => {
    const check = () => {
      if (!isProcessGroupAlive(pid)) { resolve(); return; }
      const left = deadlineMs - Date.now();
      if (left <= 0) {
        terminateProcess(pid, "SIGKILL");
        const finalTimer = setTimeout(() => resolve(), 50);
        finalTimer.unref?.();
        return;
      }
      const next = setTimeout(check, Math.min(25, left));
      next.unref?.();
    };
    check();
  });
}

export async function runQualityGate(
  gate: GoalGate,
  cwd: string,
  signal?: AbortSignal,
): Promise<GateRunResult> {
  const startedAt = Date.now();
  if (signal?.aborted) {
    return {
      gate,
      passed: false,
      exitCode: null,
      timedOut: false,
      aborted: true,
      durationMs: 0,
      outputTail: "",
    };
  }
  const timeoutMs = gate.timeoutMs ?? DEFAULT_GATE_TIMEOUT_MS;
  return new Promise<GateRunResult>(resolve => {
    const child = spawn(gate.command, {
      cwd,
      shell: true,
      detached: process.platform !== "win32",
      windowsHide: true,
      stdio: ["ignore", "pipe", "pipe"],
      env: process.env,
    });
    let tail: Buffer = Buffer.alloc(0);
    let timedOut = false;
    let aborted = false;
    let settled = false;
    let killEscalation: ReturnType<typeof setTimeout> | undefined;
    let escalationDeadlineMs = 0;

    const killChild = () => {
      terminateProcess(child.pid, "SIGTERM");
      if (killEscalation) return;
      escalationDeadlineMs = Date.now() + 500;
      killEscalation = setTimeout(() => {
        killEscalation = undefined;
        terminateProcess(child.pid, "SIGKILL");
        child.stdout?.destroy();
        child.stderr?.destroy();
        if (!settled) finish(null);
      }, 500);
      killEscalation.unref?.();
    };

    const timer = setTimeout(() => {
      timedOut = true;
      killChild();
    }, timeoutMs);
    timer.unref?.();

    const onAbort = () => {
      aborted = true;
      killChild();
    };
    signal?.addEventListener("abort", onAbort, { once: true });

    const finish = (exitCode: number | null, errorText?: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      signal?.removeEventListener("abort", onAbort);
      const outputTail = errorText
        ? `${tail.toString("utf8")}${tail.length ? "\n" : ""}${errorText}`.slice(-GATE_OUTPUT_TAIL_BYTES)
        : tail.toString("utf8");
      const deliver = () => {
        if (killEscalation) {
          clearTimeout(killEscalation);
          killEscalation = undefined;
        }
        resolve({
          gate,
          passed: !timedOut && !aborted && exitCode === 0,
          exitCode,
          timedOut,
          aborted,
          durationMs: Math.max(0, Date.now() - startedAt),
          outputTail: outputTail.trim(),
        });
      };
      if ((timedOut || aborted) && process.platform !== "win32" && child.pid && isProcessGroupAlive(child.pid)) {
        void waitForProcessGroupExit(child.pid, escalationDeadlineMs || Date.now() + 500).then(deliver);
        return;
      }
      deliver();
    };

    child.stdout?.on("data", chunk => {
      tail = appendTail(tail, Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk), GATE_OUTPUT_TAIL_BYTES);
    });
    child.stderr?.on("data", chunk => {
      tail = appendTail(tail, Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk), GATE_OUTPUT_TAIL_BYTES);
    });
    child.on("error", err => finish(null, err.message));
    child.on("close", code => finish(code));
  });
}

export async function runQualityGates(
  gates: readonly GoalGate[],
  mode: GoalGateMode,
  cwd: string,
  signal?: AbortSignal,
): Promise<QualityGatesRun> {
  const selected = gates.filter(gate => gate.mode === mode);
  if (selected.length === 0) return { passed: true, aborted: false, results: [] };
  const results: GateRunResult[] = [];
  for (const gate of selected) {
    const result = await runQualityGate(gate, cwd, signal);
    results.push(result);
    if (result.aborted) return { passed: false, aborted: true, results };
    if (!result.passed) return { passed: false, aborted: false, results };
  }
  return { passed: true, aborted: false, results };
}

export function formatGateFailureFeedback(
  results: readonly GateRunResult[],
  attempt: number,
  maxRetries = DEFAULT_GATE_MAX_RETRIES,
): string {
  const failed = results.filter(result => !result.passed);
  const lines: string[] = [`Quality gate failed (attempt ${attempt}/${maxRetries}):`];
  for (const item of failed) {
    const status = item.timedOut
      ? `timed out after ${item.gate.timeoutMs ?? DEFAULT_GATE_TIMEOUT_MS}ms`
      : item.aborted
        ? "aborted"
        : `exit ${item.exitCode ?? "unknown"}`;
    lines.push(`- [${item.gate.mode}] \`${item.gate.command}\` → ${status} (${item.durationMs}ms)`);
    if (item.outputTail) {
      lines.push("```text", item.outputTail, "```");
    }
  }
  return lines.join("\n");
}
