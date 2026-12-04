import { renderTerminalOutput } from "../../execution/exec/output.ts";

export const BG_SHELL_BRIDGE_ID = "bg_shell";
export const BG_SHELL_VIEW_ID = "bg_shell";

const BG_SHELL_TAIL_CHARS = 4_000;
const BG_SHELL_MAX_TAIL_LINES = 6;
const BG_SHELL_MAX_LINE_CHARS = 160;
const BG_SHELL_OUTPUT_THROTTLE_MS = 250;

export interface BgShellSessionSnapshot {
	id: number;
	command: string;
	running: boolean;
	terminating?: boolean | undefined;
	exitCode?: number | null | undefined;
	startedAt: number;
	updatedAt: number;
	outputTail: string;
}

export interface BgShellSessionSource {
	listSessions(tailChars?: number): BgShellSessionSnapshot[];
	terminateSession(id: number): unknown;
	onSessionChange?(listener: (reason: string) => void): () => void;
}

export interface BgShellSessionState {
	id: number;
	command: string;
	status: "running" | "terminating" | "exited" | "failed";
	statusText: string;
	exitCode?: number | undefined;
	startedAt: number;
	updatedAt: number;
	tailLines: string[];
}

export interface BgShellPanelState {
	open: boolean;
	folded: boolean;
	activeSessionId: number | null;
	sessions: BgShellSessionState[];
}

export interface BgShellAction {
	target: string;
	kind: string;
	payload?: unknown;
}

export interface BgShellBridgeHost {
	openView(kind: "bg_shell", title: string, state: unknown, viewId?: string): { viewId: string; generation: number };
	patchView(viewId: string, patch: unknown): number;
	closeView(viewId: string, reason?: string): void;
	registerActionHandler(target: string, handler: (action: BgShellAction, ctx: unknown) => Promise<unknown> | unknown): () => void;
}

function truncateLine(text: string, maxLen: number): string {
	return text.length > maxLen ? `${text.slice(0, maxLen - 1)}…` : text;
}

function toBgShellStatus(session: BgShellSessionSnapshot): Pick<BgShellSessionState, "status" | "statusText"> {
	if (session.terminating) return { status: "terminating", statusText: "terminating" };
	if (session.running) return { status: "running", statusText: "running" };
	if (session.exitCode === 0) return { status: "exited", statusText: "exited 0" };
	return { status: "failed", statusText: `failed ${session.exitCode ?? "?"}` };
}

function toBgShellSessionState(session: BgShellSessionSnapshot): BgShellSessionState {
	const cleaned = renderTerminalOutput(session.outputTail ?? "").trimEnd();
	const tailLines = cleaned
		? cleaned
				.split("\n")
				.slice(-BG_SHELL_MAX_TAIL_LINES)
				.map((line) => truncateLine(line, BG_SHELL_MAX_LINE_CHARS))
		: [];
	const { status, statusText } = toBgShellStatus(session);
	return {
		id: session.id,
		command: truncateLine(session.command, 120),
		status,
		statusText,
		...(typeof session.exitCode === "number" ? { exitCode: session.exitCode } : {}),
		startedAt: session.startedAt,
		updatedAt: session.updatedAt,
		tailLines,
	};
}

class BgShellPanelError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "BgShellPanelError";
		this.code = code;
	}
}

/**
 * Pure-data Background Shell panel bridge (`view.open("bg_shell")`, `view.state_patch`, `view.close`).
 * Supports `toggle`, `prev`, `next`, `select`, and `close` actions without `pi-tui` widgets.
 */
export class BgShellBridge {
	readonly id = BG_SHELL_BRIDGE_ID;

	private host: BgShellBridgeHost | undefined;
	private source: BgShellSessionSource | undefined;
	private isEnabled: () => boolean;
	private unregisterAction: (() => void) | undefined;
	private offSessionChange: (() => void) | undefined;
	private throttleTimer: ReturnType<typeof setTimeout> | undefined;

	private viewOpen = false;
	private folded = true;
	private activeSessionId: number | null = null;

	constructor(source?: BgShellSessionSource, isEnabled: () => boolean = () => true) {
		this.source = source;
		this.isEnabled = isEnabled;
	}

	attach(host: BgShellBridgeHost): void {
		this.host = host;
		this.unregisterAction?.();
		this.unregisterAction = host.registerActionHandler(BG_SHELL_VIEW_ID, (action) => this.handleAction(action));
		this.bindSource(this.source);
	}

	setSource(source: BgShellSessionSource | undefined, isEnabled?: () => boolean): void {
		if (isEnabled) this.isEnabled = isEnabled;
		this.bindSource(source);
		this.sync();
	}

	getState(): BgShellPanelState {
		const raw = this.isEnabled() && this.source ? this.source.listSessions(BG_SHELL_TAIL_CHARS) : [];
		const sessions = raw.map(toBgShellSessionState);
		const first = sessions[0];
		if (!first) {
			this.activeSessionId = null;
			this.folded = true;
			return { open: false, folded: true, activeSessionId: null, sessions: [] };
		}
		if (this.activeSessionId === null || !sessions.some((s) => s.id === this.activeSessionId)) {
			this.activeSessionId = first.id;
		}
		return {
			open: this.viewOpen,
			folded: this.folded,
			activeSessionId: this.activeSessionId,
			sessions,
		};
	}

	sync(): BgShellPanelState {
		const state = this.getState();
		if (state.sessions.length === 0) {
			if (this.viewOpen) {
				this.viewOpen = false;
				this.host?.closeView(BG_SHELL_VIEW_ID, "empty");
			}
			return state;
		}
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("bg_shell", "Background Shell", { ...state, open: true }, BG_SHELL_VIEW_ID);
		} else {
			this.host?.patchView(BG_SHELL_VIEW_ID, { ...state, open: true });
		}
		return this.getState();
	}

	dispatchLocalAction(kind: "toggle" | "prev" | "next" | "close" | "select", sessionId?: number): BgShellPanelState {
		const snapshots = this.isEnabled() && this.source ? this.source.listSessions(BG_SHELL_TAIL_CHARS) : [];
		switch (kind) {
			case "toggle":
				this.folded = !this.folded;
				return this.sync();
			case "prev": {
				if (snapshots.length > 0) {
					const idx = Math.max(
						0,
						snapshots.findIndex((s) => s.id === this.activeSessionId),
					);
					const prev = snapshots[(idx + snapshots.length - 1) % snapshots.length];
					if (prev) this.activeSessionId = prev.id;
				}
				return this.sync();
			}
			case "next": {
				if (snapshots.length > 0) {
					const idx = Math.max(
						0,
						snapshots.findIndex((s) => s.id === this.activeSessionId),
					);
					const next = snapshots[(idx + 1) % snapshots.length];
					if (next) this.activeSessionId = next.id;
				}
				return this.sync();
			}
			case "select": {
				if (sessionId !== undefined && snapshots.some((s) => s.id === sessionId)) {
					this.activeSessionId = sessionId;
				}
				return this.sync();
			}
			case "close": {
				const target =
					(sessionId !== undefined ? snapshots.find((s) => s.id === sessionId) : undefined) ??
					snapshots.find((s) => s.id === this.activeSessionId) ??
					snapshots[0];
				if (target) {
					this.source?.terminateSession(target.id);
				}
				return this.sync();
			}
		}
	}

	onSessionTransition(reason: string): void {
		this.clearThrottle();
		if (this.viewOpen) {
			this.viewOpen = false;
			this.host?.closeView(BG_SHELL_VIEW_ID, reason);
		}
	}

	dispose(reason: string): void {
		this.clearThrottle();
		this.offSessionChange?.();
		this.offSessionChange = undefined;
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		if (this.viewOpen) {
			this.viewOpen = false;
			this.host?.closeView(BG_SHELL_VIEW_ID, reason);
		}
		this.host = undefined;
	}

	private bindSource(source: BgShellSessionSource | undefined): void {
		this.offSessionChange?.();
		this.offSessionChange = undefined;
		this.clearThrottle();
		this.source = source;
		if (!source?.onSessionChange) return;
		this.offSessionChange = source.onSessionChange((reason) => {
			if (reason !== "output") {
				this.clearThrottle();
				this.sync();
			} else if (!this.throttleTimer) {
				this.throttleTimer = setTimeout(() => {
					this.throttleTimer = undefined;
					this.sync();
				}, BG_SHELL_OUTPUT_THROTTLE_MS);
				this.throttleTimer.unref?.();
			}
		});
	}

	private clearThrottle(): void {
		if (this.throttleTimer) clearTimeout(this.throttleTimer);
		this.throttleTimer = undefined;
	}

	private handleAction(action: BgShellAction): BgShellPanelState {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		const rawSessionId = payload["sessionId"];
		const sessionId = typeof rawSessionId === "number" ? rawSessionId : undefined;
		switch (action.kind) {
			case "toggle":
			case "prev":
			case "next":
			case "select":
			case "close":
				return this.dispatchLocalAction(action.kind, sessionId);
			default:
				throw new BgShellPanelError("UNKNOWN_BG_SHELL_ACTION", `Unsupported bg_shell action "${action.kind}"`);
		}
	}
}
