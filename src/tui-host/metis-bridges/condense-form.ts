import {
	SCALAR_ROWS,
	displayValue,
	parseScalar,
	rowDescription,
	writeScalar,
} from "../../condense/setting-fields.ts";
import { scalarConfigKind } from "../../condense/scalar-config.ts";
import type { ContextPruneConfig } from "../../condense/types.ts";
import type { NativeExtensionUIContext } from "../native-ui-context.ts";
import type { DecisionField, DecisionOpenPayload, DecisionReplyPayload } from "../protocol-types.ts";

export interface CondenseModelOption {
	id: string;
	provider: string;
	name?: string;
}

export interface CondenseFormApplyResult {
	applied: boolean;
	config: ContextPruneConfig;
	changedFields: string[];
	invalidFields: string[];
}

function parseListInput(raw: string): string[] {
	const trimmed = raw.trim();
	if (!trimmed || trimmed.toLowerCase() === "none" || trimmed === "(none)") return [];
	return trimmed
		.split(",")
		.map((part) => part.trim())
		.filter((part) => part.length > 0);
}

/** Builds a declarative `decision.open { kind: "form" }` payload from canonical Condense `SCALAR_ROWS`. */
export function buildCondenseSettingsFormPayload(
	config: ContextPruneConfig,
	availableModels: readonly CondenseModelOption[] = [],
): Omit<DecisionOpenPayload, "requestId"> {
	const toField = (row: (typeof SCALAR_ROWS)[number]): DecisionField => {
		const kind = scalarConfigKind(row.path);
		return {
			id: row.id,
			label: row.label,
			kind: kind === "boolean" ? "boolean" : "select",
			required: false,
			defaultValue: displayValue(row, config),
			placeholder: rowDescription(row, config),
			options: row.options.map((opt) => ({ id: opt.value, label: opt.label })),
		};
	};

	const modelIndex = SCALAR_ROWS.findIndex((r) => r.id === "pruneOn") + 1;
	const modelOptions = [
		{ id: "default", label: "default (active model)", description: "Use the currently active model" },
		...availableModels.map((m) => {
			const displayId = `${m.provider}/${m.id}`;
			return { id: displayId, label: displayId, description: m.name || displayId };
		}),
	];
	if (config.summarizerModel && !modelOptions.some((opt) => opt.id === config.summarizerModel)) {
		modelOptions.push({
			id: config.summarizerModel,
			label: config.summarizerModel,
			description: "Configured summarizer model",
		});
	}

	const fields: DecisionField[] = [
		...SCALAR_ROWS.slice(0, modelIndex).map(toField),
		{
			id: "summarizerModel",
			label: "Summarizer model",
			kind: "select",
			required: false,
			defaultValue: config.summarizerModel,
			placeholder: "Model used for summarizing tool outputs",
			options: modelOptions,
		},
		...SCALAR_ROWS.slice(modelIndex).map(toField),
		{
			id: "protectedTools",
			label: "Protected tools",
			kind: "text",
			required: false,
			defaultValue: config.protectedTools.join(", "),
			placeholder: "Comma-separated tool names (or 'none')",
		},
		{
			id: "protectedPaths",
			label: "Protected paths",
			kind: "text",
			required: false,
			defaultValue: config.protectedPaths.join(", "),
			placeholder: "Comma-separated globs (or 'none')",
		},
	];

	return {
		kind: "form",
		title: "Pruner Settings",
		message: "Configure Metis context pruning settings",
		fields,
		blockedKind: "input",
		cancellable: true,
	};
}

/** Validates and applies submitted form values to `ContextPruneConfig`. Fail-closed on cancel/timeout. */
export function applyCondenseFormReply(
	current: ContextPruneConfig,
	reply: DecisionReplyPayload | undefined,
): CondenseFormApplyResult {
	if (!reply || reply.cancelled || reply.timedOut || !reply.values || typeof reply.values !== "object") {
		return { applied: false, config: current, changedFields: [], invalidFields: [] };
	}

	let next = current;
	const changedFields: string[] = [];
	const invalidFields: string[] = [];

	for (const row of SCALAR_ROWS) {
		if (!Object.hasOwn(reply.values, row.id)) continue;
		const rawValue = reply.values[row.id];
		const rawStr = typeof rawValue === "boolean" || typeof rawValue === "number" ? String(rawValue) : rawValue;
		if (typeof rawStr !== "string") {
			invalidFields.push(row.id);
			continue;
		}
		const parsed = parseScalar(row, rawStr);
		if (parsed === undefined) {
			invalidFields.push(row.id);
			continue;
		}
		const before = displayValue(row, next);
		next = writeScalar(next, row, parsed);
		if (displayValue(row, next) !== before) changedFields.push(row.id);
	}

	if (Object.hasOwn(reply.values, "summarizerModel")) {
		const rawModel = reply.values.summarizerModel;
		if (typeof rawModel === "string" && rawModel.trim().length > 0) {
			const trimmed = rawModel.trim();
			if (trimmed !== next.summarizerModel) {
				next = { ...next, summarizerModel: trimmed };
				changedFields.push("summarizerModel");
			}
		} else {
			invalidFields.push("summarizerModel");
		}
	}

	for (const key of ["protectedTools", "protectedPaths"] as const) {
		if (!Object.hasOwn(reply.values, key)) continue;
		const rawList = reply.values[key];
		const parsed =
			typeof rawList === "string"
				? parseListInput(rawList)
				: Array.isArray(rawList) && rawList.every((x) => typeof x === "string")
					? rawList.map((x) => x.trim()).filter(Boolean)
					: undefined;
		if (!parsed) {
			invalidFields.push(key);
		} else if (JSON.stringify(parsed) !== JSON.stringify(next[key])) {
			next = { ...next, [key]: parsed };
			changedFields.push(key);
		}
	}

	return { applied: true, config: next, changedFields, invalidFields };
}

export async function openCondenseSettingsForm(
	ui: Pick<NativeExtensionUIContext, "openDecision" | "notify">,
	options: {
		config: ContextPruneConfig;
		availableModels?: readonly CondenseModelOption[];
		applyConfig: (config: ContextPruneConfig) => void;
		save: (config: ContextPruneConfig) => Promise<void>;
		refreshStatus?: (config: ContextPruneConfig) => void;
		signal?: AbortSignal;
	},
): Promise<CondenseFormApplyResult> {
	const payload = buildCondenseSettingsFormPayload(options.config, options.availableModels ?? []);
	const reply = await ui.openDecision(payload, { signal: options.signal, blockedKind: "input" });
	const applied = applyCondenseFormReply(options.config, reply);
	if (!applied.applied) return applied;
	if (applied.invalidFields.length > 0) {
		ui.notify(`Ignored invalid pruner fields: ${applied.invalidFields.join(", ")}`, "warning");
	}
	if (applied.changedFields.length > 0) {
		options.applyConfig(applied.config);
		await options.save(applied.config);
		options.refreshStatus?.(applied.config);
	}
	return applied;
}
