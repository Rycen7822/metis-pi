import {
  applyModelEdits, applyModelMetadata, buildModelEntry, buildProviderConfig, dedupe, describeModel, diffStoredModel,
  editableMetadata, editedModelOptions, editMetadataValue, editorDefaults, normalizeBaseUrl, PRICE_KEYS, priceValidation,
  readOnlyModelDetails, slugify, storedMetadata, suggestProviderId, summarizeOrigins, type EditorDefaults, type ModelEdits, type PriceKey,
} from "./models.ts";
import {
  chatModelCandidates, fetchModelMetadata, fetchModelsDevProviders, probeDeveloperRole, type MetadataContext, type ModelsDevProvider,
} from "./probe.ts";
import {
  describeApiKey, ensureCustomId, parseApiKeyInput, providerStyleOf, resolveApiKeyForProbe, serializeApiKey, type CustomProviderStore,
} from "./store.ts";
import type { CustomProviderSyncManager } from "./sync.ts";
import {
  isProviderApi, type ApiKeySpec, type CustomModelEntry, type CustomProviderEntry, type DetailField, type DetailSection,
  type ModelProbeInfo, type ProviderApi, type ProviderStyle, type SelectItem, type WorkbenchActionSpec, type WorkbenchDispatchAction,
  type WorkbenchDispatchResult, type WorkbenchViewState,
} from "./types.ts";

const API_OPTIONS: ReadonlyArray<{ value: ProviderApi; label: string }> = [
  { value: "openai-completions", label: "OpenAI Chat Completions" },
  { value: "openai-responses", label: "OpenAI Responses API" },
  { value: "anthropic-messages", label: "Anthropic Messages" },
  { value: "google-generative-ai", label: "Gemini (Google)" },
];
const STYLE_OPTIONS: ReadonlyArray<{ value: ProviderStyle; label: string; api: ProviderApi }> = [
  { value: "openai", label: "OpenAI-compatible (Chat)", api: "openai-completions" },
  { value: "openai-responses", label: "OpenAI-compatible (Responses)", api: "openai-responses" },
  { value: "anthropic", label: "Anthropic Messages", api: "anthropic-messages" },
  { value: "ollama", label: "Ollama (local)", api: "openai-completions" },
  { value: "gemini", label: "Google Gemini", api: "google-generative-ai" },
];

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
const findModel = (p: CustomProviderEntry | undefined, id: string) => p?.models?.find((m) => m.id === id);

interface ModelOverridesDraft { baseUrl?: string | null; api?: ProviderApi | null; headers?: Record<string, string> | null }
interface ModelDraft { base: CustomModelEntry; edits: ModelEdits; overrides?: ModelOverridesDraft }
type Notice = { level: "info" | "warning" | "error"; message: string };
interface ReviewItem {
  value: string; label: string; kind: "new" | "changed" | "missing" | "same";
  info?: ModelProbeInfo; current?: CustomModelEntry; description?: string; searchText?: string; defaults?: EditorDefaults;
}
interface AddWizard {
  catalogProvider?: ModelsDevProvider; endpoint: string; style: ProviderStyle; api: ProviderApi; providerId: string;
  providerIdManual: boolean; apiKey: ApiKeySpec; discoveredBaseUrl: string; context?: MetadataContext;
  catalogIds: string[]; infos: Map<string, ModelProbeInfo>; selected: Set<string>; edits: Map<string, ModelEdits>; issue?: string;
}
interface ManualAdd {
  target: { kind: "wizard" } | { kind: "provider"; providerId: string };
  style: ProviderStyle; idText: string; ids: string[]; infos: Map<string, ModelProbeInfo>; edits: ModelEdits;
}

type Screen =
  | { kind: "providers" }
  | { kind: "models"; providerId: string; drafts: Map<string, ModelDraft> }
  | { kind: "settings"; providerId: string; defaults: CustomProviderEntry }
  | { kind: "rename"; providerId: string; value: string }
  | { kind: "remove_models"; providerId: string; selected: Set<string> }
  | {
      kind: "overrides";
      providerId: string;
      modelId: string;
      baseUrl: string;
      api: ProviderApi | "inherit";
      headersJson: string;
      hasHeaders: boolean;
    }
  | { kind: "review"; providerId: string; title: string; items: ReviewItem[]; selected: Set<string>; edits: Map<string, ModelEdits> }
  | { kind: "add_source" }
  | { kind: "add_catalog"; providers: ModelsDevProvider[] }
  | { kind: "add_connection"; wizard: AddWizard }
  | { kind: "add_models"; wizard: AddWizard }
  | { kind: "manual_models"; state: ManualAdd }
  | { kind: "migrate"; selected: Set<string> }
  | { kind: "unsaved_drafts"; providerId: string; nextAction: "back" | string; itemValue?: string }
  | { kind: "confirm"; title: string; message: string; confirmLabel: string; onConfirm: (signal?: AbortSignal) => Promise<void> | void };

export interface WorkbenchSessionOptions {
  store: CustomProviderStore;
  sync: CustomProviderSyncManager;
  catalogUrl?: string;
  onStateChange?: (state: WorkbenchViewState) => void;
  onNotify?: (level: Notice["level"], message: string) => void;
}

const draftDirty = (d: ModelDraft) => Object.keys(d.edits).length > 0 || Boolean(d.overrides && Object.keys(d.overrides).length > 0);
function applyDraft(model: CustomModelEntry, draft?: ModelDraft): CustomModelEntry {
  if (!draft) return model;
  const out = structuredClone(model);
  if (Object.keys(draft.edits).length) applyModelEdits(out, draft.edits);
  const ov = draft.overrides;
  if (ov) {
    if ("baseUrl" in ov) { if (ov.baseUrl) out.baseUrl = ov.baseUrl; else delete out.baseUrl; }
    if ("api" in ov) { if (ov.api) out.api = ov.api; else delete out.api; }
    if ("headers" in ov) { if (ov.headers) out.headers = ov.headers; else delete out.headers; }
  }
  return out;
}

const textField = (label: string, value: string, action: string, editVal: string, placeholder: string, source?: string): DetailField =>
  ({ label, value, ...(source ? { source } : {}), action, editor: { kind: "text", value: editVal, placeholder } });
const choiceField = (
  label: string,
  value: string,
  action: string,
  editVal: string,
  choices: Array<{ value: string; label: string }>,
  source?: string,
): DetailField => ({ label, value, ...(source ? { source } : {}), action, editor: { kind: "choice", value: editVal, choices } });

export class CustomProvidersWorkbench {
  private readonly store: CustomProviderStore;
  private readonly sync: CustomProviderSyncManager;
  private readonly catalogUrl?: string;
  private readonly onStateChange?: (state: WorkbenchViewState) => void;
  private readonly onNotify?: (level: Notice["level"], message: string) => void;

  private stack: Screen[] = [{ kind: "providers" }];
  private busyMessage?: string;
  private lastError?: string;
  private lastNotice?: Notice;
  private selectedHint?: string;

  constructor(options: WorkbenchSessionOptions) {
    this.store = options.store;
    this.sync = options.sync;
    this.catalogUrl = options.catalogUrl;
    this.onStateChange = options.onStateChange;
    this.onNotify = options.onNotify;
  }

  private top = (): Screen => this.stack[this.stack.length - 1]!;
  private push(s: Screen, hint?: string): void { this.stack.push(s); this.selectedHint = hint; this.lastError = undefined; }
  private pop(hint?: string): boolean {
    if (this.stack.length <= 1) return false;
    this.stack.pop();
    this.selectedHint = hint;
    this.lastError = undefined;
    return true;
  }
  private notify(level: Notice["level"], message: string): void { this.lastNotice = { level, message }; this.onNotify?.(level, message); }
  private async withBusy<T>(message: string, run: () => Promise<T>): Promise<T> {
    this.busyMessage = message;
    this.onStateChange?.(this.getViewState());
    try { return await run(); } finally { this.busyMessage = undefined; }
  }
  private modelsScreen = () => [...this.stack].reverse().find((s): s is Extract<Screen, { kind: "models" }> => s.kind === "models");

  private mutateProvider(id: string, fn: (p: CustomProviderEntry) => boolean | void): boolean {
    const config = this.store.loadConfig();
    const p = config.providers[id];
    if (!p) return false;
    if (fn(p) !== false) this.store.saveConfig(config);
    return true;
  }

  private async resolveKey(id: string, p: CustomProviderEntry, signal?: AbortSignal): Promise<string | undefined> {
    const spec = this.store.apiKeySpecOf(id, p);
    return resolveApiKeyForProbe(spec.mode, spec.value, signal);
  }

  private connectionDetails(id: string, p: CustomProviderEntry, def: CustomProviderEntry = p, showModels = true): DetailSection[] {
    const api: ProviderApi = p.api ?? "openai-completions";
    const defApi: ProviderApi = def.api ?? "openai-completions";
    const role = p.compat?.supportsDeveloperRole === true;
    const defRole = def.compat?.supportsDeveloperRole === true;
    const style = providerStyleOf(p);
    const fields: DetailField[] = [
      textField(
        "Endpoint",
        p.baseUrl || "Not set",
        "endpoint",
        p.baseUrl ?? "",
        `${def.baseUrl || "Required"} · saved`,
        p.baseUrl === def.baseUrl ? "saved" : "custom",
      ),
      choiceField(
        "API",
        api,
        "api",
        api,
        API_OPTIONS.map((o) => ({ value: o.value, label: `${o.label} · ${o.value === defApi ? "saved" : "custom"}` })),
        api === defApi ? "saved" : "custom",
      ),
      textField("API key", describeApiKey(this.store.apiKeySpecOf(id, p)), "apikey", "", "Blank keeps; '-' removes; $ENV / !cmd"),
      ...(style === "openai" || style === "openai-responses"
        ? [choiceField(
            "Developer role",
            role ? "On" : "Off",
            "devrole",
            role ? "on" : "off",
            [false, true].map((on) => ({ value: on ? "on" : "off", label: `${on ? "On" : "Off"} · ${on === defRole ? "saved" : "custom"}` })),
            role === defRole ? "saved" : "custom",
          )]
        : []),
      ...(showModels ? [{ label: "Models", value: String(p.models?.length ?? 0) }] : []),
    ];
    return [{ title: "Connection", fields }];
  }

  private editConnectionField(id: string, field: string, value: string, def: CustomProviderEntry): string | undefined {
    try {
      let err: string | undefined;
      const found = this.mutateProvider(id, (p) => {
        if (field === "apikey") {
          if (!value.trim()) return false;
          const spec = value.trim() === "-" ? { mode: "none" as const } : parseApiKeyInput(value);
          const ser = serializeApiKey(spec.mode, spec.value, providerStyleOf(p));
          if (ser) this.store.saveProviderApiKey(id, ser);
          return false;
        }
        if (field === "endpoint") p.baseUrl = normalizeBaseUrl(value.trim() || def.baseUrl || "");
        else if (field === "api") { if (!isProviderApi(value)) { err = "Choose a valid API protocol."; return false; } p.api = value; }
        else if (field === "devrole") p.compat = { ...(p.compat ?? {}), supportsDeveloperRole: value === "on" };
        else { err = "This field cannot be edited."; return false; }
      });
      return found ? err : "Provider no longer exists.";
    } catch (e) { return e instanceof Error ? e.message : String(e); }
  }

  private validateEdits(ids: Iterable<string>, getDef: (id: string) => EditorDefaults | undefined, getEdits: (id: string) => ModelEdits): string {
    for (const id of ids) {
      const base = getDef(id);
      if (!base) continue;
      const edits = getEdits(id);
      const err = priceValidation(base.options.cost, edits.cost);
      if (err) return `${id}: ${err}`;
      const val = editedModelOptions(base, edits);
      if (val.contextWindow && val.maxTokens && val.maxTokens > val.contextWindow) return `${id}: max output exceeds context`;
    }
    return "";
  }

  private draftErr(drafts: Map<string, ModelDraft>): string {
    return this.validateEdits(
      drafts.keys(),
      (id) => { const d = drafts.get(id); return d ? editorDefaults(storedMetadata(d.base), d.base) : undefined; },
      (id) => drafts.get(id)?.edits ?? {},
    );
  }

  private saveDrafts(s: Extract<Screen, { kind: "models" }>): boolean {
    if (!s.drafts.size) return true;
    const err = this.draftErr(s.drafts);
    if (err) { this.notify("warning", err); return false; }
    let ok = true;
    const found = this.mutateProvider(s.providerId, (p) => {
      const models = [...(p.models ?? [])];
      for (const [id, d] of s.drafts) {
        const cur = findModel(p, id);
        if (!cur) { this.notify("warning", `"${id}" was removed while editing.`); ok = false; return false; }
        const next = applyDraft(d.base, d);
        const touched = [
          ...Object.keys(d.edits).map((k) => (k === "image" ? "input" : k)),
          ...(d.edits.reasoning !== undefined ? ["thinkingLevelMap"] : []),
          ...Object.keys(d.overrides ?? {}),
        ] as Array<keyof CustomModelEntry>;
        if (touched.some((k) => !same(cur[k], d.base[k]) && !same(cur[k], next[k]))) {
          this.notify("warning", `"${id}" changed outside this editor. Discard drafts to review latest values.`);
          ok = false;
          return false;
        }
      }
      for (const [id, d] of s.drafts) {
        const idx = models.findIndex((m) => m.id === id);
        if (idx >= 0) models[idx] = applyDraft(models[idx]!, d);
      }
      p.models = models;
    });
    if (!found) { this.notify("warning", `Provider "${s.providerId}" no longer exists.`); return false; }
    if (!ok) return false;
    s.drafts.clear();
    this.notify("info", "Model changes saved.");
    return true;
  }

  getViewState(): WorkbenchViewState {
    const s = this.top();
    const base = {
      ...(this.busyMessage ? { busy: this.busyMessage } : {}),
      ...(this.lastError ? { error: this.lastError } : {}),
      ...(this.lastNotice ? { notice: this.lastNotice.message } : {}),
      ...(this.selectedHint ? { selectedValue: this.selectedHint } : {}),
      canGoBack: this.stack.length > 1,
    };
    const view = (
      screen: string,
      title: string,
      items: SelectItem[],
      actions: WorkbenchActionSpec[],
      extra?: Partial<WorkbenchViewState>,
    ): WorkbenchViewState => ({ ...base, screen, title, items, actions, ...extra });
    const form = (
      screen: string,
      title: string,
      value: string,
      details: DetailSection[],
      actions: WorkbenchActionSpec[],
      extra?: Partial<WorkbenchViewState>,
    ) => view(screen, title, [{ value, label: value, details }], actions, { formMode: true, ...extra });

    switch (s.kind) {
      case "providers": {
        let providers: Record<string, CustomProviderEntry>;
        try {
          providers = this.store.loadConfig().providers;
        } catch (e) {
          return view("providers", "Custom providers", [], [], {
            error: `Could not read store: ${e instanceof Error ? e.message : String(e)}`,
          });
        }
        const legacy = this.store.readLegacyProviders();
        const items: SelectItem[] = Object.keys(providers).sort().map((id) => {
          const p = providers[id]!;
          const managed = this.sync.managedProvider(id);
          return {
            value: id, label: id, description: `${p.models?.length ?? 0} models · ${p.api ?? "API not set"}`,
            tag: managed ? "catalog sync" : "static", searchText: `${id} ${p.baseUrl ?? ""} ${p.api ?? ""}`,
            details: [
              ...this.connectionDetails(id, p),
              ...(managed ? [{ title: "Catalog sync", lines: [`models.dev/${managed.modelsDevProviderId} · at session start`] }] : []),
            ],
          };
        });
        return view("providers", "Custom providers", items, [
          { id: "add", label: "+ Add provider", shortcut: "Ctrl+N" },
          ...(legacy.length ? [{ id: "migrate", label: `Import legacy (${legacy.length})` }] : []),
        ], { empty: "No custom providers yet. Press Ctrl+N to add one." });
      }

      case "models": {
        const p = this.store.loadConfig().providers[s.providerId];
        if (!p) return view("models", `${s.providerId} · Models`, [], [{ id: "back", label: "Back" }], { error: "Provider no longer exists." });
        const items: SelectItem[] = (p.models ?? []).map((raw) => {
          const draft = s.drafts.get(raw.id);
          const preview = applyDraft(raw, draft);
          const def = editorDefaults(storedMetadata(draft?.base ?? raw), draft?.base ?? raw);
          return {
            value: raw.id, label: raw.id, description: describeModel(preview), tag: draft ? "*" : undefined,
            searchText: `${raw.id} ${describeModel(preview)}`,
            details: editableMetadata(def, draft?.edits ?? {}, { overrideModel: preview, provider: p }),
          };
        });
        const err = this.draftErr(s.drafts);
        return view("models", `${s.providerId} · Models`, items, [
          ...(s.drafts.size
            ? [{ id: "save", label: "Save", shortcut: "Ctrl+S", disabled: Boolean(err) }, { id: "discard", label: "Discard" }]
            : []),
          { id: "add", label: "Add", shortcut: "Ctrl+N" },
          { id: "probe", label: "Discover", shortcut: "Ctrl+R" },
          { id: "refresh", label: "Refresh", shortcut: "Ctrl+U", disabled: !items.length },
          { id: "override", label: "Overrides", shortcut: "Ctrl+O", disabled: !items.length },
          { id: "settings", label: "Settings", shortcut: "Ctrl+E" },
          { id: "remove", label: "Remove", shortcut: "Ctrl+D", disabled: !items.length },
        ], {
          status: err || (s.drafts.size ? `${s.drafts.size} unsaved` : undefined),
          empty: "No models yet. Choose Add (Ctrl+N) or Discover (Ctrl+R).",
        });
      }

      case "settings": {
        const p = this.store.loadConfig().providers[s.providerId];
        if (!p) return form("settings", `${s.providerId} · Settings`, s.providerId, [], [{ id: "back", label: "Back" }]);
        const managed = this.sync.managedProvider(s.providerId);
        const style = providerStyleOf(p);
        const note = managed
          ? `Mirrors models.dev/${managed.modelsDevProviderId} at session start.`
          : "Static model list. Discovery is reviewed before applying.";
        return form("settings", `${s.providerId} · Settings`, s.providerId,
          [...this.connectionDetails(s.providerId, p, s.defaults, false), { title: "Model list", lines: [note] }],
          [
            { id: "back", label: "Back" },
            ...(style === "openai" || style === "openai-responses" ? [{ id: "detect_role", label: "Detect role" }] : []),
            { id: "rename", label: "Rename" },
            { id: "delete", label: "Delete provider" },
          ],
          { subtitle: "Connection changes save immediately." },
        );
      }

      case "rename":
        return form("rename", `Rename ${s.providerId}`, "rename",
          [{ title: "Provider ID", fields: [textField("New name", s.value || "(enter slug)", "name", s.value, `current: ${s.providerId}`)] }],
          [{ id: "apply_rename", label: "Rename", shortcut: "Ctrl+S", disabled: !s.value.trim() }, { id: "back", label: "Cancel" }],
        );

      case "remove_models": {
        const p = this.store.loadConfig().providers[s.providerId];
        const items = (p?.models ?? []).map((m) => ({
          value: m.id, label: m.id, mark: s.selected.has(m.id) ? "[x]" : "[ ]", description: describeModel(m), details: readOnlyModelDetails(m, p),
        }));
        return view("remove_models", `Remove models from ${s.providerId}`, items, [
          { id: "apply_remove", label: `Remove (${s.selected.size})`, shortcut: "Ctrl+S", disabled: !s.selected.size },
          { id: "back", label: "Cancel" },
        ], { selectable: true, status: `${s.selected.size} selected` });
      }

      case "overrides":
        return form("overrides", `Overrides · ${s.modelId}`, "overrides", [{
          title: "Model connection overrides",
          fields: [
            textField("Endpoint", s.baseUrl || "Use provider endpoint", "baseUrl", s.baseUrl, "Blank inherits provider endpoint"),
            choiceField(
              "API",
              s.api === "inherit" ? "Use provider API" : s.api,
              "api",
              s.api,
              [{ value: "inherit", label: "Use provider API" }, ...API_OPTIONS],
            ),
            textField(
              "Headers JSON",
              s.headersJson ? "Edited" : s.hasHeaders ? "Saved (hidden)" : "None",
              "headers",
              s.headersJson,
              'Blank keeps; "-" clears; JSON object',
            ),
          ],
        }], [{ id: "apply_overrides", label: "Apply overrides", shortcut: "Ctrl+S" }, { id: "back", label: "Cancel" }]);

      case "review": {
        const inv = this.validateEdits(s.selected, (id) => s.items.find((i) => i.value === id)?.defaults, (id) => s.edits.get(id) ?? {});
        const items: SelectItem[] = s.items.map((it) => {
          const custom = Object.keys(s.edits.get(it.value) ?? {}).length > 0;
          const sel = it.kind === "new" || it.kind === "changed" || (it.info !== undefined && custom);
          const tag =
            it.kind === "missing"
              ? "not returned · kept"
              : sel
                ? `${it.kind === "new" ? "add" : "update"}${custom ? " · custom" : ""}`
                : "unchanged";
          const details = it.defaults
            ? editableMetadata(it.defaults, s.edits.get(it.value) ?? {}, { compare: it.current })
            : it.current
              ? [{ title: "Not returned ≠ unsupported", lines: ["Keeping omitted models is safe."] }, ...readOnlyModelDetails(it.current)]
              : [];
          return {
            value: it.value,
            label: it.label,
            mark: sel ? (s.selected.has(it.value) ? "[x]" : "[ ]") : "—",
            tag,
            description: it.description,
            searchText: it.searchText,
            details,
          };
        });
        return view("review", s.title, items, [
          { id: "apply_review", label: `Apply (${s.selected.size})`, shortcut: "Ctrl+S", disabled: !s.selected.size || Boolean(inv) },
          { id: "back", label: "Cancel" },
        ], { selectable: true, status: inv || `${s.selected.size} selected` });
      }

      case "add_source":
        return view("add_source", "Add provider", [
          { value: "catalog", label: "From models.dev catalog", description: "Known providers with optional session-start catalog sync" },
          { value: "custom", label: "Custom endpoint", description: "Configure base URL, API protocol, and discover or add models" },
        ], [{ id: "back", label: "Cancel" }]);

      case "add_catalog":
        return view("add_catalog", "models.dev providers", s.providers.map((p) => ({
          value: p.id, label: p.name, description: `${p.baseUrl} · ${p.modelCount} models`, searchText: `${p.id} ${p.name} ${p.baseUrl}`,
        })), [{ id: "back", label: "Back" }], { subtitle: "Select a catalog provider to prefill connection and enable catalog sync." });

      case "add_connection": {
        const w = s.wizard;
        let urlErr = "";
        if (w.endpoint.trim()) try { normalizeBaseUrl(w.endpoint); } catch (e) { urlErr = e instanceof Error ? e.message : String(e); }
        const normId = w.providerId.trim() ? ensureCustomId(slugify(w.providerId)) : "";
        const collision = Boolean(normId && this.store.loadConfig().providers[normId]);
        const ready = Boolean(w.endpoint.trim() && !urlErr && normId && !collision);
        return form(
          "add_connection",
          w.catalogProvider ? `Add provider · 1/2 (${w.catalogProvider.name})` : "Add provider · 1/2 Connection",
          "connection",
          [{
            title: "Connection",
            fields: [
              textField("Endpoint", w.endpoint || "Required (e.g. https://api.example.com/v1)", "endpoint", w.endpoint, "https://api.example.com/v1"),
              choiceField(
                "Style",
                STYLE_OPTIONS.find((o) => o.value === w.style)?.label ?? w.style,
                "style",
                w.style,
                STYLE_OPTIONS.map((o) => ({ value: o.value, label: o.label })),
              ),
              textField("Provider ID", normId || "Auto from endpoint", "providerId", w.providerId, "slug (custom. prefix added)"),
              textField("API key", describeApiKey(w.apiKey), "apikey", "", "Blank = none; $ENV / !cmd / literal"),
            ],
          }],
          [{ id: "next_models", label: "Next: Models", shortcut: "Ctrl+S", disabled: !ready }, { id: "back", label: "Back" }],
          { subtitle: collision ? `Provider "${normId}" already exists.` : urlErr || undefined },
        );
      }

      case "add_models": {
        const w = s.wizard;
        const defs = new Map([...w.infos].map(([id, info]) => [id, editorDefaults(info)]));
        const inv = this.validateEdits(w.selected, (id) => defs.get(id), (id) => w.edits.get(id) ?? {});
        const items: SelectItem[] = [...w.infos].map(([id, info]) => ({
          value: id, label: id, mark: w.selected.has(id) ? "[x]" : "[ ]",
          tag: `add${Object.keys(w.edits.get(id) ?? {}).length ? " · custom" : ""}`,
          description: describeModel(info), details: editableMetadata(defs.get(id)!, w.edits.get(id) ?? {}),
        }));
        return view("add_models", "Add provider · 2/2 Models", items, [
          { id: "create_provider", label: `Create provider (${w.selected.size})`, shortcut: "Ctrl+S", disabled: !w.selected.size || Boolean(inv) },
          { id: "discover", label: w.catalogProvider ? "Reload catalog" : "Discover", shortcut: "Ctrl+R" },
          { id: "manual", label: "Add by ID", shortcut: "Ctrl+N" },
          { id: "back", label: "Back", shortcut: "Ctrl+B" },
        ], {
          subtitle: w.issue,
          selectable: true,
          status: inv || `${w.selected.size} selected`,
          empty: "No models returned. Press Ctrl+N to add by ID.",
        });
      }

      case "manual_models": {
        const m = s.state;
        const defs = m.ids.map((id) => editorDefaults(m.infos.get(id) ?? {}));
        const first = defs[0] ?? editorDefaults({});
        const inv = this.validateEdits(m.ids, (id) => editorDefaults(m.infos.get(id) ?? {}), () => m.edits);
        const mixedPrices = new Set<PriceKey>(PRICE_KEYS.filter((k) => defs.some((b) => b.options.cost?.[k] !== first.options.cost?.[k])));
        const idSum = m.ids.length > 1 ? `${m.ids[0]} + ${m.ids.length - 1} more` : (m.ids[0] ?? "Required");
        return form("manual_models", "Add model(s) by ID", "manual", [
          { title: "Model ID(s)", fields: [textField("Model ID(s)", idSum, "ids", m.idText, "e.g. deepseek-v4, qwen3-coder")] },
          ...editableMetadata(first, m.edits, { mixedPrices }),
        ], [
          { id: "apply_manual", label: `Add (${m.ids.length})`, shortcut: "Ctrl+S", disabled: !m.ids.length || Boolean(inv) },
          { id: "back", label: "Cancel" },
        ], { status: inv || (m.ids.length ? `${m.ids.length} model(s)` : "Enter comma-separated IDs") });
      }

      case "migrate": {
        const items: SelectItem[] = this.store.readLegacyProviders().map((e) => ({
          value: e.id, label: e.id, mark: s.selected.has(e.id) ? "[x]" : "[ ]",
          description: `${e.provider.baseUrl ?? "(no baseUrl)"} · ${e.provider.models?.length ?? 0} model(s)${e.apiKey ? " · has key" : ""}`,
          details: [
            { title: "Import target", lines: [`${e.id} → ${ensureCustomId(e.id)}`, "Moves providers and keys into Metis's isolated store."] },
          ],
        }));
        return view("migrate", "Move providers out of models.json", items, [
          { id: "apply_migrate", label: `Import (${s.selected.size})`, shortcut: "Ctrl+S", disabled: !s.selected.size },
          { id: "back", label: "Cancel" },
        ], { selectable: true, status: `${s.selected.size} selected`, empty: "models.json has no legacy providers to import." });
      }

      case "unsaved_drafts":
        return view("unsaved_drafts", `${this.modelsScreen()?.drafts.size ?? 0} unsaved model draft(s)`, [
          { value: "save", label: "Save changes and continue", description: "Write edited fields to store" },
          { value: "discard", label: "Discard changes and continue", description: "Restore stored values" },
          { value: "cancel", label: "Keep editing", description: "Return to models with drafts intact" },
        ], [{ id: "back", label: "Cancel" }]);

      case "confirm":
        return form("confirm", s.title, "confirm", [{ title: "Confirm", lines: s.message.split("\n") }], [
          { id: "confirm_ok", label: s.confirmLabel, shortcut: "Ctrl+S" },
          { id: "back", label: "Cancel" },
        ]);
    }
  }

  async dispatch(action: WorkbenchDispatchAction, signal?: AbortSignal): Promise<WorkbenchDispatchResult> {
    this.lastError = undefined;
    this.lastNotice = undefined;
    this.selectedHint = undefined;
    if (action.kind === "close") return { closed: true, state: this.getViewState() };

    const s = this.top();
    if (action.kind === "back") {
      if (s.kind === "models" && s.drafts.size) {
        this.push({ kind: "unsaved_drafts", providerId: s.providerId, nextAction: "back" });
        return this.reply();
      }
      return this.pop() ? this.reply() : { closed: true, state: this.getViewState() };
    }
    if (action.kind === "toggle" || action.kind === "toggle_all") {
      this.handleToggle(s, action.kind === "toggle" ? [action.value] : action.values, action.kind === "toggle_all");
      return this.reply();
    }
    if (action.kind === "edit_field") {
      const fieldError = await this.handleEditField(s, action.itemValue, action.fieldAction, action.value, signal);
      return { ...(fieldError ? { fieldError } : {}), ...this.reply() };
    }
    if (action.kind === "select") await this.handleSelect(s, action.value, signal);
    else await this.handleAction(s, action.actionId, action.itemValue, signal);
    return this.reply();
  }

  private reply(): WorkbenchDispatchResult {
    const state = this.getViewState();
    this.onStateChange?.(state);
    return { ...(this.lastNotice ? { notice: this.lastNotice } : {}), state };
  }

  private handleToggle(s: Screen, values: string[] | undefined, all: boolean): void {
    const set = s.kind === "remove_models" || s.kind === "migrate" ? s.selected
      : s.kind === "add_models" ? s.wizard.selected : s.kind === "review" ? s.selected : undefined;
    if (!set) return;
    if (!all) {
      const val = values?.[0] ?? "";
      const allowed = s.kind === "add_models" ? s.wizard.infos.has(val)
        : s.kind === "review" ? (() => {
          const it = s.items.find((i) => i.value === val);
          return Boolean(it && (it.kind === "new" || it.kind === "changed" || (it.info && Object.keys(s.edits.get(val) ?? {}).length)));
        })() : true;
      if (allowed && !set.delete(val)) set.add(val);
      return;
    }
    const v = this.getViewState();
    const cands = (values ?? v.items.map((i) => i.value)).filter((id) => {
      const row = v.items.find((i) => i.value === id);
      return row?.mark === "[x]" || row?.mark === "[ ]";
    });
    if (!cands.length) return;
    const allOn = cands.every((id) => set.has(id));
    for (const id of cands) if (allOn) set.delete(id); else set.add(id);
  }

  private async handleEditField(s: Screen, itemValue: string, field: string, value: string, signal?: AbortSignal): Promise<string | undefined> {
    if (s.kind === "providers") {
      const cur = this.store.loadConfig().providers[itemValue];
      return cur ? this.editConnectionField(itemValue, field, value, cur) : "Provider no longer exists.";
    }
    if (s.kind === "settings") return this.editConnectionField(s.providerId, field, value, s.defaults);
    if (s.kind === "rename" && field === "name") { s.value = value.trim(); return undefined; }
    if (s.kind === "models") {
      const raw = findModel(this.store.loadConfig().providers[s.providerId], itemValue);
      if (!raw) return "Model no longer exists.";
      const draft = s.drafts.get(itemValue) ?? { base: structuredClone(raw), edits: {} };
      const err = editMetadataValue(editorDefaults(storedMetadata(draft.base), draft.base), draft.edits, field, value);
      if (err) return err;
      if (draftDirty(draft)) s.drafts.set(itemValue, draft); else s.drafts.delete(itemValue);
      return undefined;
    }
    if (s.kind === "overrides") {
      const t = value.trim();
      if (field === "baseUrl") {
        if (t && t !== "-") {
          try {
            const u = new URL(t);
            if (u.protocol !== "http:" && u.protocol !== "https:") return "Use http:// or https:// URL.";
            s.baseUrl = t;
          } catch { return "Invalid URL."; }
        } else s.baseUrl = "";
      } else if (field === "api") {
        if (value === "inherit" || isProviderApi(value)) s.api = value; else return "Invalid API choice.";
      } else if (field === "headers") {
        if (t && t !== "-") {
          try {
            const p: unknown = JSON.parse(t);
            if (!p || typeof p !== "object" || Array.isArray(p) || Object.values(p as Record<string, unknown>).some((v) => typeof v !== "string")) {
              return "Expected a JSON object of string header values.";
            }
          } catch { return "Invalid JSON."; }
        }
        s.headersJson = t;
      }
      return undefined;
    }
    if (s.kind === "add_connection") {
      const w = s.wizard;
      if (field === "endpoint") {
        w.endpoint = value.trim();
        if (!w.providerIdManual && w.endpoint) try { w.providerId = suggestProviderId(w.endpoint); } catch {}
      } else if (field === "style") {
        const match = STYLE_OPTIONS.find((o) => o.value === value);
        if (!match) return "Choose a valid provider style.";
        w.style = match.value;
        w.api = match.api;
      } else if (field === "providerId") { w.providerId = value.trim(); w.providerIdManual = Boolean(w.providerId); }
      else if (field === "apikey") w.apiKey = parseApiKeyInput(value);
      return undefined;
    }
    if (s.kind === "add_models" || s.kind === "review") {
      const def = s.kind === "add_models"
        ? s.wizard.infos.has(itemValue) ? editorDefaults(s.wizard.infos.get(itemValue)!) : undefined
        : s.items.find((i) => i.value === itemValue)?.defaults;
      if (!def) return "This model has no editable metadata.";
      const map = s.kind === "add_models" ? s.wizard.edits : s.edits;
      const sel = s.kind === "add_models" ? s.wizard.selected : s.selected;
      const edits = map.get(itemValue) ?? {};
      const err = editMetadataValue(def, edits, field, value);
      if (err) return err;
      if (Object.keys(edits).length) map.set(itemValue, edits); else map.delete(itemValue);
      sel.add(itemValue);
      return undefined;
    }
    if (s.kind === "manual_models") {
      const m = s.state;
      if (field === "ids") {
        m.idText = value;
        m.ids = dedupe(value.split(/[\s,]+/).map((x) => x.trim()).filter(Boolean));
        if (m.ids.length) {
          const meta = await this.withBusy("Resolving model metadata...", () =>
            fetchModelMetadata(this.store.paths.agentDir, m.ids, {
              api: STYLE_OPTIONS.find((o) => o.value === m.style)?.api ?? "openai-completions", signal, catalogUrl: this.catalogUrl,
            }),
          );
          m.infos = meta.infoById;
        }
        return undefined;
      }
      return editMetadataValue(editorDefaults(m.infos.get(m.ids[0] ?? "") ?? {}), m.edits, field, value);
    }
    return undefined;
  }

  private async handleSelect(s: Screen, value: string, signal?: AbortSignal): Promise<void> {
    const newWizard = (catalogProvider?: ModelsDevProvider): AddWizard => ({
      catalogProvider, endpoint: catalogProvider?.baseUrl ?? "", style: "openai", api: "openai-completions",
      providerId: catalogProvider ? slugify(catalogProvider.id) : "", providerIdManual: false, apiKey: { mode: "none" },
      discoveredBaseUrl: catalogProvider?.baseUrl ?? "", catalogIds: [], infos: new Map(), selected: new Set(), edits: new Map(),
    });
    if (s.kind === "providers" && this.store.loadConfig().providers[value]) {
      this.push({ kind: "models", providerId: value, drafts: new Map() });
    } else if (s.kind === "add_source") {
      if (value === "custom") this.push({ kind: "add_connection", wizard: newWizard() });
      else if (value === "catalog") {
        try {
          const map = await this.withBusy("Fetching models.dev provider catalog...", () =>
            fetchModelsDevProviders(this.store.paths.agentDir, { signal, catalogUrl: this.catalogUrl }),
          );
          this.push({ kind: "add_catalog", providers: [...map.values()].sort((a, b) => a.name.localeCompare(b.name)) });
        } catch (e) { this.lastError = `Could not fetch catalog: ${e instanceof Error ? e.message : String(e)}`; }
      }
    } else if (s.kind === "add_catalog") {
      const picked = s.providers.find((p) => p.id === value);
      if (picked) this.push({ kind: "add_connection", wizard: newWizard(picked) });
    } else if (s.kind === "unsaved_drafts") {
      const ms = this.modelsScreen();
      this.pop();
      if (!ms || value === "cancel") return;
      if (value === "save" && !this.saveDrafts(ms)) return;
      if (value === "discard") ms.drafts.clear();
      if (s.nextAction === "back") this.pop(ms.providerId);
      else await this.handleAction(ms, s.nextAction, s.itemValue, signal);
    }
  }

  private async runWizardDiscover(w: AddWizard, signal?: AbortSignal): Promise<void> {
    w.issue = undefined;
    try {
      const apiKey = await resolveApiKeyForProbe(w.apiKey.mode, w.apiKey.value, signal);
      const batch = await this.withBusy(w.catalogProvider ? `Loading ${w.catalogProvider.name} catalog...` : "Discovering models...", () =>
        fetchModelMetadata(this.store.paths.agentDir, [], {
          baseUrl: normalizeBaseUrl(w.endpoint), api: w.api, apiKey, ollama: w.style === "ollama",
          catalogProviderId: w.catalogProvider?.id, signal, catalogUrl: this.catalogUrl,
        }),
      );
      w.context = batch.context;
      w.discoveredBaseUrl = batch.baseUrl ?? normalizeBaseUrl(w.endpoint);
      w.catalogIds = w.catalogProvider ? batch.ids : [];
      w.infos = new Map(batch.infoById);
      if (!w.infos.size) w.issue = "No models returned. Press Ctrl+N to add by ID or Ctrl+B to go back.";
    } catch (e) { w.issue = `Discovery failed: ${e instanceof Error ? e.message : String(e)}`; }
  }

  private async handleAction(s: Screen, actionId: string, itemValue: string | undefined, signal?: AbortSignal): Promise<void> {
    if (actionId === "back") {
      if (s.kind === "models" && s.drafts.size) this.push({ kind: "unsaved_drafts", providerId: s.providerId, nextAction: "back" });
      else this.pop();
      return;
    }
    if (s.kind === "confirm" && actionId === "confirm_ok") { const fn = s.onConfirm; this.pop(); await fn(signal); return; }
    if (s.kind === "providers") {
      if (actionId === "add") this.push({ kind: "add_source" });
      else if (actionId === "migrate") this.push({ kind: "migrate", selected: new Set() });
      return;
    }
    if (s.kind === "migrate" && actionId === "apply_migrate" && s.selected.size) {
      const picked = [...s.selected];
      const list = picked.map((id) => `- ${id} → ${ensureCustomId(id)}`).join("\n");
      this.push({
        kind: "confirm", title: "Move providers?", confirmLabel: "Import",
        message: `Move ${picked.length} provider(s) into Metis custom-providers.json:\n${list}\n\nRemoved from models.json/auth.json.`,
        onConfirm: () => {
          const res = this.store.importLegacyProviders(picked);
          this.pop();
          if (res.imported.length) this.notify("info", `Imported ${res.imported.length} provider(s): ${res.imported.join(", ")}`);
          if (res.skipped.length) this.notify("warning", `Skipped existing: ${res.skipped.join(", ")}`);
        },
      });
      return;
    }
    if (s.kind === "add_connection" && actionId === "next_models") {
      const w = s.wizard;
      const norm = normalizeBaseUrl(w.endpoint);
      const dupes = Object.entries(this.store.loadConfig().providers).filter(([, p]) => {
        try { return Boolean(p.baseUrl && normalizeBaseUrl(p.baseUrl) === norm); } catch { return false; }
      }).map(([id]) => id);
      const go = async (sig?: AbortSignal) => { await this.runWizardDiscover(w, sig); this.push({ kind: "add_models", wizard: w }); };
      if (dupes.length) {
        this.push({
          kind: "confirm",
          title: "Endpoint already exists",
          message: `Already used by ${dupes.join(", ")}.\nAdd another?`,
          confirmLabel: "Continue",
          onConfirm: go,
        });
      } else await go(signal);
      return;
    }
    if (s.kind === "add_models") {
      const w = s.wizard;
      if (actionId === "discover") return this.runWizardDiscover(w, signal);
      if (actionId === "manual") {
        this.push({ kind: "manual_models", state: { target: { kind: "wizard" }, style: w.style, idText: "", ids: [], infos: new Map(), edits: {} } });
        return;
      }
      if (actionId === "create_provider" && w.selected.size) {
        const ids = [...w.selected];
        const providerId = ensureCustomId(slugify(w.providerId || suggestProviderId(w.endpoint)));
        const apiKey = await resolveApiKeyForProbe(w.apiKey.mode, w.apiKey.value, signal);
        const baseUrl = w.discoveredBaseUrl || normalizeBaseUrl(w.endpoint);
        const batch = await this.withBusy("Fetching model details...", () =>
          fetchModelMetadata(this.store.paths.agentDir, ids, {
            baseUrl, api: w.api, apiKey, ollama: w.style === "ollama", catalogProviderId: w.catalogProvider?.id,
            context: w.context, perModelDetails: true, signal, catalogUrl: this.catalogUrl,
          }),
        );
        const overrides = new Map(
          ids.map((id) => [id, editedModelOptions(editorDefaults(batch.infoById.get(id) ?? w.infos.get(id) ?? {}), w.edits.get(id) ?? {})]),
        );
        const devRole = !w.catalogProvider && (w.style === "openai" || w.style === "openai-responses")
          ? await this.withBusy("Probing developer-role support...", () => probeDeveloperRole(baseUrl, apiKey, chatModelCandidates(ids), signal))
          : undefined;
        const config = this.store.loadConfig();
        if (config.providers[providerId]) { this.lastError = `Provider "${providerId}" already exists.`; return; }
        config.providers[providerId] = buildProviderConfig(w.style, w.api, baseUrl, ids, batch.infoById, devRole, overrides);
        this.store.saveConfig(config);
        const ser = serializeApiKey(w.apiKey.mode, w.apiKey.value, w.style);
        if (ser) this.store.saveProviderApiKey(providerId, ser);
        if (w.catalogProvider && w.catalogIds.length) this.sync.markManaged(providerId, w.catalogProvider.id, ids, w.catalogIds);
        const origins = summarizeOrigins(ids, batch.infoById);
        this.notify("info", `Created "${providerId}" with ${ids.length} model(s)${origins ? ` · ${origins}` : ""}.`);
        this.stack = [{ kind: "providers" }, { kind: "models", providerId, drafts: new Map() }];
        this.selectedHint = ids[0];
      }
      return;
    }
    if (s.kind === "manual_models" && actionId === "apply_manual") {
      const m = s.state;
      if (!m.ids.length || this.validateEdits(m.ids, (id) => editorDefaults(m.infos.get(id) ?? {}), () => m.edits)) return;
      if (m.target.kind === "wizard") {
        this.pop();
        const top = this.top();
        if (top.kind === "add_models") {
          for (const id of m.ids) {
            top.wizard.infos.set(id, m.infos.get(id) ?? {});
            if (Object.keys(m.edits).length) top.wizard.edits.set(id, structuredClone(m.edits));
            top.wizard.selected.add(id);
          }
          top.wizard.issue = undefined;
          this.selectedHint = m.ids[0];
        }
      } else {
        const pid = m.target.providerId;
        this.mutateProvider(pid, (p) => {
          const ex = new Set((p.models ?? []).map((x) => x.id));
          const fresh = m.ids.filter((id) => !ex.has(id));
          if (!fresh.length) return false;
          p.models ||= [];
          for (const id of fresh) p.models.push(buildModelEntry(id, editedModelOptions(editorDefaults(m.infos.get(id) ?? {}), m.edits)));
          this.notify("info", `Added ${fresh.length} model(s) to "${pid}".`);
        });
        this.pop(m.ids[0]);
      }
      return;
    }
    if (s.kind === "models") {
      if (actionId === "save") { this.saveDrafts(s); return; }
      if (actionId === "discard" && s.drafts.size) {
        this.push({
          kind: "confirm",
          title: "Discard model drafts?",
          message: `Discard unsaved edits to ${s.drafts.size} model(s)?`,
          confirmLabel: "Discard",
          onConfirm: () => { s.drafts.clear(); },
        });
        return;
      }
      if (actionId === "override" && itemValue) {
        const raw = findModel(this.store.loadConfig().providers[s.providerId], itemValue);
        if (!raw) return;
        const cur = applyDraft(raw, s.drafts.get(itemValue));
        this.push({
          kind: "overrides",
          providerId: s.providerId,
          modelId: itemValue,
          baseUrl: cur.baseUrl ?? "",
          api: cur.api ?? "inherit",
          headersJson: "",
          hasHeaders: Boolean(cur.headers && Object.keys(cur.headers).length),
        });
        return;
      }
      if (actionId === "refresh" && itemValue) return this.refreshSingleModel(s, itemValue, signal);
      if (s.drafts.size) { this.push({ kind: "unsaved_drafts", providerId: s.providerId, nextAction: actionId, itemValue }); return; }
      if (actionId === "add") {
        const p = this.store.loadConfig().providers[s.providerId];
        this.push({
          kind: "manual_models",
          state: {
            target: { kind: "provider", providerId: s.providerId },
            style: providerStyleOf(p), idText: "", ids: [], infos: new Map(), edits: {},
          },
        });
      } else if (actionId === "probe") return this.startReprobe(s.providerId, signal);
      else if (actionId === "remove") this.push({ kind: "remove_models", providerId: s.providerId, selected: new Set() });
      else if (actionId === "settings") {
        const p = this.store.loadConfig().providers[s.providerId];
        if (p) this.push({ kind: "settings", providerId: s.providerId, defaults: structuredClone(p) });
      }
      return;
    }
    if (s.kind === "overrides" && actionId === "apply_overrides") {
      const ms = this.modelsScreen();
      const raw = ms ? findModel(this.store.loadConfig().providers[s.providerId], s.modelId) : undefined;
      if (ms && raw) {
        const d = ms.drafts.get(s.modelId) ?? { base: structuredClone(raw), edits: {} };
        const ov: ModelOverridesDraft = {};
        if ((s.baseUrl || undefined) !== d.base.baseUrl) ov.baseUrl = s.baseUrl || null;
        const nextApi = s.api === "inherit" ? undefined : s.api;
        if (nextApi !== d.base.api) ov.api = nextApi ?? null;
        if (s.headersJson === "-") { if (d.base.headers) ov.headers = null; }
        else if (s.headersJson) ov.headers = JSON.parse(s.headersJson) as Record<string, string>;
        d.overrides = Object.keys(ov).length ? ov : undefined;
        if (draftDirty(d)) ms.drafts.set(s.modelId, d); else ms.drafts.delete(s.modelId);
      }
      this.pop(s.modelId);
      return;
    }
    if (s.kind === "remove_models" && actionId === "apply_remove" && s.selected.size) {
      const picked = [...s.selected];
      this.mutateProvider(s.providerId, (p) => { p.models = (p.models ?? []).filter((m) => !s.selected.has(m.id)); });
      this.sync.suppressModels(s.providerId, picked);
      this.notify("info", `Deleted ${picked.length} model(s) from "${s.providerId}".`);
      this.pop();
      return;
    }
    if (s.kind === "review" && actionId === "apply_review") {
      this.mutateProvider(s.providerId, (p) => {
        const models = [...(p.models ?? [])];
        let added = 0;
        let updated = 0;
        for (const it of s.items) {
          if (!s.selected.has(it.value)) continue;
          const edits = s.edits.get(it.value) ?? {};
          if (it.kind === "new" && it.defaults) {
            if (!models.some((m) => m.id === it.value)) { models.push(buildModelEntry(it.value, editedModelOptions(it.defaults, edits))); added++; }
          } else {
            const idx = models.findIndex((m) => m.id === it.value);
            if (idx >= 0 && it.info) {
              const t = structuredClone(models[idx]!);
              applyModelMetadata(t, it.info);
              applyModelEdits(t, edits);
              models[idx] = t;
              updated++;
            }
          }
        }
        if (added + updated === 0) return false;
        p.models = models;
        this.notify("info", `Discovery applied: ${added} added, ${updated} updated.`);
      });
      this.pop();
      return;
    }
    if (s.kind === "settings") {
      if (actionId === "detect_role") return this.detectDeveloperRole(s.providerId, signal);
      if (actionId === "rename") this.push({ kind: "rename", providerId: s.providerId, value: s.providerId });
      else if (actionId === "delete") {
        const p = this.store.loadConfig().providers[s.providerId];
        this.push({
          kind: "confirm", title: "Delete provider?", confirmLabel: "Delete",
          message: `${s.providerId}\n${p?.api ?? ""} · ${p?.models?.length ?? 0} model(s)\n${p?.baseUrl ?? ""}`,
          onConfirm: () => {
            const cfg = this.store.loadConfig();
            delete cfg.providers[s.providerId];
            this.store.saveConfig(cfg);
            this.store.removeProviderApiKey(s.providerId);
            this.sync.unmarkManaged(s.providerId);
            this.notify("info", `Deleted provider "${s.providerId}".`);
            this.stack = [{ kind: "providers" }];
          },
        });
      }
      return;
    }
    if (s.kind === "rename" && actionId === "apply_rename") {
      const slug = slugify(s.value.trim());
      if (!slug) { this.lastError = "Enter a valid provider slug."; return; }
      const newId = ensureCustomId(slug);
      if (newId === s.providerId) { this.pop(); return; }
      const cfg = this.store.loadConfig();
      if (cfg.providers[newId]) { this.lastError = `Provider "${newId}" already exists.`; return; }
      cfg.providers = Object.fromEntries(Object.entries(cfg.providers).map(([k, v]) => [k === s.providerId ? newId : k, v]));
      this.store.saveConfig(cfg);
      this.store.renameProviderApiKey(s.providerId, newId);
      this.sync.renameManaged(s.providerId, newId);
      for (const sc of this.stack) if ("providerId" in sc && sc.providerId === s.providerId) sc.providerId = newId;
      this.notify("info", `Renamed "${s.providerId}" → "${newId}".`);
      this.pop(newId);
    }
  }

  private async refreshSingleModel(s: Extract<Screen, { kind: "models" }>, modelId: string, signal?: AbortSignal): Promise<void> {
    const p = this.store.loadConfig().providers[s.providerId];
    const stored = findModel(p, modelId);
    if (!p || !stored) { this.notify("warning", `Model "${modelId}" no longer exists.`); return; }
    const apiKey = await this.resolveKey(s.providerId, p, signal);
    try {
      const batch = await this.withBusy(`Refreshing "${modelId}"...`, () =>
        fetchModelMetadata(this.store.paths.agentDir, [modelId], {
          baseUrl: stored.baseUrl ?? p.baseUrl, api: stored.api ?? p.api ?? "openai-completions", apiKey,
          ollama: providerStyleOf(p) === "ollama", catalogProviderId: this.sync.managedProvider(s.providerId)?.modelsDevProviderId,
          requireLiveCatalog: true, perModelDetails: true, signal, catalogUrl: this.catalogUrl,
        }),
      );
      const info = batch.infoById.get(modelId);
      if (!info) { this.notify("warning", `No metadata found for "${modelId}".`); return; }
      let changes = 0;
      let updated: CustomModelEntry | undefined;
      this.mutateProvider(s.providerId, (curP) => {
        const idx = (curP.models ?? []).findIndex((m) => m.id === modelId);
        if (idx < 0) return false;
        const target = structuredClone(curP.models![idx]!);
        changes = applyModelMetadata(target, info);
        if (!changes) return false;
        curP.models![idx] = target;
        updated = target;
      });
      if (changes && updated) {
        const draft = s.drafts.get(modelId);
        if (draft) draft.base = structuredClone(updated);
        this.notify("info", `"${modelId}": refreshed ${changes} metadata field(s).`);
      } else this.notify("info", `"${modelId}": no metadata changes.`);
    } catch (e) { this.notify("warning", `Could not refresh "${modelId}": ${e instanceof Error ? e.message : String(e)}`); }
  }

  private async startReprobe(providerId: string, signal?: AbortSignal): Promise<void> {
    const p = this.store.loadConfig().providers[providerId];
    if (!p?.baseUrl) { this.lastError = `Provider "${providerId}" has no baseUrl to probe.`; return; }
    const apiKey = await this.resolveKey(providerId, p, signal);
    let probed;
    try {
      probed = await this.withBusy(`Discovering models at ${p.baseUrl}...`, () =>
        fetchModelMetadata(this.store.paths.agentDir, [], {
          baseUrl: p.baseUrl,
          api: p.api ?? "openai-completions",
          apiKey,
          ollama: providerStyleOf(p) === "ollama",
          signal,
          catalogUrl: this.catalogUrl,
        }),
      );
    } catch (e) { this.lastError = `Probe failed: ${e instanceof Error ? e.message : String(e)}`; return; }
    const byId = new Map((p.models ?? []).map((m) => [m.id, m]));
    const seen = new Set(probed.ids);
    const changed: ReviewItem[] = [];
    const added: ReviewItem[] = [];
    const sameItems: ReviewItem[] = [];
    for (const id of probed.ids) {
      const info = probed.infoById.get(id)!;
      const cur = byId.get(id);
      if (!cur) {
        added.push({
          value: id, label: id, kind: "new", info, defaults: editorDefaults(info),
          description: describeModel(info), searchText: `${id} new`,
        });
      } else {
        const diff = diffStoredModel(cur, info);
        if (diff.length) {
          changed.push({
            value: id, label: id, kind: "changed", info, current: cur, defaults: editorDefaults(info, cur),
            description: diff.join(" · "), searchText: `${id} updated changed`,
          });
        } else {
          sameItems.push({
            value: id, label: id, kind: "same", info, current: cur, defaults: editorDefaults(info, cur),
            description: describeModel(cur) || "No changes",
          });
        }
      }
    }
    const missing: ReviewItem[] = [...byId].filter(([id]) => !seen.has(id)).map(([id, cur]) => ({
      value: id, label: id, kind: "missing", current: cur,
      description: "Not returned by discovery. Kept unless explicitly removed.", searchText: `${id} missing`,
    }));
    this.push({
      kind: "review", providerId, title: `Discover · ${providerId}`,
      items: [...changed, ...added, ...missing, ...sameItems], selected: new Set(), edits: new Map(),
    });
  }

  private async detectDeveloperRole(providerId: string, signal?: AbortSignal): Promise<void> {
    const p = this.store.loadConfig().providers[providerId];
    const ids = (p?.models ?? []).map((m) => m.id);
    if (!p?.baseUrl || !ids.length) { this.notify("warning", "Detection needs an endpoint and at least one model."); return; }
    const apiKey = await this.resolveKey(providerId, p, signal);
    const res = await this.withBusy("Probing developer-role support...", () =>
      probeDeveloperRole(p.baseUrl!, apiKey, chatModelCandidates(ids), signal),
    );
    if (res === undefined) { this.notify("warning", "Developer-role probe was inconclusive — nothing changed."); return; }
    this.mutateProvider(providerId, (t) => { t.compat = { ...(t.compat ?? {}), supportsDeveloperRole: res }; });
    this.notify("info", `Developer role for "${providerId}" is now ${res ? "on" : "off"}.`);
  }
}
