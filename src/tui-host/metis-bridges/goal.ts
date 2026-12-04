import { randomUUID } from "node:crypto";
import type { GoalControlAction, GoalStatus } from "../../goal/state.ts";
import type { ActionPayload } from "../protocol-types.ts";
import type { BridgeActionContext, MetisBridge, MetisBridgeHost } from "./types.ts";

export const GOAL_BRIDGE_ID = "goal";
export const GOAL_VIEW_ID = "goal";
export const GOAL_JUDGE_VIEW_ID = "goal_judge";
export const GOAL_JUDGE_SUMMARY_TARGET = "goal-judge-summary";

export interface GoalJudgeSummaryActionMeta {
	readonly customType: "goal-judge-summary";
	readonly clickable: true;
	readonly turnId?: string;
	readonly verdict?: string;
	readonly summaryLine: string;
	readonly action: {
		readonly target: typeof GOAL_JUDGE_SUMMARY_TARGET;
		readonly kind: "open_judge";
		readonly payload: { readonly turnId?: string };
	};
}

/** Pure-data clickable action descriptor emitted for `goal-judge-summary` cards in `mode: "native-ui"`. */
export function buildGoalJudgeSummaryActionMeta(details: {
	turnId?: string;
	verdict?: string;
	summaryLine?: string;
	content?: string;
}): GoalJudgeSummaryActionMeta {
	const summaryLine = details.summaryLine ?? details.content ?? "Goal Judge";
	return {
		customType: "goal-judge-summary",
		clickable: true,
		...(details.turnId ? { turnId: details.turnId } : {}),
		...(details.verdict ? { verdict: details.verdict } : {}),
		summaryLine,
		action: {
			target: GOAL_JUDGE_SUMMARY_TARGET,
			kind: "open_judge",
			payload: details.turnId ? { turnId: details.turnId } : {},
		},
	};
}

export interface GoalJudgeTurnViewItem {
	turnId: string;
	timestamp?: string;
	verdict?: string;
	summaryLine: string;
	reasoning?: string;
	evidenceSummary?: string;
	raw?: unknown;
}

export interface GoalSnapshotSummary {
	id: string;
	objective: string;
	status: GoalStatus;
	elapsedSeconds?: number;
	tokenBudget?: number;
	tokensUsed?: number;
	gates?: Array<{ command: string; mode: string }>;
	plan?: unknown;
	contract?: unknown;
	waitBarrier?: unknown;
	lastJudgeSummary?: GoalJudgeSummaryActionMeta;
}

export interface GoalViewState {
	open: boolean;
	goal: GoalSnapshotSummary | null;
	availableControls: GoalControlAction[];
	activeGateOpId: string | null;
	activeJudgeOpId: string | null;
	judgeTurnCount: number;
}

export interface GoalJudgeViewState {
	open: boolean;
	goalId: string | null;
	selectedTurnId: string | null;
	archivePath: string | null;
	running: boolean;
	activeJudgeOpId: string | null;
	turns: GoalJudgeTurnViewItem[];
}

export interface GoalBridgeController {
	getGoalSnapshot(): GoalSnapshotSummary | null;
	getAvailableControls?(status: GoalStatus): GoalControlAction[];
	getJudgeTurns(): GoalJudgeTurnViewItem[];
	getJudgeArchivePath?(): string | undefined;
	controlGoal?(action: GoalControlAction, expectedGoalId?: string): Promise<void> | void;
	saveObjective?(objective: string, originalObjective: string, expectedGoalId?: string): Promise<void> | void;
}

export interface ActiveGoalOpHandle {
	readonly opId: string;
	readonly kind: "gate" | "judge";
	readonly cancelledByUser: () => boolean;
	finish(): void;
}

const DEFAULT_CONTROLS_BY_STATUS: Record<GoalStatus, GoalControlAction[]> = {
	active: ["pause", "clear"],
	paused: ["resume", "clear"],
	blocked: ["resume", "clear"],
	usageLimited: ["resume", "clear"],
	budgetLimited: ["resume", "clear"],
	complete: ["clear"],
};

class GoalActionError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "GoalActionError";
		this.code = code;
	}
}

/**
 * Pure-data Goal & Judge bridge for `mode: "native-ui"`.
 * Exposes `view.open("goal" | "goal_judge")`, clickable `goal-judge-summary` actions, and
 * cancellable `op_id` handles for quality gates & Judge evaluations (replacing `onTerminalInput`).
 */
export class GoalBridge implements MetisBridge {
	readonly id = GOAL_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private controller: GoalBridgeController | undefined;
	private readonly unsubscribers: Array<() => void> = [];

	private goalViewOpen = false;
	private judgeViewOpen = false;
	private selectedJudgeTurnId: string | null = null;
	private activeGateOp: { opId: string; label: string; unregister: () => void; abort: () => void } | null = null;
	private activeJudgeOp: { opId: string; label: string; unregister: () => void; abort: () => void } | null = null;

	constructor(controller?: GoalBridgeController) {
		this.controller = controller;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
		this.clearActionHandlers();
		this.unsubscribers.push(
			host.registerActionHandler(GOAL_VIEW_ID, (action, ctx) => this.handleGoalAction(action, ctx)),
			host.registerActionHandler(GOAL_JUDGE_VIEW_ID, (action, ctx) => this.handleJudgeAction(action, ctx)),
			host.registerActionHandler(GOAL_JUDGE_SUMMARY_TARGET, (action) => this.handleJudgeSummaryClick(action)),
		);
	}

	setController(controller: GoalBridgeController | undefined): void {
		this.controller = controller;
		this.syncViews();
	}

	get activeGateOpId(): string | null {
		return this.activeGateOp?.opId ?? null;
	}

	get activeJudgeOpId(): string | null {
		return this.activeJudgeOp?.opId ?? null;
	}

	getGoalViewState(): GoalViewState {
		const goal = this.controller?.getGoalSnapshot() ?? null;
		const controls = goal
			? (this.controller?.getAvailableControls?.(goal.status) ?? DEFAULT_CONTROLS_BY_STATUS[goal.status] ?? [])
			: [];
		const turns = this.controller?.getJudgeTurns() ?? [];
		return {
			open: this.goalViewOpen,
			goal,
			availableControls: controls,
			activeGateOpId: this.activeGateOpId,
			activeJudgeOpId: this.activeJudgeOpId,
			judgeTurnCount: turns.length,
		};
	}

	getJudgeViewState(): GoalJudgeViewState {
		const goal = this.controller?.getGoalSnapshot() ?? null;
		const turns = this.controller?.getJudgeTurns() ?? [];
		const selected =
			this.selectedJudgeTurnId && turns.some((t) => t.turnId === this.selectedJudgeTurnId)
				? this.selectedJudgeTurnId
				: (turns.at(-1)?.turnId ?? null);
		return {
			open: this.judgeViewOpen,
			goalId: goal?.id ?? null,
			selectedTurnId: selected,
			archivePath: this.controller?.getJudgeArchivePath?.() ?? null,
			running: this.activeJudgeOp !== null,
			activeJudgeOpId: this.activeJudgeOpId,
			turns,
		};
	}

	/** Registers an active quality-gate evaluation cancellable via protocol `op.cancel` (zero `onTerminalInput`). */
	beginGateOperation(controller: AbortController, label = "Running goal quality gates..."): ActiveGoalOpHandle {
		if (this.activeGateOp) {
			this.activeGateOp.abort();
			this.activeGateOp.unregister();
		}
		const opId = `goal-gate-${randomUUID()}`;
		let cancelled = false;
		const abort = (reason = "user_cancel") => {
			if (cancelled) return;
			cancelled = true;
			if (!controller.signal.aborted) controller.abort(new Error(reason));
		};
		const unregister =
			this.host?.registerCancellableOp(opId, (reason) => {
				abort(reason);
			}) ?? (() => {});
		const entry = { opId, label, unregister, abort: () => abort("user_cancel") };
		this.activeGateOp = entry;
		this.syncWorkingState();
		this.syncViews();
		return {
			opId,
			kind: "gate",
			cancelledByUser: () => cancelled,
			finish: () => {
				unregister();
				if (this.activeGateOp === entry) {
					this.activeGateOp = null;
					this.syncWorkingState();
					this.syncViews();
				}
			},
		};
	}

	/** Registers an active Judge evaluation cancellable via protocol `op.cancel` (zero `onTerminalInput`). */
	beginJudgeOperation(
		controller: AbortController,
		onCancel?: (reason: string) => void,
		label = "Evaluating goal with Judge...",
	): ActiveGoalOpHandle {
		if (this.activeJudgeOp) {
			this.activeJudgeOp.abort();
			this.activeJudgeOp.unregister();
		}
		const opId = `goal-judge-${randomUUID()}`;
		let cancelled = false;
		const abort = (reason = "escape") => {
			if (cancelled) return;
			cancelled = true;
			onCancel?.(reason);
			if (!controller.signal.aborted) controller.abort(new Error(reason));
		};
		const unregister =
			this.host?.registerCancellableOp(opId, (reason) => {
				abort(reason);
			}) ?? (() => {});
		const entry = { opId, label, unregister, abort: () => abort("escape") };
		this.activeJudgeOp = entry;
		this.syncWorkingState();
		this.syncViews();
		return {
			opId,
			kind: "judge",
			cancelledByUser: () => cancelled,
			finish: () => {
				unregister();
				if (this.activeJudgeOp === entry) {
					this.activeJudgeOp = null;
					this.syncWorkingState();
					this.syncViews();
				}
			},
		};
	}

	private syncWorkingState(): void {
		if (this.activeGateOp) {
			this.host?.setWorking(true, this.activeGateOp.label);
		} else if (this.activeJudgeOp) {
			this.host?.setWorking(true, this.activeJudgeOp.label);
		} else {
			this.host?.setWorking(false);
		}
	}

	openGoalView(): GoalViewState {
		const state = this.getGoalViewState();
		if (!this.goalViewOpen) {
			this.goalViewOpen = true;
			this.host?.openView("goal", "Goal", { ...state, open: true }, GOAL_VIEW_ID);
		} else {
			this.host?.patchView(GOAL_VIEW_ID, { ...state, open: true });
		}
		return this.getGoalViewState();
	}

	openJudgeView(selectedTurnId?: string): GoalJudgeViewState {
		if (selectedTurnId) this.selectedJudgeTurnId = selectedTurnId;
		const state = this.getJudgeViewState();
		if (!this.judgeViewOpen) {
			this.judgeViewOpen = true;
			this.host?.openView("goal_judge", "Goal Judge", { ...state, open: true }, GOAL_JUDGE_VIEW_ID);
		} else {
			this.host?.patchView(GOAL_JUDGE_VIEW_ID, { ...state, open: true });
		}
		return this.getJudgeViewState();
	}

	closeGoalView(reason = "user_closed"): void {
		if (!this.goalViewOpen) return;
		this.goalViewOpen = false;
		this.host?.closeView(GOAL_VIEW_ID, reason);
	}

	closeJudgeView(reason = "user_closed"): void {
		if (!this.judgeViewOpen) return;
		this.judgeViewOpen = false;
		this.host?.closeView(GOAL_JUDGE_VIEW_ID, reason);
	}

	syncViews(): void {
		if (!this.host) return;
		if (this.goalViewOpen) {
			this.host.patchView(GOAL_VIEW_ID, this.getGoalViewState());
		}
		if (this.judgeViewOpen) {
			this.host.patchView(GOAL_JUDGE_VIEW_ID, this.getJudgeViewState());
		}
	}

	onSessionTransition(reason: string): void {
		const hadActive = this.activeGateOp !== null || this.activeJudgeOp !== null;
		this.activeGateOp?.abort();
		this.activeGateOp?.unregister();
		this.activeGateOp = null;
		this.activeJudgeOp?.abort();
		this.activeJudgeOp?.unregister();
		this.activeJudgeOp = null;
		if (hadActive) this.syncWorkingState();
		this.closeGoalView(reason);
		this.closeJudgeView(reason);
		this.selectedJudgeTurnId = null;
	}

	dispose(reason: string): void {
		this.onSessionTransition(reason);
		this.clearActionHandlers();
		this.host = undefined;
	}

	private clearActionHandlers(): void {
		for (const off of this.unsubscribers.splice(0)) off();
	}

	private async handleGoalAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		switch (action.kind) {
			case "open":
				return this.openGoalView();
			case "control": {
				const goalAction = payload.action;
				const expectedGoalId = typeof payload.goalId === "string" ? payload.goalId : undefined;
				const current = this.controller?.getGoalSnapshot();
				if (!current) throw new GoalActionError("NO_ACTIVE_GOAL", "No active goal to control.");
				if (expectedGoalId && current.id !== expectedGoalId) {
					throw new GoalActionError("STALE_GOAL", "The goal changed. Reopen to use its current controls.");
				}
				const allowed = this.getGoalViewState().availableControls;
				if (typeof goalAction !== "string" || !allowed.includes(goalAction as GoalControlAction)) {
					throw new GoalActionError("INVALID_GOAL_CONTROL", `Goal control "${String(goalAction)}" is not allowed in status "${current.status}".`);
				}
				await this.controller?.controlGoal?.(goalAction as GoalControlAction, current.id);
				this.syncViews();
				return this.getGoalViewState();
			}
			case "save_objective": {
				const objective = typeof payload.objective === "string" ? payload.objective : "";
				if (objective.trim().length === 0) {
					throw new GoalActionError("EMPTY_OBJECTIVE", "Goal objective cannot be empty.");
				}
				const originalObjective = typeof payload.originalObjective === "string" ? payload.originalObjective : "";
				const expectedGoalId = typeof payload.goalId === "string" ? payload.goalId : undefined;
				const current = this.controller?.getGoalSnapshot();
				if (!current) throw new GoalActionError("NO_ACTIVE_GOAL", "No active goal to edit.");
				if ((expectedGoalId && current.id !== expectedGoalId) || (originalObjective && current.objective !== originalObjective)) {
					throw new GoalActionError("STALE_GOAL", "The goal changed while editing. Reopen to load the current goal.");
				}
				await this.controller?.saveObjective?.(objective, current.objective, current.id);
				this.syncViews();
				return this.getGoalViewState();
			}
			case "open_judge":
				return this.openJudgeView(typeof payload.turnId === "string" ? payload.turnId : undefined);
			case "cancel_gate":
				if (this.activeGateOp) {
					const opId = this.activeGateOp.opId;
					this.activeGateOp.abort();
					return { cancelled: true, opId };
				}
				return { cancelled: false };
			case "cancel_judge":
				if (this.activeJudgeOp) {
					const opId = this.activeJudgeOp.opId;
					this.activeJudgeOp.abort();
					return { cancelled: true, opId };
				}
				return { cancelled: false };
			case "close":
				this.closeGoalView(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new GoalActionError("UNKNOWN_GOAL_ACTION", `Unsupported Goal action "${action.kind}"`);
		}
	}

	private async handleJudgeAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		switch (action.kind) {
			case "open":
				return this.openJudgeView(typeof payload.turnId === "string" ? payload.turnId : undefined);
			case "select_turn":
				this.selectedJudgeTurnId = typeof payload.turnId === "string" ? payload.turnId : null;
				this.syncViews();
				return this.getJudgeViewState();
			case "cancel_judge":
				if (this.activeJudgeOp) {
					const opId = this.activeJudgeOp.opId;
					this.activeJudgeOp.abort();
					return { cancelled: true, opId };
				}
				return { cancelled: false };
			case "close":
				this.closeJudgeView(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new GoalActionError("UNKNOWN_JUDGE_ACTION", `Unsupported Goal Judge action "${action.kind}"`);
		}
	}

	private handleJudgeSummaryClick(action: ActionPayload): GoalJudgeViewState {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		const turnId = typeof payload.turnId === "string" ? payload.turnId : undefined;
		return this.openJudgeView(turnId);
	}
}
