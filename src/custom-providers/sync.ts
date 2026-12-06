import { applyModelMetadata, buildModelEntry, modelOptionsFromProbe } from "./models.ts";
import { fetchModelMetadata } from "./probe.ts";
import { atomicWriteFile, readJsonRecord, type CustomProviderStore } from "./store.ts";
import type { ManagedProviderSync, SyncStateFile } from "./types.ts";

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

  private loadState(): SyncStateFile {
    return readJsonRecord(this.store.paths.syncPath) as SyncStateFile;
  }

  private mutateState(fn: (auto: Record<string, ManagedProviderSync>) => boolean): void {
    const state = this.loadState();
    state.autoUpdate ||= {};
    if (fn(state.autoUpdate)) atomicWriteFile(this.store.paths.syncPath, `${JSON.stringify(state, null, "\t")}\n`);
  }

  hasManagedProviders(): boolean {
    return Object.keys(this.loadState().autoUpdate ?? {}).length > 0;
  }

  managedProvider(providerId: string): ManagedProviderSync | undefined {
    return this.loadState().autoUpdate?.[providerId];
  }

  markManaged(providerId: string, modelsDevProviderId: string, selectedIds: readonly string[], catalogIds: readonly string[]): void {
    const selected = new Set(selectedIds);
    const catalog = new Set(catalogIds);
    this.mutateState((auto) => {
      auto[providerId] = {
        modelsDevProviderId,
        ownedIds: [...selected].filter((id) => catalog.has(id)),
        suppressed: [...catalog].filter((id) => !selected.has(id)),
      };
      return true;
    });
  }

  unmarkManaged(providerId: string): void {
    this.mutateState((auto) => {
      if (!auto[providerId]) return false;
      delete auto[providerId];
      return true;
    });
  }

  renameManaged(oldId: string, newId: string): void {
    this.mutateState((auto) => {
      if (!auto[oldId]) return false;
      auto[newId] = auto[oldId]!;
      delete auto[oldId];
      return true;
    });
  }

  suppressModels(providerId: string, modelIds: readonly string[]): void {
    const drop = new Set(modelIds);
    this.mutateState((auto) => {
      const m = auto[providerId];
      if (!m) return false;
      m.ownedIds = m.ownedIds.filter((id) => !drop.has(id));
      m.suppressed = [...new Set([...m.suppressed, ...modelIds])];
      return true;
    });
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
    const models = [...(provider.models ?? [])];
    const result: SyncResult = { added: 0, updated: 0, removed: 0 };

    for (let i = models.length - 1; i >= 0; i--) {
      const id = models[i]!.id;
      if (owned.has(id) && !catalog.has(id)) {
        models.splice(i, 1);
        result.removed++;
      }
    }
    for (const [id, info] of catalog) {
      if (suppressed.has(id)) continue;
      const idx = models.findIndex((m) => m.id === id);
      if (idx === -1) {
        models.push(buildModelEntry(id, modelOptionsFromProbe(info, { reasoning: "xhigh", image: true })));
        result.added++;
      } else {
        const entry = structuredClone(models[idx]!);
        if (applyModelMetadata(entry, info) > 0) {
          models[idx] = entry;
          result.updated++;
        }
      }
    }

    provider.models = models;
    managed.ownedIds = [...catalog.keys()].filter((id) => !suppressed.has(id));
    this.mutateState((auto) => {
      auto[providerId] = managed;
      return true;
    });
    if (result.added + result.updated + result.removed > 0) this.store.saveConfig(config);
    return result;
  }

  async syncAllManaged(signal?: AbortSignal): Promise<Array<{ providerId: string; result: SyncResult }>> {
    const changed: Array<{ providerId: string; result: SyncResult }> = [];
    for (const providerId of Object.keys(this.loadState().autoUpdate ?? {})) {
      if (signal?.aborted) break;
      try {
        const result = await this.syncProvider(providerId, signal);
        if (result && result.added + result.updated + result.removed > 0) changed.push({ providerId, result });
      } catch {}
    }
    return changed;
  }
}

export const describeSyncResult = (r: SyncResult): string =>
  [r.added && `added ${r.added}`, r.updated && `updated ${r.updated}`, r.removed && `removed ${r.removed}`].filter(Boolean).join(", ");
