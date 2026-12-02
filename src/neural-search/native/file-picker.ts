import type { InitOptions, Result } from "./binding/api.ts";
import type { AsyncFileFinderApi } from "./daemon-client.ts";
import { loadSdk, SCAN_TIMEOUT_MS, type FileFinderStatic } from "./sdk.ts";

type PickerOptions = Required<Pick<InitOptions, "enableHomeDirScanning" | "enableFsRootScanning" | "followSymlinks" | "frecencyDbPath" | "historyDbPath">>;

export class FilePickerFactory {
  private dbDisabled = false;
  constructor(private readonly options: PickerOptions & { onDbFailure?: (error: string) => void }) {}


  async create(basePath: string, signal?: AbortSignal, persistent = true): Promise<AsyncFileFinderApi> {
    signal?.throwIfAborted();
    const { FileFinder } = await loadSdk();
    signal?.throwIfAborted();
    const openWork = this.open(FileFinder, basePath, persistent, signal);
    let result: Result<AsyncFileFinderApi>;
    if (signal) {
      let onOpenAbort: (() => void) | undefined;
      const openAborted = new Promise<never>((_resolve, reject) => {
        onOpenAbort = () => reject(new Error("Neural-search lifecycle ended during index creation."));
        signal.addEventListener("abort", onOpenAbort, { once: true });
        if (signal.aborted) onOpenAbort();
      });
      const guardedOpen = openWork.then(opened => {
        if (signal.aborted && opened.ok && !opened.value.isDestroyed) opened.value.destroy();
        return opened;
      });
      void guardedOpen.catch(() => {});
      try {
        result = await Promise.race([guardedOpen, openAborted]);
      } finally {
        if (onOpenAbort) signal.removeEventListener("abort", onOpenAbort);
      }
    } else {
      result = await openWork;
    }
    if (!result.ok) throw new Error(`Failed to create neural-search index for ${basePath}: ${result.error}`);
    const finder = result.value;
    let onAbort: (() => void) | undefined;
    try {
      const aborted = new Promise<never>((_resolve, reject) => {
        onAbort = () => {
          if (!finder.isDestroyed) finder.destroy();
          reject(new Error("Neural-search lifecycle ended during index creation."));
        };
        signal?.addEventListener("abort", onAbort, { once: true });
        if (signal?.aborted) onAbort();
      });
      // Timeout or unavailable monitoring may leave a usable partial index.
      // Only a failed walk/commit makes the initialization result fatal.
      const scanned = await Promise.race([finder.waitForScan(SCAN_TIMEOUT_MS), aborted]);
      signal?.throwIfAborted();
      if (!scanned.ok) throw new Error(scanned.error);
      return finder;
    } catch (error) {
      if (!finder.isDestroyed) finder.destroy();
      throw error;
    } finally {
      if (onAbort) signal?.removeEventListener("abort", onAbort);
    }
  }

  private async open(FileFinder: FileFinderStatic, basePath: string, persistent: boolean, signal?: AbortSignal): Promise<Result<AsyncFileFinderApi>> {
    // Explicit fields keep database paths out of auxiliary and fallback indexes.
    const { enableHomeDirScanning, enableFsRootScanning, followSymlinks } = this.options;
    const init = { basePath, enableHomeDirScanning, enableFsRootScanning, followSymlinks };
    if (!persistent || this.dbDisabled) return FileFinder.create(init);
    const result = await FileFinder.create({ ...init,
      frecencyDbPath: this.options.frecencyDbPath, historyDbPath: this.options.historyDbPath,
    });
    if (result.ok || signal?.aborted) return result;
    const dbLess = await FileFinder.create(init);
    if (!dbLess.ok) return result;
    this.dbDisabled = true;
    try { this.options.onDbFailure?.(result.error); }
    catch { /* Notification failures must not leak a successfully opened picker. */ }
    return dbLess;
  }
}
