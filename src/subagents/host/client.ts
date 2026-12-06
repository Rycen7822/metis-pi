import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { randomUUID } from "node:crypto";
import { accessSync, constants, realpathSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { getPackageDir, type ExtensionContext } from "@earendil-works/pi-coding-agent";
import { metisConfigPath } from "../../configuration/store.ts";
import type { RuntimePackage } from "./runtime-package.ts";
import { getPythonCommand } from "./python.ts";

function isExecutableFile(path: string): boolean {
  try {
    if (!statSync(path).isFile()) return false;
    if (process.platform !== "win32") accessSync(path, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveSubagentBridgeBin(): string | undefined {
  if ((process.platform !== "linux" && process.platform !== "win32") || process.arch !== "x64") return undefined;
  if (process.env.METIS_SUBAGENT_BRIDGE_BIN !== undefined) {
    const override = process.env.METIS_SUBAGENT_BRIDGE_BIN.trim();
    return override && isExecutableFile(override) ? override : undefined;
  }
  const exe = process.platform === "win32" ? "metis_subagent_bridge.exe" : "metis_subagent_bridge";
  const bundled = fileURLToPath(
    new URL(`../../../assets/native-tools/subagent/${process.platform}-x64/${exe}`, import.meta.url),
  );
  return isExecutableFile(bundled) ? bundled : undefined;
}
export class RuntimeError extends Error {
  readonly code: string;
  readonly agent_id?: string;
  readonly run_id?: string;
  readonly request_id?: string;
  constructor(error: { code: string; message: string; agent_id?: string; run_id?: string; request_id?: string }) {
    const ids = [
      error.agent_id && `agent_id=${error.agent_id}`,
      error.run_id && `run_id=${error.run_id}`,
      error.request_id && `request_id=${error.request_id}`,
    ].filter(Boolean);
    super(error.message + (ids.length ? ` (${ids.join(", ")})` : ""));
    this.code = error.code;
    this.agent_id = error.agent_id;
    this.run_id = error.run_id;
    this.request_id = error.request_id;
  }
}
export function isDaemonIdle(error: unknown): error is RuntimeError {
  return error instanceof RuntimeError && error.code === "daemon_idle";
}
interface Pending { resolve: (result: Record<string, unknown>) => void; reject: (error: Error) => void; cleanup: () => void }
interface Bridge {
  child: ChildProcessWithoutNullStreams;
  ready?: Promise<void>;
  fragments: Buffer[];
  frameBytes: number;
  stderr: string;
}

export class SubagentClient {
  private bridge?: Bridge;
  private parking?: Promise<void>;
  private reconnect = false;
  private ended = false;
  private bootTimeout = 120;
  private readonly pending = new Map<string, Pending>();
  private readonly runtime: RuntimePackage;
  private ctx: ExtensionContext;
  private readonly agentDir: string;
  private readonly attached: (scope: string) => void;
  private readonly lease = randomUUID();
  scope?: string;

  constructor(runtime: RuntimePackage, ctx: ExtensionContext, agentDir: string, scope: string | undefined, attached: (scope: string) => void) {
    this.runtime = runtime; this.ctx = ctx; this.agentDir = agentDir; this.scope = scope; this.attached = attached;
  }
  update(ctx: ExtensionContext) { this.ctx = ctx; }
  private fail(bridge: Bridge | undefined, error: Error) {
    if (bridge !== this.bridge) return; // All transport failures, including late writes, have one owner.
    this.ended = true;
    if (bridge) { bridge.fragments.length = 0; bridge.frameBytes = 0; }
    for (const call of this.pending.values()) { call.cleanup(); call.reject(error); }
    bridge?.child.stdin.destroy();
  }
  private receive(bridge: Bridge, chunk: Buffer) {
    if (bridge !== this.bridge) return;
    let start = 0;
    while (start < chunk.length) {
      // LF is ASCII even in UTF8: scan only new bytes, then join a completed
      // frame once so fragmented responses never recopy or rescan the prefix.
      const end = chunk.indexOf(10, start);
      const part = chunk.subarray(start, end < 0 ? chunk.length : end);
      bridge.frameBytes += part.length;
      if (bridge.frameBytes >= this.runtime.maxFrame) { this.fail(bridge, new Error("Subagent response exceeds frame limit")); return; }
      bridge.fragments.push(part);
      if (end < 0) return;
      const line = bridge.fragments.length === 1 ? part : Buffer.concat(bridge.fragments, bridge.frameBytes);
      bridge.fragments.length = 0;
      bridge.frameBytes = 0;
      start = end + 1;
      try {
        const message = JSON.parse(line.toString("utf8"));
        const call = this.pending.get(message.id);
        if (!call) {
          // A cancelled wait may have won the response race. It did not reach
          // Pi, so its reserved attention can be made eligible again.
          const ticket = message.result?._pi_delivery;
          if (ticket && this.scope && !this.ended)
            for (const receipt of ticket.receipts ?? [ticket.id])
              void this.rpc("pi_release", { receipt }).catch(() => {});
          continue;
        }
        call.cleanup();
        if (message.ok) call.resolve(message.result);
        else call.reject(new RuntimeError(message.error));
      } catch { this.fail(bridge, new Error("Invalid subagent protocol response")); return; }
    }
  }
  private send(frame: object) {
    const body = JSON.stringify(frame) + "\n", bridge = this.bridge;
    if (Buffer.byteLength(body) > this.runtime.maxFrame) throw new Error("Subagent request exceeds frame limit");
    if (!bridge || this.ended || bridge.child.stdin.writableLength + Buffer.byteLength(body) > this.runtime.maxFrame)
      throw new Error("Subagent connection unavailable; inspect before retrying a mutation");
    bridge.child.stdin.write(body, error => { if (error) this.fail(bridge, error); });
  }
  private rpc(operation: string, params: object, signal?: AbortSignal, extra?: object): Promise<Record<string, unknown>> {
    if (signal?.aborted) return Promise.reject(signal.reason ?? new Error("Subagent wait cancelled"));
    if (this.pending.size >= 64) return Promise.reject(new Error("Too many subagent requests"));
    const id = randomUUID();
    return new Promise((resolve, reject) => {
      const cancel = () => {
        const call = this.pending.get(id); if (!call) return;
        call.cleanup();
        try { this.send({ cancel: id }); } catch {}
        reject(signal?.reason ?? new Error("Subagent request cancelled; mutation may have committed"));
      };
      const op = this.runtime.tools.find(tool => tool.name === operation)?._op ?? operation;
      const waitSeconds = (params as { timeout_seconds?: number }).timeout_seconds ?? 600;
      const boot = ["spawn", "message", "followup", "soft_interrupt"].includes(op);
      const seconds = op === "wait" ? Math.max(45, waitSeconds + 10) : boot ? this.bootTimeout : 45;
      const timer = setTimeout(cancel, (seconds + 50) * 1000);
      const cleanup = () => { this.pending.delete(id); clearTimeout(timer); signal?.removeEventListener("abort", cancel); };
      this.pending.set(id, { resolve, reject, cleanup });
      signal?.addEventListener("abort", cancel, { once: true });
      try { this.send({ id, operation, params, ...extra }); }
      catch (error) { cleanup(); reject(error); }
    });
  }
  private async connect(passive = false): Promise<void> {
    if (this.parking) await this.parking;
    if (this.ended) throw new Error("Subagent frontend closed; reload to reconnect");
    if (!this.bridge) {
      const mainPy = join(this.runtime.root, "main.py");
      const home = join(this.agentDir, "metis", "subagent");
      const python = getPythonCommand();
      const bridgeBin = resolveSubagentBridgeBin();
      const [command, args] = bridgeBin
        ? [bridgeBin, ["--home", home, "--python", python, "--backend-main", mainPy, "pi-host"]]
        : [python, [mainPy, "--home", home, "pi-host"]];
      const child = spawn(
        command,
        args,
        { cwd: this.ctx.cwd, stdio: "pipe", windowsHide: true,
          env: { ...process.env, PYTHONUTF8: "1", METIS_PI_CONFIG: metisConfigPath(this.agentDir) } },
      );
      const bridge = (this.bridge = { child, fragments: [], frameBytes: 0, stderr: "" });
      child.stdout.on("data", (chunk: Buffer) => this.receive(bridge, chunk));
      child.stderr.on("data", (chunk: Buffer) => {
        bridge.stderr = (bridge.stderr + chunk.toString("utf8")).slice(-2048);
      });
      child.on("error", (error) =>
        this.fail(
          bridge,
          new Error(
            bridgeBin
              ? `Subagent bridge failed to start: ${error.message}`
              : `Subagents require Python 3.11+: ${error.message}`,
          ),
        ),
      );
      child.on("exit", () =>
        this.fail(bridge, new Error(`Subagent bridge exited; inspect mutations before retrying. ${bridge.stderr}`)),
      );
    }
    const bridge = this.bridge;
    if (bridge.ready) return bridge.ready;
    const reconnect = this.reconnect;
    return (bridge.ready = (async () => {
      const env = Object.fromEntries(
        this.runtime.scopeEnvKeys.flatMap((key) => (process.env[key] === undefined ? [] : [[key, process.env[key]]])),
      );
      // An unconfirmed bind may already have committed: never regain takeover rights.
      this.reconnect = true;
      const result = await this.rpc(
        "initialize",
        { cwd: this.ctx.cwd, label: "Pi subagents", ...(this.scope ? { scope: this.scope } : {}) },
        undefined,
        {
          passive,
          reconnect,
          source: {
            env,
            project_trust: { cwd: realpathSync(this.ctx.cwd), trusted: this.ctx.isProjectTrusted() },
            parent: {
              kind: "pi",
              session_id: this.ctx.sessionManager.getSessionId(),
              agent_dir: this.agentDir,
              session_file: this.ctx.sessionManager.getSessionFile() ?? "",
              sdk_path: join(getPackageDir(), "dist/index.js"),
              node_path: process.execPath,
              lease: this.lease,
              model: this.ctx.model ? { provider: this.ctx.model.provider, id: this.ctx.model.id } : null,
            },
          },
        },
      );
      this.scope = result.scope as string;
      this.bootTimeout = result.boot_timeout as number;
      this.attached(this.scope);
    })().catch((error) => {
      const preAdmission = isDaemonIdle(error)
        || (error instanceof RuntimeError && error.code === "version_mismatch");
      if (preAdmission && this.bridge === bridge) {
        bridge.ready = undefined;
        this.reconnect = reconnect; // Proven pre-admission rejection only.
      }
      throw error;
    }));
  }
  async call(operation: string, params: object, signal?: AbortSignal, extra?: object) {
    const passive = (extra as { passive?: boolean } | undefined)?.passive === true;
    try {
      await this.connect(passive);
    } catch (error) {
      if (!passive && isDaemonIdle(error)) await this.connect();
      else throw error;
    }
    return this.rpc(operation, params, signal, {
      model: this.ctx.model ? { provider: this.ctx.model.provider, id: this.ctx.model.id } : null,
      ...extra,
    });
  }
  async park() {
    if (this.pending.size || !this.bridge || this.ended) return;
    const { child } = this.bridge;
    this.send({ park: true }); // Drop transport, not the frontend's logical lease.
    this.bridge = undefined;
    this.parking = this.stopChild(child);
    try { await this.parking; } finally { this.parking = undefined; }
  }
  private async stopChild(child: ChildProcessWithoutNullStreams) {
    child.stdin.end();
    await new Promise<void>(resolve => {
      if (child.exitCode !== null || child.signalCode !== null) { resolve(); return; }
      let killTimer: ReturnType<typeof setTimeout> | undefined;
      const timer = setTimeout(() => {
        child.kill("SIGTERM");
        killTimer = setTimeout(() => { child.kill("SIGKILL"); }, 1500);
      }, 2500);
      child.once("exit", () => { clearTimeout(timer); clearTimeout(killTimer); resolve(); });
    });
  }
  async close() {
    this.ended = true;
    if (this.parking) await this.parking;
    if (this.bridge) await this.stopChild(this.bridge.child);
    this.fail(this.bridge, new Error("Subagent frontend detached; background tasks remain in the daemon"));
  }
}
