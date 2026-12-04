import { randomUUID } from "node:crypto";
import {
	activeAgents,
	cleanLabel,
	describeAgentActivity,
	isActiveAgent,
	type WidgetAgent,
} from "../../subagents/host/agent-summary.ts";
import type { ActionPayload } from "../protocol-types.ts";
import type { BridgeActionContext, MetisBridge, MetisBridgeHost } from "./types.ts";

export const SUBAGENTS_BRIDGE_ID = "subagents";
export const SUBAGENTS_VIEW_ID = "agents";
export const SUBAGENTS_WIDGET_KEY = "metis-subagents";
export const SUBAGENTS_RECOVERY_STATUS_KEY = "metis-subagent-recovery";

const MAX_STREAMED_VIEW_ENTRIES = 200;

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
}

export interface SubagentAttentionNotice {
	notificationId: string;
	runId: string;
	agentId: string;
	name: string;
	event: string;
	state: string;
	uiRequestId?: string;
}

export interface SubagentInspectionDelta {
	/** Opaque `after` cursor returned by `pi_view(agent_id, after)`. */
	cursor?: unknown;
	entries?: unknown[];
	agent?: WidgetAgent;
	status?: string;
	truncated?: boolean;
}

export interface SubagentInspectionState {
	agentId: string;
	cursor: unknown;
	entries: unknown[];
	truncated: boolean;
	loading: boolean;
	error?: string;
	lastUpdatedAt: number;
	/** Invariant: viewing/inspecting NEVER acknowledges or consumes delivery receipts. */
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

class SubagentActionError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "SubagentActionError";
		this.code = code;
	}
}

function toTreeNode(agent: WidgetAgent): SubagentTreeNode {
	const activeTools = [...new Set((agent.active_tools ?? []).filter((t) => typeof t === "string"))];
	return {
		id: agent.id,
		name: cleanLabel(agent.name),
		state: agent.state,
		active: isActiveAgent(agent),
		waitingForInput: agent.state === "needs_input",
		...(agent.cleanup ? { cleanup: agent.cleanup } : {}),
		...(agent.started !== undefined ? { started: agent.started } : {}),
		activeTools,
		toolUses: agent.tool_uses ?? 0,
		totalTokens: agent.total_tokens ?? 0,
		thinking: agent.thinking === true,
		activity: describeAgentActivity(agent),
	};
}

function formatCompactWidgetLines(agents: readonly WidgetAgent[]): string[] {
	const active = activeAgents([...agents]).sort(
		(a, b) => Number(b.state === "needs_input") - Number(a.state === "needs_input"),
	);
	if (active.length === 0) return [];
	const shown = active.slice(0, 5);
	const overflow = active.length - shown.length;
	const lines = [`Subagents · ${active.length} active`];
	for (const agent of shown) {
		const stateLabel = agent.state === "needs_input" ? "waiting for input" : agent.state;
		lines.push(`  ${cleanLabel(agent.name)} · ${stateLabel} · ${describeAgentActivity(agent)}`);
	}
	if (overflow > 0) lines.push(`  +${overflow} more active`);
	return lines;
}

/**
 * Pure-data Subagents bridge for `mode: "native-ui"`.
 * Exposes `view.open("agents")` / `view.state_patch` / `view.close` with incremental
 * `pi_view(agent_id, after)` streaming and `inspect`/`answer`/`interrupt`/`close` actions
 * without `SubagentViewer` or `EmbeddedView`, strictly preserving read-does-not-consume semantics.
 */
export class SubagentsBridge implements MetisBridge {
	readonly id = SUBAGENTS_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private controller: SubagentsBridgeController | undefined;
	private unregisterAction: (() => void) | undefined;

	private viewOpen = false;
	private agents: WidgetAgent[] = [];
	private notices: SubagentAttentionNotice[] = [];
	private unconfirmedDeliveries = 0;
	private selectedAgentId: string | null = null;
	private inspection: SubagentInspectionState | null = null;
	private inspectAbort: { controller: AbortController; unregister: () => void } | null = null;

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

	/** Pushes live tree & attention notice snapshots from `SubagentSession` without any `pi-tui` widget. */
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
		const lines = formatCompactWidgetLines(this.agents);
		this.host?.setWidget(SUBAGENTS_WIDGET_KEY, lines.length > 0 ? lines : undefined, "aboveEditor");
		this.syncView();
	}

	getState(): SubagentsViewState {
		const nodes = this.agents.map(toTreeNode);
		return {
			open: this.viewOpen,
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
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("agents", "Subagents", this.getState(), SUBAGENTS_VIEW_ID);
		} else {
			this.syncView();
		}
		if (options.agentId) {
			await this.inspect(options.agentId, { reset: true });
		}
		return this.getState();
	}

	/**
	 * Performs a read-only incremental `pi_view(agent_id, after)` poll.
	 * Preserves read-does-not-consume receipt semantics: never acknowledges delivery tickets.
	 */
	async inspect(agentId: string, options: { reset?: boolean } = {}): Promise<SubagentsViewState> {
		if (!agentId) {
			throw new SubagentActionError("MISSING_AGENT_ID", "Subagent inspect requires an agentId.");
		}
		if (!this.controller) {
			throw new SubagentActionError("NO_CONTROLLER", "Subagents controller is not attached.");
		}
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("agents", "Subagents", this.getState(), SUBAGENTS_VIEW_ID);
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
			const delta = await this.controller.viewAgent(agentId, after, ac.signal);
			if (ac.signal.aborted || this.inspectAbort !== currentAbort || this.selectedAgentId !== agentId) {
				return this.getState();
			}
			const incoming = Array.isArray(delta.entries) ? delta.entries : [];
			const merged = [...(previous?.entries ?? []), ...incoming];
			const truncated = Boolean(previous?.truncated || delta.truncated || merged.length > MAX_STREAMED_VIEW_ENTRIES);
			const bounded = merged.length > MAX_STREAMED_VIEW_ENTRIES ? merged.slice(-MAX_STREAMED_VIEW_ENTRIES) : merged;
			if (delta.agent) {
				const idx = this.agents.findIndex((a) => a.id === delta.agent!.id);
				if (idx >= 0) this.agents[idx] = delta.agent;
				else this.agents.push(delta.agent);
			}
			this.inspection = {
				agentId,
				cursor: delta.cursor !== undefined ? delta.cursor : after,
				entries: bounded,
				truncated,
				loading: false,
				lastUpdatedAt: Date.now(),
				readDoesNotConsume: true,
			};
		} catch (error) {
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
			}
		}
		return this.getState();
	}

	async answer(request: { agentId: string; uiRequestId?: string; answer?: string | boolean }): Promise<unknown> {
		if (!request.agentId) {
			throw new SubagentActionError("MISSING_AGENT_ID", "Subagent answer requires an agentId.");
		}
		if (!this.controller) {
			throw new SubagentActionError("NO_CONTROLLER", "Subagents controller is not attached.");
		}
		const result = await this.controller.answerAgent(request);
		this.syncView();
		return result;
	}

	async interrupt(agentId: string): Promise<unknown> {
		if (!agentId) {
			throw new SubagentActionError("MISSING_AGENT_ID", "Subagent interrupt requires an agentId.");
		}
		if (!this.controller) {
			throw new SubagentActionError("NO_CONTROLLER", "Subagents controller is not attached.");
		}
		const result = await this.controller.interruptAgent(agentId);
		this.syncView();
		return result;
	}

	close(reason = "user_closed"): void {
		this.cancelActiveInspect();
		if (!this.viewOpen) return;
		this.viewOpen = false;
		this.host?.closeView(SUBAGENTS_VIEW_ID, reason);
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
		this.onSessionTransition(reason);
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		this.host = undefined;
	}

	private cancelActiveInspect(): void {
		if (!this.inspectAbort) return;
		this.inspectAbort.controller.abort();
		this.inspectAbort.unregister();
		this.inspectAbort = null;
	}

	private async handleAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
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
				throw new SubagentActionError("UNKNOWN_SUBAGENTS_ACTION", `Unsupported Subagents action "${action.kind}"`);
		}
	}

	private syncView(): void {
		if (!this.viewOpen || !this.host) return;
		this.host.patchView(SUBAGENTS_VIEW_ID, this.getState());
	}
}
