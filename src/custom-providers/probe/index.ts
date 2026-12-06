import type { ModelProbeInfo, ProviderApi } from "../types.ts";
import { dedupe, normalizeBaseUrl } from "../url.ts";
import {
  chatModelCandidates,
  fetchGatewayEnrichments,
  probeDeveloperRole,
  probeModels,
  type ProbeListingResult,
} from "./gateway.ts";
import { mayForwardCredentials } from "./http.ts";
import {
  fetchModelsDevInfoForBaseUrl,
  fetchModelsDevModels,
  fetchModelsDevProviders,
  type ModelsDevProvider,
} from "./modelsdev.ts";
import { mergeMetadataInfo } from "./provenance.ts";
import { applyKnownModelFallback } from "./rules.ts";

export interface MetadataContext {
  baseUrl?: string;
  listing?: ProbeListingResult;
  gatewayWide?: Map<string, ModelProbeInfo>;
  catalog?: Map<string, ModelProbeInfo>;
}

export interface FetchModelMetadataOptions {
  baseUrl?: string;
  api?: ProviderApi;
  apiKey?: string;
  ollama?: boolean;
  catalogProviderId?: string;
  requireLiveCatalog?: boolean;
  perModelDetails?: boolean;
  context?: MetadataContext;
  signal?: AbortSignal;
  catalogUrl?: string;
}

export interface FetchModelMetadataResult {
  ids: string[];
  baseUrl?: string;
  infoById: Map<string, ModelProbeInfo>;
  context: MetadataContext;
}

export async function fetchModelMetadata(
  agentDir: string,
  requestedIds: readonly string[],
  options: FetchModelMetadataOptions = {},
): Promise<FetchModelMetadataResult> {
  const context: MetadataContext = options.context ? { ...options.context } : {};
  let baseUrl = options.context?.baseUrl;
  if (options.baseUrl) {
    try {
      baseUrl = normalizeBaseUrl(options.baseUrl);
    } catch (error) {
      if (requestedIds.length === 0) throw error;
      baseUrl = undefined;
    }
  }

  let ids = dedupe(requestedIds.map((id) => id.trim()).filter(Boolean));
  let catalogMap = new Map<string, ModelProbeInfo>();

  if (options.catalogProviderId) {
    catalogMap =
      context.catalog ??
      (await fetchModelsDevModels(agentDir, options.catalogProviderId, {
        requireLive: options.requireLiveCatalog,
        signal: options.signal,
        catalogUrl: options.catalogUrl,
      }));
    context.catalog = catalogMap;
    if (ids.length === 0) ids = [...catalogMap.keys()];
  }

  if (ids.length === 0 && !options.catalogProviderId && baseUrl) {
    context.listing ??= await probeModels(baseUrl, options.apiKey, options.signal);
    ids = context.listing.ids;
  }

  if (baseUrl && ids.length > 0 && !context.listing && !options.catalogProviderId) {
    try {
      context.listing = await probeModels(baseUrl, options.apiKey, options.signal);
    } catch {
      // Explicit IDs can still resolve via enrichers / models.dev / rules.
    }
  }

  if (baseUrl && context.listing) {
    try {
      if (mayForwardCredentials(new URL(baseUrl), new URL(context.listing.baseUrl))) {
        baseUrl = context.listing.baseUrl;
      }
    } catch {
      // Keep requested baseUrl.
    }
  }
  context.baseUrl = baseUrl;

  if (ids.length === 0) {
    return { ids, baseUrl, infoById: new Map(), context };
  }

  const [gatewayEnriched, inferredCatalog] = await Promise.all([
    baseUrl && !options.catalogProviderId
      ? context.gatewayWide && !options.perModelDetails
        ? Promise.resolve(context.gatewayWide)
        : fetchGatewayEnrichments(baseUrl, options.apiKey, ids, {
            ollama: options.ollama,
            perModelDetails: options.perModelDetails,
            signal: options.signal,
          })
      : Promise.resolve(new Map<string, ModelProbeInfo>()),
    !options.catalogProviderId
      ? fetchModelsDevInfoForBaseUrl(agentDir, baseUrl, ids, {
          signal: options.signal,
          catalogUrl: options.catalogUrl,
        })
      : Promise.resolve(new Map<string, ModelProbeInfo>()),
  ]);
  if (!options.perModelDetails && gatewayEnriched.size > 0) context.gatewayWide = gatewayEnriched;

  const infoById = new Map<string, ModelProbeInfo>();
  for (const id of ids) {
    let merged: ModelProbeInfo = {};
    const cat = catalogMap.get(id) ?? inferredCatalog.get(id);
    if (cat) merged = mergeMetadataInfo(merged, cat);
    const listInfo = context.listing?.infoById.get(id);
    if (listInfo) merged = mergeMetadataInfo(merged, listInfo);
    const extraInfo = gatewayEnriched.get(id);
    if (extraInfo) merged = mergeMetadataInfo(merged, extraInfo);
    infoById.set(id, applyKnownModelFallback(id, merged, options.api));
  }

  return { ids, baseUrl, infoById, context };
}

export {
  chatModelCandidates,
  fetchModelsDevModels,
  fetchModelsDevProviders,
  probeDeveloperRole,
  probeModels,
  type ModelsDevProvider,
};
