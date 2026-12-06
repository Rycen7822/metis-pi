import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { parseStoredApiKey } from "./api-key.ts";
import {
  isRecord,
  type ApiKeySpec,
  type AuthFile,
  type CustomProviderEntry,
  type CustomProvidersConfigFile,
} from "./types.ts";

export const CUSTOM_PREFIX = "custom.";
const LEGACY_PREFIXES = ["custom-"] as const;

export interface CustomProvidersPaths {
  agentDir: string;
  storePath: string;
  authPath: string;
  syncPath: string;
  piModelsPath: string;
  piAuthPath: string;
}

export function customProvidersPaths(agentDir: string): CustomProvidersPaths {
  return {
    agentDir,
    storePath: join(agentDir, "custom-providers.json"),
    authPath: join(agentDir, "custom-providers-auth.json"),
    syncPath: join(agentDir, "custom-provider-sync.json"),
    piModelsPath: join(agentDir, "models.json"),
    piAuthPath: join(agentDir, "auth.json"),
  };
}

export function isCustomId(id: string): boolean {
  return id.startsWith(CUSTOM_PREFIX);
}

export function ensureCustomId(id: string): string {
  let trimmed = id.trim();
  if (isCustomId(trimmed)) trimmed = trimmed.slice(CUSTOM_PREFIX.length);
  for (const legacy of LEGACY_PREFIXES) {
    if (trimmed.startsWith(legacy)) trimmed = trimmed.slice(legacy.length);
  }
  return `${CUSTOM_PREFIX}${trimmed}`;
}

export function atomicWriteFile(filePath: string, content: string, mode?: number): void {
  mkdirSync(dirname(filePath), { recursive: true });
  const temp = `${filePath}.${randomBytes(8).toString("hex")}.tmp`;
  try {
    writeFileSync(temp, content, mode !== undefined ? { encoding: "utf8", mode } : "utf8");
    renameSync(temp, filePath);
  } finally {
    try {
      unlinkSync(temp);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
  }
}

export interface LegacyProviderEntry {
  id: string;
  provider: CustomProviderEntry;
  apiKey?: string;
}

export class CustomProviderStore {
  readonly paths: CustomProvidersPaths;
  private readonly listeners = new Set<() => void>();

  constructor(agentDir: string) {
    this.paths = customProvidersPaths(agentDir);
  }

  onSaved(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  private emitSaved(): void {
    for (const listener of this.listeners) listener();
  }

  loadAuthFile(): AuthFile {
    if (!existsSync(this.paths.authPath)) return {};
    const raw = readFileSync(this.paths.authPath, "utf8").trim();
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) throw new Error(`${this.paths.authPath} must be an object`);
    return parsed as AuthFile;
  }

  private writeAuthFile(auth: AuthFile, notify = true): void {
    atomicWriteFile(this.paths.authPath, `${JSON.stringify(auth, null, 2)}\n`, 0o600);
    if (notify) this.emitSaved();
  }

  storedApiKey(providerId: string, provider?: CustomProviderEntry): string | undefined {
    try {
      const entry = this.loadAuthFile()[providerId];
      if (isRecord(entry) && typeof entry.key === "string" && entry.key) return entry.key;
    } catch {
      // Unreadable auth file falls back to inline key.
    }
    const inline = typeof provider?.apiKey === "string" ? provider.apiKey : "";
    return inline || undefined;
  }

  apiKeySpecOf(providerId: string, provider?: CustomProviderEntry): ApiKeySpec {
    return parseStoredApiKey(this.storedApiKey(providerId, provider));
  }

  saveProviderApiKey(providerId: string, serializedKey: string): void {
    const auth = this.loadAuthFile();
    auth[providerId] = { type: "api_key", key: serializedKey };
    this.writeAuthFile(auth);
  }

  removeProviderApiKey(providerId: string): void {
    let auth: AuthFile;
    try {
      auth = this.loadAuthFile();
    } catch {
      return;
    }
    if (!(providerId in auth)) return;
    delete auth[providerId];
    this.writeAuthFile(auth);
  }

  renameProviderApiKey(oldId: string, newId: string): void {
    let auth: AuthFile;
    try {
      auth = this.loadAuthFile();
    } catch {
      return;
    }
    if (!(oldId in auth)) return;
    if (!(newId in auth)) auth[newId] = auth[oldId]!;
    delete auth[oldId];
    this.writeAuthFile(auth);
  }

  loadConfig(): CustomProvidersConfigFile {
    if (!existsSync(this.paths.storePath)) return { providers: {} };
    const raw = readFileSync(this.paths.storePath, "utf8").trim();
    if (!raw) return { providers: {} };
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch (error) {
      throw new Error(
        `${this.paths.storePath} is not valid JSON: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
    if (!isRecord(parsed)) throw new Error(`${this.paths.storePath} must be an object`);
    const providers = isRecord(parsed.providers) ? (parsed.providers as Record<string, CustomProviderEntry>) : {};
    return { providers };
  }

  private migrateInlineApiKeys(config: CustomProvidersConfigFile): void {
    const inline: Array<[string, string]> = [];
    for (const [id, provider] of Object.entries(config.providers)) {
      if (typeof provider?.apiKey === "string" && provider.apiKey) inline.push([id, provider.apiKey]);
    }
    if (inline.length === 0) return;
    const auth = this.loadAuthFile();
    for (const [id, key] of inline) {
      if (!(id in auth)) auth[id] = { type: "api_key", key };
    }
    this.writeAuthFile(auth, false);
    for (const [id] of inline) delete config.providers[id]?.apiKey;
  }

  saveConfig(config: CustomProvidersConfigFile): void {
    this.migrateInlineApiKeys(config);
    atomicWriteFile(this.paths.storePath, `${JSON.stringify(config, null, 2).trimEnd()}\n`);
    this.emitSaved();
  }

  normalizeStoreIds(): boolean {
    let config: CustomProvidersConfigFile;
    try {
      config = this.loadConfig();
    } catch {
      return false;
    }
    const renames: Array<[string, string]> = [];
    for (const id of Object.keys(config.providers)) {
      if (isCustomId(id)) continue;
      const renamed = ensureCustomId(id);
      if (renamed === id || config.providers[renamed]) continue;
      renames.push([id, renamed]);
    }
    if (renames.length === 0) return false;

    const renameMap = new Map(renames);
    const rebuilt: Record<string, CustomProviderEntry> = {};
    for (const [id, provider] of Object.entries(config.providers)) {
      rebuilt[renameMap.get(id) ?? id] = provider;
    }
    config.providers = rebuilt;
    atomicWriteFile(this.paths.storePath, `${JSON.stringify(config, null, 2).trimEnd()}\n`);

    try {
      const auth = this.loadAuthFile();
      let authChanged = false;
      for (const [oldId, newId] of renames) {
        if (!(oldId in auth) || newId in auth) continue;
        auth[newId] = auth[oldId]!;
        delete auth[oldId];
        authChanged = true;
      }
      if (authChanged) this.writeAuthFile(auth, false);
    } catch {
      // Keys remain under old id; provider still registers cleanly.
    }
    return true;
  }

  readLegacyProviders(): LegacyProviderEntry[] {
    let rawConfig: unknown;
    try {
      if (!existsSync(this.paths.piModelsPath)) return [];
      const raw = readFileSync(this.paths.piModelsPath, "utf8").trim();
      if (!raw) return [];
      rawConfig = JSON.parse(raw);
    } catch {
      return [];
    }
    if (!isRecord(rawConfig) || !isRecord(rawConfig.providers)) return [];

    let piAuth: AuthFile = {};
    try {
      if (existsSync(this.paths.piAuthPath)) {
        const parsed: unknown = JSON.parse(readFileSync(this.paths.piAuthPath, "utf8"));
        if (isRecord(parsed)) piAuth = parsed as AuthFile;
      }
    } catch {
      // Unreadable pi auth simply carries no keys.
    }

    const out: LegacyProviderEntry[] = [];
    for (const [id, provider] of Object.entries(rawConfig.providers)) {
      if (!isRecord(provider)) continue;
      const entry = piAuth[id];
      const apiKey =
        isRecord(entry) && entry.type === "api_key" && typeof entry.key === "string"
          ? entry.key
          : typeof provider.apiKey === "string"
            ? provider.apiKey
            : undefined;
      out.push({ id, provider: provider as CustomProviderEntry, ...(apiKey ? { apiKey } : {}) });
    }
    return out.sort((a, b) => a.id.localeCompare(b.id));
  }

  importLegacyProviders(ids: readonly string[]): { imported: string[]; skipped: string[] } {
    const legacy = this.readLegacyProviders();
    const wanted = new Set(ids);
    const store = this.loadConfig();
    const auth = this.loadAuthFile();
    const imported: string[] = [];
    const skipped: string[] = [];
    const importedSourceIds: string[] = [];

    for (const entry of legacy) {
      if (!wanted.has(entry.id)) continue;
      const newId = ensureCustomId(entry.id);
      if (store.providers[newId]) {
        skipped.push(entry.id);
        continue;
      }
      const cloned = structuredClone(entry.provider);
      delete cloned.apiKey;
      store.providers[newId] = cloned;
      if (entry.apiKey && !(newId in auth)) auth[newId] = { type: "api_key", key: entry.apiKey };
      imported.push(newId);
      importedSourceIds.push(entry.id);
    }
    if (imported.length === 0) return { imported, skipped };

    this.writeAuthFile(auth, false);
    atomicWriteFile(this.paths.storePath, `${JSON.stringify(store, null, 2).trimEnd()}\n`);

    try {
      const parsed: unknown = JSON.parse(readFileSync(this.paths.piModelsPath, "utf8"));
      if (isRecord(parsed) && isRecord(parsed.providers)) {
        for (const id of importedSourceIds) delete parsed.providers[id];
        atomicWriteFile(this.paths.piModelsPath, `${JSON.stringify(parsed, null, 2).trimEnd()}\n`);
      }
    } catch {
      // Leave Pi's models.json untouched if unreadable.
    }
    try {
      if (existsSync(this.paths.piAuthPath)) {
        const parsed: unknown = JSON.parse(readFileSync(this.paths.piAuthPath, "utf8"));
        if (isRecord(parsed)) {
          for (const id of importedSourceIds) {
            const item = parsed[id];
            if (isRecord(item) && item.type === "api_key") delete parsed[id];
          }
          atomicWriteFile(this.paths.piAuthPath, `${JSON.stringify(parsed, null, 2).trimEnd()}\n`, 0o600);
        }
      }
    } catch {
      // Import already succeeded; leave Pi's auth.json untouched if unreadable.
    }

    this.emitSaved();
    return { imported, skipped };
  }
}
