import {
	InteractionOutcomeTracker,
	type InteractionOutcome,
	type OutcomeVerdict,
} from "../../appearance/activity/interaction-outcome.ts";
import { UiMetrics, type ActivityPhase, type InteractionSnapshot } from "../../appearance/activity/ui-metrics.ts";
import { UsageLedger, sanitizeUsage, usageKeyOf, type RawUsage, type UsageRecord } from "../../appearance/activity/usage-ledger.ts";
import { isCondenseContextUsage, METIS_EVENTS, type CondenseContextUsage } from "../../collaboration.ts";
import { openAISafetyNotice, type OpenAISafetyMessage } from "../../openai-safety.ts";
import type { MetisBridge, MetisBridgeHost } from "./types.ts";

export const APPEARANCE_BRIDGE_ID = "appearance";
export const APPEARANCE_TELEMETRY_STATUS_KEY = "metis:telemetry";
export const APPEARANCE_SUMMARY_STATUS_KEY = "codex-summary";

const MAX_RETAINED_TOOL_META = 128;

export interface RoutedModelTelemetry {
	id: string;
	name?: string;
	provider?: string;
	responseModel?: string;
	thinkingLevel?: string;
	contextWindow?: number;
}

export interface ContextUsageTelemetry {
	tokens: number | null;
	contextWindow: number;
	percent: number | null;
	source?: "host" | "condense-estimate" | "previous-request";
}

export interface OutputThroughputTelemetry {
	outputTokens: number;
	durationMs: number;
	tokensPerSecond: number;
}

export interface ToolCallMetadataTelemetry {
	toolCallId: string;
	parentToolCallId?: string;
	toolName: string;
	source?: string;
	isCodemode: boolean;
	argsSummary?: string;
	startedAt: number;
	finishedAt?: number;
	durationMs?: number;
	isError?: boolean;
}

export interface InteractionSummaryTelemetry {
	outcome: InteractionOutcome;
	evidence: OutcomeVerdict["evidence"];
	reason: string;
	attempt: number;
	toolErrorsObserved: number;
	elapsedMs: number;
	thinkingMs: number;
	usage: InteractionSnapshot["usage"];
	replyEndedAt: number;
	formattedLine: string;
}

export interface AppearanceTelemetrySnapshot {
	revision: number;
	appearanceVersion?: string;
	sessionId?: string;
	cwd?: string;
	model?: RoutedModelTelemetry;
	contextUsage?: ContextUsageTelemetry;
	sessionUsage?: UsageRecord;
	cacheLastPct?: number | null;
	throughput?: OutputThroughputTelemetry;
	activity: InteractionSnapshot;
	activeTools: ToolCallMetadataTelemetry[];
	recentTools: ToolCallMetadataTelemetry[];
	lastSafetyNotice?: string;
	lastSummary?: InteractionSummaryTelemetry;
}

export interface AppearanceEventBusLike {
	on(channel: string, handler: (data: unknown) => void): () => void;
}

export interface AppearanceSessionContextLike {
	appearanceVersion?: string;
	sessionId?: string;
	cwd?: string;
	model?: {
		id?: unknown;
		name?: unknown;
		provider?: unknown;
		contextWindow?: unknown;
	};
	thinkingLevel?: unknown;
	getContextUsage?: () => unknown;
	getSessionEntries?: () => unknown[];
	getToolSource?: (toolName: string) => string | undefined;
}

export interface AppearanceBridgeOptions {
	now?: () => number;
	wall?: () => number;
	tickMs?: number;
	onTelemetry?: (snapshot: AppearanceTelemetrySnapshot) => void;
}

function finitePositive(value: unknown): number | undefined {
	return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : undefined;
}

function finiteNonNegative(value: unknown): number | undefined {
	return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function nonEmptyString(value: unknown): string | undefined {
	return typeof value === "string" && value.length > 0 ? value : undefined;
}

function formatDurationCompact(ms: number): string {
	const totalSeconds = Math.max(0, Math.floor(ms / 1000));
	if (totalSeconds < 60) return `${totalSeconds}s`;
	const minutes = Math.floor(totalSeconds / 60);
	const seconds = totalSeconds % 60;
	if (minutes < 60) return seconds > 0 ? `${minutes}m ${seconds}s` : `${minutes}m`;
	const hours = Math.floor(minutes / 60);
	const remMin = minutes % 60;
	return remMin > 0 ? `${hours}h ${remMin}m` : `${hours}h`;
}

function formatSummaryLine(snapshot: InteractionSnapshot, outcome: InteractionOutcome): string {
	const verb =
		outcome === "failed"
			? "Failed"
			: outcome === "interrupted"
				? "Interrupted"
				: outcome === "incomplete"
					? "Incomplete"
					: "Worked";
	const parts = [`${verb} for ${formatDurationCompact(snapshot.elapsedMs)}`];
	if (snapshot.thinkingMs >= 1000) {
		parts.push(`thought ${formatDurationCompact(snapshot.thinkingMs)}`);
	}
	const uncached = snapshot.usage.input + snapshot.usage.output;
	if (uncached > 0) {
		parts.push(`${uncached.toLocaleString("en-US")} tok`);
	}
	return parts.join(" · ");
}

function summarizeArgs(args: unknown): string | undefined {
	if (!args || typeof args !== "object") return undefined;
	const rec = args as Record<string, unknown>;
	const candidate = rec.path ?? rec.cmd ?? rec.command ?? rec.pattern ?? rec.query ?? rec.action;
	if (typeof candidate !== "string" || candidate.length === 0) return undefined;
	return candidate.length > 120 ? `${candidate.slice(0, 119)}…` : candidate;
}

function toModelTelemetry(raw: AppearanceSessionContextLike["model"], thinkingLevel: unknown): RoutedModelTelemetry | undefined {
	if (!raw || typeof raw !== "object") return undefined;
	const id = nonEmptyString(raw.id);
	if (!id) return undefined;
	const name = nonEmptyString(raw.name);
	const provider = nonEmptyString(raw.provider);
	const contextWindow = finitePositive(raw.contextWindow);
	const level = nonEmptyString(thinkingLevel);
	return {
		id,
		...(name ? { name } : {}),
		...(provider ? { provider } : {}),
		...(contextWindow !== undefined ? { contextWindow } : {}),
		...(level ? { thinkingLevel: level } : {}),
	};
}

function toContextUsage(raw: unknown): ContextUsageTelemetry | undefined {
	if (!raw || typeof raw !== "object") return undefined;
	const rec = raw as Record<string, unknown>;
	const contextWindow = finitePositive(rec.contextWindow);
	if (contextWindow === undefined) return undefined;
	const tokens = finiteNonNegative(rec.tokens) ?? null;
	const percent = finiteNonNegative(rec.percent) ?? (tokens !== null ? (tokens / contextWindow) * 100 : null);
	return { tokens, contextWindow, percent, source: "host" };
}

/**
 * Pure-data Appearance & Activity telemetry bridge for `mode: "native-ui"`.
 * Emits footer telemetry, working phase, interaction summaries, safety notices, and tool/codemode
 * metadata WITHOUT importing `@earendil-works/pi-tui` or installing ANY prototype monkey-patches.
 */
export class AppearanceMetricsBridge implements MetisBridge {
	readonly id = APPEARANCE_BRIDGE_ID;

	private readonly now: () => number;
	private readonly wall: () => number;
	private readonly onTelemetryCallback?: (snapshot: AppearanceTelemetrySnapshot) => void;
	private readonly ledger = new UsageLedger();
	private readonly outcome = new InteractionOutcomeTracker();
	private readonly metrics: UiMetrics;

	private host: MetisBridgeHost | undefined;
	private context: AppearanceSessionContextLike | undefined;
	private stopCondenseListener: (() => void) | undefined;
	private revision = 0;
	private condenseTokens: number | undefined;
	private routedResponseModel: string | undefined;
	private turnStartedAt: number | undefined;
	private throughput: OutputThroughputTelemetry | undefined;
	private pendingSafetyNotice: string | undefined;
	private lastSafetyNotice: string | undefined;
	private replyEndedAt: number | undefined;
	private lastSummary: InteractionSummaryTelemetry | undefined;
	private readonly activeToolMeta = new Map<string, ToolCallMetadataTelemetry>();
	private readonly recentToolMeta: ToolCallMetadataTelemetry[] = [];

	constructor(options: AppearanceBridgeOptions = {}) {
		this.now = options.now ?? (() => performance.now());
		this.wall = options.wall ?? (() => Date.now());
		this.onTelemetryCallback = options.onTelemetry;
		this.metrics = new UiMetrics(
			{ now: this.now, wall: this.wall, tickMs: options.tickMs },
			{
				onTick: (snapshot) => {
					this.emitWorking(snapshot);
					this.publishTelemetry();
				},
				onSettled: (snapshot) => {
					this.handleInteractionSettled(snapshot);
				},
			},
		);
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
	}

	bindExtensionEvents(events: AppearanceEventBusLike | undefined): () => void {
		this.stopCondenseListener?.();
		this.stopCondenseListener = undefined;
		if (!events) return () => {};
		this.stopCondenseListener = events.on(METIS_EVENTS.condenseContextUsage, (value) => {
			if (isCondenseContextUsage(value)) {
				this.applyCondenseContextUsage(value);
			}
		});
		return () => {
			this.stopCondenseListener?.();
			this.stopCondenseListener = undefined;
		};
	}

	onSessionStart(ctx: AppearanceSessionContextLike): void {
		this.resetEphemeralState();
		this.context = ctx;
		const entries = ctx.getSessionEntries?.();
		if (Array.isArray(entries)) {
			this.ledger.rebuild(entries);
		}
		this.publishTelemetry();
	}

	onModelSelect(model?: AppearanceSessionContextLike["model"], thinkingLevel?: unknown): void {
		if (this.context) {
			if (model !== undefined) this.context = { ...this.context, model };
			if (thinkingLevel !== undefined) this.context = { ...this.context, thinkingLevel };
		}
		this.condenseTokens = undefined;
		this.routedResponseModel = undefined;
		this.throughput = undefined;
		this.publishTelemetry();
	}

	onSessionStructureChange(entries?: unknown[]): void {
		this.condenseTokens = undefined;
		this.throughput = undefined;
		const source = entries ?? this.context?.getSessionEntries?.();
		if (Array.isArray(source)) this.ledger.rebuild(source);
		this.publishTelemetry();
	}

	applyCondenseContextUsage(usage: CondenseContextUsage): boolean {
		if (!this.context?.sessionId || this.context.sessionId !== usage.sessionId) {
			return false;
		}
		this.condenseTokens = usage.tokens ?? undefined;
		this.publishTelemetry();
		return true;
	}

	onAgentStart(): void {
		this.pendingSafetyNotice = undefined;
		if (!this.metrics.active) {
			this.outcome.reset();
			this.replyEndedAt = undefined;
			this.host?.setStatus(APPEARANCE_SUMMARY_STATUS_KEY, undefined);
		}
		this.metrics.agentStart();
		this.emitWorking(this.metrics.snapshot());
		this.publishTelemetry();
	}

	onTurnStart(): void {
		this.turnStartedAt = this.now();
	}

	onMessageStart(message: Record<string, unknown> | undefined): void {
		const role = nonEmptyString(message?.role);
		if (role === "user") this.metrics.uiPromptEnd();
		if (role) this.outcome.messageStart(role);
	}

	onMessageUpdate(event: {
		message?: Record<string, unknown>;
		assistantMessageEvent?: {
			type?: string;
			contentIndex?: number;
			toolCall?: { name?: unknown };
			partial?: { content?: Array<Record<string, unknown>> };
		};
	}): void {
		const message = event.message;
		const role = nonEmptyString(message?.role);
		const stream = event.assistantMessageEvent;
		const eventType = nonEmptyString(stream?.type);
		if (role === "assistant" && eventType) {
			switch (eventType) {
				case "thinking_start":
				case "thinking_delta":
					this.metrics.thinkingStart();
					break;
				case "thinking_end":
					this.metrics.thinkingEnd();
					break;
				case "text_start":
				case "text_delta":
				case "text_end":
					this.metrics.thinkingEnd();
					this.metrics.setPhase("working");
					break;
				case "toolcall_start":
				case "toolcall_delta":
				case "toolcall_end": {
					this.metrics.thinkingEnd();
					const block =
						typeof stream?.contentIndex === "number" ? stream.partial?.content?.[stream.contentIndex] : undefined;
					const toolName =
						nonEmptyString(stream?.toolCall?.name) ?? nonEmptyString(block?.name);
					if (toolName === "write") this.metrics.writeStreaming();
					else this.metrics.setPhase("working");
					break;
				}
				default:
					break;
			}
		}
		if (role === "assistant" && this.outcome.attemptCount > 0) {
			const usage = message?.usage as RawUsage | undefined;
			if (usage && typeof usage === "object") {
				this.metrics.previewUsage(this.outcome.attemptCount, sanitizeUsage(usage));
			}
		}
	}

	onMessageEnd(message: Record<string, unknown> | undefined): void {
		this.metrics.thinkingEnd();
		if (!message) return;
		const role = nonEmptyString(message.role);
		const stopReason = nonEmptyString(message.stopReason);
		if (role === "assistant" && stopReason && stopReason !== "toolUse") {
			this.replyEndedAt = this.wall();
		}
		if (stopReason) this.outcome.terminalStop(stopReason);
		if (role !== "assistant") return;

		const responseModel = nonEmptyString(message.responseModel);
		if (responseModel) this.routedResponseModel = responseModel;

		const usage = message.usage as RawUsage | undefined;
		if (usage && typeof usage === "object") {
			const identified = usageKeyOf(message);
			const key = identified?.key ?? `u-${this.wall()}-${this.revision}`;
			const sanitized = sanitizeUsage(usage);
			this.metrics.recordUsage(key, sanitized, identified ? identified.identified : false);
			this.ledger.confirm(key, usage);

			// Pure event-driven throughput estimate without AssistantMessageEventStream prototype hook.
			const explicitDuration = finitePositive(message.durationMs);
			const elapsed = explicitDuration ?? (this.turnStartedAt !== undefined ? this.now() - this.turnStartedAt : undefined);
			const outputTokens = sanitized.output;
			if (outputTokens !== undefined && outputTokens > 0 && elapsed !== undefined && elapsed > 0) {
				const tps = outputTokens / (elapsed / 1000);
				if (Number.isFinite(tps) && tps > 0) {
					this.throughput = { outputTokens, durationMs: elapsed, tokensPerSecond: tps };
				}
			}
		}
		this.turnStartedAt = undefined;
		this.metrics.clearPreviewUsage(this.outcome.attemptCount);
		this.publishTelemetry();
	}

	onToolExecutionStart(event: {
		toolCallId: string;
		parentToolCallId?: string;
		toolName: string;
		args?: unknown;
		source?: string;
	}): void {
		const source = event.source ?? this.context?.getToolSource?.(event.toolName);
		const meta: ToolCallMetadataTelemetry = {
			toolCallId: event.toolCallId,
			...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
			toolName: event.toolName,
			...(source ? { source } : {}),
			isCodemode: event.toolName === "codemode" || Boolean(event.parentToolCallId),
			...(summarizeArgs(event.args) ? { argsSummary: summarizeArgs(event.args) } : {}),
			startedAt: this.wall(),
		};
		this.activeToolMeta.set(event.toolCallId, meta);
		this.metrics.toolStart(event.toolCallId, event.toolName);
		if (event.toolName === "write") this.metrics.writeStreaming();
		this.emitWorking(this.metrics.snapshot());
		this.publishTelemetry();
	}

	onToolExecutionEnd(event: { toolCallId: string; toolName: string; isError?: boolean }): void {
		if (event.isError === true) this.outcome.toolError();
		const active = this.activeToolMeta.get(event.toolCallId);
		const finishedAt = this.wall();
		if (active) {
			this.activeToolMeta.delete(event.toolCallId);
			active.finishedAt = finishedAt;
			active.durationMs = Math.max(0, finishedAt - active.startedAt);
			active.isError = Boolean(event.isError);
			this.recentToolMeta.push(active);
			if (this.recentToolMeta.length > MAX_RETAINED_TOOL_META) {
				this.recentToolMeta.shift();
			}
		}
		this.metrics.toolEnd(event.toolCallId);
		this.emitWorking(this.metrics.snapshot());
		this.publishTelemetry();
	}

	onUiPromptStart(): void {
		this.metrics.uiPromptStart();
		this.emitWorking(this.metrics.snapshot());
		this.publishTelemetry();
	}

	onUiPromptEnd(): void {
		this.metrics.uiPromptEnd();
		this.emitWorking(this.metrics.snapshot());
		this.publishTelemetry();
	}

	onAgentEnd(messages: readonly (OpenAISafetyMessage & { role?: string })[] = []): void {
		const lastAssistant = [...messages].reverse().find((m) => m.role === "assistant");
		this.pendingSafetyNotice = openAISafetyNotice(lastAssistant);
		this.metrics.agentEnd();
		this.publishTelemetry();
	}

	onAgentSettled(event: { aborted?: boolean } = {}): void {
		const notice = this.pendingSafetyNotice;
		this.pendingSafetyNotice = undefined;
		this.metrics.agentSettled();
		if (notice && !event.aborted) {
			this.lastSafetyNotice = notice;
			this.host?.notify("error", notice);
		}
		this.publishTelemetry();
	}

	getToolMetadata(toolCallId: string): ToolCallMetadataTelemetry | undefined {
		const active = this.activeToolMeta.get(toolCallId);
		if (active) return { ...active };
		for (let i = this.recentToolMeta.length - 1; i >= 0; i--) {
			if (this.recentToolMeta[i]!.toolCallId === toolCallId) {
				return { ...this.recentToolMeta[i]! };
			}
		}
		return undefined;
	}

	getSnapshot(): AppearanceTelemetrySnapshot {
		const baseModel = toModelTelemetry(this.context?.model, this.context?.thinkingLevel);
		const model =
			baseModel && this.routedResponseModel
				? { ...baseModel, responseModel: this.routedResponseModel }
				: baseModel;
		const baseContext = toContextUsage(this.context?.getContextUsage?.());
		const contextUsage: ContextUsageTelemetry | undefined =
			baseContext && this.condenseTokens !== undefined
				? {
						...baseContext,
						tokens: this.condenseTokens,
						percent: (this.condenseTokens / baseContext.contextWindow) * 100,
						source: "condense-estimate",
					}
				: baseContext;
		const totals = this.ledger.totals();
		const hasLedger = totals.input > 0 || totals.output > 0 || totals.cacheRead > 0 || totals.cacheWrite > 0;
		const cacheLastPct = this.ledger.cacheRateLast();
		return {
			revision: this.revision,
			...(this.context?.appearanceVersion ? { appearanceVersion: this.context.appearanceVersion } : {}),
			...(this.context?.sessionId ? { sessionId: this.context.sessionId } : {}),
			...(this.context?.cwd ? { cwd: this.context.cwd } : {}),
			...(model ? { model } : {}),
			...(contextUsage ? { contextUsage } : {}),
			...(hasLedger ? { sessionUsage: totals } : {}),
			...(cacheLastPct !== undefined ? { cacheLastPct } : {}),
			...(this.throughput ? { throughput: { ...this.throughput } } : {}),
			activity: this.metrics.snapshot(),
			activeTools: [...this.activeToolMeta.values()].map((item) => ({ ...item })),
			recentTools: this.recentToolMeta.slice(-16).map((item) => ({ ...item })),
			...(this.lastSafetyNotice ? { lastSafetyNotice: this.lastSafetyNotice } : {}),
			...(this.lastSummary ? { lastSummary: { ...this.lastSummary } } : {}),
		};
	}

	onSessionTransition(_reason: string): void {
		this.resetEphemeralState();
		this.host?.setWorking(false);
		this.host?.setStatus(APPEARANCE_TELEMETRY_STATUS_KEY, undefined);
		this.host?.setStatus(APPEARANCE_SUMMARY_STATUS_KEY, undefined);
	}

	dispose(_reason: string): void {
		this.stopCondenseListener?.();
		this.stopCondenseListener = undefined;
		this.resetEphemeralState();
		this.context = undefined;
		this.host = undefined;
	}

	private handleInteractionSettled(snapshot: InteractionSnapshot): void {
		this.host?.setWorking(false);
		const verdict = this.outcome.freeze();
		const replyEndedAt = this.replyEndedAt ?? this.wall();
		const formattedLine = formatSummaryLine(snapshot, verdict.outcome);
		this.lastSummary = {
			outcome: verdict.outcome,
			evidence: verdict.evidence,
			reason: verdict.reason,
			attempt: verdict.attempt,
			toolErrorsObserved: verdict.toolErrorsObserved,
			elapsedMs: snapshot.elapsedMs,
			thinkingMs: snapshot.thinkingMs,
			usage: snapshot.usage,
			replyEndedAt,
			formattedLine,
		};
		this.host?.setStatus(APPEARANCE_SUMMARY_STATUS_KEY, formattedLine);
	}

	private emitWorking(snapshot: InteractionSnapshot): void {
		if (!this.host) return;
		if (!snapshot.active) {
			this.host.setWorking(false);
			return;
		}
		const phaseText: Record<ActivityPhase, string> = {
			idle: "Working",
			working: "Working",
			thinking: "Thinking",
			writing: "Writing",
			"waiting-for-input": "Waiting for input",
		};
		const toolSuffix = snapshot.tools
			? ` · ${snapshot.tools.first}${snapshot.tools.count > 1 ? ` +${snapshot.tools.count - 1}` : ""}`
			: "";
		this.host.setWorking(true, `${phaseText[snapshot.phase]}${toolSuffix}`);
	}

	private publishTelemetry(): void {
		this.revision += 1;
		const snapshot = this.getSnapshot();
		this.host?.setStatus(APPEARANCE_TELEMETRY_STATUS_KEY, JSON.stringify(snapshot));
		this.onTelemetryCallback?.(snapshot);
	}

	private resetEphemeralState(): void {
		this.metrics.reset();
		this.outcome.reset();
		this.ledger.reset();
		this.activeToolMeta.clear();
		this.recentToolMeta.length = 0;
		this.condenseTokens = undefined;
		this.routedResponseModel = undefined;
		this.turnStartedAt = undefined;
		this.throughput = undefined;
		this.pendingSafetyNotice = undefined;
		this.lastSafetyNotice = undefined;
		this.replyEndedAt = undefined;
		this.lastSummary = undefined;
	}
}
