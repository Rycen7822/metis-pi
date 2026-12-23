import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import path from "node:path";
import { type HistorySessionSource, HistoryViewService } from "./history-view.ts";
import { APPEARANCE_BRIDGE_ID, type AppearanceMetricsBridge } from "./metis-bridges/appearance.ts";
import { emptyCompletionResult } from "./metis-bridges/bridge-helpers.ts";
import { MetisBridgeRegistry } from "./metis-bridges/registry.ts";
import {
	DeltaOffsetTracker,
	extractBoundedToolDiff,
	extractBoundedToolImages,
	extractCodemodeGroups,
	extractToolLivePreview,
	extractToolSummary,
	summarizeBoundedPreview,
	summarizeToolArgsFor,
} from "./stream-helpers.ts";
import {
	METIS_BRIDGE_REGISTRY_SYMBOL,
	acquireNativeUiHostLease,
	type MetisBridge,
} from "./metis-bridges/types.ts";
import {
	NATIVE_UI_CAPABILITIES,
	type NativeExtensionUIContext,
	NativeUiController,
} from "./native-ui-context.ts";
import {
	type AckPayload,
	type ActionPayload,
	BINARY_BLOCK_DELTA_CAPABILITY,
	type BlockDeltaPayload,
	type BlockedKind,
	type BodyPartRequestPayload,
	type BootDecisionKind,
	type BootDecisionOption,
	type BootReplyPayload,
	type CompletionQueryPayload,
	type CompletionResultPayload,
	type CreditPayload,
	type DecisionReplyPayload,
	type DiagnosticItem,
	type Durability,
	type EditorReadTextReplyPayload,
	type EntryLinkPayload,
	type HelloPayload,
	type HistoryOpenPayload,
	type HistoryPageRequestPayload,
	type InvalidationReason,
	type KnownMessageType,
	type Lane,
	type OpCancelPayload,
	PROTOCOL_MAJOR,
	PROTOCOL_MINOR,
	type PayloadByType,
	type ProtocolError,
	type SnapshotKey,
	type TreeChildrenRequestPayload,
	type TurnAbortPayload,
	type TurnPromptPayload,
	type WireEnvelope,
	type WireFrame,
	type WireLimits,
	defaultWireLimits,
} from "./protocol-types.ts";
import type { NativeHostTransport } from "./transport.ts";

export interface BootDecisionRequest {
	kind: BootDecisionKind;
	cwd: string;
	title: string;
	message?: string;
	options: BootDecisionOption[];
	deadlineMs?: number;
	timeoutMs?: number;
	blockedKind?: BlockedKind;
}

export interface BootDecisionOutcome {
	accepted: boolean;
	choiceId?: string;
	cancelled: boolean;
	timedOut: boolean;
	reason?: string;
}

export interface SessionAppendNotification {
	entryId: string;
	parentId: string | null;
	entryType: string;
	durability: Durability;
	liveId?: string;
	message?: unknown;
}

export type HeadlessSessionEvent =
	| { type: "agent_start"; runId?: string }
	| { type: "message_start"; runId?: string; liveId?: string; role?: string }
	| {
			type: "message_update";
			runId?: string;
			liveId?: string;
			partId?: string;
			blockKind?: string;
			delta?: string;
			toolcallDeltaChars?: number;
			message?: Record<string, unknown>;
			assistantMessageEvent?: {
				type?: string;
				delta?: string;
				contentIndex?: number;
				toolCall?: { name?: unknown };
				partial?: { content?: Array<Record<string, unknown>> };
			};
	  }
	| {
			type: "tool_args_received";
			runId?: string;
			liveId?: string;
			toolCallId: string;
			parentToolCallId?: string;
			toolName: string;
			argsSummary?: string;
			toolSummary?: string;
	  }
	| {
			type: "tool_execution_start";
			runId?: string;
			liveId?: string;
			toolCallId: string;
			parentToolCallId?: string;
			groupId?: string;
			toolName: string;
			args?: unknown;
	  }
	| {
			type: "tool_execution_update";
			runId?: string;
			liveId?: string;
			toolCallId: string;
			parentToolCallId?: string;
			toolName?: string;
			partialResult?: unknown;
			previewText?: string;
			totalBytes?: number;
	  }
	| {
			type: "tool_execution_end";
			runId?: string;
			liveId?: string;
			toolCallId: string;
			parentToolCallId?: string;
			toolName: string;
			isError?: boolean;
			result?: unknown;
			previewText?: string;
			totalBytes?: number;
			durationMs?: number;
	  }
	| { type: "queue_update"; steering: string[]; followUp: string[] }
	| { type: "cache_notice"; kind: string; message: string; savedTokens?: number; wastedTokens?: number }
	| { type: "turn_end"; messages?: unknown[]; toolResults?: unknown[] }
	| { type: "agent_end"; messages?: unknown[]; willRetry?: boolean }
	| { type: "agent_settled"; runId?: string; aborted: boolean; willRetry?: boolean; stopReason?: string; error?: string };

export interface HeadlessSessionAdapter {
	readonly sessionManager: HistorySessionSource & {
		onEntryAppended?(listener: (info: SessionAppendNotification) => void): () => void;
	};
	readonly hasModel: boolean;
	readonly projectTrusted: boolean;
	getBillingLabel?(): string | undefined;
	readonly diagnostics?: DiagnosticItem[];
	subscribe(listener: (event: HeadlessSessionEvent) => void): () => void;
	bindExtensions(uiContext: NativeExtensionUIContext, mode: "native-ui"): Promise<void>;
	prompt(
		req: TurnPromptPayload,
		signal: AbortSignal,
		requestId?: string,
	): Promise<{ disposition: "started" | "queued" | "handled" | "error"; runId?: string; error?: string }>;
	steer?(req: TurnPromptPayload): Promise<void>;
	followUp?(req: TurnPromptPayload): Promise<void>;
	clearQueue?(): Promise<unknown>;
	abort(targetRunId?: string): Promise<void>;
	compact?(customInstructions?: string, signal?: AbortSignal): Promise<unknown>;
	abortCompaction?(): Promise<void>;
	abortRetry?(): Promise<void>;
	runBash?(command: string, excludeFromContext: boolean, signal: AbortSignal, liveId?: string): Promise<unknown>;
	abortBash?(): Promise<void>;
	queryCompletions?(query: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload>;
	handleControlOp?(type: string, payload: unknown, signal: AbortSignal): Promise<unknown>;
	enrichHistoryItem?(entry: unknown, entryId: string, findToolArgs: (toolCallId: string) => unknown): unknown;
	renderLiveTool?(input: {
		toolCallId: string;
		toolName: string;
		args?: unknown;
		result?: { content?: unknown; details?: unknown };
		isError: boolean;
		isPartial: boolean;
		durationMs?: number;
	}): { lines: string[]; width: number } | undefined;
	onReady?(): Promise<void> | void;
	dispose?(): Promise<void>;
}

export interface HostBootstrapContext {
	readonly bootId: string;
	readonly connectionId: string;
	readonly uiContext: NativeExtensionUIContext;
	readonly uiController: NativeUiController;
	readonly bridges: MetisBridgeRegistry;
	requestBootDecision(req: BootDecisionRequest): Promise<BootDecisionOutcome>;
	sendAuthResult?(loginId: string, ok: boolean, result?: unknown, error?: ProtocolError): void;
	runSessionTransition?<T>(
		reason: string,
		op: () => Promise<T>,
		options?: { kind?: "replace" | "reload" | "branch_switch" },
	): Promise<T>;
}

export interface NativeHostServerOptions {
	release: string;
	transport: NativeHostTransport;
	bootstrap: (ctx: HostBootstrapContext) => Promise<HeadlessSessionAdapter>;
	limits?: Partial<WireLimits>;
	maxWalkSteps?: number;
	maxInlineEntryBytes?: number;
	isVisibleCustomType?: (customType: string) => boolean;
	bridges?: readonly MetisBridge[];
}

interface PendingBootDecision {
	requestId: string;
	bootId: string;
	kind: BootDecisionKind;
	canonicalCwd: string;
	allowedChoiceIds: ReadonlySet<string>;
	resolve: (outcome: BootDecisionOutcome) => void;
	timer?: ReturnType<typeof setTimeout>;
}

function extractErrorCode(error: unknown): string | undefined {
	return error && typeof error === "object" && "code" in error && typeof (error as { code?: unknown }).code === "string"
		? (error as { code: string }).code
		: undefined;
}

const MAX_INLINE_LINK_USER_TEXT_BYTES = 256 * 1024;

function extractExpandedSkillUserText(message: unknown): string | undefined {
	if (!message || typeof message !== "object") return undefined;
	const { role, content } = message as { role?: unknown; content?: unknown };
	if (role !== "user") return undefined;
	const text =
		typeof content === "string"
			? content
			: Array.isArray(content)
				? content
						.filter((b): b is { type: "text"; text: string } => {
							if (!b || typeof b !== "object") return false;
							const rec = b as { type?: unknown; text?: unknown };
							return rec.type === "text" && typeof rec.text === "string";
						})
						.map((b) => b.text)
						.join("\n")
				: "";
	const trimmed = text.trimStart();
	if (!trimmed.startsWith("<skill ") && !trimmed.startsWith("<skill>")) return undefined;
	return Buffer.byteLength(text, "utf8") <= MAX_INLINE_LINK_USER_TEXT_BYTES ? text : undefined;
}

/**
 * Bidirectional Node headless host server.
 * Key invariant: IPC reader, stdin EOF lease, and control handlers attach BEFORE any
 * pre-trust decision, resource loading, or `session_start` extension hook executes.
 */
export class NativeHostServer {
	readonly connectionId: string;
	readonly bootId: string;
	readonly limits: WireLimits;
	readonly uiController: NativeUiController;
	readonly bridges: MetisBridgeRegistry;

	private readonly release: string;
	private readonly transport: NativeHostTransport;
	private readonly bootstrapFn: (ctx: HostBootstrapContext) => Promise<HeadlessSessionAdapter>;
	private readonly historyOptions: Pick<
		NativeHostServerOptions,
		"maxWalkSteps" | "maxInlineEntryBytes" | "isVisibleCustomType"
	>;

	private seq = 0;
	private sessionEpoch = 0;
	private negotiated = false;
	private binaryBlockDeltaEnabled = false;
	private disposed = false;
	private readerAttached = false;
	private bootstrapStarted = false;
	private readonly ackedSeqByLane = new Map<Lane, number>();
	private activeRunId: string | undefined;
	private activeRunAssistantSeq = 0;
	private currentAssistantLiveId: string | undefined;
	private lastStreamDeltaBlockKind: string | undefined;
	private activeRunTurns = 0;
	private activeRunMessages = 0;
	private activeRunToolResults = 0;
	private readonly partByteOffsets = new DeltaOffsetTracker();
	private readonly inflightRequests = new Map<string, AbortController>();
	private readonly pendingBootDecisions = new Map<string, PendingBootDecision>();
	private readonly consumedBootRequestIds = new Set<string>();
	private switchQueue: Promise<void> = Promise.resolve();
	private pendingSwitches = 0;
	private readonly switchContext = new AsyncLocalStorage<boolean>();

	private session: HeadlessSessionAdapter | undefined;
	private historyView: HistoryViewService | undefined;
	private unsubscribeSession: (() => void) | undefined;
	private unsubscribeEntryLink: (() => void) | undefined;
	private controlledGcTimer: ReturnType<typeof setTimeout> | undefined;
	private readonly releaseNativeHostLease: () => void;

	constructor(options: NativeHostServerOptions) {
		this.releaseNativeHostLease = acquireNativeUiHostLease();
		this.connectionId = `conn-${randomUUID()}`;
		this.bootId = `boot-${randomUUID()}`;
		this.release = options.release;
		this.transport = options.transport;
		this.bootstrapFn = options.bootstrap;
		this.limits = { ...defaultWireLimits(), ...(options.limits ?? {}) };
		this.historyOptions = {
			maxWalkSteps: options.maxWalkSteps,
			maxInlineEntryBytes: options.maxInlineEntryBytes,
			isVisibleCustomType: options.isVisibleCustomType,
		};
		this.uiController = new NativeUiController({
			isConnected: () => this.transport.isConnected && !this.disposed,
			sendDecisionOpen: (payload) => this.emit("control", "decision.open", payload),
			sendDecisionDismiss: (payload) => this.emit("control", "decision.dismiss", payload),
			sendEditorReadText: (requestId) => this.emit("control", "editor.read_text", { requestId }),
			sendEditorSetText: (text, paste) => this.emit("control", "editor.set_text", { text, paste }),
			sendNotify: (level, message) => this.emit("control", "notify", { level, message }),
			sendStatus: (key, text) => this.emit("control", "status", { key, text }),
			sendWidget: (key, lines, placement) => this.emit("control", "widget", { key, lines, placement }),
			sendWorking: (visible, message, hiddenThinkingLabel) =>
				this.emit("control", "working", {
					visible,
					...(message !== undefined ? { message } : {}),
					...(hiddenThinkingLabel !== undefined ? { hiddenThinkingLabel } : {}),
				}),
			sendTitle: (title) => this.emit("control", "title", { title }),
			sendViewOpen: (viewId, kind, title, generation, state) =>
				this.emit("control", "view.open", { viewId, kind, title, generation, state }),
			sendViewStatePatch: (viewId, generation, patch) =>
				this.emit("control", "view.state_patch", { viewId, generation, patch }),
			sendViewClose: (viewId, reason) =>
				this.emit("control", "view.close", { viewId, ...(reason !== undefined ? { reason } : {}) }),
		});
		this.bridges = new MetisBridgeRegistry({
			ui: this.uiController.context,
			getViewGeneration: (viewId) => this.uiController.getViewGeneration(viewId),
			getSessionEpoch: () => this.sessionEpoch,
			getBillingLabel: () => this.session?.getBillingLabel?.(),
			setWorking: (visible, message, hiddenThinkingLabel) =>
				this.uiController.setWorkingState(visible, message, hiddenThinkingLabel),
			emitStreamStarted: (payload) => this.emit("control", "run.started", payload),
			emitBlockDelta: (payload) => this.emitBlockDeltaFast(payload),
			emitToolStarted: (payload) => this.emit("data", "tool.started", payload),
			emitToolPreview: (payload) => this.emit("data", "tool.preview", payload),
			emitToolFinished: (payload) => this.emit("data", "tool.finished", payload),
			emitRunSettled: (payload) => this.emit("control", "run.settled", payload),
		});
		this.uiController.attachBridgeRegistry(METIS_BRIDGE_REGISTRY_SYMBOL, this.bridges);
		for (const bridge of options.bridges ?? []) {
			this.bridges.register(bridge);
		}

		this.attachTransport();
	}

	get isReaderAttached(): boolean {
		return this.readerAttached;
	}

	get currentHistoryView(): HistoryViewService | undefined {
		return this.historyView;
	}

	get currentSnapshot(): SnapshotKey | undefined {
		return this.historyView?.currentSnapshotKey("chat");
	}

	getAckedSeq(lane: Lane): number {
		return this.ackedSeqByLane.get(lane) ?? 0;
	}

	private hasBoundedSemiSpace(): boolean {
		const tokens: string[] = [];
		for (let i = 0; i < process.execArgv.length; i += 1) {
			const arg = process.execArgv[i]!;
			if (arg === "-e" || arg === "--eval" || arg === "-p" || arg === "--print") {
				i += 1;
				continue;
			}
			tokens.push(arg);
		}
		if (process.env.NODE_OPTIONS) {
			tokens.push(...process.env.NODE_OPTIONS.trim().split(/\s+/));
		}
		for (let i = 0; i < tokens.length; i += 1) {
			const tok = tokens[i]!;
			if (tok === "--optimize-for-size") return true;
			if (tok.startsWith("--max-semi-space-size=")) {
				const sizeMiB = Number(tok.slice("--max-semi-space-size=".length));
				if (Number.isFinite(sizeMiB) && sizeMiB > 0 && sizeMiB <= 16) return true;
			} else if (tok === "--max-semi-space-size" && i + 1 < tokens.length) {
				const sizeMiB = Number(tokens[i + 1]);
				if (Number.isFinite(sizeMiB) && sizeMiB > 0 && sizeMiB <= 16) return true;
			}
		}
		return false;
	}

	private scheduleControlledGc(delayMs = 200): void {
		if (this.disposed || process.env.METIS_CONTROLLED_GC !== "1") return;
		const gcFn = (globalThis as { gc?: () => void }).gc;
		if (typeof gcFn !== "function") return;
		if (process.env.METIS_CONTROLLED_GC_FORCE !== "1" && !this.hasBoundedSemiSpace()) return;
		if (this.controlledGcTimer) clearTimeout(this.controlledGcTimer);
		this.controlledGcTimer = setTimeout(() => {
			this.controlledGcTimer = undefined;
			if (this.disposed || this.activeRunId) return;
			try {
				gcFn();
			} catch {
				return;
			}
		}, delayMs);
		this.controlledGcTimer.unref?.();
	}

	private attachTransport(): void {
		if (this.readerAttached) return;
		this.readerAttached = true;
		this.transport.setCallbacks({
			onFrame: (frame) => this.handleIncomingFrame(frame),
			onProtocolError: () => {
				void this.shutdown("protocol_error");
			},
			onDisconnect: (reason) => {
				void this.shutdown(reason);
			},
		});
	}

	private nextSeq(): number {
		this.seq += 1;
		return this.seq;
	}

	private emit<K extends KnownMessageType>(
		lane: Lane,
		type: K,
		payload: PayloadByType[K],
		id?: string,
	): void {
		if (this.disposed) return;
		const env: WireEnvelope<K, PayloadByType[K]> = {
			v: PROTOCOL_MAJOR,
			lane,
			seq: this.nextSeq(),
			...(id !== undefined ? { id } : {}),
			type,
			payload,
		};
		this.transport.sendEnvelope(env, this.historyView?.currentSnapshotKey("chat"));
	}

	private emitBlockDeltaFast(payload: BlockDeltaPayload, utf8Bytes?: number): void {
		if (this.disposed) return;
		if (this.binaryBlockDeltaEnabled) {
			const bytes = utf8Bytes ?? Buffer.byteLength(payload.delta, "utf8");
			this.transport.sendBlockDelta(
				this.nextSeq(),
				payload.runId,
				payload.liveId,
				payload.partId,
				payload.blockKind,
				payload.offset,
				payload.delta,
				bytes,
				this.historyView?.currentSnapshotKey("chat"),
			);
			return;
		}
		this.emit("data", "block.delta", payload);
	}

	private sendResponse(requestId: string, ok: boolean, result?: unknown, error?: ProtocolError): void {
		this.emit("control", "response", {
			requestId,
			ok,
			...(result !== undefined ? { result } : {}),
			...(error !== undefined ? { error } : {}),
		});
	}

	/** Requests a pre-session bootstrap decision bound to canonical cwd + bootId + one-shot requestId. */
	requestBootDecision(req: BootDecisionRequest): Promise<BootDecisionOutcome> {
		const requestId = `boot-dec-${randomUUID()}`;
		const canonicalCwd = path.resolve(req.cwd);
		if (this.disposed || !this.transport.isConnected) {
			return Promise.resolve({ accepted: false, cancelled: true, timedOut: false, reason: "disconnected" });
		}
		const deadlineMs = req.deadlineMs ?? (req.timeoutMs ? Date.now() + req.timeoutMs : undefined);
		return new Promise<BootDecisionOutcome>((resolve) => {
			const entry: PendingBootDecision = {
				requestId,
				bootId: this.bootId,
				kind: req.kind,
				canonicalCwd,
				allowedChoiceIds: new Set(req.options.map((opt) => opt.id)),
				resolve,
			};
			if (req.timeoutMs && req.timeoutMs > 0) {
				entry.timer = setTimeout(() => {
					if (!this.pendingBootDecisions.delete(requestId)) return;
					this.consumedBootRequestIds.add(requestId);
					resolve({ accepted: false, cancelled: true, timedOut: true, reason: "timeout" });
				}, req.timeoutMs);
			}
			this.pendingBootDecisions.set(requestId, entry);
			this.emit("control", "boot.decision", {
				requestId,
				bootId: this.bootId,
				kind: req.kind,
				canonicalCwd,
				title: req.title,
				...(req.message !== undefined ? { message: req.message } : {}),
				options: req.options,
				...(deadlineMs !== undefined ? { deadlineMs } : {}),
				blockedKind: req.blockedKind ?? (req.kind === "trust" ? "permission" : "question"),
			});
		});
	}

	private handleBootReply(reply: BootReplyPayload): void {
		if (this.consumedBootRequestIds.has(reply.requestId)) return;
		const pending = this.pendingBootDecisions.get(reply.requestId);
		if (!pending) return;
		const replyCwd = typeof reply.canonicalCwd === "string" && reply.canonicalCwd.length > 0
			? path.resolve(reply.canonicalCwd)
			: undefined;
		if (reply.bootId !== pending.bootId || !replyCwd || replyCwd !== pending.canonicalCwd) {
			this.pendingBootDecisions.delete(reply.requestId);
			this.consumedBootRequestIds.add(reply.requestId);
			if (pending.timer) clearTimeout(pending.timer);
			pending.resolve({ accepted: false, cancelled: true, timedOut: false, reason: "binding_mismatch" });
			return;
		}
		this.pendingBootDecisions.delete(reply.requestId);
		this.consumedBootRequestIds.add(reply.requestId);
		if (pending.timer) clearTimeout(pending.timer);
		if (reply.cancelled || !reply.choiceId) {
			pending.resolve({
				accepted: false,
				cancelled: true,
				timedOut: false,
				...(reply.reason ? { reason: reply.reason } : {}),
			});
			return;
		}
		const resumeMetaAllowed =
			pending.kind === "resume" &&
			(reply.choiceId === "__scope__:local" ||
				reply.choiceId === "__scope__:all" ||
				(reply.choiceId.startsWith("__delete__:") &&
					pending.allowedChoiceIds.has(reply.choiceId.slice("__delete__:".length))) ||
				(reply.choiceId.startsWith("__session__:") &&
					pending.allowedChoiceIds.has("__prewarm_resume__")));
		if (!pending.allowedChoiceIds.has(reply.choiceId) && !resumeMetaAllowed) {
			pending.resolve({ accepted: false, cancelled: true, timedOut: false, reason: "invalid_choice" });
			return;
		}
		pending.resolve({ accepted: true, choiceId: reply.choiceId, cancelled: false, timedOut: false });
	}

	private async handleIncomingFrame(frame: WireFrame): Promise<void> {
		if (this.disposed) return;
		if (frame.kind === "binary") return;
		const env = frame.envelope;

		switch (env.type) {
			case "credit": {
				const p = env.payload as CreditPayload;
				this.transport.grantCredit(p.lane, p.bytes);
				return;
			}
			case "ack": {
				const ack = env.payload as AckPayload;
				const prev = this.ackedSeqByLane.get(ack.lane) ?? 0;
				if (ack.throughSeq > prev) this.ackedSeqByLane.set(ack.lane, ack.throughSeq);
				if (ack.lane === "data") this.transport.ackDataReset(ack.throughSeq);
				return;
			}
			case "boot.reply": {
				this.handleBootReply(env.payload as BootReplyPayload);
				return;
			}
			case "decision.reply": {
				this.uiController.handleDecisionReply(env.payload as DecisionReplyPayload);
				return;
			}
			case "editor.read_text.reply": {
				this.uiController.handleEditorReadReply(env.payload as EditorReadTextReplyPayload);
				return;
			}
			case "op.cancel": {
				const p = env.payload as OpCancelPayload;
				const reason = p.reason ?? "cancelled";
				const controller = this.inflightRequests.get(p.targetRequestId);
				controller?.abort(new Error(reason));
				const bridgeCancelled = await this.bridges.cancelOp(p.targetRequestId, reason);
				if (env.id) this.sendResponse(env.id, true, { cancelled: controller !== undefined || bridgeCancelled });
				return;
			}
			case "turn.abort": {
				const p = env.payload as TurnAbortPayload;
				try {
					await this.session?.abort(p.targetRunId);
					if (env.id) this.sendResponse(env.id, true, { aborted: true });
				} catch (error) {
					if (env.id) {
						this.sendResponse(env.id, false, undefined, {
							code: extractErrorCode(error) ?? "HOST_ERROR",
							message: error instanceof Error ? error.message : String(error),
						});
					}
				}
				return;
			}
			case "host.shutdown": {
				const reason =
					typeof (env.payload as { reason?: unknown } | undefined)?.reason === "string"
						? (env.payload as { reason: string }).reason
						: "client_shutdown";
				if (env.id) this.sendResponse(env.id, true, { shuttingDown: true });
				void this.shutdown(reason);
				return;
			}
			case "hello": {
				await this.handleHello(env.id, env.payload as HelloPayload);
				return;
			}
			default:
				break;
		}

		if (!this.negotiated) {
			if (env.id) {
				this.sendResponse(env.id, false, undefined, {
					code: "NOT_NEGOTIATED",
					message: "Handshake required before sending session requests",
				});
			}
			return;
		}

		if (!this.session || !this.historyView) {
			if (env.id) {
				this.sendResponse(env.id, false, undefined, {
					code: "HOST_NOT_READY",
					message: "Session bootstrap is still in progress",
					retryable: true,
				});
			}
			return;
		}

		const requestId = env.id;
		const controller = new AbortController();
		if (requestId) this.inflightRequests.set(requestId, controller);
		try {
			await this.dispatchSessionRequest(env, controller.signal);
		} catch (error) {
			if (requestId) {
				const explicitCode = extractErrorCode(error);
				this.sendResponse(requestId, false, undefined, {
					code: controller.signal.aborted ? "CANCELLED" : (explicitCode ?? "HOST_ERROR"),
					message: error instanceof Error ? error.message : String(error),
				});
			}
		} finally {
			if (requestId) this.inflightRequests.delete(requestId);
		}
	}

	private async handleHello(requestId: string | undefined, payload: HelloPayload): Promise<void> {
		if (payload.major !== PROTOCOL_MAJOR) {
			if (requestId) {
				this.sendResponse(requestId, false, undefined, {
					code: "PROTOCOL_VERSION_MISMATCH",
					message: `Unsupported protocol major ${payload.major}; expected ${PROTOCOL_MAJOR}`,
				});
			}
			await this.shutdown("version_mismatch");
			return;
		}

		this.negotiated = true;
		const clientCaps = Array.isArray(payload.capabilities) ? payload.capabilities : [];
		this.binaryBlockDeltaEnabled = clientCaps.includes(BINARY_BLOCK_DELTA_CAPABILITY);
		const negotiatedCaps = this.binaryBlockDeltaEnabled
			? [...NATIVE_UI_CAPABILITIES, BINARY_BLOCK_DELTA_CAPABILITY]
			: [...NATIVE_UI_CAPABILITIES];
		this.emit(
			"control",
			"negotiated",
			{
				major: PROTOCOL_MAJOR,
				minor: Math.min(PROTOCOL_MINOR, payload.minor ?? PROTOCOL_MINOR),
				release: this.release,
				connectionId: this.connectionId,
				mode: "native-ui",
				capabilities: negotiatedCaps,
				limits: this.limits,
			},
			requestId,
		);

		if (this.bootstrapStarted) return;
		this.bootstrapStarted = true;
		void this.runBootstrap();
	}

	private async runBootstrap(): Promise<void> {
		try {
			const session = await this.bootstrapFn({
				bootId: this.bootId,
				connectionId: this.connectionId,
				uiContext: this.uiController.context,
				uiController: this.uiController,
				bridges: this.bridges,
				requestBootDecision: (req) => this.requestBootDecision(req),
				sendAuthResult: (loginId, ok, result, error) =>
					this.sendResponse(`auth-done:${loginId}`, ok, result, error),
				runSessionTransition: (reason, op, opts) => this.runExternalSessionTransition(reason, op, opts),
			});
			if (this.disposed) {
				await session.dispose?.();
				return;
			}
			await this.bindSession(session);
			const snapshot = this.historyView!.currentSnapshotKey("chat");
			const cwd = session.sessionManager.getCwd?.();
			this.emit("control", "host.ready", {
				snapshot,
				hasModel: session.hasModel,
				needsLogin: !session.hasModel,
				projectTrusted: session.projectTrusted,
				...(cwd ? { cwd } : {}),
				diagnostics: session.diagnostics ?? [],
			});
			this.scheduleControlledGc();
			if (!this.disposed) {
				void Promise.resolve(session.onReady?.()).catch((error: unknown) => {
					if (this.disposed) return;
					this.emit("control", "notify", {
						level: "error",
						message: error instanceof Error ? error.message : String(error),
					});
				});
			}
		} catch (error) {
			const code = extractErrorCode(error);
			const msg = error instanceof Error ? error.message : String(error);
			if (code === "BOOT_CANCELLED") {
				await this.shutdown(`boot_cancelled:${msg}`);
				return;
			}
			this.emit("control", "notify", {
				level: "error",
				message: msg,
			});
			await this.shutdown("bootstrap_failed");
		}
	}

	private resetActiveRunState(runId?: string): void {
		this.activeRunId = runId;
		this.activeRunAssistantSeq = 0;
		this.currentAssistantLiveId = undefined;
		this.lastStreamDeltaBlockKind = undefined;
		this.activeRunTurns = 0;
		this.activeRunMessages = 0;
		this.activeRunToolResults = 0;
		this.partByteOffsets.clear();
	}

	private async bindSession(session: HeadlessSessionAdapter): Promise<void> {
		this.unsubscribeSession?.();
		this.unsubscribeEntryLink?.();
		this.session = session;
		this.sessionEpoch += 1;
		this.resetActiveRunState();

		if (!this.historyView) {
			this.historyView = new HistoryViewService(session.sessionManager, {
				connectionId: this.connectionId,
				...this.historyOptions,
				getHighWaterSeq: () => this.seq,
				getActiveRunIds: () => (this.activeRunId ? [this.activeRunId] : []),
				enrichHistoryItem: session.enrichHistoryItem,
			});
		} else {
			this.historyView.replaceSessionSource(session.sessionManager);
			this.historyView.setEnrichHistoryItem(session.enrichHistoryItem);
		}

		this.unsubscribeEntryLink = session.sessionManager.onEntryAppended?.((info) => {
			this.handleEntryAppended(info);
		});
		this.unsubscribeSession = session.subscribe((event) => {
			this.handleSessionEvent(event);
		});

		await session.bindExtensions(this.uiController.context, "native-ui");
	}

	private handleEntryAppended(info: SessionAppendNotification): void {
		if (!this.historyView || this.disposed) return;
		if (info.entryType === "compaction") {
			this.historyView.bumpBranchViewEpoch();
			this.emit("control", "view.invalidated", {
				snapshot: this.historyView.currentSnapshotKey("chat"),
				reason: "compaction",
			});
		} else if (info.entryType === "context_edit") {
			this.historyView.absorbChatContextEditEpoch();
		}
		const userText =
			info.entryType === "message" && info.liveId?.startsWith("local-")
				? extractExpandedSkillUserText(info.message)
				: undefined;
		const payload: EntryLinkPayload = {
			...(info.liveId !== undefined ? { liveId: info.liveId } : {}),
			entryId: info.entryId,
			parentId: info.parentId,
			entryType: info.entryType,
			durability: info.durability,
			snapshotLeafId: this.session?.sessionManager.getLeafId() ?? null,
			storeGeneration: this.historyView.currentSnapshotKey("chat").storeGeneration,
			...(userText !== undefined ? { userText } : {}),
		};
		this.emit("data", "entry.link", payload);
	}

	private ackOk(requestId: string | undefined, result?: unknown): void {
		if (requestId) this.sendResponse(requestId, true, result);
	}

	private emitSessionReplaced(reason: string, previousSessionId?: string): void {
		if (!this.historyView || this.disposed) return;
		this.transport.clearQueuedData();
		const cwd = this.session?.sessionManager.getCwd?.();
		const projectTrusted = this.session?.projectTrusted;
		this.emit("control", "session.replaced", {
			snapshot: this.historyView.currentSnapshotKey("chat"),
			reason,
			...(previousSessionId ? { previousSessionId } : {}),
			...(cwd ? { cwd } : {}),
			...(typeof projectTrusted === "boolean" ? { projectTrusted } : {}),
		});
	}

	async replaceSession(session: HeadlessSessionAdapter, reason: string): Promise<void> {
		const transitionGen = this.uiController.markTransitionStart();
		const previousSessionId = this.session?.sessionManager.getSessionId();
		await this.bindSession(session);
		this.emitSessionReplaced(reason, previousSessionId);
		this.uiController.replayTrackedUiSince(transitionGen);
	}

	notifyViewInvalidated(reason: InvalidationReason): void {
		if (!this.historyView || this.disposed) return;
		if (reason === "file_rewrite") this.historyView.bumpStoreGeneration();
		else if (reason === "reload") this.historyView.bumpProjectionRev();
		else this.historyView.bumpBranchViewEpoch();
		this.emit("control", "view.invalidated", {
			snapshot: this.historyView.currentSnapshotKey("chat"),
			reason,
		});
	}

	private handleSessionEvent(event: HeadlessSessionEvent): void {
		if (this.disposed || !this.session) return;
		switch (event.type) {
			case "agent_start": {
				const incomingRunId = event.runId ?? `run-${randomUUID()}`;
				if (this.activeRunId && this.activeRunId === incomingRunId) {
					this.currentAssistantLiveId = undefined;
					return;
				}
				this.resetActiveRunState(incomingRunId);
				this.emit("control", "run.started", {
					runId: this.activeRunId!,
					sessionId: this.session.sessionManager.getSessionId(),
					streamKind: "main",
				});
				return;
			}
			case "message_start": {
				if (event.role === "assistant") {
					const runId = event.runId ?? this.activeRunId ?? "run-unknown";
					this.activeRunAssistantSeq += 1;
					this.currentAssistantLiveId = event.liveId ?? `${runId}:msg:${this.activeRunAssistantSeq}`;
					this.lastStreamDeltaBlockKind = undefined;
				}
				return;
			}
			case "message_update": {
				if (typeof event.toolcallDeltaChars === "number" && event.toolcallDeltaChars > 0) {
					this.bridges.get<AppearanceMetricsBridge>(APPEARANCE_BRIDGE_ID)?.onStreamDelta("toolcall", event.toolcallDeltaChars);
					return;
				}
				const delta = event.delta ?? event.assistantMessageEvent?.delta;
				if (!delta) {
					if (event.assistantMessageEvent) {
						this.lastStreamDeltaBlockKind = undefined;
						this.bridges.get<AppearanceMetricsBridge>(APPEARANCE_BRIDGE_ID)?.onMessageUpdate({
							message: event.message,
							assistantMessageEvent: event.assistantMessageEvent,
						});
					}
					return;
				}
				const runId = event.runId ?? this.activeRunId ?? "run-unknown";
				const liveId = event.liveId ?? this.currentAssistantLiveId ?? `${runId}:msg:1`;
				const partId = event.partId ?? String(event.assistantMessageEvent?.contentIndex ?? 0);
				const blockKind = event.blockKind ?? event.assistantMessageEvent?.type ?? "text";
				const appearanceBridge = this.bridges.get<AppearanceMetricsBridge>(APPEARANCE_BRIDGE_ID);
				if (blockKind !== this.lastStreamDeltaBlockKind) {
					this.lastStreamDeltaBlockKind = blockKind;
					appearanceBridge?.onStreamDeltaPhase(blockKind);
				}
				appearanceBridge?.onStreamDelta(blockKind, delta.length);
				const { offset, utf8Bytes } = this.partByteOffsets.advance(liveId, partId, delta);
				this.emitBlockDeltaFast({ runId, liveId, partId, blockKind, offset, delta }, utf8Bytes);
				return;
			}
			case "tool_args_received": {
				this.emit("data", "tool.started", {
					runId: event.runId ?? this.activeRunId ?? "run-unknown",
					liveId: event.liveId ?? event.toolCallId,
					toolCallId: event.toolCallId,
					...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
					toolName: event.toolName,
					phase: "args_received",
					...(event.argsSummary ? { argsSummary: event.argsSummary } : {}),
					...(event.toolSummary ? { toolSummary: event.toolSummary } : {}),
				});
				return;
			}
			case "tool_execution_start": {
				const argsSummary = summarizeToolArgsFor(event.toolName, event.args);
				const toolSummary = extractToolSummary(event.args);
				const customStart = this.session?.renderLiveTool?.({
					toolCallId: event.toolCallId,
					toolName: event.toolName,
					args: event.args,
					isError: false,
					isPartial: true,
				});
				this.emit("data", "tool.started", {
					runId: event.runId ?? this.activeRunId ?? "run-unknown",
					liveId: event.liveId ?? event.toolCallId,
					toolCallId: event.toolCallId,
					...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
					...(event.groupId ? { groupId: event.groupId } : {}),
					toolName: event.toolName,
					phase: "executing",
					...(argsSummary ? { argsSummary } : {}),
					...(toolSummary ? { toolSummary } : {}),
					...(customStart ? { renderedLines: customStart.lines, renderedWidth: customStart.width } : {}),
				});
				const livePreview = extractToolLivePreview(event.toolName, event.args);
				if (livePreview) {
					this.emit("data", "tool.preview", {
						runId: event.runId ?? this.activeRunId ?? "run-unknown",
						liveId: event.liveId ?? event.toolCallId,
						toolCallId: event.toolCallId,
						...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
						replace: true,
						previewText: livePreview,
						truncated: false,
					});
				}
				return;
			}
			case "tool_execution_update": {
				const preview = summarizeBoundedPreview(event.partialResult, event.previewText, event.totalBytes);
				const partialObj =
					event.partialResult && typeof event.partialResult === "object"
						? (event.partialResult as { content?: unknown; details?: unknown })
						: undefined;
				const customUpdate =
					event.toolName && partialObj
						? this.session?.renderLiveTool?.({
								toolCallId: event.toolCallId,
								toolName: event.toolName,
								result: partialObj,
								isError: false,
								isPartial: true,
							})
						: undefined;
				const codemodeGroups = extractCodemodeGroups(event.partialResult);
				this.emit("data", "tool.preview", {
					runId: event.runId ?? this.activeRunId ?? "run-unknown",
					liveId: event.liveId ?? event.toolCallId,
					toolCallId: event.toolCallId,
					...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
					replace: true,
					previewText: preview.previewText,
					truncated: preview.truncated,
					...(preview.totalBytes > 0
						? { bodyRef: { entryId: event.toolCallId, totalBytes: preview.totalBytes } }
						: {}),
					...(customUpdate ? { renderedLines: customUpdate.lines, renderedWidth: customUpdate.width } : {}),
					...(codemodeGroups ? { codemodeGroups: codemodeGroups.groups } : {}),
					...(codemodeGroups?.callGroups ? { codemodeCallGroups: codemodeGroups.callGroups } : {}),
				});
				return;
			}
			case "tool_execution_end":
				this.handleToolExecutionEnd(event);
				return;
			case "queue_update": {
				this.emit("control", "queue_update", {
					steering: event.steering,
					followUp: event.followUp,
				});
				return;
			}
			case "cache_notice": {
				this.emit("data", "cache_notice", {
					kind: event.kind,
					message: event.message,
					...(event.savedTokens !== undefined ? { savedTokens: event.savedTokens } : {}),
					...(event.wastedTokens !== undefined ? { wastedTokens: event.wastedTokens } : {}),
				});
				return;
			}
			case "turn_end": {
				this.activeRunTurns += 1;
				if (Array.isArray(event.messages)) this.activeRunMessages += event.messages.length;
				if (Array.isArray(event.toolResults)) this.activeRunToolResults = Math.max(this.activeRunToolResults, event.toolResults.length);
				return;
			}
			case "agent_end": {
				if (Array.isArray(event.messages)) {
					this.activeRunMessages = Math.max(this.activeRunMessages, event.messages.length);
				}
				return;
			}
			case "agent_settled": {
				const runId = event.runId ?? this.activeRunId ?? "run-unknown";
				this.emit("control", "run.settled", {
					runId,
					aborted: event.aborted,
					willRetry: Boolean(event.willRetry),
					turnCount: this.activeRunTurns,
					messageCount: this.activeRunMessages,
					toolResultCount: this.activeRunToolResults,
					...(event.stopReason ? { stopReason: event.stopReason } : {}),
					...(event.error ? { error: event.error } : {}),
				});
				this.activeRunId = undefined;
				this.lastStreamDeltaBlockKind = undefined;
				this.partByteOffsets.clear();
				this.scheduleControlledGc();
				return;
			}
		}
	}

	private handleToolExecutionEnd(event: Extract<HeadlessSessionEvent, { type: "tool_execution_end" }>): void {
		this.activeRunToolResults += 1;
		const runId = event.runId ?? this.activeRunId ?? "run-unknown";
		const fusionReceipt =
			event.result && typeof event.result === "object" && "details" in event.result
				? (event.result as { details?: { metisActionFusion?: Record<string, unknown> } }).details?.metisActionFusion
				: undefined;
		const fusionCmd =
			fusionReceipt &&
			typeof fusionReceipt === "object" &&
			fusionReceipt.command &&
			typeof fusionReceipt.command === "object"
				? (fusionReceipt.command as { command?: unknown; status?: unknown; outputBlock?: unknown; exitCode?: unknown })
				: undefined;
		const contentArr =
			event.result && typeof event.result === "object" && Array.isArray((event.result as { content?: unknown }).content)
				? (event.result as { content: unknown[] }).content
				: undefined;
		const outBlockIdx =
			fusionCmd && typeof fusionCmd.outputBlock === "number" && fusionCmd.outputBlock >= 1
				? Math.floor(fusionCmd.outputBlock) - 1
				: undefined;
		const mutationResult =
			fusionReceipt && contentArr && outBlockIdx !== undefined
				? { ...(event.result as Record<string, unknown>), content: contentArr.slice(0, outBlockIdx) }
				: event.result;
		const mutationIsError = fusionReceipt ? fusionReceipt.mutationStatus !== "success" : Boolean(event.isError);
		const preview = summarizeBoundedPreview(mutationResult, event.previewText, event.totalBytes);
		const imgRes = extractBoundedToolImages(mutationResult);
		const diffText = extractBoundedToolDiff(event.result);
		const totalBytes = preview.totalBytes + imgRes.totalBase64Bytes;
		const resultObj =
			mutationResult && typeof mutationResult === "object"
				? (mutationResult as { content?: unknown; details?: unknown })
				: undefined;
		const customFinished = !fusionReceipt
			? this.session?.renderLiveTool?.({
					toolCallId: event.toolCallId,
					toolName: event.toolName,
					result: resultObj,
					isError: mutationIsError,
					isPartial: false,
					durationMs: event.durationMs,
				})
			: undefined;
		const codemodeGroups = extractCodemodeGroups(event.result);
		const isBackground =
			!fusionReceipt &&
			resultObj?.details !== null &&
			typeof resultObj?.details === "object" &&
			(resultObj.details as { running?: unknown }).running === true;
		this.emit("data", "tool.finished", {
			runId,
			liveId: event.liveId ?? event.toolCallId,
			toolCallId: event.toolCallId,
			...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
			toolName: event.toolName,
			isError: mutationIsError,
			...(isBackground ? { background: true } : {}),
			previewText: preview.previewText,
			truncated: preview.truncated || imgRes.truncated,
			...(totalBytes > 0 ? { bodyRef: { entryId: event.toolCallId, totalBytes } } : {}),
			...(event.durationMs !== undefined ? { durationMs: event.durationMs } : {}),
			...(imgRes.images.length > 0 ? { images: imgRes.images } : {}),
			...(diffText ? { diff: diffText } : {}),
			...(customFinished ? { renderedLines: customFinished.lines, renderedWidth: customFinished.width } : {}),
			...(codemodeGroups ? { codemodeGroups: codemodeGroups.groups } : {}),
			...(codemodeGroups?.callGroups ? { codemodeCallGroups: codemodeGroups.callGroups } : {}),
		});
		if (fusionCmd && typeof fusionCmd.command === "string" && fusionCmd.command.trim()) {
			const fusionId = `${event.toolCallId}::fusion`;
			const cmdBlockIdx =
				typeof fusionCmd.outputBlock === "number" && fusionCmd.outputBlock >= 0
					? Math.floor(fusionCmd.outputBlock)
					: undefined;
			const cmdContent = contentArr && cmdBlockIdx !== undefined ? { content: contentArr.slice(cmdBlockIdx) } : "";
			const cmdPreview = summarizeBoundedPreview(cmdContent);
			const cmdFailed = fusionCmd.status !== "succeeded" && fusionCmd.status !== "running";
			this.emit("data", "tool.started", {
				runId,
				liveId: fusionId,
				toolCallId: fusionId,
				...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
				toolName: "bash",
				phase: "executing",
				argsSummary: fusionCmd.command,
			});
			this.emit("data", "tool.finished", {
				runId,
				liveId: fusionId,
				toolCallId: fusionId,
				...(event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {}),
				toolName: "bash",
				isError: cmdFailed,
				previewText: cmdPreview.previewText,
				truncated: cmdPreview.truncated,
			});
		}
	}

	private async dispatchSessionRequest(env: WireEnvelope, signal: AbortSignal): Promise<void> {
		const session = this.session!;
		const history = this.historyView!;
		switch (env.type) {
			case "history.open": {
				this.transport.clearDataReset();
				const page = history.open(env.payload as HistoryOpenPayload);
				this.emit("data", "history.page", page, env.id);
				return;
			}
			case "history.before": {
				const page = history.before(env.payload as HistoryPageRequestPayload);
				this.emit("data", "history.page", page, env.id);
				return;
			}
			case "history.after": {
				const page = history.after(env.payload as HistoryPageRequestPayload);
				this.emit("data", "history.page", page, env.id);
				return;
			}
			case "body.part": {
				const part = history.readBodyPart(env.payload as BodyPartRequestPayload);
				this.emit("data", "body.part.result", part, env.id);
				return;
			}
			case "tree.children": {
				const tree = history.readTreeChildren(env.payload as TreeChildrenRequestPayload);
				this.emit("data", "tree.children.result", tree, env.id);
				return;
			}
			case "turn.prompt": {
				const onAborted = () => this.emit("control", "turn.ack", { disposition: "error", error: "Cancelled" }, env.id);
				const active = this.pendingSwitches > 0
					? await this.awaitSessionAfterSwitches(signal, env.id, onAborted)
					: this.checkActiveSession(signal, env.id, onAborted);
				if (!active) return;
				try {
					const ack = await active.prompt(env.payload as TurnPromptPayload, signal, env.id);
					this.emit("control", "turn.ack", ack, env.id);
				} catch (err) {
					const error = err instanceof Error ? err.message : String(err);
					this.emit("control", "turn.ack", { disposition: "error", error }, env.id);
				}
				return;
			}
			case "turn.steer": {
				const active = this.pendingSwitches > 0
					? await this.awaitSessionAfterSwitches(signal, env.id)
					: this.checkActiveSession(signal, env.id);
				if (!active) return;
				await active.steer?.(env.payload as TurnPromptPayload);
				this.ackOk(env.id);
				return;
			}
			case "turn.follow_up": {
				const active = this.pendingSwitches > 0
					? await this.awaitSessionAfterSwitches(signal, env.id)
					: this.checkActiveSession(signal, env.id);
				if (!active) return;
				await active.followUp?.(env.payload as TurnPromptPayload);
				this.ackOk(env.id);
				return;
			}
			case "turn.clear_queue": {
				const cleared = await session.clearQueue?.();
				this.ackOk(env.id, cleared ?? { steering: [], followUp: [] });
				return;
			}
			case "turn.compact": {
				const active = this.pendingSwitches > 0
					? await this.awaitSessionAfterSwitches(signal, env.id)
					: this.checkActiveSession(signal, env.id);
				if (!active) return;
				await active.compact?.((env.payload as { customInstructions?: string }).customInstructions, signal);
				this.ackOk(env.id);
				this.scheduleControlledGc();
				return;
			}
			case "turn.abort_compaction":
				await session.abortCompaction?.();
				this.ackOk(env.id);
				return;
			case "turn.abort_retry":
				await session.abortRetry?.();
				this.ackOk(env.id);
				return;
			case "bash": {
				const active = this.pendingSwitches > 0
					? await this.awaitSessionAfterSwitches(signal, env.id)
					: this.checkActiveSession(signal, env.id);
				if (!active) return;
				const p = env.payload as { command: string; excludeFromContext?: boolean };
				const liveId = env.id ? `bash-${env.id}` : undefined;
				this.ackOk(env.id, await active.runBash?.(p.command, Boolean(p.excludeFromContext), signal, liveId));
				return;
			}
			case "abort_bash":
				await session.abortBash?.();
				this.ackOk(env.id);
				return;
			case "completion.query": {
				const query = env.payload as CompletionQueryPayload;
				if (query.sessionEpoch !== this.sessionEpoch) {
					this.emit("control", "completion.result", emptyCompletionResult(query), env.id);
					return;
				}
				const fallback = session.queryCompletions
					? (q: CompletionQueryPayload, sig: AbortSignal) => session.queryCompletions!(q, sig)
					: undefined;
				const result = this.bridges.hasCompletionProviders()
					? await this.bridges.queryCompletions(query, signal, fallback)
					: (await fallback?.(query, signal)) ?? emptyCompletionResult(query);
				this.emit("control", "completion.result", result, env.id);
				return;
			}
			case "session.new":
			case "session.switch":
			case "session.fork":
			case "session.clone":
			case "session.import_jsonl":
			case "session.navigate_tree":
			case "session.reload":
			case "trust.set": {
				await this.runSerializedSwitch(async () => {
					if (this.disposed || this.session !== session) return;
					if (signal.aborted) {
						if (env.id) {
							this.sendResponse(env.id, false, undefined, { code: "CANCELLED", message: "Cancelled" });
						}
						return;
					}
					const transitionGen = this.uiController.markTransitionStart();
					const bridgeTransitionsBefore = this.bridges.transitionCount;
					const previousSessionId = session.sessionManager.getSessionId();
					const result = await session.handleControlOp?.(env.type, env.payload, signal);
					if (this.disposed) return;
					if (!this.isResultFlag(result, "cancelled") && this.session === session) {
						const replaced =
							session.sessionManager.getSessionId() !== previousSessionId ||
							this.isResultFlag(result, "replaced");
						if (env.type !== "session.reload" && env.type !== "trust.set" && replaced) {
							await this.finishSessionTransition(
								session,
								env.type,
								previousSessionId,
								transitionGen,
								bridgeTransitionsBefore,
								"replace",
							);
						} else if (
							env.type === "session.reload" ||
							env.type === "trust.set" ||
							env.type === "session.navigate_tree"
						) {
							await this.finishSessionTransition(
								session,
								env.type,
								previousSessionId,
								transitionGen,
								bridgeTransitionsBefore,
								env.type === "session.navigate_tree" ? "branch_switch" : "reload",
							);
						}
					}
					this.ackOk(env.id, result);
				});
				return;
			}
			case "action": {
				const action = env.payload as ActionPayload;
				const dispatched = await this.bridges.dispatchAction(action, signal);
				const result = dispatched.handled
					? dispatched.result
					: await session.handleControlOp?.("action", action, signal);
				this.ackOk(env.id, result);
				return;
			}
			default: {
				if (session.handleControlOp) {
					this.ackOk(env.id, await session.handleControlOp(env.type, env.payload, signal));
					return;
				}
				if (env.id) {
					this.sendResponse(env.id, false, undefined, {
						code: "UNSUPPORTED_MESSAGE",
						message: `Unhandled message type "${env.type}"`,
					});
				}
			}
		}
	}

	private isResultFlag(result: unknown, key: "cancelled" | "replaced"): boolean {
		return Boolean(result && typeof result === "object" && (result as Record<string, unknown>)[key] === true);
	}

	private checkActiveSession(
		signal: AbortSignal,
		envId: string | undefined,
		onAborted?: () => void,
	): HeadlessSessionAdapter | undefined {
		const active = this.session;
		if (!active || this.disposed) return undefined;
		if (signal.aborted) {
			if (onAborted) onAborted();
			else this.ackOk(envId);
			return undefined;
		}
		return active;
	}

	private async awaitSessionAfterSwitches(
		signal: AbortSignal,
		envId: string | undefined,
		onAborted?: () => void,
	): Promise<HeadlessSessionAdapter | undefined> {
		while (this.pendingSwitches > 0) await this.switchQueue;
		return this.checkActiveSession(signal, envId, onAborted);
	}

	private async finishSessionTransition(
		session: HeadlessSessionAdapter,
		reason: string,
		previousSessionId: string,
		transitionGen: number,
		bridgeTransitionsBefore: number,
		kind: "replace" | "reload" | "branch_switch",
	): Promise<void> {
		if (kind === "branch_switch") {
			this.notifyViewInvalidated(kind);
			return;
		}
		if (this.bridges.transitionCount === bridgeTransitionsBefore) {
			const tr = `session_transition:${reason}`;
			this.uiController.cancelAllPending(tr);
			await this.bridges.onSessionTransition(tr);
			if (kind === "reload") this.uiController.clearTrackedUiBefore(transitionGen);
		}
		if (kind === "reload") {
			this.notifyViewInvalidated(kind);
			return;
		}
		await this.bindSession(session);
		this.emitSessionReplaced(reason, previousSessionId);
		this.uiController.replayTrackedUiSince(transitionGen);
	}

	private async runExternalSessionTransition<T>(
		reason: string,
		op: () => Promise<T>,
		options?: { kind?: "replace" | "reload" | "branch_switch" },
	): Promise<T> {
		const kind = options?.kind ?? "replace";
		let result!: T;
		const run = async () => {
			const session = this.session;
			if (!session || this.disposed) return;
			const transitionGen = this.uiController.markTransitionStart();
			const bridgeTransitionsBefore = this.bridges.transitionCount;
			const previousSessionId = session.sessionManager.getSessionId();
			result = await op();
			if (this.disposed || this.session !== session || this.isResultFlag(result, "cancelled")) return;
			await this.finishSessionTransition(session, reason, previousSessionId, transitionGen, bridgeTransitionsBefore, kind);
		};
		if (this.switchContext.getStore() === true) {
			await run();
		} else {
			await this.runSerializedSwitch(run);
		}
		return result;
	}

	private runSerializedSwitch(task: () => Promise<void>): Promise<void> {
		this.pendingSwitches += 1;
		const wrapped = async () => {
			try {
				await this.switchContext.run(true, task);
			} finally {
				this.pendingSwitches = Math.max(0, this.pendingSwitches - 1);
			}
		};
		const next = this.switchQueue.then(wrapped, wrapped);
		this.switchQueue = next.catch(() => {});
		return next;
	}

	async shutdown(reason: string = "shutdown"): Promise<void> {
		if (this.disposed) return;
		this.disposed = true;
		if (this.controlledGcTimer) {
			clearTimeout(this.controlledGcTimer);
			this.controlledGcTimer = undefined;
		}

		for (const [requestId, pending] of this.pendingBootDecisions) {
			this.consumedBootRequestIds.add(requestId);
			if (pending.timer) clearTimeout(pending.timer);
			pending.resolve({ accepted: false, cancelled: true, timedOut: false, reason });
		}
		this.pendingBootDecisions.clear();
		this.uiController.cancelAllPending(reason);
		await this.bridges.dispose(reason);

		for (const controller of this.inflightRequests.values()) {
			controller.abort(new Error(reason));
		}
		this.inflightRequests.clear();

		this.unsubscribeSession?.();
		this.unsubscribeEntryLink?.();
		this.unsubscribeSession = undefined;
		this.unsubscribeEntryLink = undefined;

		const shutdownEnvelope: WireEnvelope | undefined = this.transport.isConnected
			? {
				v: PROTOCOL_MAJOR,
				lane: "control",
				seq: this.nextSeq(),
				type: "host.shutdown",
				payload: { reason },
			}
			: undefined;
		try {
			await this.session?.dispose?.();
		} finally {
			try {
				await this.transport.close(reason, shutdownEnvelope);
			} finally {
				this.releaseNativeHostLease();
			}
		}
	}
}
