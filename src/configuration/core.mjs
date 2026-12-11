import { randomBytes } from "node:crypto";
import {
  closeSync, fsyncSync, linkSync, mkdirSync, openSync, readdirSync, readFileSync, renameSync, statSync, unlinkSync, writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { lockSync } from "proper-lockfile";
import { parse, stringify } from "smol-toml";

export const METIS_CONFIG_FILE = "metis-pi.toml";
export const METIS_CONFIG_GUIDE = "metis-pi-config.md";
const DEFAULT_MAX_CONFIG_BACKUPS = 20;
const MANAGED_BACKUP_FILE = /^metis-pi\.\d{8}-\d{6}(?:-[0-9a-f]{4,8})?\.toml$/;

export const metisConfigPath = (agentDir) => join(agentDir, METIS_CONFIG_FILE);
export const metisConfigBackupDir = (agentDir) => join(agentDir, "metis", "config-backups");
export const isMetisConfigTable = (value) =>
  Boolean(value) && typeof value === "object" && !Array.isArray(value) && !(value instanceof Date);

export const readOptionalConfigFile = (filePath) => {
  try { return readFileSync(filePath, "utf8"); }
  catch (error) { if (error?.code === "ENOENT") return undefined; throw error; }
};

export class MetisConfigError extends Error {
  constructor(filePath, reason) {
    super(`Configuration unreadable at ${filePath}: ${reason}`);
    this.path = filePath;
    this.reason = reason;
    this.name = "MetisConfigError";
  }
}

export function parseMetisConfig(text, filePath = METIS_CONFIG_FILE) {
  try { return parse(text.replace(/^\uFEFF/, "")); }
  catch (error) { throw new MetisConfigError(filePath, `invalid TOML: ${error.message}`); }
}

function resolveBundledAsset(fileName) {
  for (const rel of [`../../${fileName}`, `../../../${fileName}`, `../metis-pkg/${fileName}`]) {
    const url = new URL(rel, import.meta.url);
    try { statSync(url); return url; } catch {}
  }
  return new URL(`../../${fileName}`, import.meta.url);
}

let template;
const bundledTemplate = () => template ??= readFileSync(resolveBundledAsset(METIS_CONFIG_FILE), "utf8");
let defaults;
export function defaultMetisConfig() {
  defaults ??= parseMetisConfig(bundledTemplate());
  return structuredClone(defaults);
}

let annotations;
function templateAnnotations() {
  if (annotations) return annotations;
  const result = new Map();
  let table = "";
  let pending = [];
  for (const line of bundledTemplate().split(/\r?\n/)) {
    if (!line.trim() || line.startsWith("#")) { pending.push(line); continue; }
    const header = line.match(/^\[([\w.]+)\]$/);
    const field = line.match(/^(\w+)\s*=/);
    if (header) {
      if (!table) {
        const borders = pending.flatMap((note, i) => /^# ={3,}/.test(note) ? [i] : []);
        pending = pending.slice(borders.at(-2) ?? pending.length);
      }
      table = header[1];
      result.set(`[${table}]`, pending);
    } else if (field) result.set(`${table}.${field[1]}`, pending);
    pending = [];
  }
  annotations = result;
  return result;
}

/** Decorate serializer output, never user TOML: smol-toml escapes string newlines on one line. */
export function renderMetisConfig(config) {
  const notes = templateAnnotations();
  const output = [];
  let table = "";
  for (const line of stringify(config).split(/\r?\n/)) {
    const header = line.match(/^\[\[?(.*?)\]\]?$/);
    const field = line.match(/^(\w+)\s*=/);
    if (header) {
      table = header[1];
      output.push(...(notes.get(`[${table}]`) ?? notes.get(table) ?? []));
    } else if (field) output.push(...(notes.get(`${table}.${field[1]}`) ?? []));
    output.push(line);
  }
  return (
    `# metis-pi · 全局配置\n` +
    `# 以下为当前有效设置；包内 metis-pi.toml 提供默认值。\n` +
    `# 参数说明：同目录 ${METIS_CONFIG_GUIDE}。密钥与 Pi 自有设置仍由 Pi 管理。\n\n${output.join("\n")}`
  );
}

export function mergeMetisConfig(base, overrides) {
  const result = { ...base };
  for (const [key, value] of Object.entries(overrides)) {
    if (value === undefined || value === null) continue;
    Object.defineProperty(result, key, {
      value: isMetisConfigTable(value) && isMetisConfigTable(result[key]) ? mergeMetisConfig(result[key], value) : value,
      enumerable: true,
      writable: true,
      configurable: true,
    });
  }
  return result;
}

export function readMetisConfigText(agentDir, read = readOptionalConfigFile) {
  const filePath = metisConfigPath(agentDir);
  try { return read(filePath); }
  catch (error) { throw new MetisConfigError(filePath, error?.code ?? String(error)); }
}

function writeExclusiveSynced(filePath, text) {
  const fd = openSync(filePath, "wx", 0o600);
  try {
    writeFileSync(fd, text, "utf8");
    fsyncSync(fd);
  } finally { closeSync(fd); }
}

export function atomicWriteFile(filePath, text, exclusive = false) {
  mkdirSync(dirname(filePath), { recursive: true });
  const temp = `${filePath}.${randomBytes(8).toString("hex")}.tmp`;
  try {
    writeExclusiveSynced(temp, text);
    if (exclusive) {
      try { linkSync(temp, filePath); }
      catch (error) { if (error?.code === "EEXIST") return false; throw error; }
    } else renameSync(temp, filePath);
    return true;
  } finally {
    try { unlinkSync(temp); }
    catch (error) { if (error?.code !== "ENOENT") throw error; }
  }
}

export function withConfigLock(agentDir, write) {
  mkdirSync(agentDir, { recursive: true });
  const filePath = metisConfigPath(agentDir);
  const deadline = Date.now() + 5_000;
  const wait = new Int32Array(new SharedArrayBuffer(4));
  let release;
  for (;;) {
    try {
      release = lockSync(filePath, { realpath: false });
      break;
    } catch (error) {
      if (error?.code !== "ELOCKED" || Date.now() >= deadline) throw error;
      Atomics.wait(wait, 0, 0, 10);
    }
  }
  try { return write(); }
  finally { release(); }
}

export function installConfigGuide(agentDir, { overwrite = false, onlyIfExists = false } = {}) {
  try {
    const guidePath = join(agentDir, METIS_CONFIG_GUIDE);
    const bundled = readFileSync(resolveBundledAsset(METIS_CONFIG_GUIDE), "utf8");
    const existing = readOptionalConfigFile(guidePath);
    if (onlyIfExists && existing === undefined) return false;
    if (existing !== undefined && (!overwrite || existing === bundled)) return false;
    return atomicWriteFile(guidePath, bundled, !overwrite);
  } catch (error) {
    throw new Error(
      `Configuration ready at ${metisConfigPath(agentDir)}, but parameter guide could not be installed: ${error.message}`,
    );
  }
}

function collectLeafPaths(value, prefix, out) {
  if (!isMetisConfigTable(value)) { out.push(prefix); return; }
  const entries = Object.entries(value);
  if (entries.length === 0) { out.push(prefix); return; }
  for (const [key, entry] of entries) collectLeafPaths(entry, prefix ? `${prefix}.${key}` : key, out);
}

/** List default option paths present in `defaults` but absent from `local`. */
export function findMissingMetisConfigKeys(defaultsObj, localObj, prefix = "", out = []) {
  for (const [key, defaultValue] of Object.entries(defaultsObj)) {
    const fieldPath = prefix ? `${prefix}.${key}` : key;
    if (!Object.hasOwn(localObj, key)) {
      collectLeafPaths(defaultValue, fieldPath, out);
      continue;
    }
    const localValue = localObj[key];
    if (isMetisConfigTable(defaultValue) && isMetisConfigTable(localValue)) {
      findMissingMetisConfigKeys(defaultValue, localValue, fieldPath, out);
    }
  }
  return out;
}

function formatBackupStamp(date) {
  const pad = (n) => String(n).padStart(2, "0");
  return `${date.getFullYear()}${pad(date.getMonth() + 1)}${pad(date.getDate())}`
    + `-${pad(date.getHours())}${pad(date.getMinutes())}${pad(date.getSeconds())}`;
}

function writeConfigBackup(agentDir, rawText, now) {
  const backupDir = metisConfigBackupDir(agentDir);
  mkdirSync(backupDir, { recursive: true, mode: 0o700 });
  const stamp = formatBackupStamp(now);
  for (let attempt = 0; attempt < 8; attempt++) {
    const suffix = attempt === 0 ? "" : `-${randomBytes(3).toString("hex")}`;
    const candidate = join(backupDir, `metis-pi.${stamp}${suffix}.toml`);
    try {
      writeExclusiveSynced(candidate, rawText);
      return candidate;
    } catch (error) {
      if (error?.code === "EEXIST") continue;
      throw error;
    }
  }
  throw new Error(`Could not allocate a unique backup file in ${backupDir}`);
}

function pruneConfigBackups(agentDir, maxBackups) {
  if (!Number.isFinite(maxBackups) || maxBackups < 1) return;
  const backupDir = metisConfigBackupDir(agentDir);
  let names;
  try { names = readdirSync(backupDir).filter((name) => MANAGED_BACKUP_FILE.test(name)); }
  catch { return; }
  if (names.length <= maxBackups) return;
  const ranked = names.map((name) => {
    const full = join(backupDir, name);
    try { return { full, name, mtimeMs: statSync(full).mtimeMs }; }
    catch { return { full, name, mtimeMs: 0 }; }
  }).sort((a, b) => b.mtimeMs - a.mtimeMs || b.name.localeCompare(a.name));
  for (const stale of ranked.slice(maxBackups)) {
    try { unlinkSync(stale.full); } catch {}
  }
}

/** Back up an existing global TOML, fork local settings onto new defaults, and write atomically. */
export function syncMetisConfig(agentDir, options = {}) {
  const maxBackups = options.maxBackups ?? DEFAULT_MAX_CONFIG_BACKUPS;
  const now = options.now ?? new Date();
  const outcome = withConfigLock(agentDir, () => {
    const filePath = metisConfigPath(agentDir);
    const raw = readMetisConfigText(agentDir);
    if (raw === undefined) return { status: "absent", path: filePath, addedKeys: [] };
    const local = parseMetisConfig(raw, filePath);
    const bundled = defaultMetisConfig();
    const addedKeys = findMissingMetisConfigKeys(bundled, local);
    if (addedKeys.length === 0) return { status: "current", path: filePath, addedKeys: [] };
    const merged = mergeMetisConfig(bundled, local);
    const rendered = renderMetisConfig(merged);
    parseMetisConfig(rendered, filePath);
    const backupPath = writeConfigBackup(agentDir, raw, now);
    atomicWriteFile(filePath, rendered);
    pruneConfigBackups(agentDir, maxBackups);
    return { status: "updated", path: filePath, backupPath, addedKeys };
  });
  let guideUpdated = false;
  try {
    guideUpdated = installConfigGuide(agentDir, { overwrite: true, onlyIfExists: outcome.status !== "updated" });
  } catch {}
  return { ...outcome, guideUpdated };
}
