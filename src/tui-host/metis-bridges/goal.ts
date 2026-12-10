import { randomUUID } from "node:crypto";
import type { GoalControlAction, GoalStatus } from "../../goal/state.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, ManagedViewSlot, asPayloadRecord } from "./bridge-helpers.ts";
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
	notes?: string[];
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
	addNote?(note: string, expectedGoalId?: string): Promise<void> | void;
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
	blocked: ["pause", "resume", "clear"],
	usageLimited: ["pause", "resume", "clear"],
	budgetLimited: ["pause", "resume", "clear"],
	complete: ["clear"],
};

interface ActiveOpEntry {
	opId: string;
	label: string;
	unregister: () => void;
	abort: (reason?: string) => void;
}

const USER_GOAL_CANCEL_REASONS = new Set([
	"escape",
	"user_cancel",
	"user_esc",
	"goal_judge_esc",
	"goal_popup_esc",
	"cancelled",
	"user_abort",
	"abort",
]);

export function isUserGoalCancelReason(reason: string): boolean {
	return USER_GOAL_CANCEL_REASONS.has(reason);
}

export function isSystemGoalCancelReason(reason: string): boolean {
	return !USER_GOAL_CANCEL_REASONS.has(reason);
}

export class GoalBridge implements MetisBridge {
	readonly id = GOAL_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private controller: GoalBridgeController | undefined;
	private readonly unsubscribers: Array<() => void> = [];
	private readonly goalView = new ManagedViewSlot(GOAL_VIEW_ID, "goal", "Goal");
	private readonly judgeView = new ManagedViewSlot(GOAL_JUDGE_VIEW_ID, "goal_judge", "Goal Judge");

	private selectedJudgeTurnId: string | null = null;
	private activeOps: Record<"gate" | "judge", ActiveOpEntry | null> = { gate: null, judge: null };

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
		return this.activeOps.gate?.opId ?? null;
	}

	get activeJudgeOpId(): string | null {
		return this.activeOps.judge?.opId ?? null;
	}

	getGoalViewState(): GoalViewState {
		const goal = this.controller?.getGoalSnapshot() ?? null;
		const controls = goal
			? (this.controller?.getAvailableControls?.(goal.status) ?? DEFAULT_CONTROLS_BY_STATUS[goal.status] ?? [])
			: [];
		const turns = this.controller?.getJudgeTurns() ?? [];
		return {
			open: this.goalView.isOpen,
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
			open: this.judgeView.isOpen,
			goalId: goal?.id ?? null,
			selectedTurnId: selected,
			archivePath: this.controller?.getJudgeArchivePath?.() ?? null,
			running: this.activeOps.judge !== null,
			activeJudgeOpId: this.activeJudgeOpId,
			turns,
		};
	}

	private beginOperation(
		kind: "gate" | "judge",
		controller: AbortController,
		defaultReason: string,
		label: string,
		onCancel?: (reason: string) => void,
	): ActiveGoalOpHandle {
		const existing = this.activeOps[kind];
		if (existing) {
			existing.abort("superseded");
			existing.unregister();
		}
		const opId = `goal-${kind}-${randomUUID()}`;
		let cancelled = false;
		let cancelledByUserFlag = false;
		const abort = (reason = defaultReason) => {
			if (cancelled) return;
			cancelled = true;
			if (isUserGoalCancelReason(reason)) {
				cancelledByUserFlag = true;
			}
			onCancel?.(reason);
			if (!controller.signal.aborted) controller.abort(new Error(reason));
		};
		const unregister = this.host?.registerCancellableOp(opId, (reason) => abort(reason)) ?? (() => {});
		const entry: ActiveOpEntry = { opId, label, unregister, abort: (reason = defaultReason) => abort(reason) };
		this.activeOps[kind] = entry;
		this.syncWorkingState();
		this.syncViews();
		return {
			opId,
			kind,
			cancelledByUser: () => cancelledByUserFlag,
			finish: () => {
				unregister();
				if (this.activeOps[kind] === entry) {
					this.activeOps[kind] = null;
					this.syncWorkingState();
					this.syncViews();
				}
			},
		};
	}

	beginGateOperation(controller: AbortController, label = "Running goal quality gates..."): ActiveGoalOpHandle {
		return this.beginOperation("gate", controller, "user_cancel", label);
	}

	beginJudgeOperation(
		controller: AbortController,
		onCancel?: (reason: string) => void,
		label = "Evaluating goal with Judge...",
	): ActiveGoalOpHandle {
		return this.beginOperation("judge", controller, "escape", label, onCancel);
	}

	private syncWorkingState(): void {
		const active = this.activeOps.gate ?? this.activeOps.judge;
		if (active) this.host?.setWorking(true, active.label);
		else this.host?.setWorking(false);
	}

	openGoalView(): GoalViewState {
		return this.goalView.openOrPatch(this.host, () => this.getGoalViewState());
	}

	openJudgeView(selectedTurnId?: string): GoalJudgeViewState {
		if (selectedTurnId) this.selectedJudgeTurnId = selectedTurnId;
		return this.judgeView.openOrPatch(this.host, () => this.getJudgeViewState());
	}

	closeGoalView(reason = "user_closed"): void {
		this.goalView.close(this.host, reason);
	}

	closeJudgeView(reason = "user_closed"): void {
		this.judgeView.close(this.host, reason);
	}

	syncViews(): void {
		this.goalView.patchIfOpen(this.host, () => this.getGoalViewState());
		this.judgeView.patchIfOpen(this.host, () => this.getJudgeViewState());
	}

	onSessionTransition(reason: string): void {
		const normalizedReason = isSystemGoalCancelReason(reason) ? reason : "session_transition";
		const hadActive = this.activeOps.gate !== null || this.activeOps.judge !== null;
		for (const kind of ["gate", "judge"] as const) {
			this.activeOps[kind]?.abort(normalizedReason);
			this.activeOps[kind]?.unregister();
			this.activeOps[kind] = null;
		}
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

	private cancelActiveOp(kind: "gate" | "judge"): { cancelled: boolean; opId?: string } {
		const op = this.activeOps[kind];
		if (!op) return { cancelled: false };
		const opId = op.opId;
		op.abort();
		return { cancelled: true, opId };
	}

	private async handleGoalAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload = asPayloadRecord(action.payload);
		switch (action.kind) {
			case "open":
				return this.openGoalView();
			case "control": {
				const goalAction = payload.action;
				const expectedGoalId = typeof payload.goalId === "string" ? payload.goalId : undefined;
				const current = this.controller?.getGoalSnapshot();
				if (!current) throw new BridgeActionError("NO_ACTIVE_GOAL", "No active goal to control.");
				if (expectedGoalId && current.id !== expectedGoalId) {
					throw new BridgeActionError("STALE_GOAL", "The goal changed. Reopen to use its current controls.");
				}
				const allowed = this.getGoalViewState().availableControls;
				if (typeof goalAction !== "string" || !allowed.includes(goalAction as GoalControlAction)) {
					throw new BridgeActionError(
						"INVALID_GOAL_CONTROL",
						`Goal control "${String(goalAction)}" is not allowed in status "${current.status}".`,
					);
				}
				await this.controller?.controlGoal?.(goalAction as GoalControlAction, current.id);
				this.syncViews();
				return this.getGoalViewState();
			}
			case "save_objective": {
				const objective = typeof payload.objective === "string" ? payload.objective : "";
				if (objective.trim().length === 0) {
					throw new BridgeActionError("EMPTY_OBJECTIVE", "Goal objective cannot be empty.");
				}
				const originalObjective = typeof payload.originalObjective === "string" ? payload.originalObjective : "";
				const expectedGoalId = typeof payload.goalId === "string" ? payload.goalId : undefined;
				const current = this.controller?.getGoalSnapshot();
				if (!current) throw new BridgeActionError("NO_ACTIVE_GOAL", "No active goal to edit.");
				if ((expectedGoalId && current.id !== expectedGoalId) || (originalObjective && current.objective !== originalObjective)) {
					throw new BridgeActionError("STALE_GOAL", "The goal changed while editing. Reopen to load the current goal.");
				}
				await this.controller?.saveObjective?.(objective, current.objective, current.id);
				this.syncViews();
				return this.getGoalViewState();
			}
			case "add_note": {
				const note = typeof payload.note === "string" ? payload.note.trim() : "";
				if (note.length === 0) {
					throw new BridgeActionError("EMPTY_NOTE", "Goal note cannot be empty.");
				}
				const expectedGoalId = typeof payload.goalId === "string" ? payload.goalId : undefined;
				const current = this.controller?.getGoalSnapshot();
				if (!current) throw new BridgeActionError("NO_ACTIVE_GOAL", "No active goal to annotate.");
				if (expectedGoalId && current.id !== expectedGoalId) {
					throw new BridgeActionError("STALE_GOAL", "The goal changed. Reopen to add a note.");
				}
				if (!this.controller?.addNote) {
					throw new BridgeActionError("GOAL_NOTE_UNAVAILABLE", "Goal note handler is unavailable.");
				}
				await this.controller.addNote(note, current.id);
				this.syncViews();
				return this.getGoalViewState();
			}
			case "open_judge":
				return this.openJudgeView(typeof payload.turnId === "string" ? payload.turnId : undefined);
			case "cancel_gate":
				return this.cancelActiveOp("gate");
			case "cancel_judge":
				return this.cancelActiveOp("judge");
			case "close":
				this.closeGoalView(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new BridgeActionError("UNKNOWN_GOAL_ACTION", `Unsupported Goal action "${action.kind}"`);
		}
	}

	private async handleJudgeAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload = asPayloadRecord(action.payload);
		switch (action.kind) {
			case "open":
				return this.openJudgeView(typeof payload.turnId === "string" ? payload.turnId : undefined);
			case "select_turn":
				this.selectedJudgeTurnId = typeof payload.turnId === "string" ? payload.turnId : null;
				this.syncViews();
				return this.getJudgeViewState();
			case "cancel_judge":
				return this.cancelActiveOp("judge");
			case "close":
				this.closeJudgeView(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new BridgeActionError("UNKNOWN_JUDGE_ACTION", `Unsupported Goal Judge action "${action.kind}"`);
		}
	}

	private handleJudgeSummaryClick(action: ActionPayload): GoalJudgeViewState {
		const payload = asPayloadRecord(action.payload);
		return this.openJudgeView(typeof payload.turnId === "string" ? payload.turnId : undefined);
	}
}
