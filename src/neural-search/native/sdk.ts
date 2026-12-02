import {
  createDaemonFileFinderStatic,
  resolveDaemonBinaryPath,
  type AsyncFileFinderApi,
  type AsyncFileFinderStatic,
} from "./daemon-client.ts";

export const SCAN_TIMEOUT_MS = 15_000;
export type FileFinderStatic = AsyncFileFinderStatic;
export type { AsyncFileFinderApi };
type Sdk = { FileFinder: FileFinderStatic };

// Cache the daemon static factory per binary path, never live finders.
const sdkGlobal = globalThis as typeof globalThis & {
  __metisNeuralSearchSdkPromisesV9?: Map<string, Promise<Sdk>>;
};
const sdkPromises = sdkGlobal.__metisNeuralSearchSdkPromisesV9 ??= new Map<string, Promise<Sdk>>();

export function loadSdk(): Promise<Sdk> {
  if (process.arch !== "x64" || (process.platform !== "linux" && process.platform !== "win32")) {
    return Promise.reject(new Error(`Metis Neural Search does not support ${process.platform} ${process.arch}.`));
  }
  const daemonBin = resolveDaemonBinaryPath();
  if (!daemonBin) {
    return Promise.reject(
      new Error(`Metis Neural Search daemon binary is unavailable for ${process.platform}-${process.arch}.`),
    );
  }
  const key = `${import.meta.url}::${daemonBin}`;
  let pending = sdkPromises.get(key);
  if (!pending) {
    pending = Promise.resolve({
      FileFinder: createDaemonFileFinderStatic(daemonBin),
    });
    sdkPromises.set(key, pending);
  }
  return pending;
}
