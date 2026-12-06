import type { ExtensionAPI, ProviderConfig, ProviderModelConfig } from "@earendil-works/pi-coding-agent";
import { normalizeModelLimits } from "./model-entry.ts";
import type { CustomProviderStore } from "./store.ts";
import type { CustomProviderEntry, StoredModelEntry } from "./types.ts";

export interface ProviderRegistryApi {
  registerProvider: ExtensionAPI["registerProvider"];
  unregisterProvider: ExtensionAPI["unregisterProvider"];
}

function toModelConfig(provider: CustomProviderEntry, raw: StoredModelEntry): ProviderModelConfig | null {
  const model = typeof raw === "string" ? { id: raw } : raw;
  const id = typeof model.id === "string" ? model.id.trim() : "";
  if (!id) return null;
  const providerApi = model.api ?? provider.api;
  const limits = normalizeModelLimits(model.contextWindow, model.maxTokens, providerApi);
  const config: ProviderModelConfig = {
    id,
    name: typeof model.name === "string" && model.name ? model.name : id,
    input: Array.isArray(model.input) && model.input.length > 0 ? model.input : ["text"],
    cost: model.cost
      ? {
          input: model.cost.input,
          output: model.cost.output,
          cacheRead: model.cost.cacheRead ?? 0,
          cacheWrite: model.cost.cacheWrite ?? 0,
        }
      : { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    reasoning: model.reasoning === true,
    contextWindow: limits.contextWindow,
    maxTokens: limits.maxTokens,
  };
  const extended = config as ProviderModelConfig & {
    thinkingLevelMap?: Record<string, string | null>;
    baseUrl?: string;
    api?: string;
  };
  if (model.thinkingLevelMap && typeof model.thinkingLevelMap === "object") {
    extended.thinkingLevelMap = model.thinkingLevelMap;
  }
  const compat = model.compat ?? provider.compat;
  if (compat && typeof compat === "object") config.compat = compat;
  if (typeof model.baseUrl === "string") extended.baseUrl = model.baseUrl;
  if (model.headers && typeof model.headers === "object") config.headers = model.headers;
  if (typeof model.api === "string") extended.api = model.api;
  return config;
}

export function toProviderConfig(
  store: CustomProviderStore,
  providerId: string,
  provider: CustomProviderEntry,
): ProviderConfig | null {
  const baseUrl = typeof provider.baseUrl === "string" ? provider.baseUrl.trim() : "";
  if (!baseUrl) return null;
  const models = (Array.isArray(provider.models) ? provider.models : [])
    .map((entry) => toModelConfig(provider, entry))
    .filter((entry): entry is ProviderModelConfig => entry !== null);
  if (models.length === 0) return null;

  const apiKey = store.storedApiKey(providerId, provider);
  const config: ProviderConfig = {
    name: typeof provider.name === "string" && provider.name ? provider.name : providerId,
    baseUrl,
    models,
  };
  if (provider.api) config.api = provider.api;
  if (apiKey) config.apiKey = apiKey;
  if (provider.headers && typeof provider.headers === "object") config.headers = provider.headers;
  if (provider.authHeader === true) config.authHeader = true;
  return config;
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
    try {
      providers = this.store.loadConfig().providers;
    } catch {
      return;
    }

    for (const id of [...this.registered]) {
      if (providers[id]) continue;
      try {
        this.api.unregisterProvider(id);
      } catch {
        // Already unregistered.
      }
      this.registered.delete(id);
    }

    for (const [id, provider] of Object.entries(providers)) {
      const config = toProviderConfig(this.store, id, provider);
      if (!config) continue;
      try {
        this.api.registerProvider(id, config);
        this.registered.add(id);
      } catch {
        // Keep invalid provider in store so user can repair it.
      }
    }
  }

  registeredIds(): string[] {
    return [...this.registered];
  }

  dispose(): void {
    this.unsubscribe();
  }
}
