export type ProviderApi =
  | "openai-completions"
  | "openai-responses"
  | "anthropic-messages"
  | "google-generative-ai";

export type ProviderStyle = "openai" | "openai-responses" | "anthropic" | "ollama" | "gemini";
export type ApiKeyMode = "env" | "literal" | "shell" | "none";

export const THINKING_LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;
export type ReasoningCeiling = (typeof THINKING_LEVELS)[number];

export const PROVIDER_APIS: readonly ProviderApi[] = [
  "openai-completions",
  "openai-responses",
  "anthropic-messages",
  "google-generative-ai",
];

export type MetadataField = "contextWindow" | "maxTokens" | "image" | "reasoning" | "cost";
export type MetadataSourceKind = "gateway" | "models.dev" | "rule" | "default" | "saved" | "custom";

export interface FieldProvenance {
  source: MetadataSourceKind;
  infer?: boolean;
}

export type MetadataProvenance = Partial<Record<MetadataField, FieldProvenance>>;

export interface ModelCostInfo {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

export interface ModelProbeInfo {
  contextWindow?: number;
  maxTokens?: number;
  image?: boolean;
  reasoning?: boolean;
  cost?: ModelCostInfo;
  provenance?: MetadataProvenance;
}

export interface ModelOptions {
  metadataProvenance?: MetadataProvenance;
  reasoning: ReasoningCeiling;
  image: boolean;
  contextWindow?: number;
  maxTokens?: number;
  cost?: ModelCostInfo;
  thinkingLevelMap?: Record<string, string | null>;
}

export interface ProviderCompat {
  supportsDeveloperRole?: boolean;
  supportsReasoningEffort?: boolean;
  [key: string]: unknown;
}

export interface CustomModelEntry {
  id: string;
  name?: string;
  input?: Array<"text" | "image">;
  contextWindow?: number;
  maxTokens?: number;
  cost?: ModelCostInfo;
  reasoning?: boolean;
  thinkingLevelMap?: Record<string, string | null>;
  compat?: ProviderCompat;
  baseUrl?: string;
  api?: ProviderApi;
  headers?: Record<string, string>;
  metadataProvenance?: MetadataProvenance;
}

export interface CustomProviderEntry {
  name?: string;
  baseUrl?: string;
  api?: ProviderApi;
  apiKey?: string;
  headers?: Record<string, string>;
  authHeader?: boolean;
  compat?: ProviderCompat;
  models?: CustomModelEntry[];
}

export interface CustomProvidersConfigFile {
  providers: Record<string, CustomProviderEntry>;
}

export type AuthFile = Record<string, { type: string; key?: string; [key: string]: unknown }>;
export interface ApiKeySpec { mode: ApiKeyMode; value?: string }
export interface ManagedProviderSync { modelsDevProviderId: string; ownedIds: string[]; suppressed: string[] }
export interface SyncStateFile { autoUpdate?: Record<string, ManagedProviderSync> }
export interface CustomProvidersSettings { enabled: boolean; autoSync: boolean }

export type FieldEditor =
  | { kind: "text"; value: string; placeholder?: string }
  | { kind: "choice"; value: string; choices: Array<{ value: string; label: string }> };

export interface DetailField {
  label: string;
  value: string;
  source?: string;
  action?: string;
  editor?: FieldEditor;
}

export interface DetailSection {
  title: string;
  fields?: DetailField[];
  lines?: string[];
}

export interface SelectItem {
  value: string;
  label: string;
  description?: string;
  searchText?: string;
  tag?: string;
  mark?: string;
  details?: DetailSection[];
}

export interface WorkbenchActionSpec {
  id: string;
  label: string;
  shortcut?: string;
  disabled?: boolean;
}

export interface WorkbenchViewState {
  screen: string;
  title: string;
  subtitle?: string;
  status?: string;
  busy?: string;
  error?: string;
  notice?: string;
  empty?: string;
  formMode?: boolean;
  selectable?: boolean;
  selectedValue?: string;
  items: SelectItem[];
  actions: WorkbenchActionSpec[];
  canGoBack?: boolean;
}

export type WorkbenchDispatchAction =
  | { kind: "select"; value: string }
  | { kind: "toggle"; value: string }
  | { kind: "toggle_all"; values?: string[] }
  | { kind: "edit_field"; itemValue: string; fieldAction: string; value: string }
  | { kind: "action"; actionId: string; itemValue?: string }
  | { kind: "back" }
  | { kind: "close" };

export interface WorkbenchDispatchResult {
  closed?: boolean;
  fieldError?: string;
  notice?: { level: "info" | "warning" | "error"; message: string };
  state: WorkbenchViewState;
}

export const isProviderApi = (v: unknown): v is ProviderApi =>
  typeof v === "string" && (PROVIDER_APIS as readonly string[]).includes(v);

export const isRecord = (v: unknown): v is Record<string, unknown> =>
  !!v && typeof v === "object" && !Array.isArray(v);
