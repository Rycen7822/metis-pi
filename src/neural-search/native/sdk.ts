import type { InitOptions, Result } from "./binding/api.ts";
import {
  createDaemonFileFinderStatic,
  isDaemonBinaryFailed,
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

function loadFfiSdk(): Promise<Sdk> {
  const key = `${import.meta.url}::ffi`;
  let pending = sdkPromises.get(key);
  if (!pending) {
    pending = import("./binding/finder.ts").then(({ FileFinder }) => ({
      FileFinder: {
        async create(options: InitOptions): Promise<Result<AsyncFileFinderApi>> {
          const result = FileFinder.create(options);
          return result.ok ? { ok: true, value: wrapSyncFinder(result.value) } : result;
        },
      },
    })).catch(error => {
      sdkPromises.delete(key);
      throw new Error(
        `Neural Search could not load its binding: ${error instanceof Error ? error.message : String(error)}`,
        { cause: error },
      );
    });
    sdkPromises.set(key, pending);
  }
  return pending;
}

export function loadSdk(): Promise<Sdk> {
  if (process.arch !== "x64" || (process.platform !== "linux" && process.platform !== "win32"))
    return Promise.reject(new Error(`Metis Neural Search does not support ${process.platform} ${process.arch}.`));
  const daemonBin = resolveDaemonBinaryPath();
  if (!daemonBin || isDaemonBinaryFailed(daemonBin)) return loadFfiSdk();
  const key = `${import.meta.url}::${daemonBin}`;
  let pending = sdkPromises.get(key);
  if (!pending) {
    pending = Promise.resolve({
      FileFinder: createDaemonFileFinderStatic(daemonBin, () => loadFfiSdk().then(sdk => sdk.FileFinder)),
    });
    sdkPromises.set(key, pending);
  }
  return pending;
}
