import {
	isMetisConfigTable,
	parseMetisConfig,
	patchMetisConfig,
	readMetisConfigText,
	type MetisConfig,
} from "../configuration/store.ts";
import type {
	PiAgentSessionLike,
	PiModelLike,
	PiModelRuntimeLike,
	PiModelScopeResolver,
	PiScopedModelEntry,
	PiSettingsManagerLike,
} from "./pi-runtime-types.ts";

const THINKING_LEVEL_SUFFIXES = new Set(["off", "minimal", "low", "medium", "high", "xhigh", "max"]);

export class UnsupportedControlOpError extends Error {
	readonly code = "UNSUPPORTED_MESSAGE" as const;
	constructor(op: string) {
		super(`Unsupported native-host control operation: "${op}"`);
		this.name = "UnsupportedControlOpError";
	}
}

export function stripSurroundingQuotes(raw: string): string {
	const t = raw.trim();
	if (t.length >= 2 && ((t.startsWith('"') && t.endsWith('"')) || (t.startsWith("'") && t.endsWith("'")))) {
		return t.slice(1, -1).trim();
	}
	return t;
}

export function extractOpParams(payload: unknown): Record<string, unknown> {
	const data = (payload ?? {}) as Record<string, unknown>;
	if (data.params && typeof data.params === "object") {
		return { ...data, ...(data.params as Record<string, unknown>) };
	}
	return data;
}

export function splitModelThinkingSuffix(pattern: string): { base: string; thinkingLevel?: string } {
	const idx = pattern.lastIndexOf(":");
	if (idx <= 0) return { base: pattern };
	const suffix = pattern.slice(idx + 1).trim();
	if (!THINKING_LEVEL_SUFFIXES.has(suffix)) return { base: pattern };
	return { base: pattern.slice(0, idx), thinkingLevel: suffix };
}

function globMatchesModel(value: string, pattern: string): boolean {
	if (!pattern.includes("*") && !pattern.includes("?")) {
		return value.toLowerCase() === pattern.toLowerCase();
	}
	const escaped = pattern.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
	return new RegExp(`^${escaped}$`, "i").test(value);
}

export function resolveModelScopeFallback(
	patterns: readonly string[],
	available: readonly PiModelLike[],
): PiScopedModelEntry[] {
	const resolved: PiScopedModelEntry[] = [];
	const seen = new Set<string>();
	for (const pattern of patterns) {
		const { base, thinkingLevel } = splitModelThinkingSuffix(pattern.trim());
		if (!base) continue;
		for (const model of available) {
			const ref = `${model.provider}/${model.id}`;
			if (seen.has(ref)) continue;
			if (globMatchesModel(ref, base) || globMatchesModel(model.id, base)) {
				seen.add(ref);
				resolved.push({ model, ...(thinkingLevel ? { thinkingLevel } : {}) });
			}
		}
	}
	return resolved;
}

export async function resolveAvailableModels(modelRuntime: PiModelRuntimeLike | undefined): Promise<readonly PiModelLike[]> {
	if (!modelRuntime) return [];
	await modelRuntime.ensureAllBuiltinsLoaded?.();
	if (typeof modelRuntime.getAvailable === "function") {
		try {
			return await modelRuntime.getAvailable();
		} catch {
			if (typeof modelRuntime.getAvailableSnapshot === "function") {
				return modelRuntime.getAvailableSnapshot();
			}
			return [];
		}
	}
	if (typeof modelRuntime.getAvailableSnapshot === "function") {
		return modelRuntime.getAvailableSnapshot();
	}
	if (typeof modelRuntime.getAllModels === "function") {
		return modelRuntime.getAllModels();
	}
	return [];
}

export function serializeModelChoice(m: PiModelLike, current?: { provider?: string; id?: string }) {
	const isCurrent = Boolean(current && current.provider === m.provider && current.id === m.id);
	return {
		provider: m.provider,
		modelId: m.id,
		displayName: m.name ?? m.id,
		...(m.label ? { label: m.label } : {}),
		...(typeof m.rank === "number" ? { rank: m.rank } : {}),
		...(typeof m.contextWindow === "number" ? { contextWindow: m.contextWindow } : {}),
		...(typeof m.reasoning === "boolean" ? { reasoning: m.reasoning } : {}),
		...(m.cost ? { cost: m.cost } : {}),
		...(typeof m.cost?.input === "number" ? { inputCostPerM: m.cost.input } : {}),
		...(typeof m.cost?.output === "number" ? { outputCostPerM: m.cost.output } : {}),
		isCurrent,
	};
}

interface HostSettingSpec {
	readonly key: string;
	readonly kind: "boolean" | "number" | "string";
	readonly read?: (sm: PiSettingsManagerLike) => unknown;
	readonly write: (sm: PiSettingsManagerLike, value: never) => void;
}

const HOST_SETTINGS_SPECS: readonly HostSettingSpec[] = [
	{ key: "compactionEnabled", kind: "boolean", read: (sm) => sm.getCompactionEnabled?.(), write: (sm, v: boolean) => sm.setCompactionEnabled?.(v) },
	{ key: "retryEnabled", kind: "boolean", read: (sm) => sm.getRetryEnabled?.(), write: (sm, v: boolean) => sm.setRetryEnabled?.(v) },
	{ key: "hideThinkingBlock", kind: "boolean", read: (sm) => sm.getHideThinkingBlock?.(), write: (sm, v: boolean) => sm.setHideThinkingBlock?.(v) },
	{ key: "showImages", kind: "boolean", read: (sm) => sm.getShowImages?.(), write: (sm, v: boolean) => sm.setShowImages?.(v) },
	{ key: "imageAutoResize", kind: "boolean", read: (sm) => sm.getImageAutoResize?.(), write: (sm, v: boolean) => sm.setImageAutoResize?.(v) },
	{ key: "blockImages", kind: "boolean", read: (sm) => sm.getBlockImages?.(), write: (sm, v: boolean) => sm.setBlockImages?.(v) },
	{
		key: "enableSkillCommands",
		kind: "boolean",
		read: (sm) => sm.getEnableSkillCommands?.(),
		write: (sm, v: boolean) => sm.setEnableSkillCommands?.(v),
	},
	{
		key: "fullscreenCopyOnSelect",
		kind: "boolean",
		read: (sm) => sm.getFullscreenCopyOnSelect?.(),
		write: (sm, v: boolean) => sm.setFullscreenCopyOnSelect?.(v),
	},
	{ key: "showHardwareCursor", kind: "boolean", write: (sm, v: boolean) => sm.setShowHardwareCursor?.(v) },
	{ key: "editorPaddingX", kind: "number", read: (sm) => sm.getEditorPaddingX?.(), write: (sm, v: number) => sm.setEditorPaddingX?.(v) },
	{
		key: "autocompleteMaxVisible",
		kind: "number",
		read: (sm) => sm.getAutocompleteMaxVisible?.(),
		write: (sm, v: number) => sm.setAutocompleteMaxVisible?.(v),
	},
	{ key: "doubleEscapeAction", kind: "string", read: (sm) => sm.getDoubleEscapeAction?.(), write: (sm, v: string) => sm.setDoubleEscapeAction?.(v) },
	{ key: "theme", kind: "string", read: (sm) => sm.getTheme?.(), write: (sm, v: string) => sm.setTheme?.(v) },
	{ key: "steeringMode", kind: "string", read: (sm) => sm.getSteeringMode?.(), write: (sm, v: string) => sm.setSteeringMode?.(v) },
	{ key: "followUpMode", kind: "string", read: (sm) => sm.getFollowUpMode?.(), write: (sm, v: string) => sm.setFollowUpMode?.(v) },
	{ key: "externalEditor", kind: "string", read: (sm) => sm.getExternalEditor?.(), write: (sm, v: string) => sm.setExternalEditor?.(v) },
	{
		key: "fullscreenScrollbar",
		kind: "string",
		read: (sm) => sm.getFullscreenScrollbar?.(),
		write: (sm, v: string) => sm.setFullscreenScrollbar?.(v),
	},
	{ key: "ui.thinkingMode", kind: "string", write: (sm, v: string) => sm.setHideThinkingBlock?.(v === "hidden") },
	{ key: "ui.scrollbar", kind: "string", write: (sm, v: string) => sm.setFullscreenScrollbar?.(v) },
];

const HOST_SETTINGS_BY_KEY = new Map<string, HostSettingSpec>(HOST_SETTINGS_SPECS.map((spec) => [spec.key, spec]));

const METIS_APPEARANCE_BOOL_SPECS: readonly (readonly [string, string, string, boolean?])[] = [
	["footer.details", "footer", "details"],
	["footer.showCache", "footer", "showCache"],
	["footer.showChanges", "footer", "showChanges"],
	["footer.showSpeed", "footer", "showSpeed"],
	["footer.showCost", "footer", "showCost"],
	["ui.toolsExpanded", "ui", "toolsExpanded"],
	["ui.reducedMotion", "working", "animation", true],
];
const METIS_APPEARANCE_BOOL_BY_KEY = new Map(METIS_APPEARANCE_BOOL_SPECS.map((s) => [s[0], s]));

function readMetisAppearanceOverlay(
	agentDir: string | undefined,
	out: Record<string, boolean | number | string>,
): void {
	if (!agentDir) return;
	let parsed: MetisConfig;
	try {
		const raw = readMetisConfigText(agentDir);
		if (raw === undefined) return;
		parsed = parseMetisConfig(raw);
	} catch {
		return;
	}
	const app = isMetisConfigTable(parsed.appearance) ? parsed.appearance : undefined;
	if (!app) return;
	for (const [key, section, field, invert] of METIS_APPEARANCE_BOOL_SPECS) {
		const tbl = isMetisConfigTable(app[section]) ? app[section] : undefined;
		if (tbl && typeof tbl[field] === "boolean") out[key] = invert ? !tbl[field] : tbl[field];
	}
	const thinking = isMetisConfigTable(app.thinking) ? app.thinking : undefined;
	if (thinking) {
		const streaming = typeof thinking.streaming === "string" ? thinking.streaming.trim().toLowerCase() : undefined;
		const completed = typeof thinking.completed === "string" ? thinking.completed.trim().toLowerCase() : undefined;
		if (completed === "full" || streaming === "full") {
			out["ui.thinkingMode"] = "expanded";
		} else if (streaming === "peek") {
			out["ui.thinkingMode"] = out.hideThinkingBlock === true ? "hidden" : "peek";
		} else if (streaming === "collapsed" || completed === "collapsed") {
			out["ui.thinkingMode"] = "hidden";
		}
	}
}

export function readHostSettings(
	sm: PiSettingsManagerLike,
	agentDir?: string,
): Record<string, boolean | number | string> {
	const out: Record<string, boolean | number | string> = {};
	const setIf = (key: string, val: unknown) => {
		if (
			typeof val === "boolean" ||
			typeof val === "string" ||
			(typeof val === "number" && Number.isFinite(val))
		) {
			out[key] = val;
		}
	};
	for (const spec of HOST_SETTINGS_SPECS) {
		if (spec.read) setIf(spec.key, spec.read(sm));
	}
	const explicitHwCursor = sm.getSettings?.()?.showHardwareCursor;
	if (typeof explicitHwCursor === "boolean") setIf("showHardwareCursor", explicitHwCursor);
	else if (process.env.PI_HARDWARE_CURSOR === "1" || (!sm.getSettings && sm.getShowHardwareCursor?.())) {
		setIf("showHardwareCursor", true);
	}
	if (Object.keys(out).length === 0 && sm.getSettings) {
		for (const [k, v] of Object.entries(sm.getSettings())) setIf(k, v);
	}
	readMetisAppearanceOverlay(agentDir, out);
	return out;
}

function buildMetisAppearancePatch(patch: Record<string, unknown>): MetisConfig | undefined {
	const appearance: Record<string, Record<string, unknown>> = {};
	const setNested = (section: string, field: string, value: unknown) => {
		appearance[section] ??= {};
		appearance[section][field] = value;
	};
	const setThinking = (streaming: string, completed: string) => {
		setNested("thinking", "streaming", streaming);
		setNested("thinking", "completed", completed);
	};
	for (const [key, val] of Object.entries(patch)) {
		const boolSpec = METIS_APPEARANCE_BOOL_BY_KEY.get(key);
		if (boolSpec && typeof val === "boolean") {
			setNested(boolSpec[1], boolSpec[2], boolSpec[3] ? !val : val);
		} else if (key === "ui.thinkingMode" && typeof val === "string") {
			if (val === "expanded") setThinking("full", "full");
			else if (val === "peek") setThinking("peek", "collapsed");
			else setThinking("collapsed", "collapsed");
		} else if (key === "hideThinkingBlock" && typeof val === "boolean" && patch["ui.thinkingMode"] === undefined) {
			setThinking(val ? "collapsed" : "full", val ? "collapsed" : "full");
		}
	}
	return Object.keys(appearance).length > 0 ? { appearance } : undefined;
}

export async function applyHostSettingsPatch(
	sm: PiSettingsManagerLike,
	patch: Record<string, unknown>,
	agentDir?: string,
): Promise<void> {
	for (const [key, val] of Object.entries(patch)) {
		const spec = HOST_SETTINGS_BY_KEY.get(key);
		if (spec) {
			if (typeof val === spec.kind) spec.write(sm, val as never);
		} else if (!key.startsWith("ui.") && !key.startsWith("footer.")) {
			sm.applyOverrides?.({ [key]: val });
		}
	}
	await sm.flush?.();
	if (agentDir) {
		const metisPatch = buildMetisAppearancePatch(patch);
		if (metisPatch) {
			patchMetisConfig(agentDir, metisPatch);
		}
	}
}

export interface ExtensionShortcutEntry {
	key: string;
	description: string;
	handler?: (ctx: unknown) => Promise<void> | void;
}

export function readExtensionShortcuts(
	session: PiAgentSessionLike,
	effectiveKeybindings: Record<string, string[]>,
): ExtensionShortcutEntry[] {
	let rawShortcuts: unknown;
	try {
		rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
	} catch {}
	const entries: Iterable<[string, unknown]> =
		rawShortcuts instanceof Map
			? Array.from(rawShortcuts.entries(), ([k, v]) => [String(k), v])
			: rawShortcuts && typeof rawShortcuts === "object"
				? Object.entries(rawShortcuts)
				: [];
	const out: ExtensionShortcutEntry[] = [];
	for (const [rawKey, val] of entries) {
		const key = rawKey.trim().toLowerCase();
		if (!key) continue;
		const rec = val && typeof val === "object" ? (val as { description?: unknown; handler?: unknown }) : undefined;
		const description = typeof rec?.description === "string" ? rec.description : "Extension shortcut";
		const handler = typeof rec?.handler === "function" ? (rec.handler as (ctx: unknown) => Promise<void> | void) : undefined;
		out.push({ key, description, ...(handler ? { handler } : {}) });
	}
	return out;
}

export interface ScopedModelsSnapshot {
	orderedEnabledRefs: string[];
	thinkingByRef: Map<string, string>;
}

export async function resolveActiveScopedModels(
	session: PiAgentSessionLike,
	available: readonly PiModelLike[],
	settingsManager: PiSettingsManagerLike,
	modelRuntime: PiModelRuntimeLike | undefined,
	resolveModelScope?: PiModelScopeResolver,
): Promise<{ hasScope: boolean; entries: readonly PiScopedModelEntry[] }> {
	const activeScoped = session.scopedModels ?? [];
	if (activeScoped.length > 0) return { hasScope: true, entries: activeScoped };
	const enabledPatterns = settingsManager.getEnabledModels?.();
	if (!enabledPatterns || enabledPatterns.length === 0) return { hasScope: false, entries: [] };
	if (resolveModelScope && modelRuntime) {
		const res = await resolveModelScope(enabledPatterns, modelRuntime);
		return { hasScope: true, entries: res.scopedModels };
	}
	return { hasScope: true, entries: resolveModelScopeFallback(enabledPatterns, available) };
}

export async function getScopedModelsResponse(
	session: PiAgentSessionLike,
	settingsManager: PiSettingsManagerLike,
	modelRuntime: PiModelRuntimeLike | undefined,
	resolveModelScope?: PiModelScopeResolver,
): Promise<{
	models: Array<{ provider: string; modelId: string; enabled: boolean; label?: string; rank?: number }>;
	snapshot: ScopedModelsSnapshot;
}> {
	const available = await resolveAvailableModels(modelRuntime);
	const { hasScope, entries } = await resolveActiveScopedModels(
		session,
		available,
		settingsManager,
		modelRuntime,
		resolveModelScope,
	);
	const availableByRef = new Map<string, PiModelLike>(available.map((m) => [`${m.provider}/${m.id}`, m]));
	const orderedEnabledRefs: string[] = [];
	const enabledSet = new Set<string>();
	const thinkingByRef = new Map<string, string>();
	if (hasScope) {
		for (const entry of entries) {
			const ref = `${entry.model.provider}/${entry.model.id}`;
			if (!availableByRef.has(ref) || enabledSet.has(ref)) continue;
			enabledSet.add(ref);
			orderedEnabledRefs.push(ref);
			if (entry.thinkingLevel) thinkingByRef.set(ref, entry.thinkingLevel);
		}
	} else {
		for (const m of available) {
			const ref = `${m.provider}/${m.id}`;
			enabledSet.add(ref);
			orderedEnabledRefs.push(ref);
		}
	}
	const orderedModels = hasScope
		? [
				...orderedEnabledRefs.map((ref) => availableByRef.get(ref)!),
				...available.filter((m) => !enabledSet.has(`${m.provider}/${m.id}`)),
			]
		: available;
	return {
		models: orderedModels.map((m) => ({
			provider: m.provider,
			modelId: m.id,
			...(m.label ? { label: m.label } : {}),
			...(typeof m.rank === "number" ? { rank: m.rank } : {}),
			enabled: enabledSet.has(`${m.provider}/${m.id}`),
		})),
		snapshot: { orderedEnabledRefs: [...orderedEnabledRefs], thinkingByRef },
	};
}

export async function applyScopedModelsUpdate(
	session: PiAgentSessionLike,
	rawModelsParam: unknown,
	lastScopedSnapshot: ScopedModelsSnapshot | undefined,
	settingsManager: PiSettingsManagerLike,
	modelRuntime: PiModelRuntimeLike | undefined,
	resolveModelScope?: PiModelScopeResolver,
): Promise<{ response: { models: string[]; unchanged?: true }; snapshot: ScopedModelsSnapshot }> {
	const rawModels = Array.isArray(rawModelsParam)
		? rawModelsParam.filter((m): m is string => typeof m === "string" && m.trim().length > 0)
		: [];
	const available = await resolveAvailableModels(modelRuntime);
	const modelByRef = new Map<string, PiModelLike>();
	const modelById = new Map<string, PiModelLike>();
	for (const m of available) {
		modelByRef.set(`${m.provider}/${m.id}`, m);
		if (!modelById.has(m.id)) modelById.set(m.id, m);
	}
	const nextRefs = new Set<string>();
	const explicitThinking = new Map<string, string>();
	const orderedTargets: Array<{ ref: string; model?: PiModelLike; raw: string }> = [];
	for (const raw of rawModels) {
		const { base, thinkingLevel } = splitModelThinkingSuffix(raw.trim());
		const model = modelByRef.get(base) ?? modelById.get(base);
		const ref = model ? `${model.provider}/${model.id}` : base;
		if (nextRefs.has(ref)) continue;
		nextRefs.add(ref);
		if (thinkingLevel) explicitThinking.set(ref, thinkingLevel);
		orderedTargets.push({ ref, model, raw: raw.trim() });
	}
	const nextOrderedRefs = orderedTargets.map((item) => item.ref);
	const sameOrderAndThinking =
		lastScopedSnapshot !== undefined &&
		nextOrderedRefs.length === lastScopedSnapshot.orderedEnabledRefs.length &&
		nextOrderedRefs.every((ref, idx) => ref === lastScopedSnapshot.orderedEnabledRefs[idx]) &&
		[...explicitThinking.entries()].every(([ref, lvl]) => lastScopedSnapshot.thinkingByRef.get(ref) === lvl);
	if (sameOrderAndThinking && lastScopedSnapshot) {
		return { response: { models: rawModels, unchanged: true }, snapshot: lastScopedSnapshot };
	}
	const thinkingByRef = new Map<string, string>(lastScopedSnapshot?.thinkingByRef);
	if (thinkingByRef.size === 0) {
		const active = await resolveActiveScopedModels(
			session,
			available,
			settingsManager,
			modelRuntime,
			resolveModelScope,
		);
		for (const entry of active.entries) {
			if (entry.thinkingLevel) {
				thinkingByRef.set(`${entry.model.provider}/${entry.model.id}`, entry.thinkingLevel);
			}
		}
	}
	const persistedPatterns: string[] = [];
	const nextScoped: PiScopedModelEntry[] = [];
	const nextThinkingByRef = new Map<string, string>();
	for (const item of orderedTargets) {
		const thinking = explicitThinking.get(item.ref) ?? thinkingByRef.get(item.ref);
		if (thinking) nextThinkingByRef.set(item.ref, thinking);
		persistedPatterns.push(thinking ? `${item.ref}:${thinking}` : item.ref);
		if (item.model) {
			nextScoped.push({ model: item.model, ...(thinking ? { thinkingLevel: thinking } : {}) });
		}
	}
	const allInDefaultOrder =
		available.length > 0 &&
		nextOrderedRefs.length === available.length &&
		available.every((m, idx) => nextOrderedRefs[idx] === `${m.provider}/${m.id}`) &&
		nextThinkingByRef.size === 0;
	const storedPatterns = persistedPatterns.length === 0 || allInDefaultOrder ? undefined : persistedPatterns;
	settingsManager.setEnabledModels?.(storedPatterns);
	await settingsManager.flush?.();
	if (session.setScopedModels) {
		session.setScopedModels(storedPatterns ? nextScoped : []);
	}
	return {
		response: { models: storedPatterns ?? [] },
		snapshot: {
			orderedEnabledRefs: storedPatterns ? nextOrderedRefs : available.map((m) => `${m.provider}/${m.id}`),
			thinkingByRef: nextThinkingByRef,
		},
	};
}

export function enrichSessionStatsByModel(session: PiAgentSessionLike, rawStats: unknown): unknown {
	if (!rawStats || typeof rawStats !== "object") return rawStats;
	const base = { ...(rawStats as Record<string, unknown>) };
	const rawSm = session.sessionManager as {
		isHotTailOnly?: () => boolean;
		getEntries?: () => unknown[];
		getEntriesMetadata?: () => unknown[];
	};
	if (Array.isArray(base.byModel) || rawSm.isHotTailOnly?.()) {
		return base;
	}
	const entries = rawSm.getEntriesMetadata?.() ?? rawSm.getEntries?.() ?? [];
	const byModelMap = new Map<
		string,
		{ model: string; input: number; output: number; cacheRead: number; cacheWrite: number; cost: number }
	>();
	for (const rawEntry of entries) {
		const rec = rawEntry as { type?: unknown; message?: Record<string, unknown> };
		if (rec?.type !== "message" || rec.message?.role !== "assistant") continue;
		const usage = rec.message.usage as
			| {
					input?: unknown;
					output?: unknown;
					cacheRead?: unknown;
					cacheWrite?: unknown;
					cost?: { total?: unknown };
			  }
			| undefined;
		if (!usage || typeof usage !== "object") continue;
		const modelName =
			(typeof rec.message.responseModel === "string" && rec.message.responseModel) ||
			(typeof rec.message.model === "string" && rec.message.model) ||
			session.model?.id ||
			"unknown";
		const cur = byModelMap.get(modelName) ?? {
			model: modelName,
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			cost: 0,
		};
		if (typeof usage.input === "number") cur.input += usage.input;
		if (typeof usage.output === "number") cur.output += usage.output;
		if (typeof usage.cacheRead === "number") cur.cacheRead += usage.cacheRead;
		if (typeof usage.cacheWrite === "number") cur.cacheWrite += usage.cacheWrite;
		if (typeof usage.cost?.total === "number") cur.cost += usage.cost.total;
		byModelMap.set(modelName, cur);
	}
	if (byModelMap.size > 0) {
		base.byModel = [...byModelMap.values()];
	}
	return base;
}
