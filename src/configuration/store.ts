import { readFileSync, mkdirSync, writeFileSync, renameSync, unlinkSync, linkSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { randomBytes } from "node:crypto";
import { parse, stringify } from "smol-toml";
import { lockSync } from "proper-lockfile";

export const METIS_CONFIG_FILE = "metis-pi.toml";
export const METIS_CONFIG_GUIDE = "metis-pi-config.md";
export type MetisConfig = Record<string, unknown>;
export type ReadConfigFile = (path: string) => string | undefined;
export const metisConfigPath = (agentDir: string) => join(agentDir, METIS_CONFIG_FILE);
export const isMetisConfigTable = (value: unknown): value is MetisConfig =>
  !!value && typeof value === "object" && !Array.isArray(value) && !(value instanceof Date);
export const readOptionalConfigFile: ReadConfigFile = path => {
  try { return readFileSync(path, "utf8"); }
  catch (error) { if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined; throw error; }
};
export class MetisConfigError extends Error {
  public readonly path: string;
  public readonly reason: string;
  constructor(path: string, reason: string) {
    super(`Configuration unreadable at ${path}: ${reason}`);
    this.path = path; this.reason = reason; this.name = "MetisConfigError";
  }
}
export function parseMetisConfig(text: string, path = METIS_CONFIG_FILE): MetisConfig {
  try { return parse(text.replace(/^\uFEFF/, "")); }
  catch (error) { throw new MetisConfigError(path, `invalid TOML: ${(error as Error).message}`); }
}
function resolveBundledAsset(fileName: string): URL {
  for (const rel of [`../../${fileName}`, `../../../${fileName}`, `../metis-pkg/${fileName}`]) {
    const url = new URL(rel, import.meta.url);
    try {
      statSync(url);
      return url;
    } catch {}
  }
  return new URL(`../../${fileName}`, import.meta.url);
}
let template: string | undefined;
const bundledTemplate = () => template ??= readFileSync(resolveBundledAsset(METIS_CONFIG_FILE), "utf8");
let defaults: MetisConfig | undefined;
export function defaultMetisConfig(): MetisConfig {
  defaults ??= parseMetisConfig(bundledTemplate());
  return structuredClone(defaults);
}
let annotations: Map<string, string[]> | undefined;
function templateAnnotations(): Map<string, string[]> {
  if (annotations) return annotations;
  const result = new Map<string, string[]>();
  let table = "", pending: string[] = [];
  for (const line of bundledTemplate().split("\n")) {
    if (!line.trim() || line.startsWith("#")) { pending.push(line); continue; }
    const header = line.match(/^\[([\w.]+)\]$/);
    const field = line.match(/^(\w+)\s*=/);
    if (header) {
      if (!table) {
        // Drop the template-only introduction (values below are personalized).
        const borders = pending.flatMap((note, i) => /^# ={3,}/.test(note) ? [i] : []);
        pending = pending.slice(borders.at(-2) ?? pending.length);
      }
      table = header[1]!;
      result.set(`[${table}]`, pending);
    } else if (field) result.set(`${table}.${field[1]}`, pending);
    pending = [];
  }
  annotations = result;
  return result;
}
/** Decorate serializer output, never user TOML: smol-toml escapes string newlines on one line. */
export function renderMetisConfig(config: MetisConfig): string {
  const notes = templateAnnotations(), output: string[] = [];
  let table = "";
  for (const line of stringify(config).split("\n")) {
    const header = line.match(/^\[\[?(.*?)\]\]?$/);
    const field = line.match(/^(\w+)\s*=/);
    if (header) {
      table = header[1]!;
      output.push(...(notes.get(`[${table}]`) ?? notes.get(table) ?? []));
    } else if (field) output.push(...(notes.get(`${table}.${field[1]}`) ?? []));
    output.push(line);
  }
  return `# metis-pi · 全局配置\n# 以下为当前有效设置；包内 metis-pi.toml 提供默认值。\n# 参数说明：同目录 ${METIS_CONFIG_GUIDE}。密钥与 Pi 自有设置仍由 Pi 管理。\n\n${output.join("\n")}`;
}
export function mergeMetisConfig(base: MetisConfig, overrides: MetisConfig): MetisConfig {
  const result = { ...base };
  for (const [key, value] of Object.entries(overrides)) {
    if (value === undefined || value === null) continue;
    // Retain TOML date/time classes and unknown fields, without mutating the inputs.
    Object.defineProperty(result, key, {
      value: isMetisConfigTable(value) && isMetisConfigTable(result[key]) ? mergeMetisConfig(result[key], value) : value,
      enumerable: true, writable: true, configurable: true,
    });
  }
  return result;
}
export function readMetisConfigText(agentDir: string, read: ReadConfigFile = readOptionalConfigFile): string | undefined {
  const path = metisConfigPath(agentDir);
  try { return read(path); }
  catch (error) { throw new MetisConfigError(path, (error as NodeJS.ErrnoException).code ?? String(error)); }
}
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
    return { device: String(stat.dev), inode: String(stat.ino), length: String(stat.size),
      modified_ns: String(stat.mtimeNs), changed_ns: String(stat.ctimeNs) };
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
      present: text !== undefined, path, text, stamp,
    };
  }
  throw new MetisConfigError(path, "configuration changed while reading; retry the request");
}

function installGuide(agentDir: string): void {
  try {
    atomicWrite(
      join(agentDir, METIS_CONFIG_GUIDE),
      readFileSync(resolveBundledAsset(METIS_CONFIG_GUIDE), "utf8"),
      true,
    );
  } catch (error) {
    throw new Error(
      `Configuration ready at ${metisConfigPath(agentDir)}, but parameter guide could not be installed: ${(error as Error).message}`,
    );
  }
}
function atomicWrite(path: string, text: string, exclusive = false): boolean {
  mkdirSync(dirname(path), { recursive: true });
  const temp = `${path}.${randomBytes(8).toString("hex")}.tmp`;
  try {
    writeFileSync(temp, text, { mode: 0o600 });
    if (exclusive) {
      try { linkSync(temp, path); }
      catch (error) { if ((error as NodeJS.ErrnoException).code === "EEXIST") return false; throw error; }
    } else renameSync(temp, path);
    configReadCache.delete(resolve(path));
    return true;
  }
  finally { try { unlinkSync(temp); } catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error; } }
}

function withConfigLock<T>(agentDir: string, write: () => T): T {
  mkdirSync(agentDir, { recursive: true });
  const path = metisConfigPath(agentDir);
  const deadline = Date.now() + 5_000;
  const wait = new Int32Array(new SharedArrayBuffer(4));
  let release: () => void;
  for (;;) {
    try {
      release = lockSync(path, { realpath: false });
      break;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ELOCKED" || Date.now() >= deadline) throw error;
      Atomics.wait(wait, 0, 0, 10);
    }
  }
  try { return write(); }
  finally { release(); }
}

/** Serialize the fresh read, merge and publication across Pi processes. */
export function updateMetisConfig(agentDir: string, patch: MetisConfig): void {
  withConfigLock(agentDir, () => {
    const current = readMetisConfig(agentDir);
    atomicWrite(metisConfigPath(agentDir), renderMetisConfig(mergeMetisConfig(current.config, patch)));
  });
  // A documentation failure must not report a successfully persisted setting as lost.
  try { installGuide(agentDir); } catch { /* /metis-config init can retry guide installation */ }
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
  installGuide(agentDir);
  return result;
}
