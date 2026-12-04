import { randomUUID } from "node:crypto";
import { btwTools, isBtwAccess, type BtwAccess } from "../../btw/access-policy.ts";
import type { ActionPayload } from "../protocol-types.ts";
import type { BridgeActionContext, MetisBridge, MetisBridgeHost } from "./types.ts";

export const BTW_BRIDGE_ID = "btw";
export const BTW_VIEW_ID = "btw";
export const BTW_ENTRY_TYPE = "btw-thread-entry";
export const BTW_RESET_TYPE = "btw-thread-reset";

const MAX_BTW_THREAD_ITEMS = 64;
const MAX_BTW_PREVIEW_CHARS = 4096;

export interface BtwThreadItem {
	question: string;
	answer: string;
	timestamp: number;
	provider: string;
	model: string;
	thinkingLevel: string;
	error?: string;
}

export interface BtwViewState {
	open: boolean;
	access: BtwAccess;
	activeTools: string[];
	status: string;
	busy: boolean;
	streamId: string | null;
	model: string | null;
	thread: BtwThreadItem[];
	pendingQuestion: string | null;
	draft: string;
}

export type BtwSideSessionEvent =
	| {
			type: "message_start" | "message_update" | "message_end";
			message: {
				role?: string;
				content?: unknown;
				stopReason?: string;
				errorMessage?: string;
				usage?: unknown;
			};
			assistantMessageEvent?: {
				type?: string;
				delta?: string;
				contentIndex?: number;
			};
	  }
	| {
			type: "tool_execution_start";
			toolCallId: string;
			toolName: string;
			args?: unknown;
	  }
	| {
			type: "tool_execution_update";
			toolCallId: string;
			toolName?: string;
			partialResult?: unknown;
	  }
	| {
			type: "tool_execution_end";
			toolCallId: string;
			toolName: string;
			result?: unknown;
			isError?: boolean;
	  };

/** Structural contract matching Pi's real in-memory side `AgentSession`. */
export interface BtwSideSession {
	readonly sessionId?: string;
	readonly model?: { provider: string; id: string; api?: string };
	readonly thinkingLevel?: string;
	readonly isStreaming: boolean;
	prompt(text: string, options?: { source?: string }): Promise<void>;
	abort(): Promise<void>;
	setActiveToolsByName(names: string[]): void;
	subscribe(listener: (event: BtwSideSessionEvent) => void): () => void;
	dispose(): void;
}

export interface BtwBridgeBackend {
	createSideSession(options: {
		getAccess: () => BtwAccess;
		seedThread: readonly BtwThreadItem[];
	}): Promise<BtwSideSession | null>;
	summarizeThread?(thread: readonly BtwThreadItem[]): Promise<string>;
	sendHandoffMessage?(summary: string): Promise<void> | void;
	appendEntry?(type: string, data: unknown): void;
	getModelLabel?(): string | undefined;
}

function extractTextFromContent(content: unknown): string {
	if (typeof content === "string") return content.trim();
	if (!Array.isArray(content)) return "";
	const parts: string[] = [];
	for (const block of content) {
		if (block && typeof block === "object" && (block as { type?: unknown }).type === "text") {
			const text = (block as { text?: unknown }).text;
			if (typeof text === "string" && text.length > 0) parts.push(text);
		}
	}
	return parts.join("\n").trim();
}

function summarizeToolPayload(value: unknown): { previewText: string; truncated: boolean } {
	if (typeof value === "string") {
		const truncated = value.length > MAX_BTW_PREVIEW_CHARS;
		return { previewText: truncated ? value.slice(0, MAX_BTW_PREVIEW_CHARS) : value, truncated };
	}
	if (value && typeof value === "object" && "content" in value) {
		const text = extractTextFromContent((value as { content?: unknown }).content);
		const truncated = text.length > MAX_BTW_PREVIEW_CHARS;
		return { previewText: truncated ? text.slice(0, MAX_BTW_PREVIEW_CHARS) : text, truncated };
	}
	return { previewText: "", truncated: false };
}

class BtwActionError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "BtwActionError";
		this.code = code;
	}
}

/**
 * Pure-data BTW side-session bridge for `mode: "native-ui"`.
 * Exposes `view.open("btw")` / `view.state_patch` / `view.close` and isolated `stream_id`
 * streaming backed by the real in-memory side `AgentSession` + `access.ts` read/write policy,
 * without ever constructing `BtwOverlay` or `EmbeddedView`.
 */
export class BtwBridge implements MetisBridge {
	readonly id = BTW_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private backend: BtwBridgeBackend | undefined;
	private unregisterAction: (() => void) | undefined;
	private unregisterOp: (() => void) | undefined;

	private viewOpen = false;
	private access: BtwAccess = "read";
	private changingAccess = false;
	private status = "Ready";
	private draft = "";
	private thread: BtwThreadItem[] = [];
	private activeStreamId: string | null = null;
	private pendingQuestion: string | null = null;
	private activeSide: { session: BtwSideSession; modelKey: string; unsubscribe: () => void } | null = null;
	private sideGeneration = 0;
	private pendingRun: {
		streamId: string;
		streamStarted: boolean;
		cancelledByAccess: boolean;
		abortedByUser: boolean;
		messages: Array<{ role?: string; content?: unknown; stopReason?: string; errorMessage?: string }>;
		turnCount: number;
		toolResultCount: number;
	} | null = null;
	private readonly partOffsets = new Map<string, number>();

	constructor(backend?: BtwBridgeBackend) {
		this.backend = backend;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
		this.unregisterAction?.();
		this.unregisterAction = host.registerActionHandler(BTW_VIEW_ID, (action, ctx) =>
			this.handleAction(action, ctx),
		);
	}

	setBackend(backend: BtwBridgeBackend | undefined): void {
		this.backend = backend;
	}

	restoreThread(items: readonly BtwThreadItem[]): void {
		this.settlePendingRunAborted("BTW thread restored.");
		this.access = "read";
		this.thread = items.slice(-MAX_BTW_THREAD_ITEMS).map((item) => ({ ...item }));
		this.pendingQuestion = null;
		this.status = "Ready";
		this.draft = "";
		void this.disposeSideSession();
		this.syncView();
	}

	getAccess(): BtwAccess {
		return this.access;
	}

	getState(): BtwViewState {
		const model =
			this.activeSide?.modelKey ??
			this.backend?.getModelLabel?.() ??
			null;
		return {
			open: this.viewOpen,
			access: this.access,
			activeTools: btwTools(this.access),
			status: this.status,
			busy: this.pendingRun !== null,
			streamId: this.activeStreamId,
			model,
			thread: this.thread.slice(-MAX_BTW_THREAD_ITEMS),
			pendingQuestion: this.pendingQuestion,
			draft: this.draft,
		};
	}

	async open(options: { question?: string; reset?: boolean } = {}): Promise<BtwViewState> {
		if (options.reset) {
			await this.resetThread();
		}
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("btw", "BTW Side Chat", this.getState(), BTW_VIEW_ID);
		} else {
			this.syncView();
		}
		if (options.question && options.question.trim().length > 0) {
			await this.runPrompt(options.question.trim());
		}
		return this.getState();
	}

	async setAccess(next?: BtwAccess): Promise<BtwViewState> {
		if (next !== undefined && !isBtwAccess(next)) {
			throw new BtwActionError("INVALID_ACCESS", `Invalid BTW access mode "${String(next)}"; expected "read" or "write"`);
		}
		if (this.changingAccess) return this.getState();
		this.changingAccess = true;
		const target: BtwAccess = next ?? (this.access === "read" ? "write" : "read");
		this.access = target;
		this.status =
			target === "read"
				? "Switching to read; stopping active BTW work..."
				: "Write enabled for BTW.";
		this.syncView();
		try {
			const side = this.activeSide;
			if (side) {
				if (target === "read" && (side.session.isStreaming || this.pendingRun !== null)) {
					if (this.pendingRun) this.pendingRun.cancelledByAccess = true;
					await side.session.abort();
				}
				if (this.activeSide === side) {
					side.session.setActiveToolsByName(btwTools(target));
				}
			}
			this.status = `${target} mode · ${this.pendingRun ? "BTW is responding." : "Ready."}`;
		} finally {
			this.changingAccess = false;
			this.syncView();
		}
		return this.getState();
	}

	async runPrompt(rawQuestion: string): Promise<BtwViewState> {
		const question = rawQuestion.trim();
		if (!question) {
			this.status = "Enter a question first.";
			this.syncView();
			return this.getState();
		}
		if (this.pendingRun) {
			this.draft = question;
			this.host?.notify("warning", "BTW is still processing the previous message.");
			this.syncView();
			return this.getState();
		}
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("btw", "BTW Side Chat", this.getState(), BTW_VIEW_ID);
		}

		const streamId = `btw-stream-${randomUUID()}`;
		const run = {
			streamId,
			streamStarted: false,
			cancelledByAccess: false,
			abortedByUser: false,
			messages: [] as Array<{ role?: string; content?: unknown; stopReason?: string; errorMessage?: string }>,
			turnCount: 0,
			toolResultCount: 0,
		};
		this.pendingRun = run;
		this.activeStreamId = streamId;
		this.pendingQuestion = question;
		this.draft = "";
		this.partOffsets.clear();

		let side: { session: BtwSideSession; modelKey: string; unsubscribe: () => void } | null;
		try {
			side = await this.ensureSideSession();
		} catch (error) {
			if (this.pendingRun === run) {
				this.pendingRun = null;
				this.activeStreamId = null;
				this.pendingQuestion = null;
				const msg = error instanceof Error ? error.message : String(error);
				this.status = `BTW could not start: ${msg}`;
				this.host?.notify("error", msg);
				this.syncView();
			}
			return this.getState();
		}

		if (this.pendingRun !== run) return this.getState();
		if (!side || !side.session.model) {
			this.pendingRun = null;
			this.activeStreamId = null;
			this.pendingQuestion = null;
			this.status = "No active model selected.";
			this.host?.notify("error", "No active model selected.");
			this.syncView();
			return this.getState();
		}

		this.status = "Streaming side response...";
		this.unregisterOp?.();
		this.unregisterOp = this.host?.registerCancellableOp(streamId, async () => {
			await this.abortActivePrompt();
		});
		run.streamStarted = true;
		this.host?.emitStreamStarted({
			runId: streamId,
			sessionId: side.session.sessionId ?? "btw-inmemory",
			streamKind: "btw",
		});
		this.syncView();

		let failure: string | undefined;
		let assistantMsg: { role?: string; content?: unknown; stopReason?: string; errorMessage?: string } | undefined;
		try {
			await side.session.prompt(question, { source: "extension" });
			if (this.pendingRun !== run) return this.getState();
			if (run.cancelledByAccess) throw new Error("BTW request stopped after switching to read mode.");
			if (run.abortedByUser) throw new Error("BTW request aborted.");
			assistantMsg = [...run.messages].reverse().find((m) => m.role === "assistant");
			if (!assistantMsg) throw new Error("BTW request finished without a response.");
			if (assistantMsg.stopReason === "aborted") throw new Error("BTW request aborted.");
			if (assistantMsg.stopReason === "error") throw new Error(assistantMsg.errorMessage || "BTW request failed.");
		} catch (error) {
			if (this.pendingRun !== run) return this.getState();
			failure = error instanceof Error ? error.message : String(error);
			if (!run.cancelledByAccess && !run.abortedByUser) {
				this.host?.notify("error", failure);
			}
		} finally {
			this.unregisterOp?.();
			this.unregisterOp = undefined;
			if (this.pendingRun === run) {
				const model = side.session.model;
				const answer = (assistantMsg ? extractTextFromContent(assistantMsg.content) : "") || failure || "(No text response)";
				if (run.messages.length > 0 || failure) {
					const item: BtwThreadItem = {
						question,
						answer,
						timestamp: Date.now(),
						provider: model?.provider ?? "unknown",
						model: model?.id ?? "unknown",
						thinkingLevel: side.session.thinkingLevel ?? "off",
						...(failure ? { error: failure } : {}),
					};
					this.thread.push(item);
					if (this.thread.length > MAX_BTW_THREAD_ITEMS) this.thread.shift();
					this.backend?.appendEntry?.(BTW_ENTRY_TYPE, item);
				}
				const aborted = run.cancelledByAccess || run.abortedByUser || assistantMsg?.stopReason === "aborted";
				this.host?.emitRunSettled({
					runId: streamId,
					aborted,
					willRetry: false,
					turnCount: Math.max(1, run.turnCount),
					messageCount: run.messages.length,
					toolResultCount: run.toolResultCount,
					...(assistantMsg?.stopReason ? { stopReason: assistantMsg.stopReason } : {}),
					...(failure ? { error: failure } : {}),
				});
				this.pendingRun = null;
				this.activeStreamId = null;
				this.pendingQuestion = null;
				this.partOffsets.clear();
				this.status = run.cancelledByAccess
					? "Read mode. Active BTW request stopped."
					: run.abortedByUser
						? "BTW request aborted."
						: failure
							? `BTW request failed: ${failure}`
							: "Ready for the next side question.";
				this.syncView();
			}
		}
		return this.getState();
	}

	async abortActivePrompt(): Promise<BtwViewState> {
		if (this.pendingRun) {
			this.pendingRun.abortedByUser = true;
		}
		if (this.activeSide) {
			await this.activeSide.session.abort();
		}
		this.syncView();
		return this.getState();
	}

	async resetThread(): Promise<BtwViewState> {
		this.settlePendingRunAborted("BTW thread reset.");
		this.access = "read";
		this.thread = [];
		this.draft = "";
		this.status = "Ready";
		await this.disposeSideSession();
		this.backend?.appendEntry?.(BTW_RESET_TYPE, { timestamp: Date.now() });
		this.syncView();
		return this.getState();
	}

	async handoffToMain(): Promise<{ handedOff: boolean; summary?: string }> {
		if (this.thread.length === 0) {
			this.host?.notify("warning", "No BTW thread to summarize.");
			return { handedOff: false };
		}
		this.status = "Summarizing BTW thread for handoff...";
		this.syncView();
		const summary = this.backend?.summarizeThread
			? await this.backend.summarizeThread(this.thread)
			: this.thread.map((item) => `User: ${item.question}\nAssistant: ${item.answer}`).join("\n\n---\n\n");
		const message = `Summary of my BTW side conversation:\n\n${summary}`;
		await this.backend?.sendHandoffMessage?.(message);
		await this.resetThread();
		this.host?.notify("info", "Injected BTW summary into main chat.");
		return { handedOff: true, summary };
	}

	async close(options: { handoff?: boolean; reason?: string } = {}): Promise<BtwViewState> {
		if (options.handoff && this.thread.length > 0) {
			await this.handoffToMain();
		}
		this.settlePendingRunAborted(`BTW closed (${options.reason ?? "user_closed"}).`);
		await this.disposeSideSession();
		if (this.viewOpen) {
			this.viewOpen = false;
			this.host?.closeView(BTW_VIEW_ID, options.reason ?? "user_closed");
		}
		return this.getState();
	}

	private settlePendingRunAborted(reason: string): void {
		const run = this.pendingRun;
		if (!run) return;
		this.pendingRun = null;
		this.activeStreamId = null;
		this.pendingQuestion = null;
		this.partOffsets.clear();
		this.unregisterOp?.();
		this.unregisterOp = undefined;
		if (run.streamStarted) {
			this.host?.emitRunSettled({
				runId: run.streamId,
				aborted: true,
				willRetry: false,
				turnCount: Math.max(1, run.turnCount),
				messageCount: run.messages.length,
				toolResultCount: run.toolResultCount,
				stopReason: "aborted",
				error: reason,
			});
		}
	}

	async onSessionTransition(reason: string): Promise<void> {
		await this.close({ reason });
		this.thread = [];
		this.access = "read";
		this.status = "Ready";
	}

	async dispose(reason: string): Promise<void> {
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		this.unregisterOp?.();
		this.unregisterOp = undefined;
		await this.close({ reason });
		this.host = undefined;
	}

	private async handleAction(action: ActionPayload, _ctx: BridgeActionContext): Promise<unknown> {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		switch (action.kind) {
			case "open":
				return this.open({
					question: typeof payload.question === "string" ? payload.question : undefined,
					reset: payload.reset === true,
				});
			case "prompt":
				return this.runPrompt(typeof payload.text === "string" ? payload.text : "");
			case "abort":
				return this.abortActivePrompt();
			case "set_access":
				return this.setAccess(payload.access as BtwAccess | undefined);
			case "reset":
				return this.resetThread();
			case "handoff":
				return this.handoffToMain();
			case "close":
				return this.close({
					handoff: payload.handoff === true,
					reason: typeof payload.reason === "string" ? payload.reason : undefined,
				});
			default:
				throw new BtwActionError("UNKNOWN_BTW_ACTION", `Unsupported BTW action "${action.kind}"`);
		}
	}

	private async ensureSideSession(): Promise<{ session: BtwSideSession; modelKey: string; unsubscribe: () => void } | null> {
		if (!this.backend) return null;
		const currentLabel = this.backend.getModelLabel?.();
		if (
			this.activeSide &&
			(this.activeSide.session.isStreaming || !currentLabel || this.activeSide.modelKey === currentLabel)
		) {
			return this.activeSide;
		}
		await this.disposeSideSession();
		const generation = this.sideGeneration;
		const session = await this.backend.createSideSession({
			getAccess: () => this.access,
			seedThread: this.thread,
		});
		if (!session) return null;
		if (generation !== this.sideGeneration) {
			session.dispose();
			return null;
		}
		session.setActiveToolsByName(btwTools(this.access));
		const modelKey = session.model ? `${session.model.provider}/${session.model.id}` : currentLabel ?? "unknown";
		const unsubscribe = session.subscribe((event) => this.handleSideSessionEvent(session, event));
		this.activeSide = { session, modelKey, unsubscribe };
		return this.activeSide;
	}

	private handleSideSessionEvent(session: BtwSideSession, event: BtwSideSessionEvent): void {
		if (this.activeSide?.session !== session) return;
		const run = this.pendingRun;
		const streamId = run?.streamId ?? this.activeStreamId ?? "btw-stream-idle";

		if (event.type === "message_update") {
			const delta = event.assistantMessageEvent?.delta;
			if (delta) {
				const liveId = `${streamId}:msg`;
				const partId = String(event.assistantMessageEvent?.contentIndex ?? 0);
				const blockKind = event.assistantMessageEvent?.type ?? "text";
				const key = `${liveId}:${partId}`;
				const offset = this.partOffsets.get(key) ?? 0;
				this.partOffsets.set(key, offset + Buffer.byteLength(delta, "utf8"));
				this.host?.emitBlockDelta({ runId: streamId, liveId, partId, blockKind, offset, delta });
			}
			return;
		}
		if (event.type === "message_end") {
			if (run) {
				run.messages.push(event.message);
				if (event.message.role === "assistant") run.turnCount += 1;
			}
			return;
		}
		if (event.type === "tool_execution_start") {
			this.status = `Running tool: ${event.toolName}...`;
			this.host?.emitToolStarted({
				runId: streamId,
				liveId: `${streamId}:${event.toolCallId}`,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				phase: "executing",
			});
			this.syncView();
			return;
		}
		if (event.type === "tool_execution_update") {
			const preview = summarizeToolPayload(event.partialResult);
			this.host?.emitToolPreview({
				runId: streamId,
				liveId: `${streamId}:${event.toolCallId}`,
				toolCallId: event.toolCallId,
				replace: true,
				previewText: preview.previewText,
				truncated: preview.truncated,
			});
			return;
		}
		if (event.type === "tool_execution_end") {
			if (run) run.toolResultCount += 1;
			const preview = summarizeToolPayload(event.result);
			this.host?.emitToolFinished({
				runId: streamId,
				liveId: `${streamId}:${event.toolCallId}`,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				isError: Boolean(event.isError),
				previewText: preview.previewText,
				truncated: preview.truncated,
			});
		}
	}

	private async disposeSideSession(): Promise<void> {
		this.sideGeneration += 1;
		const current = this.activeSide;
		if (!current) return;
		try {
			await current.session.abort();
		} finally {
			current.unsubscribe();
			current.session.dispose();
			if (this.activeSide === current) this.activeSide = null;
		}
	}

	private syncView(): void {
		if (!this.viewOpen || !this.host) return;
		this.host.patchView(BTW_VIEW_ID, this.getState());
	}
}
