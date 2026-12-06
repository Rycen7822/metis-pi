import {
  describeApiKey,
  parseApiKeyInput,
  providerStyleOf,
  resolveApiKeyForProbe,
  serializeApiKey,
} from "./api-key.ts";
import { describeProbeInfo, describeStoredModel, formatTokens, parseTokenInput, summarizeOrigins } from "./format.ts";
import {
  applyModelEdits,
  applyModelMetadata,
  diffStoredModel,
  editableMetadata,
  editablePricing,
  editedModelOptions,
  editMetadataValue,
  editPriceValue,
  editorDefaults,
  markModelEdits,
  mergedCost,
  PRICE_KEYS,
  priceValidation,
  probeDetails,
  storedDetails,
  type EditorDefaults,
  type ModelEdits,
  type PriceKey,
} from "./metadata.ts";
import {
  applyReasoning,
  buildModelEntry,
  buildProviderConfig,
  findModel,
  modelIdOf,
  modelObject,
  modelOptionsFromProbe,
  readCeilingString,
  readModelOptions,
} from "./model-entry.ts";
import type { CustomProviderSyncManager } from "./modelsdev-sync.ts";
import {
  chatModelCandidates,
  fetchModelMetadata,
  fetchModelsDevProviders,
  probeDeveloperRole,
  type MetadataContext,
  type ModelsDevProvider,
} from "./probe/index.ts";
import { ensureCustomId, type CustomProviderStore } from "./store.ts";
import {
  isProviderApi,
  REASONING_LEVELS,
  type ApiKeySpec,
  type CustomModelEntry,
  type CustomProviderEntry,
  type DetailSection,
  type ModelProbeInfo,
  type ProviderApi,
  type ProviderStyle,
  type ReasoningCeiling,
  type SelectItem,
} from "./types.ts";
import { dedupe, normalizeBaseUrl, slugify, suggestProviderId } from "./url.ts";
import type {
  WorkbenchActionSpec,
  WorkbenchDispatchAction,
  WorkbenchDispatchResult,
  WorkbenchViewState,
} from "./workbench-protocol.ts";

const API_OPTIONS: ReadonlyArray<{ value: ProviderApi; label: string; description: string }> = [
  { value: "openai-completions", label: "OpenAI Chat Completions", description: "openai-completions" },
  { value: "openai-responses", label: "OpenAI Responses API", description: "openai-responses" },
  { value: "anthropic-messages", label: "Anthropic Messages", description: "anthropic-messages" },
  { value: "google-generative-ai", label: "Gemini (Google)", description: "google-generative-ai" },
];

const STYLE_OPTIONS: ReadonlyArray<{ value: ProviderStyle; label: string; api: ProviderApi }> = [
  { value: "openai", label: "OpenAI-compatible (Chat)", api: "openai-completions" },
  { value: "openai-responses", label: "OpenAI-compatible (Responses)", api: "openai-responses" },
  { value: "anthropic", label: "Anthropic Messages", api: "anthropic-messages" },
  { value: "ollama", label: "Ollama (local)", api: "openai-completions" },
  { value: "gemini", label: "Google Gemini", api: "google-generative-ai" },
];

const EDITABLE_KEYS = [
  "contextWindow",
  "maxTokens",
  "input",
  "reasoning",
  "thinkingLevelMap",
  "baseUrl",
  "api",
  "headers",
  "cost",
] as const;

type ModelDraft = { base: CustomModelEntry; value: CustomModelEntry };
type Notice = { level: "info" | "warning" | "error"; message: string };

interface ReviewItem {
  value: string;
  label: string;
  kind: "new" | "changed" | "missing" | "same";
  info?: ModelProbeInfo;
  current?: CustomModelEntry;
  description?: string;
  searchText?: string;
  defaults?: EditorDefaults;
}

interface AddWizardState {
  catalogProvider?: ModelsDevProvider;
  endpoint: string;
  style: ProviderStyle;
  api: ProviderApi;
  providerId: string;
  providerIdManual: boolean;
  apiKey: ApiKeySpec;
  discoveredBaseUrl: string;
  context?: MetadataContext;
  catalogIds: string[];
  infos: Map<string, ModelProbeInfo>;
  selected: Set<string>;
  edits: Map<string, ModelEdits>;
  issue?: string;
}

interface ManualAddState {
  target: { kind: "wizard" } | { kind: "provider"; providerId: string };
  style: ProviderStyle;
  idText: string;
  ids: string[];
  infos: Map<string, ModelProbeInfo>;
  edits: ModelEdits;
}

interface ReviewState {
  providerId: string;
  title: string;
  items: ReviewItem[];
  selected: Set<string>;
  edits: Map<string, ModelEdits>;
}

interface OverridesState {
  providerId: string;
  modelId: string;
  baseUrl: string;
  api: ProviderApi | "inherit";
  headersJson: string;
  hasExistingHeaders: boolean;
}

interface ConfirmState {
  title: string;
  message: string;
  confirmLabel: string;
  onConfirm: (signal?: AbortSignal) => Promise<void> | void;
}

type Screen =
  | { kind: "providers" }
  | { kind: "models"; providerId: string; drafts: Map<string, ModelDraft> }
  | { kind: "settings"; providerId: string; defaults: CustomProviderEntry }
  | { kind: "rename"; providerId: string; value: string }
  | { kind: "remove_models"; providerId: string; selected: Set<string> }
  | { kind: "overrides"; state: OverridesState }
  | { kind: "review"; state: ReviewState }
  | { kind: "add_source" }
  | { kind: "add_catalog"; providers: ModelsDevProvider[] }
  | { kind: "add_connection"; wizard: AddWizardState }
  | { kind: "add_models"; wizard: AddWizardState }
  | { kind: "manual_models"; state: ManualAddState }
  | { kind: "migrate"; selected: Set<string> }
  | { kind: "unsaved_drafts"; providerId: string; nextAction: "back" | string; itemValue?: string }
  | { kind: "confirm"; state: ConfirmState };

export interface WorkbenchSessionOptions {
  store: CustomProviderStore;
  sync: CustomProviderSyncManager;
  catalogUrl?: string;
  onStateChange?: (state: WorkbenchViewState) => void;
  onNotify?: (level: Notice["level"], message: string) => void;
}

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

function changedKeys(draft: ModelDraft): Array<(typeof EDITABLE_KEYS)[number]> {
  return EDITABLE_KEYS.filter((key) => !same(draft.base[key], draft.value[key]));
}

export class CustomProvidersWorkbench {
  private readonly store: CustomProviderStore;
  private readonly sync: CustomProviderSyncManager;
  private readonly catalogUrl?: string;
  private readonly onStateChange?: (state: WorkbenchViewState) => void;
  private readonly onNotify?: (level: Notice["level"], message: string) => void;

  private stack: Screen[] = [{ kind: "providers" }];
  private busyMessage: string | undefined;
  private lastError: string | undefined;
  private lastNotice: Notice | undefined;
  private selectedHint: string | undefined;

  constructor(options: WorkbenchSessionOptions) {
    this.store = options.store;
    this.sync = options.sync;
    this.catalogUrl = options.catalogUrl;
    this.onStateChange = options.onStateChange;
    this.onNotify = options.onNotify;
  }

  private top(): Screen {
    return this.stack[this.stack.length - 1]!;
  }

  private push(screen: Screen, selectedHint?: string): void {
    this.stack.push(screen);
    this.selectedHint = selectedHint;
    this.lastError = undefined;
  }

  private pop(selectedHint?: string): boolean {
    if (this.stack.length <= 1) return false;
    this.stack.pop();
    this.selectedHint = selectedHint;
    this.lastError = undefined;
    return true;
  }

  private notify(level: Notice["level"], message: string): void {
    this.lastNotice = { level, message };
    this.onNotify?.(level, message);
  }

  private async withBusy<T>(message: string, run: () => Promise<T>): Promise<T> {
    this.busyMessage = message;
    this.onStateChange?.(this.getViewState());
    try {
      return await run();
    } finally {
      this.busyMessage = undefined;
    }
  }

  private findModelsScreen(): Extract<Screen, { kind: "models" }> | undefined {
    for (let i = this.stack.length - 1; i >= 0; i--) {
      const s = this.stack[i]!;
      if (s.kind === "models") return s;
    }
    return undefined;
  }

  private providerConnectionDetails(
    providerId: string,
    provider: CustomProviderEntry,
    defaults: CustomProviderEntry = provider,
    showModels = true,
  ): DetailSection[] {
    const api: ProviderApi = provider.api ?? "openai-completions";
    const defaultApi: ProviderApi = defaults.api ?? "openai-completions";
    const role = provider.compat?.supportsDeveloperRole === true;
    const defaultRole = defaults.compat?.supportsDeveloperRole === true;
    const style = providerStyleOf(provider);
    const fields = [
      {
        label: "Endpoint",
        value: provider.baseUrl || "Not set",
        source: provider.baseUrl === defaults.baseUrl ? "saved" : "custom",
        action: "endpoint",
        editor: {
          kind: "text" as const,
          value: provider.baseUrl ?? "",
          placeholder: `${defaults.baseUrl || "Required"} · saved`,
        },
      },
      {
        label: "API",
        value: api,
        source: api === defaultApi ? "saved" : "custom",
        action: "api",
        editor: {
          kind: "choice" as const,
          value: api,
          choices: API_OPTIONS.map((opt) => ({
            value: opt.value,
            label: `${opt.label} · ${opt.value === defaultApi ? "saved" : "custom"}`,
          })),
        },
      },
      {
        label: "API key",
        value: describeApiKey(this.store.apiKeySpecOf(providerId, provider)),
        action: "apikey",
        editor: {
          kind: "text" as const,
          value: "",
          placeholder: "Blank keeps saved; '-' removes; $ENV_VAR / !cmd supported",
        },
      },
      ...(style === "openai" || style === "openai-responses"
        ? [
            {
              label: "Developer role",
              value: role ? "On" : "Off",
              source: role === defaultRole ? "saved" : "custom",
              action: "devrole",
              editor: {
                kind: "choice" as const,
                value: role ? "on" : "off",
                choices: [false, true].map((on) => ({
                  value: on ? "on" : "off",
                  label: `${on ? "On" : "Off"} · ${on === defaultRole ? "saved" : "custom"}`,
                })),
              },
            },
          ]
        : []),
      ...(showModels
        ? [{ label: "Models", value: String(Array.isArray(provider.models) ? provider.models.length : 0) }]
        : []),
    ];
    return [{ title: "Connection", fields }];
  }

  private editProviderConnectionField(
    providerId: string,
    field: string,
    value: string,
    defaults: CustomProviderEntry,
  ): string | undefined {
    try {
      const config = this.store.loadConfig();
      const provider = config.providers[providerId];
      if (!provider) return "Provider no longer exists.";
      if (field === "apikey") {
        if (!value.trim()) return undefined;
        const spec = value.trim() === "-" ? { mode: "none" as const } : parseApiKeyInput(value);
        const serialized = serializeApiKey(spec.mode, spec.value, providerStyleOf(provider));
        if (serialized) this.store.saveProviderApiKey(providerId, serialized);
        return undefined;
      }
      if (field === "endpoint") {
        provider.baseUrl = normalizeBaseUrl(value.trim() || defaults.baseUrl || "");
      } else if (field === "api") {
        if (!isProviderApi(value)) return "Choose a valid API protocol.";
        provider.api = value;
      } else if (field === "devrole") {
        provider.compat = { ...(provider.compat ?? {}), supportsDeveloperRole: value === "on" };
      } else {
        return "This field cannot be edited.";
      }
      this.store.saveConfig(config);
      return undefined;
    } catch (error) {
      return error instanceof Error ? error.message : String(error);
    }
  }

  private draftError(drafts: Map<string, ModelDraft>): string {
    for (const [id, draft] of drafts) {
      if (changedKeys(draft).includes("cost")) {
        const err = priceValidation(undefined, draft.value.cost);
        if (err) return `${id}: ${err}`;
      }
      if (draft.value.contextWindow && draft.value.maxTokens && draft.value.maxTokens > draft.value.contextWindow) {
        return `${id}: max output cannot exceed context window.`;
      }
    }
    return "";
  }

  private editModelDraftField(
    model: CustomModelEntry,
    field: string,
    value: string,
    defaults: CustomModelEntry,
  ): string | undefined {
    if (field.startsWith("cost.")) {
      const edits: ModelEdits = { cost: {} };
      for (const key of PRICE_KEYS) {
        if (model.cost?.[key] !== undefined && model.cost[key] !== defaults.cost?.[key]) {
          edits.cost![key] = model.cost[key];
        }
      }
      const err = editPriceValue(defaults.cost, edits, field, value);
      if (err) return err;
      const merged = { ...defaults.cost, ...edits.cost };
      if (Object.keys(merged).length > 0) model.cost = merged as CustomModelEntry["cost"];
      else delete model.cost;
      return undefined;
    }
    if (field === "context" || field === "maxtokens") {
      const key = field === "context" ? "contextWindow" : "maxTokens";
      const parsed = value.trim() ? parseTokenInput(value) : (defaults[key] ?? 0);
      if (parsed === undefined) return "Use tokens, 128K or 1M; blank restores default.";
      if (parsed === 0) delete model[key];
      else model[key] = parsed;
      return undefined;
    }
    if (field === "image") {
      const defaultImage = Array.isArray(defaults.input) && defaults.input.includes("image");
      if ((value === "on") === defaultImage) {
        if (defaults.input === undefined) delete model.input;
        else model.input = [...defaults.input];
      } else {
        model.input = value === "on" ? ["text", "image"] : ["text"];
      }
      return undefined;
    }
    if (field === "reasoning") {
      if (!(REASONING_LEVELS as readonly string[]).includes(value)) return "Choose a reasoning level.";
      if (value === readModelOptions(defaults).reasoning) {
        if (defaults.reasoning === undefined) delete model.reasoning;
        else model.reasoning = defaults.reasoning;
        if (defaults.thinkingLevelMap === undefined) delete model.thinkingLevelMap;
        else model.thinkingLevelMap = structuredClone(defaults.thinkingLevelMap);
      } else {
        applyReasoning(model, value as ReasoningCeiling, {
          xhigh: readCeilingString(model, "xhigh"),
          max: readCeilingString(model, "max"),
        });
      }
      return undefined;
    }
    return "This field cannot be edited.";
  }

  private saveModelDrafts(screen: Extract<Screen, { kind: "models" }>): boolean {
    if (screen.drafts.size === 0) return true;
    const err = this.draftError(screen.drafts);
    if (err) {
      this.notify("warning", err);
      return false;
    }
    const config = this.store.loadConfig();
    const provider = config.providers[screen.providerId];
    if (!provider) {
      this.notify("warning", `Provider "${screen.providerId}" no longer exists.`);
      return false;
    }
    const models = Array.isArray(provider.models) ? [...provider.models] : [];
    for (const [id, draft] of screen.drafts) {
      const current = findModel(provider, id);
      if (!current) {
        this.notify("warning", `"${id}" was removed while editing. Discard its draft before saving.`);
        return false;
      }
      const latest = modelObject(current);
      const conflict = changedKeys(draft).some(
        (key) => !same(latest[key], draft.base[key]) && !same(latest[key], draft.value[key]),
      );
      if (conflict) {
        this.notify("warning", `"${id}" changed outside this editor. Discard drafts to review latest values.`);
        return false;
      }
    }
    for (const [id, draft] of screen.drafts) {
      const index = models.findIndex((m) => modelIdOf(m) === id);
      if (index < 0) continue;
      const target = modelObject(models[index]!);
      const keys = changedKeys(draft);
      for (const key of keys) {
        if (draft.value[key] === undefined) delete target[key];
        else if (key === "cost") target.cost = mergedCost(draft.value.cost);
        else (target as unknown as Record<string, unknown>)[key] = draft.value[key];
      }
      markModelEdits(target, [
        ...(keys.includes("cost") ? (["cost"] as const) : []),
        ...(keys.includes("reasoning") || keys.includes("thinkingLevelMap") ? (["reasoning"] as const) : []),
      ]);
      models[index] = target;
    }
    provider.models = models;
    this.store.saveConfig(config);
    screen.drafts.clear();
    this.notify("info", "Model changes saved.");
    return true;
  }

  getViewState(): WorkbenchViewState {
    const screen = this.top();
    const common = {
      ...(this.busyMessage ? { busy: this.busyMessage } : {}),
      ...(this.lastError ? { error: this.lastError } : {}),
      ...(this.lastNotice ? { notice: this.lastNotice.message } : {}),
      ...(this.selectedHint ? { selectedValue: this.selectedHint } : {}),
      canGoBack: this.stack.length > 1,
    };

    switch (screen.kind) {
      case "providers": {
        let providers: Record<string, CustomProviderEntry> = {};
        try {
          providers = this.store.loadConfig().providers;
        } catch (error) {
          return {
            ...common,
            screen: "providers",
            title: "Custom providers",
            error: `Could not read store: ${error instanceof Error ? error.message : String(error)}`,
            items: [],
            actions: [],
          };
        }
        const legacy = this.store.readLegacyProviders();
        const items: SelectItem[] = Object.keys(providers)
          .sort((a, b) => a.localeCompare(b))
          .map((id) => {
            const provider = providers[id]!;
            const count = Array.isArray(provider.models) ? provider.models.length : 0;
            const managed = this.sync.managedProvider(id);
            return {
              value: id,
              label: id,
              description: `${count} models · ${provider.api ?? "API not set"}`,
              tag: managed ? "catalog sync" : "static",
              searchText: `${id} ${provider.baseUrl ?? ""} ${provider.api ?? ""}`,
              details: [
                ...this.providerConnectionDetails(id, provider),
                ...(managed
                  ? [{ title: "Catalog sync", lines: [`models.dev/${managed.modelsDevProviderId} · at session start`] }]
                  : []),
              ],
            };
          });
        const actions: WorkbenchActionSpec[] = [
          { id: "add", label: "+ Add provider", shortcut: "Ctrl+N" },
          ...(legacy.length > 0 ? [{ id: "migrate", label: `Import legacy (${legacy.length})` }] : []),
        ];
        return {
          ...common,
          screen: "providers",
          title: "Custom providers",
          empty: "No custom providers yet. Press Ctrl+N to add one.",
          items,
          actions,
        };
      }

      case "models": {
        const provider = this.store.loadConfig().providers[screen.providerId];
        if (!provider) {
          return {
            ...common,
            screen: "models",
            title: `${screen.providerId} · Models`,
            error: "Provider no longer exists.",
            items: [],
            actions: [{ id: "back", label: "Back" }],
          };
        }
        const models = Array.isArray(provider.models) ? provider.models : [];
        const items: SelectItem[] = models.flatMap((raw): SelectItem[] => {
          const id = modelIdOf(raw);
          if (!id) return [];
          const draft = screen.drafts.get(id);
          const active = draft?.value ?? raw;
          return [
            {
              value: id,
              label: id,
              description: describeStoredModel(active),
              tag: draft ? "*" : undefined,
              searchText: `${id} ${describeStoredModel(active)}`,
              details: storedDetails(active, provider, true, draft?.base ?? raw),
            },
          ];
        });
        const err = this.draftError(screen.drafts);
        const actions: WorkbenchActionSpec[] = [
          ...(screen.drafts.size > 0
            ? [
                { id: "save", label: "Save", shortcut: "Ctrl+S", disabled: Boolean(err) },
                { id: "discard", label: "Discard" },
              ]
            : []),
          { id: "add", label: "Add", shortcut: "Ctrl+N" },
          { id: "probe", label: "Discover", shortcut: "Ctrl+R" },
          { id: "refresh", label: "Refresh", shortcut: "Ctrl+U", disabled: items.length === 0 },
          { id: "override", label: "Overrides", shortcut: "Ctrl+O", disabled: items.length === 0 },
          { id: "settings", label: "Settings", shortcut: "Ctrl+E" },
          { id: "remove", label: "Remove", shortcut: "Ctrl+D", disabled: items.length === 0 },
        ];
        return {
          ...common,
          screen: "models",
          title: `${screen.providerId} · Models`,
          status: err || (screen.drafts.size > 0 ? `${screen.drafts.size} unsaved` : undefined),
          empty: "No models yet. Choose Add (Ctrl+N) or Discover (Ctrl+R).",
          items,
          actions,
        };
      }

      case "settings": {
        const provider = this.store.loadConfig().providers[screen.providerId];
        if (!provider) {
          return {
            ...common,
            screen: "settings",
            title: `${screen.providerId} · Settings`,
            formMode: true,
            items: [],
            actions: [{ id: "back", label: "Back" }],
          };
        }
        const managed = this.sync.managedProvider(screen.providerId);
        const style = providerStyleOf(provider);
        return {
          ...common,
          screen: "settings",
          title: `${screen.providerId} · Settings`,
          subtitle: "Connection changes save immediately.",
          formMode: true,
          items: [
            {
              value: screen.providerId,
              label: screen.providerId,
              details: [
                ...this.providerConnectionDetails(screen.providerId, provider, screen.defaults, false),
                {
                  title: "Model list",
                  lines: [
                    managed
                      ? `Mirrors models.dev/${managed.modelsDevProviderId} at session start.`
                      : "Static model list. Discovery is always reviewed before applying.",
                  ],
                },
              ],
            },
          ],
          actions: [
            { id: "back", label: "Back" },
            ...(style === "openai" || style === "openai-responses" ? [{ id: "detect_role", label: "Detect role" }] : []),
            { id: "rename", label: "Rename" },
            { id: "delete", label: "Delete provider" },
          ],
        };
      }

      case "rename":
        return {
          ...common,
          screen: "rename",
          title: `Rename ${screen.providerId}`,
          formMode: true,
          items: [
            {
              value: "rename",
              label: screen.providerId,
              details: [
                {
                  title: "Provider ID",
                  fields: [
                    {
                      label: "New name",
                      value: screen.value || "(enter slug)",
                      action: "name",
                      editor: { kind: "text", value: screen.value, placeholder: `current: ${screen.providerId}` },
                    },
                  ],
                },
              ],
            },
          ],
          actions: [
            { id: "apply_rename", label: "Rename", shortcut: "Ctrl+S", disabled: !screen.value.trim() },
            { id: "back", label: "Cancel" },
          ],
        };

      case "remove_models": {
        const provider = this.store.loadConfig().providers[screen.providerId];
        const models = Array.isArray(provider?.models) ? provider.models : [];
        const items: SelectItem[] = models.flatMap((raw): SelectItem[] => {
          const id = modelIdOf(raw);
          if (!id) return [];
          return [
            {
              value: id,
              label: id,
              mark: screen.selected.has(id) ? "[x]" : "[ ]",
              description: describeStoredModel(raw),
              details: storedDetails(raw, provider),
            },
          ];
        });
        return {
          ...common,
          screen: "remove_models",
          title: `Remove models from ${screen.providerId}`,
          selectable: true,
          status: `${screen.selected.size} selected`,
          items,
          actions: [
            {
              id: "apply_remove",
              label: `Remove (${screen.selected.size})`,
              shortcut: "Ctrl+S",
              disabled: screen.selected.size === 0,
            },
            { id: "back", label: "Cancel" },
          ],
        };
      }

      case "overrides": {
        const st = screen.state;
        return {
          ...common,
          screen: "overrides",
          title: `Overrides · ${st.modelId}`,
          formMode: true,
          items: [
            {
              value: "overrides",
              label: st.modelId,
              details: [
                {
                  title: "Model connection overrides",
                  fields: [
                    {
                      label: "Endpoint",
                      value: st.baseUrl || "Use provider endpoint",
                      action: "baseUrl",
                      editor: { kind: "text", value: st.baseUrl, placeholder: "Blank inherits provider endpoint" },
                    },
                    {
                      label: "API",
                      value: st.api === "inherit" ? "Use provider API" : st.api,
                      action: "api",
                      editor: {
                        kind: "choice",
                        value: st.api,
                        choices: [
                          { value: "inherit", label: "Use provider API" },
                          ...API_OPTIONS.map((opt) => ({ value: opt.value, label: opt.label })),
                        ],
                      },
                    },
                    {
                      label: "Headers JSON",
                      value: st.headersJson ? "Edited" : st.hasExistingHeaders ? "Saved (hidden)" : "None",
                      action: "headers",
                      editor: {
                        kind: "text",
                        value: st.headersJson,
                        placeholder: 'Blank keeps saved; "-" clears; e.g. {"x-api-version":"2024-01"}',
                      },
                    },
                  ],
                },
              ],
            },
          ],
          actions: [
            { id: "apply_overrides", label: "Apply overrides", shortcut: "Ctrl+S" },
            { id: "back", label: "Cancel" },
          ],
        };
      }

      case "review": {
        const st = screen.state;
        const invalid = this.validateSelection(st.selected, (id) => st.items.find((i) => i.value === id)?.defaults, st.edits);
        const items: SelectItem[] = st.items.map((item) => {
          const custom = Object.keys(st.edits.get(item.value) ?? {}).length > 0;
          const selectable = item.kind === "new" || item.kind === "changed" || (item.info !== undefined && custom);
          const tag =
            item.kind === "missing"
              ? "not returned · kept"
              : selectable
                ? `${item.kind === "new" ? "add" : "update"}${custom ? " · custom" : ""}`
                : "unchanged";
          return {
            value: item.value,
            label: item.label,
            mark: selectable ? (st.selected.has(item.value) ? "[x]" : "[ ]") : "—",
            tag,
            description: item.description,
            searchText: item.searchText,
            details: item.defaults
              ? editableMetadata(item.defaults, st.edits.get(item.value) ?? {}, item.current)
              : item.current
                ? [
                    {
                      title: "Not returned ≠ unsupported",
                      lines: ["Keeping models omitted by a filtered /models response is safe."],
                    },
                    ...storedDetails(item.current),
                  ]
                : [],
          };
        });
        return {
          ...common,
          screen: "review",
          title: st.title,
          selectable: true,
          status: invalid || `${st.selected.size} selected`,
          items,
          actions: [
            {
              id: "apply_review",
              label: `Apply (${st.selected.size})`,
              shortcut: "Ctrl+S",
              disabled: st.selected.size === 0 || Boolean(invalid),
            },
            { id: "back", label: "Cancel" },
          ],
        };
      }

      case "add_source":
        return {
          ...common,
          screen: "add_source",
          title: "Add provider",
          items: [
            {
              value: "catalog",
              label: "From models.dev catalog",
              description: "Known providers with optional session-start catalog sync",
            },
            {
              value: "custom",
              label: "Custom endpoint",
              description: "Configure base URL, API protocol, and discover or add models",
            },
          ],
          actions: [{ id: "back", label: "Cancel" }],
        };

      case "add_catalog":
        return {
          ...common,
          screen: "add_catalog",
          title: "models.dev providers",
          subtitle: "Select a catalog provider to prefill connection and enable catalog sync.",
          items: screen.providers.map((p) => ({
            value: p.id,
            label: p.name,
            description: `${p.baseUrl} · ${p.modelCount} models`,
            searchText: `${p.id} ${p.name} ${p.baseUrl}`,
          })),
          actions: [{ id: "back", label: "Back" }],
        };

      case "add_connection": {
        const w = screen.wizard;
        const existingProviders = this.store.loadConfig().providers;
        let endpointError = "";
        if (w.endpoint.trim()) {
          try {
            normalizeBaseUrl(w.endpoint);
          } catch (error) {
            endpointError = error instanceof Error ? error.message : String(error);
          }
        }
        const normalizedId = w.providerId.trim() ? ensureCustomId(slugify(w.providerId)) : "";
        const idCollision = normalizedId && Boolean(existingProviders[normalizedId]);
        const ready = Boolean(w.endpoint.trim() && !endpointError && normalizedId && !idCollision);
        return {
          ...common,
          screen: "add_connection",
          title: w.catalogProvider ? `Add provider · 1/2 (${w.catalogProvider.name})` : "Add provider · 1/2 Connection",
          subtitle: idCollision ? `Provider "${normalizedId}" already exists.` : endpointError || undefined,
          formMode: true,
          items: [
            {
              value: "connection",
              label: "Connection",
              details: [
                {
                  title: "Connection",
                  fields: [
                    {
                      label: "Endpoint",
                      value: w.endpoint || "Required (e.g. https://api.example.com/v1)",
                      action: "endpoint",
                      editor: { kind: "text", value: w.endpoint, placeholder: "https://api.example.com/v1" },
                    },
                    {
                      label: "Style",
                      value: STYLE_OPTIONS.find((s) => s.value === w.style)?.label ?? w.style,
                      action: "style",
                      editor: {
                        kind: "choice",
                        value: w.style,
                        choices: STYLE_OPTIONS.map((s) => ({ value: s.value, label: s.label })),
                      },
                    },
                    {
                      label: "Provider ID",
                      value: normalizedId || "Auto from endpoint",
                      action: "providerId",
                      editor: { kind: "text", value: w.providerId, placeholder: "slug (custom. prefix added)" },
                    },
                    {
                      label: "API key",
                      value: describeApiKey(w.apiKey),
                      action: "apikey",
                      editor: {
                        kind: "text",
                        value: "",
                        placeholder: "Blank = none; $ENV_VAR / !cmd / literal supported",
                      },
                    },
                  ],
                },
              ],
            },
          ],
          actions: [
            { id: "next_models", label: "Next: Models", shortcut: "Ctrl+S", disabled: !ready },
            { id: "back", label: "Back" },
          ],
        };
      }

      case "add_models": {
        const w = screen.wizard;
        const defaultsById = new Map<string, EditorDefaults>();
        for (const [id, info] of w.infos) defaultsById.set(id, editorDefaults(info));
        const invalid = this.validateSelection(w.selected, (id) => defaultsById.get(id), w.edits);
        const items: SelectItem[] = [...w.infos.entries()].map(([id, info]) => {
          const custom = Object.keys(w.edits.get(id) ?? {}).length > 0;
          return {
            value: id,
            label: id,
            mark: w.selected.has(id) ? "[x]" : "[ ]",
            tag: `add${custom ? " · custom" : ""}`,
            description: describeProbeInfo(info),
            details: editableMetadata(defaultsById.get(id)!, w.edits.get(id) ?? {}),
          };
        });
        return {
          ...common,
          screen: "add_models",
          title: "Add provider · 2/2 Models",
          subtitle: w.issue,
          selectable: true,
          status: invalid || `${w.selected.size} selected`,
          empty: "No models returned. Press Ctrl+N to add by ID or Ctrl+B to edit connection.",
          items,
          actions: [
            {
              id: "create_provider",
              label: `Create provider (${w.selected.size})`,
              shortcut: "Ctrl+S",
              disabled: w.selected.size === 0 || Boolean(invalid),
            },
            { id: "discover", label: w.catalogProvider ? "Reload catalog" : "Discover", shortcut: "Ctrl+R" },
            { id: "manual", label: "Add by ID", shortcut: "Ctrl+N" },
            { id: "back", label: "Back", shortcut: "Ctrl+B" },
          ],
        };
      }

      case "manual_models": {
        const m = screen.state;
        const baseDefaults = m.ids.map((id) => editorDefaults(m.infos.get(id) ?? {}));
        const firstBase = baseDefaults[0];
        const validation = this.validateManual(m);
        const firstCtx = m.edits.contextWindow ?? firstBase?.options.contextWindow;
        const firstOut = m.edits.maxTokens ?? firstBase?.options.maxTokens;
        const firstImg = m.edits.image ?? firstBase?.options.image;
        const firstReason = m.edits.reasoning ?? firstBase?.options.reasoning;
        const mixedPrices = new Set<PriceKey>(
          PRICE_KEYS.filter((k) => baseDefaults.some((b) => b.options.cost?.[k] !== firstBase?.options.cost?.[k])),
        );
        return {
          ...common,
          screen: "manual_models",
          title: "Add model(s) by ID",
          status: validation || (m.ids.length > 0 ? `${m.ids.length} model(s)` : "Enter comma-separated IDs"),
          formMode: true,
          items: [
            {
              value: "manual",
              label: "Add model",
              details: [
                {
                  title: "Model ID(s)",
                  fields: [
                    {
                      label: "Model ID(s)",
                      value: m.ids.length > 1 ? `${m.ids[0]} + ${m.ids.length - 1} more` : (m.ids[0] ?? "Required"),
                      action: "ids",
                      editor: { kind: "text", value: m.idText, placeholder: "e.g. deepseek-v4, qwen3-coder" },
                    },
                  ],
                },
                {
                  title: "Limits",
                  fields: [
                    {
                      label: "Context",
                      value: firstCtx ? formatTokens(firstCtx) : "Auto",
                      source: m.edits.contextWindow !== undefined ? "custom" : firstBase?.sources.contextWindow,
                      action: "contextWindow",
                      editor: { kind: "text", value: firstCtx ? String(firstCtx) : "", placeholder: "e.g. 128K or 1M" },
                    },
                    {
                      label: "Max output",
                      value: firstOut ? formatTokens(firstOut) : "Auto",
                      source: m.edits.maxTokens !== undefined ? "custom" : firstBase?.sources.maxTokens,
                      action: "maxTokens",
                      editor: { kind: "text", value: firstOut ? String(firstOut) : "", placeholder: "e.g. 16K or 64K" },
                    },
                  ],
                },
                {
                  title: "Capabilities",
                  fields: [
                    {
                      label: "Images",
                      value: firstImg === undefined ? "Auto" : firstImg ? "On" : "Off",
                      source: m.edits.image !== undefined ? "custom" : firstBase?.sources.image,
                      action: "image",
                      editor: {
                        kind: "choice",
                        value: firstImg === undefined ? "auto" : firstImg ? "on" : "off",
                        choices: [
                          { value: "auto", label: "Auto" },
                          { value: "off", label: "Off" },
                          { value: "on", label: "On" },
                        ],
                      },
                    },
                    {
                      label: "Reasoning",
                      value: firstReason ?? "Auto",
                      source: m.edits.reasoning !== undefined ? "custom" : firstBase?.sources.reasoning,
                      action: "reasoning",
                      editor: {
                        kind: "choice",
                        value: firstReason ?? "auto",
                        choices: [
                          { value: "auto", label: "Auto" },
                          ...REASONING_LEVELS.map((l) => ({ value: l, label: l })),
                        ],
                      },
                    },
                  ],
                },
                editablePricing(firstBase?.options.cost, m.edits.cost, firstBase?.sources.cost ?? "default", mixedPrices),
              ],
            },
          ],
          actions: [
            {
              id: "apply_manual",
              label: `Add (${m.ids.length})`,
              shortcut: "Ctrl+S",
              disabled: m.ids.length === 0 || Boolean(validation),
            },
            { id: "back", label: "Cancel" },
          ],
        };
      }

      case "migrate": {
        const legacy = this.store.readLegacyProviders();
        const items: SelectItem[] = legacy.map((entry) => {
          const count = Array.isArray(entry.provider.models) ? entry.provider.models.length : 0;
          const endpoint = entry.provider.baseUrl ?? "(no baseUrl)";
          return {
            value: entry.id,
            label: entry.id,
            mark: screen.selected.has(entry.id) ? "[x]" : "[ ]",
            description: `${endpoint} · ${count} model${count === 1 ? "" : "s"}${entry.apiKey ? " · has key" : ""}`,
            details: [
              {
                title: "Import target",
                lines: [
                  `${entry.id} → ${ensureCustomId(entry.id)}`,
                  "Selected providers and keys move from models.json/auth.json into Metis's isolated store.",
                ],
              },
            ],
          };
        });
        return {
          ...common,
          screen: "migrate",
          title: "Move providers out of models.json",
          selectable: true,
          status: `${screen.selected.size} selected`,
          empty: "models.json has no legacy providers to import.",
          items,
          actions: [
            {
              id: "apply_migrate",
              label: `Import (${screen.selected.size})`,
              shortcut: "Ctrl+S",
              disabled: screen.selected.size === 0,
            },
            { id: "back", label: "Cancel" },
          ],
        };
      }

      case "unsaved_drafts": {
        const modelsScreen = this.findModelsScreen();
        const count = modelsScreen?.drafts.size ?? 0;
        return {
          ...common,
          screen: "unsaved_drafts",
          title: `${count} unsaved model draft(s)`,
          items: [
            { value: "save", label: "Save changes and continue", description: "Write edited fields to store" },
            { value: "discard", label: "Discard changes and continue", description: "Restore stored values" },
            { value: "cancel", label: "Keep editing", description: "Return to models with drafts intact" },
          ],
          actions: [{ id: "back", label: "Cancel" }],
        };
      }

      case "confirm":
        return {
          ...common,
          screen: "confirm",
          title: screen.state.title,
          formMode: true,
          items: [
            {
              value: "confirm",
              label: screen.state.title,
              details: [{ title: "Confirm", lines: screen.state.message.split("\n") }],
            },
          ],
          actions: [
            { id: "confirm_ok", label: screen.state.confirmLabel, shortcut: "Ctrl+S" },
            { id: "back", label: "Cancel" },
          ],
        };
    }
  }

  private validateSelection(
    selected: ReadonlySet<string>,
    getDefaults: (id: string) => EditorDefaults | undefined,
    editsMap: ReadonlyMap<string, ModelEdits>,
  ): string {
    for (const id of selected) {
      const base = getDefaults(id);
      if (!base) continue;
      const pricingErr = priceValidation(base.options.cost, editsMap.get(id)?.cost);
      if (pricingErr) return `${id}: ${pricingErr}`;
      const val = editedModelOptions(base, editsMap.get(id) ?? {});
      if (val.contextWindow && val.maxTokens && val.maxTokens > val.contextWindow) {
        return `${id}: max output exceeds context`;
      }
    }
    return "";
  }

  private validateManual(m: ManualAddState): string {
    for (const id of m.ids) {
      const base = editorDefaults(m.infos.get(id) ?? {});
      const pricingErr = priceValidation(base.options.cost, m.edits.cost);
      if (pricingErr) return `${id}: ${pricingErr}`;
      const val = editedModelOptions(base, m.edits);
      if (val.contextWindow && val.maxTokens && val.maxTokens > val.contextWindow) {
        return `${id}: max output exceeds context`;
      }
    }
    return "";
  }

  async dispatch(action: WorkbenchDispatchAction, signal?: AbortSignal): Promise<WorkbenchDispatchResult> {
    this.lastError = undefined;
    this.lastNotice = undefined;
    this.selectedHint = undefined;

    if (action.kind === "close") {
      return { closed: true, state: this.getViewState() };
    }

    const screen = this.top();

    if (action.kind === "back") {
      if (screen.kind === "models" && screen.drafts.size > 0) {
        this.push({ kind: "unsaved_drafts", providerId: screen.providerId, nextAction: "back" });
        return this.reply();
      }
      if (!this.pop()) return { closed: true, state: this.getViewState() };
      return this.reply();
    }

    if (action.kind === "toggle") {
      this.handleToggle(screen, action.value);
      return this.reply();
    }

    if (action.kind === "toggle_all") {
      this.handleToggleAll(screen, action.values);
      return this.reply();
    }

    if (action.kind === "edit_field") {
      const fieldError = await this.handleEditField(screen, action.itemValue, action.fieldAction, action.value, signal);
      return { ...(fieldError ? { fieldError } : {}), ...this.reply() };
    }

    if (action.kind === "select") {
      await this.handleSelect(screen, action.value, signal);
      return this.reply();
    }

    await this.handleAction(screen, action.actionId, action.itemValue, signal);
    return this.reply();
  }

  private reply(): WorkbenchDispatchResult {
    const state = this.getViewState();
    this.onStateChange?.(state);
    return { ...(this.lastNotice ? { notice: this.lastNotice } : {}), state };
  }

  private handleToggle(screen: Screen, value: string): void {
    if (screen.kind === "remove_models" || screen.kind === "migrate") {
      if (!screen.selected.delete(value)) screen.selected.add(value);
    } else if (screen.kind === "add_models") {
      if (screen.wizard.infos.has(value) && !screen.wizard.selected.delete(value)) screen.wizard.selected.add(value);
    } else if (screen.kind === "review") {
      const item = screen.state.items.find((i) => i.value === value);
      const custom = Object.keys(screen.state.edits.get(value) ?? {}).length > 0;
      const selectable = item && (item.kind === "new" || item.kind === "changed" || (item.info !== undefined && custom));
      if (selectable && !screen.state.selected.delete(value)) screen.state.selected.add(value);
    }
  }

  private handleToggleAll(screen: Screen, visibleValues?: string[]): void {
    const view = this.getViewState();
    const candidates = (visibleValues ?? view.items.map((i) => i.value)).filter((v) => {
      const row = view.items.find((i) => i.value === v);
      return row?.mark === "[x]" || row?.mark === "[ ]";
    });
    const set =
      screen.kind === "remove_models" || screen.kind === "migrate"
        ? screen.selected
        : screen.kind === "add_models"
          ? screen.wizard.selected
          : screen.kind === "review"
            ? screen.state.selected
            : undefined;
    if (!set || candidates.length === 0) return;
    const allSelected = candidates.every((v) => set.has(v));
    for (const v of candidates) {
      if (allSelected) set.delete(v);
      else set.add(v);
    }
  }

  private async handleEditField(
    screen: Screen,
    itemValue: string,
    fieldAction: string,
    value: string,
    signal?: AbortSignal,
  ): Promise<string | undefined> {
    if (screen.kind === "providers") {
      const current = this.store.loadConfig().providers[itemValue];
      if (!current) return "Provider no longer exists.";
      return this.editProviderConnectionField(itemValue, fieldAction, value, current);
    }
    if (screen.kind === "settings") {
      return this.editProviderConnectionField(screen.providerId, fieldAction, value, screen.defaults);
    }
    if (screen.kind === "rename" && fieldAction === "name") {
      screen.value = value.trim();
      return undefined;
    }
    if (screen.kind === "models") {
      const provider = this.store.loadConfig().providers[screen.providerId];
      const raw = findModel(provider, itemValue);
      if (!raw) return "Model no longer exists.";
      const draft = screen.drafts.get(itemValue) ?? { base: modelObject(raw), value: modelObject(raw) };
      const err = this.editModelDraftField(draft.value, fieldAction, value, draft.base);
      if (err) return err;
      if (changedKeys(draft).length > 0) screen.drafts.set(itemValue, draft);
      else screen.drafts.delete(itemValue);
      return undefined;
    }
    if (screen.kind === "overrides") {
      if (fieldAction === "baseUrl") {
        const trimmed = value.trim();
        if (trimmed && trimmed !== "-") {
          try {
            const parsed = new URL(trimmed);
            if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return "Use http:// or https:// URL.";
            screen.state.baseUrl = trimmed;
          } catch {
            return "Invalid URL.";
          }
        } else {
          screen.state.baseUrl = "";
        }
      } else if (fieldAction === "api") {
        if (value === "inherit" || isProviderApi(value)) screen.state.api = value;
        else return "Invalid API choice.";
      } else if (fieldAction === "headers") {
        const trimmed = value.trim();
        if (trimmed && trimmed !== "-") {
          try {
            const parsed: unknown = JSON.parse(trimmed);
            if (
              !parsed ||
              typeof parsed !== "object" ||
              Array.isArray(parsed) ||
              Object.values(parsed as Record<string, unknown>).some((v) => typeof v !== "string")
            ) {
              return "Expected a JSON object of string header values.";
            }
          } catch {
            return "Invalid JSON.";
          }
        }
        screen.state.headersJson = trimmed;
      }
      return undefined;
    }
    if (screen.kind === "add_connection") {
      const w = screen.wizard;
      if (fieldAction === "endpoint") {
        w.endpoint = value.trim();
        if (!w.providerIdManual && w.endpoint) {
          try {
            w.providerId = suggestProviderId(w.endpoint);
          } catch {
            // Keep existing suggestion.
          }
        }
      } else if (fieldAction === "style") {
        const match = STYLE_OPTIONS.find((s) => s.value === value);
        if (!match) return "Choose a valid provider style.";
        w.style = match.value;
        w.api = match.api;
      } else if (fieldAction === "providerId") {
        w.providerId = value.trim();
        w.providerIdManual = Boolean(w.providerId);
      } else if (fieldAction === "apikey") {
        w.apiKey = parseApiKeyInput(value);
      }
      return undefined;
    }
    if (screen.kind === "add_models") {
      const info = screen.wizard.infos.get(itemValue);
      if (!info) return "Unknown model.";
      const edits = screen.wizard.edits.get(itemValue) ?? {};
      const err = editMetadataValue(editorDefaults(info), edits, fieldAction, value);
      if (err) return err;
      if (Object.keys(edits).length > 0) screen.wizard.edits.set(itemValue, edits);
      else screen.wizard.edits.delete(itemValue);
      screen.wizard.selected.add(itemValue);
      return undefined;
    }
    if (screen.kind === "review") {
      const item = screen.state.items.find((i) => i.value === itemValue);
      if (!item?.defaults) return "This model has no editable metadata.";
      const edits = screen.state.edits.get(itemValue) ?? {};
      const err = editMetadataValue(item.defaults, edits, fieldAction, value);
      if (err) return err;
      if (Object.keys(edits).length > 0) screen.state.edits.set(itemValue, edits);
      else screen.state.edits.delete(itemValue);
      screen.state.selected.add(itemValue);
      return undefined;
    }
    if (screen.kind === "manual_models") {
      const m = screen.state;
      if (fieldAction === "ids") {
        m.idText = value;
        m.ids = dedupe(
          value
            .split(/[\s,]+/)
            .map((s) => s.trim())
            .filter(Boolean),
        );
        if (m.ids.length > 0) {
          const meta = await this.withBusy("Resolving model metadata...", () =>
            fetchModelMetadata(this.store.paths.agentDir, m.ids, {
              api: STYLE_OPTIONS.find((s) => s.value === m.style)?.api ?? "openai-completions",
              signal,
              catalogUrl: this.catalogUrl,
            }),
          );
          m.infos = meta.infoById;
        }
        return undefined;
      }
      const refDefaults = editorDefaults(m.infos.get(m.ids[0] ?? "") ?? {});
      return editMetadataValue(refDefaults, m.edits, fieldAction, value);
    }
    return undefined;
  }

  private async handleSelect(screen: Screen, value: string, signal?: AbortSignal): Promise<void> {
    if (screen.kind === "providers") {
      if (this.store.loadConfig().providers[value]) {
        this.push({ kind: "models", providerId: value, drafts: new Map() });
      }
      return;
    }
    if (screen.kind === "add_source") {
      if (value === "custom") {
        this.push({
          kind: "add_connection",
          wizard: this.createWizard(),
        });
      } else if (value === "catalog") {
        try {
          const map = await this.withBusy("Fetching models.dev provider catalog...", () =>
            fetchModelsDevProviders(this.store.paths.agentDir, { signal, catalogUrl: this.catalogUrl }),
          );
          const list = [...map.values()].sort((a, b) => a.name.localeCompare(b.name));
          this.push({ kind: "add_catalog", providers: list });
        } catch (error) {
          this.lastError = `Could not fetch catalog: ${error instanceof Error ? error.message : String(error)}`;
        }
      }
      return;
    }
    if (screen.kind === "add_catalog") {
      const picked = screen.providers.find((p) => p.id === value);
      if (picked) {
        this.push({ kind: "add_connection", wizard: this.createWizard(picked) });
      }
      return;
    }
    if (screen.kind === "unsaved_drafts") {
      const modelsScreen = this.findModelsScreen();
      this.pop();
      if (!modelsScreen || value === "cancel") return;
      if (value === "save" && !this.saveModelDrafts(modelsScreen)) return;
      if (value === "discard") modelsScreen.drafts.clear();
      if (screen.nextAction === "back") this.pop(modelsScreen.providerId);
      else await this.handleAction(modelsScreen, screen.nextAction, screen.itemValue, signal);
    }
  }

  private createWizard(catalogProvider?: ModelsDevProvider): AddWizardState {
    return {
      catalogProvider,
      endpoint: catalogProvider?.baseUrl ?? "",
      style: "openai",
      api: "openai-completions",
      providerId: catalogProvider ? slugify(catalogProvider.id) : "",
      providerIdManual: false,
      apiKey: { mode: "none" },
      discoveredBaseUrl: catalogProvider?.baseUrl ?? "",
      catalogIds: [],
      infos: new Map(),
      selected: new Set(),
      edits: new Map(),
    };
  }

  private async runWizardDiscover(w: AddWizardState, signal?: AbortSignal): Promise<void> {
    w.issue = undefined;
    try {
      const apiKey = await resolveApiKeyForProbe(w.apiKey.mode, w.apiKey.value, signal);
      const batch = await this.withBusy(
        w.catalogProvider ? `Loading ${w.catalogProvider.name} catalog...` : "Discovering models...",
        () =>
          fetchModelMetadata(this.store.paths.agentDir, [], {
            baseUrl: normalizeBaseUrl(w.endpoint),
            api: w.api,
            apiKey,
            ollama: w.style === "ollama",
            catalogProviderId: w.catalogProvider?.id,
            perModelDetails: false,
            signal,
            catalogUrl: this.catalogUrl,
          }),
      );
      w.context = batch.context;
      w.discoveredBaseUrl = batch.baseUrl ?? normalizeBaseUrl(w.endpoint);
      w.catalogIds = w.catalogProvider ? batch.ids : [];
      w.infos = new Map(batch.infoById);
      if (w.infos.size === 0) w.issue = "No models returned. Press Ctrl+N to add by ID or Ctrl+B to go back.";
    } catch (error) {
      w.issue = `Discovery failed: ${error instanceof Error ? error.message : String(error)}`;
    }
  }

  private async handleAction(
    screen: Screen,
    actionId: string,
    itemValue: string | undefined,
    signal?: AbortSignal,
  ): Promise<void> {
    if (actionId === "back") {
      if (screen.kind === "models" && screen.drafts.size > 0) {
        this.push({ kind: "unsaved_drafts", providerId: screen.providerId, nextAction: "back" });
      } else {
        this.pop();
      }
      return;
    }

    if (screen.kind === "confirm" && actionId === "confirm_ok") {
      const fn = screen.state.onConfirm;
      this.pop();
      await fn(signal);
      return;
    }

    if (screen.kind === "providers") {
      if (actionId === "add") this.push({ kind: "add_source" });
      else if (actionId === "migrate") this.push({ kind: "migrate", selected: new Set() });
      return;
    }

    if (screen.kind === "migrate" && actionId === "apply_migrate") {
      const picked = [...screen.selected];
      if (picked.length === 0) return;
      this.push({
        kind: "confirm",
        state: {
          title: "Move providers?",
          message:
            `Move ${picked.length} provider(s) into Metis custom-providers.json:\n` +
            picked.map((id) => `- ${id} → ${ensureCustomId(id)}`).join("\n") +
            "\n\nSelected entries will be removed from models.json/auth.json.",
          confirmLabel: "Import",
          onConfirm: () => {
            const res = this.store.importLegacyProviders(picked);
            this.pop();
            if (res.imported.length > 0) {
              this.notify("info", `Imported ${res.imported.length} provider(s): ${res.imported.join(", ")}`);
            }
            if (res.skipped.length > 0) {
              this.notify("warning", `Skipped existing: ${res.skipped.join(", ")}`);
            }
          },
        },
      });
      return;
    }

    if (screen.kind === "add_connection" && actionId === "next_models") {
      const w = screen.wizard;
      const normalized = normalizeBaseUrl(w.endpoint);
      const existingAtEndpoint = Object.entries(this.store.loadConfig().providers)
        .filter(([, p]) => {
          try {
            return p.baseUrl ? normalizeBaseUrl(p.baseUrl) === normalized : false;
          } catch {
            return false;
          }
        })
        .map(([id]) => id);
      const proceed = async (sig?: AbortSignal) => {
        await this.runWizardDiscover(w, sig);
        this.push({ kind: "add_models", wizard: w });
      };
      if (existingAtEndpoint.length > 0) {
        this.push({
          kind: "confirm",
          state: {
            title: "Endpoint already exists",
            message: `Already used by ${existingAtEndpoint.join(", ")}.\nAdd another provider at this endpoint?`,
            confirmLabel: "Continue",
            onConfirm: proceed,
          },
        });
      } else {
        await proceed(signal);
      }
      return;
    }

    if (screen.kind === "add_models") {
      const w = screen.wizard;
      if (actionId === "discover") {
        await this.runWizardDiscover(w, signal);
        return;
      }
      if (actionId === "manual") {
        this.push({
          kind: "manual_models",
          state: { target: { kind: "wizard" }, style: w.style, idText: "", ids: [], infos: new Map(), edits: {} },
        });
        return;
      }
      if (actionId === "create_provider") {
        const ids = [...w.selected];
        if (ids.length === 0) return;
        const providerId = ensureCustomId(slugify(w.providerId || suggestProviderId(w.endpoint)));
        const apiKey = await resolveApiKeyForProbe(w.apiKey.mode, w.apiKey.value, signal);
        const batch = await this.withBusy("Fetching model details...", () =>
          fetchModelMetadata(this.store.paths.agentDir, ids, {
            baseUrl: w.discoveredBaseUrl || normalizeBaseUrl(w.endpoint),
            api: w.api,
            apiKey,
            ollama: w.style === "ollama",
            catalogProviderId: w.catalogProvider?.id,
            context: w.context,
            perModelDetails: true,
            signal,
            catalogUrl: this.catalogUrl,
          }),
        );
        const overrides = new Map(
          ids.map((id) => [
            id,
            editedModelOptions(editorDefaults(batch.infoById.get(id) ?? w.infos.get(id) ?? {}), w.edits.get(id) ?? {}),
          ]),
        );
        let developerRole: boolean | undefined;
        if (!w.catalogProvider && (w.style === "openai" || w.style === "openai-responses")) {
          developerRole = await this.withBusy("Probing developer-role support...", () =>
            probeDeveloperRole(w.discoveredBaseUrl || normalizeBaseUrl(w.endpoint), apiKey, chatModelCandidates(ids), signal),
          );
        }
        const provider = buildProviderConfig(
          w.style,
          w.api,
          w.discoveredBaseUrl || normalizeBaseUrl(w.endpoint),
          ids,
          { reasoning: "xhigh", image: false },
          undefined,
          batch.infoById,
          developerRole,
          overrides,
        );
        const config = this.store.loadConfig();
        if (config.providers[providerId]) {
          this.lastError = `Provider "${providerId}" already exists.`;
          return;
        }
        config.providers[providerId] = provider;
        this.store.saveConfig(config);
        const serializedKey = serializeApiKey(w.apiKey.mode, w.apiKey.value, w.style);
        if (serializedKey) this.store.saveProviderApiKey(providerId, serializedKey);
        if (w.catalogProvider && w.catalogIds.length > 0) {
          this.sync.markManaged(providerId, w.catalogProvider.id, ids, w.catalogIds);
        }
        const origins = summarizeOrigins(ids, batch.infoById);
        this.notify("info", `Created "${providerId}" with ${ids.length} model(s)${origins ? ` · ${origins}` : ""}.`);
        this.stack = [{ kind: "providers" }, { kind: "models", providerId, drafts: new Map() }];
        this.selectedHint = ids[0];
        return;
      }
      return;
    }

    if (screen.kind === "manual_models" && actionId === "apply_manual") {
      const m = screen.state;
      if (m.ids.length === 0 || this.validateManual(m)) return;
      if (m.target.kind === "wizard") {
        this.pop();
        const top = this.top();
        if (top.kind === "add_models") {
          for (const id of m.ids) {
            top.wizard.infos.set(id, m.infos.get(id) ?? {});
            if (Object.keys(m.edits).length > 0) top.wizard.edits.set(id, structuredClone(m.edits));
            top.wizard.selected.add(id);
          }
          top.wizard.issue = undefined;
          this.selectedHint = m.ids[0];
        }
      } else {
        const providerId = m.target.providerId;
        const config = this.store.loadConfig();
        const provider = config.providers[providerId];
        if (provider) {
          const existing = new Set((provider.models ?? []).map(modelIdOf));
          const fresh = m.ids.filter((id) => !existing.has(id));
          provider.models ||= [];
          for (const id of fresh) {
            const opts = editedModelOptions(editorDefaults(m.infos.get(id) ?? {}), m.edits);
            provider.models.push(buildModelEntry(id, opts));
          }
          if (fresh.length > 0) {
            this.store.saveConfig(config);
            this.notify("info", `Added ${fresh.length} model(s) to "${providerId}".`);
          }
        }
        this.pop(m.ids[0]);
      }
      return;
    }

    if (screen.kind === "models") {
      if (actionId === "save") {
        this.saveModelDrafts(screen);
        return;
      }
      if (actionId === "discard") {
        if (screen.drafts.size > 0) {
          this.push({
            kind: "confirm",
            state: {
              title: "Discard model drafts?",
              message: `Discard unsaved edits to ${screen.drafts.size} model(s)?`,
              confirmLabel: "Discard",
              onConfirm: () => {
                screen.drafts.clear();
              },
            },
          });
        }
        return;
      }
      if (actionId === "override" && itemValue) {
        const provider = this.store.loadConfig().providers[screen.providerId];
        const raw = findModel(provider, itemValue);
        if (!raw) return;
        const draft = screen.drafts.get(itemValue)?.value ?? modelObject(raw);
        this.push({
          kind: "overrides",
          state: {
            providerId: screen.providerId,
            modelId: itemValue,
            baseUrl: draft.baseUrl ?? "",
            api: draft.api ?? "inherit",
            headersJson: "",
            hasExistingHeaders: Boolean(draft.headers && Object.keys(draft.headers).length > 0),
          },
        });
        return;
      }
      if (actionId === "refresh" && itemValue) {
        await this.refreshSingleModel(screen, itemValue, signal);
        return;
      }
      if (screen.drafts.size > 0) {
        this.push({ kind: "unsaved_drafts", providerId: screen.providerId, nextAction: actionId, itemValue });
        return;
      }
      if (actionId === "add") {
        const provider = this.store.loadConfig().providers[screen.providerId];
        this.push({
          kind: "manual_models",
          state: {
            target: { kind: "provider", providerId: screen.providerId },
            style: providerStyleOf(provider),
            idText: "",
            ids: [],
            infos: new Map(),
            edits: {},
          },
        });
      } else if (actionId === "probe") {
        await this.startReprobe(screen.providerId, signal);
      } else if (actionId === "remove") {
        this.push({ kind: "remove_models", providerId: screen.providerId, selected: new Set() });
      } else if (actionId === "settings") {
        const provider = this.store.loadConfig().providers[screen.providerId];
        if (provider) this.push({ kind: "settings", providerId: screen.providerId, defaults: structuredClone(provider) });
      }
      return;
    }

    if (screen.kind === "overrides" && actionId === "apply_overrides") {
      const st = screen.state;
      const modelsScreen = this.findModelsScreen();
      if (modelsScreen) {
        const provider = this.store.loadConfig().providers[st.providerId];
        const raw = findModel(provider, st.modelId);
        if (raw) {
          const draft = modelsScreen.drafts.get(st.modelId) ?? { base: modelObject(raw), value: modelObject(raw) };
          if (st.baseUrl) draft.value.baseUrl = st.baseUrl;
          else delete draft.value.baseUrl;
          if (st.api === "inherit") delete draft.value.api;
          else draft.value.api = st.api;
          if (st.headersJson === "-") delete draft.value.headers;
          else if (st.headersJson) draft.value.headers = JSON.parse(st.headersJson) as Record<string, string>;
          if (changedKeys(draft).length > 0) modelsScreen.drafts.set(st.modelId, draft);
          else modelsScreen.drafts.delete(st.modelId);
        }
      }
      this.pop(st.modelId);
      return;
    }

    if (screen.kind === "remove_models" && actionId === "apply_remove") {
      const picked = [...screen.selected];
      if (picked.length === 0) return;
      const config = this.store.loadConfig();
      const provider = config.providers[screen.providerId];
      if (provider) {
        const drop = new Set(picked);
        provider.models = (provider.models ?? []).filter((m) => !drop.has(modelIdOf(m)));
        this.store.saveConfig(config);
        this.sync.suppressModels(screen.providerId, picked);
        this.notify("info", `Deleted ${picked.length} model(s) from "${screen.providerId}".`);
      }
      this.pop();
      return;
    }

    if (screen.kind === "review" && actionId === "apply_review") {
      const st = screen.state;
      const config = this.store.loadConfig();
      const provider = config.providers[st.providerId];
      if (!provider) {
        this.pop();
        return;
      }
      const models = Array.isArray(provider.models) ? [...provider.models] : [];
      let added = 0;
      let updated = 0;
      for (const item of st.items) {
        if (!st.selected.has(item.value)) continue;
        const edits = st.edits.get(item.value) ?? {};
        if (item.kind === "new" && item.defaults) {
          if (!models.some((m) => modelIdOf(m) === item.value)) {
            models.push(buildModelEntry(item.value, editedModelOptions(item.defaults, edits)));
            added++;
          }
        } else {
          const idx = models.findIndex((m) => modelIdOf(m) === item.value);
          if (idx >= 0 && item.info) {
            const target = modelObject(models[idx]!);
            applyModelMetadata(target, item.info);
            applyModelEdits(target, edits);
            models[idx] = target;
            updated++;
          }
        }
      }
      if (added > 0 || updated > 0) {
        provider.models = models;
        this.store.saveConfig(config);
        this.notify("info", `Discovery applied: ${added} added, ${updated} updated.`);
      }
      this.pop();
      return;
    }

    if (screen.kind === "settings") {
      if (actionId === "detect_role") {
        await this.detectDeveloperRoleForProvider(screen.providerId, signal);
      } else if (actionId === "rename") {
        this.push({ kind: "rename", providerId: screen.providerId, value: screen.providerId });
      } else if (actionId === "delete") {
        const provider = this.store.loadConfig().providers[screen.providerId];
        const count = Array.isArray(provider?.models) ? provider.models.length : 0;
        this.push({
          kind: "confirm",
          state: {
            title: "Delete provider?",
            message: `${screen.providerId}\n${provider?.api ?? ""} · ${count} model(s)\n${provider?.baseUrl ?? ""}`,
            confirmLabel: "Delete",
            onConfirm: () => {
              const config = this.store.loadConfig();
              delete config.providers[screen.providerId];
              this.store.saveConfig(config);
              this.store.removeProviderApiKey(screen.providerId);
              this.sync.unmarkManaged(screen.providerId);
              this.notify("info", `Deleted provider "${screen.providerId}".`);
              this.stack = [{ kind: "providers" }];
            },
          },
        });
      }
      return;
    }

    if (screen.kind === "rename" && actionId === "apply_rename") {
      const slug = slugify(screen.value.trim());
      if (!slug) {
        this.lastError = "Enter a valid provider slug.";
        return;
      }
      const newId = ensureCustomId(slug);
      if (newId === screen.providerId) {
        this.pop();
        return;
      }
      const config = this.store.loadConfig();
      if (config.providers[newId]) {
        this.lastError = `Provider "${newId}" already exists.`;
        return;
      }
      const rebuilt: Record<string, CustomProviderEntry> = {};
      for (const [k, v] of Object.entries(config.providers)) {
        rebuilt[k === screen.providerId ? newId : k] = v;
      }
      config.providers = rebuilt;
      this.store.saveConfig(config);
      this.store.renameProviderApiKey(screen.providerId, newId);
      this.sync.renameManaged(screen.providerId, newId);
      for (const s of this.stack) {
        if ("providerId" in s && s.providerId === screen.providerId) s.providerId = newId;
      }
      this.notify("info", `Renamed "${screen.providerId}" → "${newId}".`);
      this.pop(newId);
    }
  }

  private async refreshSingleModel(
    screen: Extract<Screen, { kind: "models" }>,
    modelId: string,
    signal?: AbortSignal,
  ): Promise<void> {
    const provider = this.store.loadConfig().providers[screen.providerId];
    const stored = findModel(provider, modelId);
    if (!provider || !stored) {
      this.notify("warning", `Model "${modelId}" no longer exists.`);
      return;
    }
    const storedObj = modelObject(stored);
    const keySpec = this.store.apiKeySpecOf(screen.providerId, provider);
    const apiKey = await resolveApiKeyForProbe(keySpec.mode, keySpec.value, signal);
    try {
      const batch = await this.withBusy(`Refreshing "${modelId}"...`, () =>
        fetchModelMetadata(this.store.paths.agentDir, [modelId], {
          baseUrl: storedObj.baseUrl ?? provider.baseUrl,
          api: storedObj.api ?? provider.api ?? "openai-completions",
          apiKey,
          ollama: providerStyleOf(provider) === "ollama",
          catalogProviderId: this.sync.managedProvider(screen.providerId)?.modelsDevProviderId,
          requireLiveCatalog: true,
          perModelDetails: true,
          signal,
          catalogUrl: this.catalogUrl,
        }),
      );
      const info = batch.infoById.get(modelId);
      if (!info) {
        this.notify("warning", `No metadata found for "${modelId}".`);
        return;
      }
      const config = this.store.loadConfig();
      const currentProvider = config.providers[screen.providerId];
      const idx = (currentProvider?.models ?? []).findIndex((m) => modelIdOf(m) === modelId);
      if (!currentProvider || idx < 0) return;
      const target = modelObject(currentProvider.models![idx]!);
      const changes = applyModelMetadata(target, info);
      if (changes > 0) {
        currentProvider.models![idx] = target;
        this.store.saveConfig(config);
        const draft = screen.drafts.get(modelId);
        if (draft) {
          const rebased: ModelDraft = { base: modelObject(target), value: modelObject(target) };
          for (const key of changedKeys(draft)) {
            if (draft.value[key] === undefined) delete rebased.value[key];
            else (rebased.value as unknown as Record<string, unknown>)[key] = draft.value[key];
          }
          if (changedKeys(rebased).length > 0) screen.drafts.set(modelId, rebased);
          else screen.drafts.delete(modelId);
        }
        this.notify("info", `"${modelId}": refreshed ${changes} metadata field(s).`);
      } else {
        this.notify("info", `"${modelId}": no metadata changes.`);
      }
    } catch (error) {
      this.notify("warning", `Could not refresh "${modelId}": ${error instanceof Error ? error.message : String(error)}`);
    }
  }

  private async startReprobe(providerId: string, signal?: AbortSignal): Promise<void> {
    const provider = this.store.loadConfig().providers[providerId];
    if (!provider?.baseUrl) {
      this.lastError = `Provider "${providerId}" has no baseUrl to probe.`;
      return;
    }
    const keySpec = this.store.apiKeySpecOf(providerId, provider);
    const apiKey = await resolveApiKeyForProbe(keySpec.mode, keySpec.value, signal);
    let probed;
    try {
      probed = await this.withBusy(`Discovering models at ${provider.baseUrl}...`, () =>
        fetchModelMetadata(this.store.paths.agentDir, [], {
          baseUrl: provider.baseUrl,
          api: provider.api ?? "openai-completions",
          apiKey,
          ollama: providerStyleOf(provider) === "ollama",
          signal,
          catalogUrl: this.catalogUrl,
        }),
      );
    } catch (error) {
      this.lastError = `Probe failed: ${error instanceof Error ? error.message : String(error)}`;
      return;
    }

    const storedModels = Array.isArray(provider.models) ? provider.models : [];
    const storedById = new Map<string, CustomModelEntry>();
    for (const m of storedModels) {
      const id = modelIdOf(m);
      if (id) storedById.set(id, modelObject(m));
    }
    const probedSet = new Set(probed.ids);
    const items: ReviewItem[] = [];

    for (const id of probed.ids) {
      const info = probed.infoById.get(id)!;
      const stored = storedById.get(id);
      if (!stored) continue;
      const changes = diffStoredModel(stored, info);
      if (changes.length > 0) {
        items.push({
          value: id,
          label: id,
          kind: "changed",
          info,
          current: stored,
          defaults: editorDefaults(info, stored),
          description: changes.join(" · "),
          searchText: `${id} updated changed`,
        });
      }
    }
    for (const id of probed.ids) {
      if (storedById.has(id)) continue;
      const info = probed.infoById.get(id)!;
      items.push({
        value: id,
        label: id,
        kind: "new",
        info,
        defaults: editorDefaults(info),
        description: describeProbeInfo(info),
        searchText: `${id} new`,
      });
    }
    for (const [id, stored] of storedById) {
      if (probedSet.has(id)) continue;
      items.push({
        value: id,
        label: id,
        kind: "missing",
        current: stored,
        description: "Not returned by discovery. Kept unless explicitly removed.",
        searchText: `${id} missing`,
      });
    }
    for (const [id, stored] of storedById) {
      if (!probedSet.has(id) || items.some((i) => i.value === id)) continue;
      const info = probed.infoById.get(id);
      items.push({
        value: id,
        label: id,
        kind: "same",
        info,
        current: stored,
        defaults: info ? editorDefaults(info, stored) : undefined,
        description: describeStoredModel(stored) || "No changes",
      });
    }

    this.push({
      kind: "review",
      state: {
        providerId,
        title: `Discover · ${providerId}`,
        items,
        selected: new Set(),
        edits: new Map(),
      },
    });
  }

  private async detectDeveloperRoleForProvider(providerId: string, signal?: AbortSignal): Promise<void> {
    const provider = this.store.loadConfig().providers[providerId];
    const ids = (provider?.models ?? []).map(modelIdOf).filter(Boolean);
    if (!provider?.baseUrl || ids.length === 0) {
      this.notify("warning", "Detection needs an endpoint and at least one model.");
      return;
    }
    const keySpec = this.store.apiKeySpecOf(providerId, provider);
    const apiKey = await resolveApiKeyForProbe(keySpec.mode, keySpec.value, signal);
    const result = await this.withBusy("Probing developer-role support...", () =>
      probeDeveloperRole(provider.baseUrl!, apiKey, chatModelCandidates(ids), signal),
    );
    if (result === undefined) {
      this.notify("warning", "Developer-role probe was inconclusive — nothing changed.");
      return;
    }
    const config = this.store.loadConfig();
    const target = config.providers[providerId];
    if (!target) return;
    target.compat = { ...(target.compat ?? {}), supportsDeveloperRole: result };
    this.store.saveConfig(config);
    this.notify("info", `Developer role for "${providerId}" is now ${result ? "on" : "off"}.`);
  }
}

export { modelOptionsFromProbe, probeDetails };
