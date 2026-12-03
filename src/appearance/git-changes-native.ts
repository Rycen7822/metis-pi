import {
  NativeHelperClient, NativeHelperRpcError, resolveHelperBinary, resolveSharedHelperEndpoint,
} from "../native-helper/client.ts";
import type { GitChangeStat } from "./git-changes.ts";

export type NativeChangeRead =
  | { readonly kind: "sample"; readonly stat: GitChangeStat; readonly rev: string | null }
  | { readonly kind: "error" };

export function gitCallerEnv(overrides?: Record<string, string>): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (typeof value === "string") env[key] = value;
  }
  return Object.assign(env, overrides);
}

export function createNativeGitChangesReader() {
  let connection: { client: NativeHelperClient; abort: AbortController; ipc: boolean; binary: string } | undefined;
  let unsupportedBinary: string | undefined;
  const error = { kind: "error" } as const;
  return {
    /** undefined selects the existing git_exec / worker fallback; a read error must not retry a slow Git command. */
    async sample(cwd: string, root: string): Promise<NativeChangeRead | undefined> {
      if (!connection) {
        const binary = resolveHelperBinary();
        if (!binary || binary === unsupportedBinary) return undefined;
        const ipc = process.env["METIS_HELPER_NO_DAEMON"] !== "1" && process.env["METIS_HELPER_BIN"] === undefined;
        // Use a private stream even when sharing the daemon: the cache and shutdown belong only to this footer.
        const client = new NativeHelperClient({
          binaryPath: binary,
          idleTimeoutMs: 60_000,
          ...(ipc ? { ipcEndpoint: resolveSharedHelperEndpoint(binary) } : {}),
        });
        connection = { client, abort: new AbortController(), ipc, binary };
      }
      const current = connection;
      try {
        return await current.client.request<NativeChangeRead>("git_changes", { cwd, root, env: gitCallerEnv() }, current.abort.signal);
      } catch (cause) {
        if (current !== connection) return error;
        if (!(cause instanceof NativeHelperRpcError) || cause.code !== "UNSUPPORTED_OP") return error;
        unsupportedBinary = current.binary;
        connection = undefined;
        await current.client.dispose();
        return undefined;
      }
    },
    async dispose(): Promise<void> {
      const current = connection;
      connection = undefined;
      if (!current) return;
      current.abort.abort();
      // For a socket, wait for the per-stream shutdown acknowledgement (after Git is reaped).
      // Stdio disposal already waits for the private helper process to exit.
      if (current.ipc && current.client.isRunning) {
        await current.client.request("shutdown", {}, AbortSignal.timeout(1_000)).catch(() => {});
      }
      await current.client.dispose();
    },
  };
}
