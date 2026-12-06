export type ProviderApi =
  | "openai-completions"
  | "openai-responses"
  | "anthropic-messages"
  | "google-generative-ai";

export type ProviderStyle = "openai" | "openai-responses" | "anthropic" | "ollama" | "gemini";
export type ApiKeyMode = "env" | "literal" | "shell" | "none";

export type ReasoningCeiling = "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max";
export const REASONING_LEVELS: readonly ReasoningCeiling[] = [
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
];
export const PI_THINKING_LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;

export const PROVIDER_APIS: readonly ProviderApi[] = [
  "openai-completions",
  "openai-responses",
  "anthropic-messages",
  "google-generative-ai",
];

export type MetadataField =
  | "contextWindow"
  | "maxTokens"
  | "image"
  | "video"
  | "reasoning"
  | "cost"
  | "alwaysThinking"
  | "effortOptions";

export type MetadataSourceKind =
  | "gateway"
  | "models.dev"
  | "rule"
  | "id-hint"
  | "api-default"
  | "default"
  | "saved"
  | "custom";

export interface FieldProvenance {
  source: MetadataSourceKind;
  match?: string;
  infer?: boolean;
  referenceModelId?: string;
  ruleMatch?: string;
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
  video?: boolean;
  reasoning?: boolean;
  alwaysThinking?: boolean;
  effortOptions?: string[];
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

export type StoredModelEntry = string | CustomModelEntry;

export interface CustomProviderEntry {
  name?: string;
  baseUrl?: string;
  api?: ProviderApi;
  apiKey?: string;
  headers?: Record<string, string>;
  authHeader?: boolean;
  compat?: ProviderCompat;
  models?: StoredModelEntry[];
}

export interface CustomProvidersConfigFile {
  providers: Record<string, CustomProviderEntry>;
}

export interface AuthKeyEntry {
  type: string;
  key?: string;
  [key: string]: unknown;
}

export type AuthFile = Record<string, AuthKeyEntry>;

export interface ApiKeySpec {
  mode: ApiKeyMode;
  value?: string;
}

export interface ManagedProviderSync {
  modelsDevProviderId: string;
  ownedIds: string[];
  suppressed: string[];
}

export interface SyncStateFile {
  autoUpdate?: Record<string, ManagedProviderSync>;
}

export interface CustomProvidersSettings {
  enabled: boolean;
  autoSync: boolean;
}

export type FieldEditor =
  | { kind: "text"; value: string; placeholder?: string }
  | { kind: "choice"; value: string; choices: Array<{ value: string; label: string }> };

export interface DetailField {
  label: string;
  value: string;
  source?: string;
  hint?: string;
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
  suffix?: string;
  description?: string;
  searchText?: string;
  tag?: string;
  mark?: string;
  details?: DetailSection[];
}

export function isProviderApi(value: unknown): value is ProviderApi {
  return typeof value === "string" && (PROVIDER_APIS as readonly string[]).includes(value);
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}
