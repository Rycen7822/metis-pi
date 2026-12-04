import type { ContextPruneConfig, PruneOn } from "./types.ts";
import { BATCHING_MODE_VALUES, PRUNE_ON_VALUES, SUMMARIZER_THINKING_VALUES } from "./types.ts";
import { defaultMetisConfig, type MetisConfig, isMetisConfigTable } from "../configuration/store.ts";

const nullable = ["autoBudgetThreshold", "budgetTurnDelta", "frontierGapThresholdTokens", "maxImagesPerRequest"];

export function encodePruneConfig(config: object): MetisConfig {
	const copy: MetisConfig = { ...config };
	for (const key of nullable) if (copy[key] === null) copy[key] = false;
	return copy;
}

export function decodePruneConfig(config: MetisConfig): MetisConfig {
	const copy = { ...config };
	for (const key of nullable) if (copy[key] === false) copy[key] = null;
	return copy;
}

const bundledDefaults = defaultMetisConfig().contextPrune;
// The bundled table is the domain's defaults; user tables still go through normalize.
export const DEFAULT_CONFIG = decodePruneConfig(
	isMetisConfigTable(bundledDefaults) ? bundledDefaults : {},
) as unknown as ContextPruneConfig;

export const booleanOrDefault = (value: unknown, fallback: boolean) =>
	typeof value === "boolean" ? value : fallback;
export const integerOrDefault = <T extends number | null>(
	value: unknown,
	fallback: T,
	minimum = 0,
	positive = false,
): number | T =>
	typeof value === "number" && Number.isFinite(value) && (positive ? value > minimum : value >= minimum)
		? Math.floor(value)
		: fallback;
export const fractionOrDefault = <T extends number | null>(value: unknown, fallback: T): number | T =>
	typeof value === "number" && Number.isFinite(value) && value > 0 && value <= 1 ? value : fallback;

export type ScalarConfigValues = Pick<
	ContextPruneConfig,
	| "enabled"
	| "showPruneStatusLine"
	| "showOccStatusLine"
	| "compactionSummaryMaxTokens"
	| "pruneOn"
	| "summarizerThinking"
	| "batchingMode"
	| "quietOversizedSkips"
	| "minBatchChars"
	| "recoveryGraceTurns"
	| "summarizerIdleTimeoutMs"
	| "summarizerMaxTimeoutMs"
	| "autoBudgetThreshold"
	| "dedupByContentHash"
> & {
	"chainCompression.enabled": ContextPruneConfig["chainCompression"]["enabled"];
	"chainCompression.rollingWindow": ContextPruneConfig["chainCompression"]["rollingWindow"];
	"chainCompression.stripFinalAssistantThinking": ContextPruneConfig["chainCompression"]["stripFinalAssistantThinking"];
	"chainCompression.fuseRangeSummary": ContextPruneConfig["chainCompression"]["fuseRangeSummary"];
	"purgeErrors.enabled": ContextPruneConfig["purgeErrors"]["enabled"];
	"purgeErrors.cooldownTurns": ContextPruneConfig["purgeErrors"]["cooldownTurns"];
	"purgeErrors.minArgChars": ContextPruneConfig["purgeErrors"]["minArgChars"];
};

export type ScalarConfigInputs = Omit<ScalarConfigValues, "pruneOn"> & { pruneOn: string };
export type ScalarConfigKey = keyof ScalarConfigValues;
export type ScalarConfigValue = ScalarConfigInputs[ScalarConfigKey];
export type ScalarConfigKind = "boolean" | "enum" | "integer" | "fraction";

interface ScalarRules<Value> {
	kind: ScalarConfigKind;
	accepts(value: unknown): value is Value;
	load(value: unknown, fallback: Value): Value;
}
interface ScalarAccessor<Value> extends ScalarRules<Value> {
	read(config: ContextPruneConfig): Value;
	write(config: ContextPruneConfig, value: Value): ContextPruneConfig;
}
function scalar<Value>(
	read: ScalarAccessor<Value>["read"],
	write: ScalarAccessor<Value>["write"],
	rules: ScalarRules<Value>,
): ScalarAccessor<Value> {
	return { read, write, ...rules };
}

const booleanRules: ScalarRules<boolean> = {
	kind: "boolean",
	accepts: (value): value is boolean => typeof value === "boolean",
	load: booleanOrDefault,
};
const integerRules: ScalarRules<number> = {
	kind: "integer",
	accepts: (value): value is number => typeof value === "number" && Number.isInteger(value) && value >= 0,
	load: integerOrDefault,
};
const summaryLimitRules: ScalarRules<number> = {
	...integerRules,
	load: (value, fallback) =>
		typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : fallback,
};
const fractionRules: ScalarRules<number | null> = {
	kind: "fraction",
	accepts: (value): value is number | null =>
		value === null || (typeof value === "number" && Number.isFinite(value) && value > 0 && value <= 1),
	load: (value, fallback) => (value === null ? null : fractionOrDefault(value, fallback)),
};
function enumRules<Value extends string>(values: readonly Value[]): ScalarRules<Value> {
	const accepts = (value: unknown): value is Value =>
		typeof value === "string" && values.some((item) => item === value);
	return { kind: "enum", accepts, load: (value, fallback) => (accepts(value) ? value : fallback) };
}

const SCALAR_FIELDS: { [Key in ScalarConfigKey]: ScalarAccessor<ScalarConfigValues[Key]> } = {
	enabled: scalar((c) => c.enabled, (c, value) => ({ ...c, enabled: value }), booleanRules),
	showPruneStatusLine: scalar((c) => c.showPruneStatusLine, (c, value) => ({ ...c, showPruneStatusLine: value }), booleanRules),
	showOccStatusLine: scalar((c) => c.showOccStatusLine, (c, value) => ({ ...c, showOccStatusLine: value }), booleanRules),
	compactionSummaryMaxTokens: scalar(
		(c) => c.compactionSummaryMaxTokens,
		(c, value) => ({ ...c, compactionSummaryMaxTokens: value }),
		summaryLimitRules,
	),
	pruneOn: scalar((c) => c.pruneOn, (c, value) => ({ ...c, pruneOn: value }), enumRules(PRUNE_ON_VALUES)),
	summarizerThinking: scalar(
		(c) => c.summarizerThinking,
		(c, value) => ({ ...c, summarizerThinking: value }),
		enumRules(SUMMARIZER_THINKING_VALUES),
	),
	batchingMode: scalar((c) => c.batchingMode, (c, value) => ({ ...c, batchingMode: value }), enumRules(BATCHING_MODE_VALUES)),
	quietOversizedSkips: scalar((c) => c.quietOversizedSkips, (c, value) => ({ ...c, quietOversizedSkips: value }), booleanRules),
	minBatchChars: scalar((c) => c.minBatchChars, (c, value) => ({ ...c, minBatchChars: value }), integerRules),
	recoveryGraceTurns: scalar((c) => c.recoveryGraceTurns, (c, value) => ({ ...c, recoveryGraceTurns: value }), integerRules),
	summarizerIdleTimeoutMs: scalar(
		(c) => c.summarizerIdleTimeoutMs,
		(c, value) => ({ ...c, summarizerIdleTimeoutMs: value }),
		integerRules,
	),
	summarizerMaxTimeoutMs: scalar(
		(c) => c.summarizerMaxTimeoutMs,
		(c, value) => ({ ...c, summarizerMaxTimeoutMs: value }),
		integerRules,
	),
	autoBudgetThreshold: scalar((c) => c.autoBudgetThreshold, (c, value) => ({ ...c, autoBudgetThreshold: value }), fractionRules),
	dedupByContentHash: scalar((c) => c.dedupByContentHash, (c, value) => ({ ...c, dedupByContentHash: value }), booleanRules),
	"chainCompression.enabled": scalar(
		(c) => c.chainCompression.enabled,
		(c, value) => ({ ...c, chainCompression: { ...c.chainCompression, enabled: value } }),
		booleanRules,
	),
	"chainCompression.rollingWindow": scalar(
		(c) => c.chainCompression.rollingWindow,
		(c, value) => ({ ...c, chainCompression: { ...c.chainCompression, rollingWindow: value } }),
		integerRules,
	),
	"chainCompression.stripFinalAssistantThinking": scalar(
		(c) => c.chainCompression.stripFinalAssistantThinking,
		(c, value) => ({ ...c, chainCompression: { ...c.chainCompression, stripFinalAssistantThinking: value } }),
		booleanRules,
	),
	"chainCompression.fuseRangeSummary": scalar(
		(c) => c.chainCompression.fuseRangeSummary,
		(c, value) => ({ ...c, chainCompression: { ...c.chainCompression, fuseRangeSummary: value } }),
		booleanRules,
	),
	"purgeErrors.enabled": scalar(
		(c) => c.purgeErrors.enabled,
		(c, value) => ({ ...c, purgeErrors: { ...c.purgeErrors, enabled: value } }),
		booleanRules,
	),
	"purgeErrors.cooldownTurns": scalar(
		(c) => c.purgeErrors.cooldownTurns,
		(c, value) => ({ ...c, purgeErrors: { ...c.purgeErrors, cooldownTurns: value } }),
		integerRules,
	),
	"purgeErrors.minArgChars": scalar(
		(c) => c.purgeErrors.minArgChars,
		(c, value) => ({ ...c, purgeErrors: { ...c.purgeErrors, minArgChars: value } }),
		integerRules,
	),
};

export function scalarConfigKind(key: ScalarConfigKey): ScalarConfigKind {
	return SCALAR_FIELDS[key].kind;
}

export function isScalarConfigValue<Key extends ScalarConfigKey>(
	key: Key,
	value: unknown,
): value is ScalarConfigValues[Key] {
	return SCALAR_FIELDS[key].accepts(value);
}

export function readScalarConfig<Key extends ScalarConfigKey>(
	config: ContextPruneConfig,
	key: Key,
): ScalarConfigValues[Key] {
	return SCALAR_FIELDS[key].read(config);
}

export function applyScalarConfig<Key extends ScalarConfigKey>(
	config: ContextPruneConfig,
	key: Key,
	value: ScalarConfigInputs[NoInfer<Key>],
): ContextPruneConfig {
	if (key === "pruneOn" && typeof value === "string") {
		return { ...config, pruneOn: value as PruneOn };
	}
	const field = SCALAR_FIELDS[key];
	if (!field.accepts(value)) throw new Error(`invalid scalar setting value for ${key}`);
	return field.write(config, value);
}

export function loadScalar<Key extends ScalarConfigKey>(key: Key, value: unknown): ScalarConfigValues[Key] {
	const field = SCALAR_FIELDS[key];
	return field.load(value, field.read(DEFAULT_CONFIG));
}
