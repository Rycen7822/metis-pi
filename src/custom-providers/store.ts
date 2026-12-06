import type { ExtensionAPI, ProviderConfig, ProviderModelConfig } from "@earendil-works/pi-coding-agent";
import { exec } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { isMetisConfigTable, readMetisConfigSection } from "../configuration/store.ts";
import { normalizeModelLimits } from "./models.ts";
import {
  isRecord,
  type ApiKeyMode,
  type ApiKeySpec,
  type AuthFile,
  type CustomModelEntry,
  type CustomProviderEntry,
  type CustomProvidersConfigFile,
  type CustomProvidersSettings,
  type ProviderStyle,
} from "./types.ts";

export const CUSTOM_PREFIX = "custom.";
export const ensureCustomId = (id: string): string => {
  const s = id.trim();
  return s.startsWith(CUSTOM_PREFIX) ? s : `${CUSTOM_PREFIX}${s}`;
};

export function readCustomProvidersSettings(agentDir: string): CustomProvidersSettings {
  const { value } = readMetisConfigSection(agentDir, "customProviders");
  if (!isMetisConfigTable(value)) return { enabled: true, autoSync: true };
  return {
    enabled: typeof value.enabled === "boolean" ? value.enabled : true,
    autoSync: typeof value.autoSync === "boolean" ? value.autoSync : true,
  };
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
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== "ENOENT") throw e;
    }
  }
}

export function readJsonRecord(filePath: string, strict = false): Record<string, unknown> {
  if (!existsSync(filePath)) return {};
  try {
    const raw = readFileSync(filePath, "utf8").trim();
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) {
      if (strict) throw new Error(`${filePath} must be an object`);
      return {};
    }
    return parsed;
  } catch (e) {
    if (strict) throw new Error(`${filePath} is not valid JSON: ${e instanceof Error ? e.message : String(e)}`);
    return {};
  }
}

export function resolveApiKeyForProbe(mode: ApiKeyMode, val?: string, signal?: AbortSignal): Promise<string | undefined> {
  if (!val || mode === "none") return Promise.resolve(undefined);
  if (mode === "literal") return Promise.resolve(val);
  if (mode === "env") return Promise.resolve(process.env[val]?.trim() || undefined);
  return new Promise((resolve) => {
    const child = exec(val, { encoding: "utf8", timeout: 5_000, maxBuffer: 64 * 1024, signal }, (err, out) =>
      resolve(err ? undefined : out.trim() || undefined),
    );
    child.stdin?.end();
  });
}

export const serializeApiKey = (mode: ApiKeyMode, value?: string, style?: ProviderStyle): string | undefined =>
  mode === "none" ? (style === "ollama" ? "ollama" : "dummy")
    : !value ? undefined
      : mode === "shell" ? (value.startsWith("!") ? value : `!${value}`)
        : mode === "env" ? (value.startsWith("$") ? value : `$${value}`)
          : value;

function parseApiKey(raw: string | undefined, stored: boolean): ApiKeySpec {
  const s = (raw ?? "").trim();
  if (!s || (stored && (s === "dummy" || s === "ollama"))) return { mode: "none" };
  if (s.startsWith("!") && s.length > 1) return { mode: "shell", value: s.slice(1).trim() };
  if (stored ? s.startsWith("$") : /^\$[A-Za-z_][A-Za-z0-9_]*$/.test(s)) return { mode: "env", value: s.slice(1) };
  return { mode: "literal", value: s };
}

export const parseApiKeyInput = (input: string): ApiKeySpec => parseApiKey(input, false);
export const parseStoredApiKey = (raw: string | undefined): ApiKeySpec => parseApiKey(raw, true);

export const describeApiKey = (key: ApiKeySpec): string =>
  key.mode === "none" || !key.value ? "none"
    : key.mode === "env" ? `$${key.value}`
      : key.mode === "shell" ? `!${key.value}`
        : key.value.length > 8 ? `…${key.value.slice(-4)}` : "set";

export const providerStyleOf = (p?: CustomProviderEntry): ProviderStyle =>
  !p ? "openai"
    : p.api === "anthropic-messages" ? "anthropic"
      : p.api === "google-generative-ai" ? "gemini"
        : p.api === "openai-responses" ? "openai-responses"
          : p.compat?.supportsDeveloperRole === false && p.compat?.supportsReasoningEffort === false ? "ollama" : "openai";

function normalizeModels(provider: CustomProviderEntry): CustomProviderEntry {
  if (!Array.isArray(provider.models)) return provider;
  provider.models = provider.models
    .map((m: unknown): CustomModelEntry | null =>
      typeof m === "string"
        ? m.trim() ? { id: m.trim() } : null
        : isRecord(m) && typeof m.id === "string" && m.id.trim() ? (m as unknown as CustomModelEntry) : null,
    )
    .filter((m): m is CustomModelEntry => m !== null);
  return provider;
}

export interface CustomProvidersPaths {
  agentDir: string;
  storePath: string;
  authPath: string;
  syncPath: string;
  piModelsPath: string;
  piAuthPath: string;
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
    this.paths = {
      agentDir,
      storePath: join(agentDir, "custom-providers.json"),
      authPath: join(agentDir, "custom-providers-auth.json"),
      syncPath: join(agentDir, "custom-provider-sync.json"),
      piModelsPath: join(agentDir, "models.json"),
      piAuthPath: join(agentDir, "auth.json"),
    };
  }

  onSaved(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }
  private emitSaved(): void { for (const fn of this.listeners) fn(); }

  private writeAuth(auth: AuthFile, notify = true): void {
    atomicWriteFile(this.paths.authPath, `${JSON.stringify(auth, null, 2)}\n`, 0o600);
    if (notify) this.emitSaved();
  }

  private mutateAuth(strict: boolean, fn: (auth: AuthFile) => boolean | void): void {
    const auth = readJsonRecord(this.paths.authPath, strict) as AuthFile;
    if (fn(auth) !== false) this.writeAuth(auth);
  }

  storedApiKey(id: string, provider?: CustomProviderEntry): string | undefined {
    const entry = readJsonRecord(this.paths.authPath)[id];
    if (isRecord(entry) && typeof entry.key === "string" && entry.key) return entry.key;
    return typeof provider?.apiKey === "string" && provider.apiKey ? provider.apiKey : undefined;
  }

  apiKeySpecOf = (id: string, p?: CustomProviderEntry): ApiKeySpec => parseStoredApiKey(this.storedApiKey(id, p));
  saveProviderApiKey = (id: string, key: string): void => this.mutateAuth(true, (a) => { a[id] = { type: "api_key", key }; });
  removeProviderApiKey = (id: string): void => this.mutateAuth(false, (a) => { if (!(id in a)) return false; delete a[id]; });
  renameProviderApiKey = (oldId: string, newId: string): void =>
    this.mutateAuth(false, (a) => { if (!(oldId in a)) return false; if (!(newId in a)) a[newId] = a[oldId]!; delete a[oldId]; });

  loadConfig(): CustomProvidersConfigFile {
    const parsed = readJsonRecord(this.paths.storePath, true);
    const raw = isRecord(parsed.providers) ? (parsed.providers as Record<string, CustomProviderEntry>) : {};
    const providers: Record<string, CustomProviderEntry> = {};
    for (const [id, entry] of Object.entries(raw)) if (isRecord(entry)) providers[id] = normalizeModels(entry);
    return { providers };
  }

  saveConfig(config: CustomProvidersConfigFile): void {
    const inline = Object.entries(config.providers).filter(([, p]) => typeof p?.apiKey === "string" && p.apiKey);
    if (inline.length) {
      const auth = readJsonRecord(this.paths.authPath, true) as AuthFile;
      for (const [id, p] of inline) {
        if (!(id in auth)) auth[id] = { type: "api_key", key: p.apiKey! };
        delete p.apiKey;
      }
      this.writeAuth(auth, false);
    }
    atomicWriteFile(this.paths.storePath, `${JSON.stringify(config, null, 2).trimEnd()}\n`);
    this.emitSaved();
  }

  readLegacyProviders(): LegacyProviderEntry[] {
    const raw = readJsonRecord(this.paths.piModelsPath);
    if (!isRecord(raw.providers)) return [];
    const piAuth = readJsonRecord(this.paths.piAuthPath);
    return Object.entries(raw.providers)
      .filter(([, p]) => isRecord(p))
      .map(([id, p]) => {
        const provider = normalizeModels(p as CustomProviderEntry);
        const a = piAuth[id];
        const apiKey = isRecord(a) && a.type === "api_key" && typeof a.key === "string"
          ? a.key : typeof provider.apiKey === "string" ? provider.apiKey : undefined;
        return { id, provider, ...(apiKey ? { apiKey } : {}) };
      })
      .sort((a, b) => a.id.localeCompare(b.id));
  }

  importLegacyProviders(ids: readonly string[]): { imported: string[]; skipped: string[] } {
    const wanted = new Set(ids);
    const store = this.loadConfig();
    const auth = readJsonRecord(this.paths.authPath, true) as AuthFile;
    const imported: string[] = [];
    const skipped: string[] = [];
    const moved: string[] = [];

    for (const entry of this.readLegacyProviders()) {
      if (!wanted.has(entry.id)) continue;
      const newId = ensureCustomId(entry.id);
      if (store.providers[newId]) { skipped.push(entry.id); continue; }
      const cloned = structuredClone(entry.provider);
      delete cloned.apiKey;
      store.providers[newId] = cloned;
      if (entry.apiKey && !(newId in auth)) auth[newId] = { type: "api_key", key: entry.apiKey };
      imported.push(newId);
      moved.push(entry.id);
    }
    if (!imported.length) return { imported, skipped };

    this.writeAuth(auth, false);
    atomicWriteFile(this.paths.storePath, `${JSON.stringify(store, null, 2).trimEnd()}\n`);
    const piModels = readJsonRecord(this.paths.piModelsPath);
    if (isRecord(piModels.providers)) {
      for (const id of moved) delete piModels.providers[id];
      atomicWriteFile(this.paths.piModelsPath, `${JSON.stringify(piModels, null, 2).trimEnd()}\n`);
    }
    if (existsSync(this.paths.piAuthPath)) {
      const piAuth = readJsonRecord(this.paths.piAuthPath);
      for (const id of moved) if (isRecord(piAuth[id]) && piAuth[id].type === "api_key") delete piAuth[id];
      atomicWriteFile(this.paths.piAuthPath, `${JSON.stringify(piAuth, null, 2).trimEnd()}\n`, 0o600);
    }
    this.emitSaved();
    return { imported, skipped };
  }
}

export interface ProviderRegistryApi {
  registerProvider: ExtensionAPI["registerProvider"];
  unregisterProvider: ExtensionAPI["unregisterProvider"];
}

export function toProviderConfig(store: CustomProviderStore, id: string, p: CustomProviderEntry): ProviderConfig | null {
  const baseUrl = typeof p.baseUrl === "string" ? p.baseUrl.trim() : "";
  if (!baseUrl) return null;
  const models: ProviderModelConfig[] = (p.models ?? [])
    .filter((m) => m.id.trim().length > 0)
    .map((m) => {
      const mid = m.id.trim();
      const lim = normalizeModelLimits(m.contextWindow, m.maxTokens, m.api ?? p.api);
      return {
        id: mid,
        name: m.name || mid,
        input: m.input?.length ? m.input : ["text"],
        cost: m.cost
          ? { input: m.cost.input, output: m.cost.output, cacheRead: m.cost.cacheRead ?? 0, cacheWrite: m.cost.cacheWrite ?? 0 }
          : { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        reasoning: m.reasoning === true,
        contextWindow: lim.contextWindow,
        maxTokens: lim.maxTokens,
        ...(m.thinkingLevelMap ? { thinkingLevelMap: m.thinkingLevelMap } : {}),
        ...(m.compat ?? p.compat ? { compat: m.compat ?? p.compat } : {}),
        ...(m.baseUrl ? { baseUrl: m.baseUrl } : {}),
        ...(m.headers ? { headers: m.headers } : {}),
        ...(m.api ? { api: m.api } : {}),
      } as ProviderModelConfig;
    });
  if (!models.length) return null;
  const apiKey = store.storedApiKey(id, p);
  return {
    name: p.name || id,
    baseUrl,
    models,
    ...(p.api ? { api: p.api } : {}),
    ...(apiKey ? { apiKey } : {}),
    ...(p.headers ? { headers: p.headers } : {}),
    ...(p.authHeader === true ? { authHeader: true } : {}),
  };
}

export class CustomProviderRegistrar {
  private readonly store: CustomProviderStore;
  private readonly api: ProviderRegistryApi;
  private readonly registered = new Set<string>();
  private readonly unsubscribe: () => void;

  constructor(store: CustomProviderStore, api: ProviderRegistryApi) {
    this.store = store;
    this.api = api;
    this.unsubscribe = store.onSaved(() => this.refresh());
  }

  refresh(): void {
    let providers: Record<string, CustomProviderEntry>;
    try { providers = this.store.loadConfig().providers; } catch { return; }
    for (const id of [...this.registered]) {
      if (providers[id]) continue;
      try { this.api.unregisterProvider(id); } catch {}
      this.registered.delete(id);
    }
    for (const [id, p] of Object.entries(providers)) {
      const cfg = toProviderConfig(this.store, id, p);
      if (!cfg) continue;
      try { this.api.registerProvider(id, cfg); this.registered.add(id); } catch {}
    }
  }

  dispose(): void { this.unsubscribe(); }
}
