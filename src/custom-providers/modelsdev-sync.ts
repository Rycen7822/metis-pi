import { existsSync, readFileSync } from "node:fs";
import { applyModelMetadata } from "./metadata.ts";
import { buildModelEntry, modelIdOf, modelObject, modelOptionsFromProbe } from "./model-entry.ts";
import { fetchModelMetadata } from "./probe/index.ts";
import { atomicWriteFile, type CustomProviderStore } from "./store.ts";
import { isRecord, type ManagedProviderSync, type SyncStateFile } from "./types.ts";

export interface SyncResult {
  added: number;
  updated: number;
  removed: number;
}

export class CustomProviderSyncManager {
  private readonly store: CustomProviderStore;
  private readonly catalogUrl?: string;

  constructor(store: CustomProviderStore, options?: { catalogUrl?: string }) {
    this.store = store;
    this.catalogUrl = options?.catalogUrl;
  }

  loadState(): SyncStateFile {
    try {
      const file = this.store.paths.syncPath;
      if (!existsSync(file)) return {};
      const raw = readFileSync(file, "utf8").trim();
      if (!raw) return {};
      const parsed: unknown = JSON.parse(raw);
      return isRecord(parsed) ? (parsed as SyncStateFile) : {};
    } catch {
      return {};
    }
  }

  private saveState(state: SyncStateFile): void {
    atomicWriteFile(this.store.paths.syncPath, `${JSON.stringify(state, null, "\t")}\n`);
  }

  hasManagedProviders(): boolean {
    const autoUpdate = this.loadState().autoUpdate;
    return Boolean(autoUpdate && Object.keys(autoUpdate).length > 0);
  }

  managedProvider(providerId: string): ManagedProviderSync | undefined {
    return this.loadState().autoUpdate?.[providerId];
  }

  markManaged(
    providerId: string,
    modelsDevProviderId: string,
    selectedIds: readonly string[],
    catalogIds: readonly string[],
  ): void {
    const state = this.loadState();
    state.autoUpdate ||= {};
    const selected = new Set(selectedIds);
    const catalog = new Set(catalogIds);
    state.autoUpdate[providerId] = {
      modelsDevProviderId,
      ownedIds: [...selected].filter((id) => catalog.has(id)),
      suppressed: [...catalog].filter((id) => !selected.has(id)),
    };
    this.saveState(state);
  }

  unmarkManaged(providerId: string): void {
    const state = this.loadState();
    if (!state.autoUpdate?.[providerId]) return;
    delete state.autoUpdate[providerId];
    this.saveState(state);
  }

  renameManaged(oldId: string, newId: string): void {
    const state = this.loadState();
    const managed = state.autoUpdate?.[oldId];
    if (!managed) return;
    delete state.autoUpdate![oldId];
    state.autoUpdate![newId] = managed;
    this.saveState(state);
  }

  suppressModels(providerId: string, modelIds: readonly string[]): void {
    const state = this.loadState();
    const managed = state.autoUpdate?.[providerId];
    if (!managed) return;
    const drop = new Set(modelIds);
    managed.ownedIds = managed.ownedIds.filter((id) => !drop.has(id));
    managed.suppressed = [...new Set([...managed.suppressed, ...modelIds])];
    this.saveState(state);
  }

  async syncProvider(providerId: string, signal?: AbortSignal): Promise<SyncResult | null> {
    const managed = this.managedProvider(providerId);
    if (!managed) return null;

    const { infoById: catalog } = await fetchModelMetadata(this.store.paths.agentDir, [], {
      catalogProviderId: managed.modelsDevProviderId,
      requireLiveCatalog: true,
      signal,
      catalogUrl: this.catalogUrl,
    });

    const config = this.store.loadConfig();
    const provider = config.providers[providerId];
    if (this.managedProvider(providerId)?.modelsDevProviderId !== managed.modelsDevProviderId) return null;
    if (!provider) {
      this.unmarkManaged(providerId);
      return null;
    }

    const suppressed = new Set(managed.suppressed);
    const owned = new Set(managed.ownedIds);
    const models = Array.isArray(provider.models) ? [...provider.models] : [];
    const result: SyncResult = { added: 0, updated: 0, removed: 0 };

    for (let i = models.length - 1; i >= 0; i--) {
      const id = modelIdOf(models[i]);
      if (id && owned.has(id) && !catalog.has(id)) {
        models.splice(i, 1);
        result.removed++;
      }
    }

    for (const [id, info] of catalog) {
      if (suppressed.has(id)) continue;
      const index = models.findIndex((m) => modelIdOf(m) === id);
      if (index === -1) {
        models.push(buildModelEntry(id, modelOptionsFromProbe(info, { reasoning: "xhigh", image: true })));
        result.added++;
        continue;
      }
      const entry = modelObject(models[index]!);
      if (applyModelMetadata(entry, info) > 0) {
        models[index] = entry;
        result.updated++;
      }
    }

    provider.models = models;
    managed.ownedIds = [...catalog.keys()].filter((id) => !suppressed.has(id));
    const state = this.loadState();
    state.autoUpdate ||= {};
    state.autoUpdate[providerId] = managed;
    this.saveState(state);

    if (result.added > 0 || result.updated > 0 || result.removed > 0) this.store.saveConfig(config);
    return result;
  }

  async syncAllManaged(signal?: AbortSignal): Promise<Array<{ providerId: string; result: SyncResult }>> {
    const ids = Object.keys(this.loadState().autoUpdate ?? {});
    const changed: Array<{ providerId: string; result: SyncResult }> = [];
    for (const providerId of ids) {
      if (signal?.aborted) break;
      try {
        const result = await this.syncProvider(providerId, signal);
        if (result && (result.added > 0 || result.updated > 0 || result.removed > 0)) {
          changed.push({ providerId, result });
        }
      } catch {
        // Offline / catalog unreachable — retry next session.
      }
    }
    return changed;
  }
}

export function describeSyncResult(result: SyncResult): string {
  const parts: string[] = [];
  if (result.added > 0) parts.push(`added ${result.added}`);
  if (result.updated > 0) parts.push(`updated ${result.updated}`);
  if (result.removed > 0) parts.push(`removed ${result.removed}`);
  return parts.join(", ");
}
