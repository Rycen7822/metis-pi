import { randomUUID } from "node:crypto";
import {
	activeAgents,
	cleanLabel,
	describeAgentActivity,
	isActiveAgent,
	type WidgetAgent,
} from "../../subagents/host/agent-summary.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, ManagedViewSlot, asPayloadRecord, truncateUtf8 } from "./bridge-helpers.ts";
import type { BridgeActionContext, MetisBridge, MetisBridgeHost } from "./types.ts";

export const SUBAGENTS_BRIDGE_ID = "subagents";
export const SUBAGENTS_VIEW_ID = "agents";
export const SUBAGENTS_WIDGET_KEY = "metis-subagents";
export const SUBAGENTS_RECOVERY_STATUS_KEY = "metis-subagent-recovery";

const MAX_STREAMED_VIEW_ENTRIES = 200;
const MAX_STREAMED_VIEW_BYTES = 64 * 1024;
const MAX_SINGLE_ENTRY_BYTES = 12 * 1024;

function summarizeMessageBody(msg: Record<string, unknown>): string {
	const parts: string[] = [];
	if (typeof msg.content === "string" && msg.content) {
		parts.push(msg.content);
	} else if (Array.isArray(msg.content)) {
		for (const block of msg.content) {
			if (!block || typeof block !== "object") continue;
			const rec = block as Record<string, unknown>;
			if (typeof rec.text === "string" && rec.text) parts.push(rec.text);
			else if (typeof rec.thinking === "string" && rec.thinking) parts.push(rec.thinking);
			else if (typeof rec.name === "string" && rec.name) parts.push(`[tool: ${rec.name}]`);
		}
	}
	if (typeof msg.errorMessage === "string" && msg.errorMessage) parts.push(`error: ${msg.errorMessage}`);
	return parts.join("\n");
}

interface ClampedInspectionEntry {
	value: unknown;
	bytes: number;
	truncated: boolean;
}

const clampedInspectionCache = new WeakMap<object, ClampedInspectionEntry>();

function clampInspectionEntry(entry: unknown, maxBytes: number): ClampedInspectionEntry {
	const useCache = maxBytes === MAX_SINGLE_ENTRY_BYTES && entry !== null && typeof entry === "object";
	if (useCache) {
		const cached = clampedInspectionCache.get(entry);
		if (cached !== undefined) return cached;
	}

	const rawJson = JSON.stringify(entry) ?? "null";
	const rawBytes = Buffer.byteLength(rawJson, "utf8");
	if (rawBytes <= maxBytes) {
		const res: ClampedInspectionEntry = { value: entry, bytes: rawBytes, truncated: false };
		if (useCache) clampedInspectionCache.set(entry, res);
		return res;
	}

	const textBudget = Math.max(256, Math.floor(maxBytes / 2));
	let candidate: unknown;
	if (typeof entry === "string") {
		candidate = `${truncateUtf8(entry, textBudget)} …(truncated)`;
	} else if (entry && typeof entry === "object" && !Array.isArray(entry)) {
		const rec = entry as Record<string, unknown>;
		const msg = rec.message && typeof rec.message === "object" && !Array.isArray(rec.message)
			? (rec.message as Record<string, unknown>)
			: undefined;
		if (msg) {
			const body = summarizeMessageBody(msg) || rawJson;
			candidate = {
				...(typeof rec.id === "string" || typeof rec.id === "number" ? { id: rec.id } : {}),
				message: {
					...(typeof msg.role === "string" ? { role: truncateUtf8(msg.role, 64) } : {}),
					...(typeof msg.toolName === "string" ? { toolName: truncateUtf8(msg.toolName, 128) } : {}),
					content: [{ type: "text", text: `${truncateUtf8(body, textBudget)}\n…(truncated)` }],
				},
			};
		} else {
			const preview =
				typeof rec.text === "string"
					? rec.text
					: typeof rec.summary === "string"
						? rec.summary
						: typeof rec.content === "string"
							? rec.content
							: rawJson;
			candidate = {
				...(typeof rec.id === "string" || typeof rec.id === "number" ? { id: rec.id } : {}),
				...(typeof rec.role === "string" ? { role: truncateUtf8(rec.role, 64) } : {}),
				text: `${truncateUtf8(preview, textBudget)} …(truncated)`,
			};
		}
	} else {
		candidate = `${truncateUtf8(rawJson, textBudget)} …(truncated)`;
	}

	let clampedBytes = Buffer.byteLength(JSON.stringify(candidate) ?? "null", "utf8");
	if (clampedBytes > maxBytes) {
		candidate = { text: `${truncateUtf8(rawJson, Math.max(128, Math.floor(maxBytes / 4)))} …(truncated)` };
		clampedBytes = Buffer.byteLength(JSON.stringify(candidate), "utf8");
	}
	const res: ClampedInspectionEntry = { value: candidate, bytes: clampedBytes, truncated: true };
	if (useCache) {
		clampedInspectionCache.set(entry, res);
		if (candidate !== null && typeof candidate === "object") {
			clampedInspectionCache.set(candidate, res);
		}
	}
	return res;
}

function boundInspectionEntries(entries: readonly unknown[]): { entries: unknown[]; truncated: boolean } {
	let truncated = entries.length > MAX_STREAMED_VIEW_ENTRIES;
	const recent = truncated ? entries.slice(-MAX_STREAMED_VIEW_ENTRIES) : entries;
	const kept: unknown[] = [];
	let usedBytes = 2;
	for (let i = recent.length - 1; i >= 0; i -= 1) {
		const clamped = clampInspectionEntry(recent[i], MAX_SINGLE_ENTRY_BYTES);
		if (clamped.truncated) truncated = true;
		const nextBytes = usedBytes + clamped.bytes + (kept.length > 0 ? 1 : 0);
		if (nextBytes > MAX_STREAMED_VIEW_BYTES) {
			truncated = true;
			break;
		}
		kept.push(clamped.value);
		usedBytes = nextBytes;
	}
	kept.reverse();
	return { entries: kept, truncated };
}

export interface SubagentTreeNode {
	id: string;
	name: string;
	state: string;
	active: boolean;
	waitingForInput: boolean;
	cleanup?: string;
	started?: number;
	activeTools: string[];
	toolUses: number;
	totalTokens: number;
	thinking: boolean;
	activity: string;
	model?: string;
	cwd?: string;
	access?: string;
}

export interface SubagentAttentionNotice {
	notificationId: string;
	runId: string;
	agentId: string;
	name: string;
	event: string;
	state: string;
	uiRequestId?: string;
	questionMethod?: string;
}

export interface SubagentInspectionDelta {
	/** Opaque `after` cursor returned by `pi_view(agent_id, after)`. */
	cursor?: unknown;
	entries?: unknown[];
	agent?: WidgetAgent;
	status?: string;
	truncated?: boolean;
	reset?: boolean;
	hasMore?: boolean;
}

export function mapPiViewResponse(res: Record<string, unknown>): SubagentInspectionDelta {
	const entries = Array.isArray(res.messages)
		? res.messages
		: Array.isArray(res.entries)
			? res.entries
			: Array.isArray(res.events)
				? res.events
				: [];
	return {
		cursor: res.next_cursor ?? res.cursor ?? res.after,
		entries,
		agent: res.agent as WidgetAgent | undefined,
		truncated: res.history_pruned === true || res.truncated === true,
		reset: res.reset === true,
		hasMore: res.has_more === true,
	};
}

export interface SubagentInspectionState {
	agentId: string;
	cursor: unknown;
	entries: unknown[];
	truncated: boolean;
	loading: boolean;
	error?: string;
	lastUpdatedAt: number;
	readDoesNotConsume: true;
}

export interface SubagentsViewState {
	open: boolean;
	activeCount: number;
	unconfirmedDeliveries: number;
	readDoesNotConsume: true;
	agents: SubagentTreeNode[];
	notices: SubagentAttentionNotice[];
	selectedAgentId: string | null;
	inspection: SubagentInspectionState | null;
}

export interface SubagentsBridgeController {
	/** Read-only incremental view call (`pi_view(agent_id, after)`). Must NEVER consume receipts! */
	viewAgent(agentId: string, after: unknown, signal: AbortSignal): Promise<SubagentInspectionDelta>;
	/** Optional read-only list refresh (`consume: false`). */
	listAgents?(signal?: AbortSignal): Promise<WidgetAgent[]>;
	answerAgent(request: { agentId: string; uiRequestId?: string; answer?: string | boolean }): Promise<unknown>;
	interruptAgent(agentId: string): Promise<unknown>;
}

function toTreeNode(agent: WidgetAgent): SubagentTreeNode {
	const activeTools = [...new Set((agent.active_tools ?? []).filter((t) => typeof t === "string"))];
	const extra = agent as WidgetAgent & { model?: string; cwd?: string; access?: string };
	return {
		id: agent.id,
		name: cleanLabel(agent.name),
		state: agent.state,
		active: isActiveAgent(agent),
		waitingForInput: agent.state === "needs_input",
		...(agent.cleanup ? { cleanup: agent.cleanup } : {}),
		...(agent.started !== undefined ? { started: agent.started } : {}),
		...(typeof extra.model === "string" && extra.model ? { model: extra.model } : {}),
		...(typeof extra.cwd === "string" && extra.cwd ? { cwd: extra.cwd } : {}),
		...(typeof extra.access === "string" && extra.access ? { access: extra.access } : {}),
		activeTools,
		toolUses: agent.tool_uses ?? 0,
		totalTokens: agent.total_tokens ?? 0,
		thinking: agent.thinking === true,
		activity: describeAgentActivity(agent),
	};
}

function serializeCompactWidgetLines(agents: readonly WidgetAgent[]): string[] {
	const active = activeAgents([...agents]).sort(
		(a, b) => Number(b.state === "needs_input") - Number(a.state === "needs_input"),
	);
	if (active.length === 0) return [];
	return [JSON.stringify({ agents: active.map(toTreeNode) })];
}

export class SubagentsBridge implements MetisBridge {
	readonly id = SUBAGENTS_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private controller: SubagentsBridgeController | undefined;
	private unregisterAction: (() => void) | undefined;
	private lifecycleEpoch = 0;
	private disposed = false;
	private readonly view = new ManagedViewSlot(SUBAGENTS_VIEW_ID, "agents", "Subagents");

	private agents: WidgetAgent[] = [];
	private notices: SubagentAttentionNotice[] = [];
	private unconfirmedDeliveries = 0;
	private selectedAgentId: string | null = null;
	private inspection: SubagentInspectionState | null = null;
	private inspectAbort: { controller: AbortController; unregister: () => void } | null = null;
	private pollTimer: ReturnType<typeof setTimeout> | null = null;
	private lastHasMore = false;

	constructor(controller?: SubagentsBridgeController) {
		this.controller = controller;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
		this.unregisterAction?.();
		this.unregisterAction = host.registerActionHandler(SUBAGENTS_VIEW_ID, (action, ctx) =>
			this.handleAction(action, ctx),
		);
	}

	setController(controller: SubagentsBridgeController | undefined): void {
		this.controller = controller;
	}

	updateSnapshot(update: {
		agents?: WidgetAgent[];
		notices?: SubagentAttentionNotice[];
		unconfirmedDeliveries?: number;
	}): void {
		if (update.agents !== undefined) this.agents = [...update.agents];
		if (update.notices !== undefined) this.notices = [...update.notices];
		if (update.unconfirmedDeliveries !== undefined) {
			this.unconfirmedDeliveries = update.unconfirmedDeliveries;
			this.host?.setStatus(
				SUBAGENTS_RECOVERY_STATUS_KEY,
				this.unconfirmedDeliveries > 0
					? `${this.unconfirmedDeliveries} subagent deliveries unconfirmed · /metis-subagents`
					: undefined,
			);
		}
		const lines = serializeCompactWidgetLines(this.agents);
		this.host?.setWidget(SUBAGENTS_WIDGET_KEY, lines.length > 0 ? lines : undefined, "aboveEditor");
		this.syncView();
	}

	getState(): SubagentsViewState {
		const nodes = this.agents.map(toTreeNode);
		return {
			open: this.view.isOpen,
			activeCount: nodes.filter((n) => n.active).length,
			unconfirmedDeliveries: this.unconfirmedDeliveries,
			readDoesNotConsume: true,
			agents: nodes,
			notices: [...this.notices],
			selectedAgentId: this.selectedAgentId,
			inspection: this.inspection ? { ...this.inspection, entries: [...this.inspection.entries] } : null,
		};
	}

	async open(options: { agentId?: string } = {}): Promise<SubagentsViewState> {
		if (this.disposed) return this.getState();
		const epoch = this.lifecycleEpoch;
		if (this.agents.length === 0 && this.controller?.listAgents) {
			let listed: unknown;
			try {
				listed = await this.controller.listAgents();
			} catch {}
			if (this.disposed || this.lifecycleEpoch !== epoch) return this.getState();
			if (Array.isArray(listed)) this.agents = [...listed];
		}
		this.view.openOrPatch(this.host, () => this.getState());
		if (options.agentId) {
			await this.inspect(options.agentId, { reset: true });
		}
		return this.getState();
	}

	private requireController(agentId: string, op: string): SubagentsBridgeController {
		if (!agentId) throw new BridgeActionError("MISSING_AGENT_ID", `Subagent ${op} requires an agentId.`);
		if (!this.controller) throw new BridgeActionError("NO_CONTROLLER", "Subagents controller is not attached.");
		return this.controller;
	}

	async inspect(agentId: string, options: { reset?: boolean } = {}): Promise<SubagentsViewState> {
		if (this.disposed) return this.getState();
		const controller = this.requireController(agentId, "inspect");
		if (!this.view.isOpen) {
			this.view.openOrPatch(this.host, () => this.getState());
		}

		this.cancelActiveInspect();
		const reset = options.reset === true || this.selectedAgentId !== agentId || !this.inspection;
		this.selectedAgentId = agentId;
		const previous = reset ? null : this.inspection;
		const after = previous?.cursor;
		this.inspection = {
			agentId,
			cursor: after,
			entries: previous ? [...previous.entries] : [],
			truncated: previous?.truncated ?? false,
			loading: true,
			lastUpdatedAt: Date.now(),
			readDoesNotConsume: true,
		};
		this.syncView();

		const ac = new AbortController();
		const opId = `subagent-view-${randomUUID()}`;
		const unregister = this.host?.registerCancellableOp(opId, () => ac.abort()) ?? (() => {});
		const currentAbort = { controller: ac, unregister };
		this.inspectAbort = currentAbort;

		try {
			const delta = await controller.viewAgent(agentId, after, ac.signal);
			if (ac.signal.aborted || this.inspectAbort !== currentAbort || this.selectedAgentId !== agentId) {
				return this.getState();
			}
			const incoming = Array.isArray(delta.entries) ? delta.entries : [];
			const didReset = delta.reset === true;
			const merged = didReset ? [...incoming] : [...(previous?.entries ?? []), ...incoming];
			const { entries: bounded, truncated: entriesTruncated } = boundInspectionEntries(merged);
			const truncated = Boolean((!didReset && previous?.truncated) || delta.truncated || entriesTruncated);
			if (delta.agent) {
				const idx = this.agents.findIndex((a) => a.id === delta.agent!.id);
				if (idx >= 0) this.agents[idx] = delta.agent;
				else this.agents.push(delta.agent);
			}
			this.lastHasMore = delta.hasMore === true;
			this.inspection = {
				agentId,
				cursor: didReset ? undefined : (delta.cursor !== undefined ? delta.cursor : after),
				entries: bounded,
				truncated,
				loading: false,
				lastUpdatedAt: Date.now(),
				readDoesNotConsume: true,
			};
		} catch (error) {
			this.lastHasMore = false;
			if (!ac.signal.aborted && this.inspectAbort === currentAbort && this.selectedAgentId === agentId && this.inspection) {
				this.inspection = {
					...this.inspection,
					loading: false,
					error: error instanceof Error ? error.message : String(error),
					lastUpdatedAt: Date.now(),
				};
			}
		} finally {
			unregister();
			if (this.inspectAbort === currentAbort) {
				this.inspectAbort = null;
				this.syncView();
				this.schedulePoll();
			}
		}
		return this.getState();
	}

	async answer(request: { agentId: string; uiRequestId?: string; answer?: string | boolean }): Promise<unknown> {
		const controller = this.requireController(request.agentId, "answer");
		const result = await controller.answerAgent(request);
		this.syncView();
		return result;
	}

	async interrupt(agentId: string): Promise<unknown> {
		const controller = this.requireController(agentId, "interrupt");
		const result = await controller.interruptAgent(agentId);
		this.syncView();
		return result;
	}

	close(reason = "user_closed"): void {
		this.lifecycleEpoch += 1;
		this.clearPollTimer();
		this.cancelActiveInspect();
		this.view.close(this.host, reason);
	}

	onSessionTransition(reason: string): void {
		this.close(reason);
		this.agents = [];
		this.notices = [];
		this.unconfirmedDeliveries = 0;
		this.selectedAgentId = null;
		this.inspection = null;
		this.host?.setWidget(SUBAGENTS_WIDGET_KEY, undefined);
		this.host?.setStatus(SUBAGENTS_RECOVERY_STATUS_KEY, undefined);
	}

	dispose(reason: string): void {
		this.disposed = true;
		this.onSessionTransition(reason);
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		this.controller = undefined;
		this.host = undefined;
	}

	private clearPollTimer(): void {
		if (!this.pollTimer) return;
		clearTimeout(this.pollTimer);
		this.pollTimer = null;
	}

	private schedulePoll(): void {
		this.clearPollTimer();
		if (this.disposed || !this.view.isOpen || !this.selectedAgentId || !this.controller) return;
		const agentId = this.selectedAgentId;
		const delay = this.lastHasMore ? 250 : 1000;
		const timer = setTimeout(() => {
			this.pollTimer = null;
			if (!this.view.isOpen || this.selectedAgentId !== agentId || this.inspectAbort) return;
			void this.inspect(agentId, { reset: false });
		}, delay);
		timer.unref?.();
		this.pollTimer = timer;
	}

	private cancelActiveInspect(): void {
		if (!this.inspectAbort) return;
		this.inspectAbort.controller.abort();
		this.inspectAbort.unregister();
		this.inspectAbort = null;
	}

	private async handleAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload = asPayloadRecord(action.payload);
		switch (action.kind) {
			case "open":
				return this.open({ agentId: typeof payload.agentId === "string" ? payload.agentId : undefined });
			case "inspect":
				return this.inspect(typeof payload.agentId === "string" ? payload.agentId : "", {
					reset: payload.reset === true,
				});
			case "poll_inspect": {
				const agentId =
					typeof payload.agentId === "string" ? payload.agentId : (this.selectedAgentId ?? "");
				return this.inspect(agentId, { reset: false });
			}
			case "answer":
				return this.answer({
					agentId: typeof payload.agentId === "string" ? payload.agentId : "",
					uiRequestId: typeof payload.uiRequestId === "string" ? payload.uiRequestId : undefined,
					answer:
						typeof payload.answer === "string" || typeof payload.answer === "boolean"
							? payload.answer
							: undefined,
				});
			case "interrupt":
				return this.interrupt(typeof payload.agentId === "string" ? payload.agentId : "");
			case "close":
				this.close(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new BridgeActionError("UNKNOWN_SUBAGENTS_ACTION", `Unsupported Subagents action "${action.kind}"`);
		}
	}

	private syncView(): void {
		this.view.patchIfOpen(this.host, () => this.getState());
	}
}
