import type { InitOptions, Result } from "./binding/api.ts";
import {
  createDaemonFileFinderStatic,
  resolveDaemonBinaryPath,
  wrapSyncFinder,
  type AsyncFileFinderApi,
  type AsyncFileFinderStatic,
} from "./daemon-client.ts";

export const SCAN_TIMEOUT_MS = 15_000;
export type FileFinderStatic = AsyncFileFinderStatic;
export type { AsyncFileFinderApi };
type Sdk = { FileFinder: FileFinderStatic };
// Reload must not re-import native modules in a compiled Bun host. Cache the
// binding, never live finders; a new engine ABI requires a new cache version.
const sdkGlobal = globalThis as typeof globalThis & {
  __metisNeuralSearchSdkPromisesV8?: Map<string, Promise<Sdk>>;
};
const sdkPromises = sdkGlobal.__metisNeuralSearchSdkPromisesV8 ??= new Map<string, Promise<Sdk>>();

export function loadSdk(): Promise<Sdk> {
  if (process.arch !== "x64" || (process.platform !== "linux" && process.platform !== "win32"))
    return Promise.reject(new Error(`Metis Neural Search does not support ${process.platform} ${process.arch}.`));
  const daemonBin = resolveDaemonBinaryPath();
  const key = `${import.meta.url}::${daemonBin ?? "ffi"}`;
  let pending = sdkPromises.get(key);
  if (!pending) {
    pending = daemonBin
      ? Promise.resolve({ FileFinder: createDaemonFileFinderStatic(daemonBin) })
      : import("./binding/finder.ts").then(({ FileFinder }) => ({
          FileFinder: {
            async create(options: InitOptions): Promise<Result<AsyncFileFinderApi>> {
              const result = FileFinder.create(options);
              return result.ok ? { ok: true, value: wrapSyncFinder(result.value) } : result;
            },
          },
        })).catch(error => {
          sdkPromises.delete(key);
          throw new Error(`Neural Search could not load its binding: ${error instanceof Error ? error.message : String(error)}`, { cause: error });
        });
    sdkPromises.set(key, pending);
  }
  return pending;
}
