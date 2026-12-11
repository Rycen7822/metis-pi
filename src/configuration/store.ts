import { statSync } from "node:fs";
import { resolve } from "node:path";
import { stringify } from "smol-toml";
import {
  MetisConfigError,
  atomicWriteFile,
  defaultMetisConfig,
  installConfigGuide,
  isMetisConfigTable,
  mergeMetisConfig,
  metisConfigPath,
  parseMetisConfig,
  readMetisConfigText,
  readOptionalConfigFile,
  renderMetisConfig,
  syncMetisConfig as syncMetisConfigRaw,
  withConfigLock,
  type MetisConfig,
  type ReadConfigFile,
  type SyncMetisConfigOptions,
  type SyncMetisConfigResult,
} from "./core.mjs";

export {
  METIS_CONFIG_FILE,
  METIS_CONFIG_GUIDE,
  MetisConfigError,
  defaultMetisConfig,
  findMissingMetisConfigKeys,
  isMetisConfigTable,
  mergeMetisConfig,
  metisConfigBackupDir,
  metisConfigPath,
  parseMetisConfig,
  readMetisConfigText,
  readOptionalConfigFile,
  renderMetisConfig,
  type MetisConfig,
  type ReadConfigFile,
  type SyncMetisConfigOptions,
  type SyncMetisConfigResult,
} from "./core.mjs";

function cloneConfigValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(cloneConfigValue);
  if (!isMetisConfigTable(value)) return value;
  const copy: MetisConfig = {};
  for (const [key, entry] of Object.entries(value)) {
    const cloned = cloneConfigValue(entry);
    if (key === "__proto__") Object.defineProperty(copy, key, { value: cloned, enumerable: true, writable: true, configurable: true });
    else copy[key] = cloned;
  }
  return copy;
}

const MAX_CACHED_CONFIG_PATHS = 16;
const configReadCache = new Map<string, { stamp: string; config: MetisConfig; present: boolean }>();

function stampKey(stamp: MetisConfigStamp | null): string {
  return stamp ? `${stamp.device}:${stamp.inode}:${stamp.length}:${stamp.modified_ns}:${stamp.changed_ns}` : "ENOENT";
}

function loadCachedMetisConfig(agentDir: string): { stamp: string; config: MetisConfig; present: boolean; cached: boolean } {
  const path = metisConfigPath(agentDir);
  const resolved = resolve(path);
  const stamp = stampKey(configStamp(resolved));
  const hit = configReadCache.get(resolved);
  if (hit && hit.stamp === stamp) {
    return { stamp, config: hit.config, present: hit.present, cached: true };
  }
  const text = readMetisConfigText(agentDir, readOptionalConfigFile);
  const afterStamp = stampKey(configStamp(resolved));
  const merged = text === undefined ? defaultMetisConfig() : mergeMetisConfig(defaultMetisConfig(), parseMetisConfig(text, path));
  const present = text !== undefined;
  if (afterStamp === stamp) {
    if (configReadCache.size >= MAX_CACHED_CONFIG_PATHS && !configReadCache.has(resolved)) {
      const oldest = configReadCache.keys().next().value;
      if (oldest !== undefined) configReadCache.delete(oldest);
    }
    configReadCache.set(resolved, { stamp, config: merged, present });
    return { stamp, config: merged, present, cached: true };
  }
  return { stamp: afterStamp, config: merged, present, cached: false };
}

/** Read the stat stamp of the global TOML without cloning or parsing unchanged content. */
export function readMetisConfigStamp(agentDir: string): string {
  return stampKey(configStamp(resolve(metisConfigPath(agentDir))));
}

/** Read and clone a single top-level TOML section without deep-cloning unrelated sections. */
export function readMetisConfigSection(
  agentDir: string,
  section: string,
): { value: unknown; present: boolean; stamp: string } {
  const loaded = loadCachedMetisConfig(agentDir);
  const raw = loaded.config[section];
  return {
    value: loaded.cached ? cloneConfigValue(raw) : raw,
    present: loaded.present,
    stamp: loaded.stamp,
  };
}

/** Read the single global TOML, or defaults when it is absent. */
export function readMetisConfig(
  agentDir: string,
  read: ReadConfigFile = readOptionalConfigFile,
): { config: MetisConfig; present: boolean } {
  const path = metisConfigPath(agentDir);
  if (read !== readOptionalConfigFile) {
    const text = readMetisConfigText(agentDir, read);
    return {
      config: text === undefined ? defaultMetisConfig() : mergeMetisConfig(defaultMetisConfig(), parseMetisConfig(text, path)),
      present: text !== undefined,
    };
  }
  const loaded = loadCachedMetisConfig(agentDir);
  return {
    config: loaded.cached ? (cloneConfigValue(loaded.config) as MetisConfig) : loaded.config,
    present: loaded.present,
  };
}

export interface MetisConfigStamp {
  device: string;
  inode: string;
  length: string;
  modified_ns: string;
  changed_ns: string;
}
export interface MetisConfigSnapshot {
  config: MetisConfig;
  present: boolean;
  path: string;
  text: string | undefined;
  stamp: MetisConfigStamp | null;
}
function configStamp(path: string): MetisConfigStamp | null {
  try {
    const stat = statSync(path, { bigint: true });
    return {
      device: String(stat.dev),
      inode: String(stat.ino),
      length: String(stat.size),
      modified_ns: String(stat.mtimeNs),
      changed_ns: String(stat.ctimeNs),
    };
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
    throw new MetisConfigError(path, (error as NodeJS.ErrnoException).code ?? String(error));
  }
}

/** One owner/read for a parsed config and the exact source version sent to a
 * child. Retry a concurrent replacement once; never bind old values to new stat.
 * Decimal strings retain nanosecond/inode precision across JSON and Rust. */
export function readMetisConfigSnapshot(agentDir: string): MetisConfigSnapshot {
  const path = resolve(metisConfigPath(agentDir));
  for (let attempt = 0; attempt < 2; attempt++) {
    const before = configStamp(path);
    const text = readMetisConfigText(agentDir);
    const stamp = configStamp(path);
    if (JSON.stringify(before) !== JSON.stringify(stamp) || (text === undefined) !== (stamp === null)) continue;
    return {
      config: text === undefined ? defaultMetisConfig() : mergeMetisConfig(defaultMetisConfig(), parseMetisConfig(text, path)),
      present: text !== undefined,
      path,
      text,
      stamp,
    };
  }
  throw new MetisConfigError(path, "configuration changed while reading; retry the request");
}

function atomicWrite(path: string, text: string, exclusive = false): boolean {
  const wrote = atomicWriteFile(path, text, exclusive);
  if (wrote) configReadCache.delete(resolve(path));
  return wrote;
}

/** Serialize the fresh read, merge and publication across Pi processes. */
export function updateMetisConfig(agentDir: string, patch: MetisConfig): void {
  withConfigLock(agentDir, () => {
    const current = readMetisConfig(agentDir);
    atomicWrite(metisConfigPath(agentDir), renderMetisConfig(mergeMetisConfig(current.config, patch)));
  });
  // A documentation failure must not report a successfully persisted setting as lost.
  try { installConfigGuide(agentDir); } catch { /* /metis-config init can retry guide installation */ }
}

/** Lock-serialized, fail-closed partial patch without requiring a bundled template file. */
export function patchMetisConfig(agentDir: string, patch: MetisConfig): void {
  withConfigLock(agentDir, () => {
    const path = metisConfigPath(agentDir);
    const raw = readMetisConfigText(agentDir);
    const base = raw === undefined ? {} : parseMetisConfig(raw, path);
    const merged = mergeMetisConfig(base, patch);
    let rendered: string;
    try {
      rendered = renderMetisConfig(merged);
    } catch {
      rendered = `${stringify(merged)}\n`;
    }
    atomicWrite(path, rendered);
  });
}

/** Initialize defaults without importing, rewriting or backing up other files. */
export function initializeMetisConfig(agentDir: string): { created: boolean; path: string } {
  const result = withConfigLock(agentDir, () => {
    const state = readMetisConfig(agentDir), path = metisConfigPath(agentDir);
    const created = !state.present && atomicWrite(path, renderMetisConfig(state.config), true);
    return { created, path };
  });
  installConfigGuide(agentDir);
  return result;
}

/** Back up an existing global TOML, fork local settings onto new defaults, and write atomically. */
export function syncMetisConfig(agentDir: string, options: SyncMetisConfigOptions = {}): SyncMetisConfigResult {
  const result = syncMetisConfigRaw(agentDir, options);
  if (result.status === "updated") configReadCache.delete(resolve(result.path));
  return result;
}
