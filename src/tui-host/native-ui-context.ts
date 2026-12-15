import { randomUUID } from "node:crypto";
import type {
	BlockedKind,
	DecisionClosePayload,
	DecisionOpenPayload,
	DecisionReplyPayload,
	EditorReadTextReplyPayload,
	NativeViewKind,
	NotifyLevel,
	WidgetPlacement,
} from "./protocol-types.ts";

export const NATIVE_UI_CAPABILITIES = ["dialogs", "forms", "actions", "completions", "views"] as const;
export type NativeUiCapability = (typeof NATIVE_UI_CAPABILITIES)[number];

export class NativeUiUnsupportedError extends Error {
	readonly code = "NATIVE_UI_UNSUPPORTED" as const;
	readonly mode = "native-ui" as const;
	readonly method: string;

	constructor(method: string, detail?: string) {
		super(
			`Extension UI method "${method}" is not supported in mode "native-ui"` +
				(detail ? `: ${detail}` : "; use standard dialogs or widgets"),
		);
		this.name = "NativeUiUnsupportedError";
		this.method = method;
	}
}

export interface NativeUiDialogOptions {
	signal?: AbortSignal;
	timeout?: number;
	blockedKind?: BlockedKind;
}

export interface NativeUiWidgetOptions {
	placement?: "aboveEditor" | "belowEditor";
}

export interface NativeUiExtensionAdapter {
	getTheme(): unknown;
	getThemeByName(name: string): unknown;
	listThemes(): { name: string; path: string | undefined }[];
	setComponentWidget(
		key: string,
		factory: ((...args: unknown[]) => unknown) | undefined,
		placement: WidgetPlacement,
		sendClear?: boolean,
	): void;
	openCustomOverlay<T>(factory: (...args: unknown[]) => unknown, options?: unknown): Promise<T>;
	addAutocompleteProvider(factory: (...args: unknown[]) => unknown): void;
	getToolsExpanded?(): boolean;
	setToolsExpanded(expanded: boolean): void;
	replayComponentWidgets?(): void;
}

export interface NativeExtensionUIContext {
	readonly mode: "native-ui";
	readonly capabilities: readonly NativeUiCapability[];
	select(title: string, options: string[], opts?: NativeUiDialogOptions): Promise<string | undefined>;
	confirm(title: string, message: string, opts?: NativeUiDialogOptions): Promise<boolean>;
	input(title: string, placeholder?: string, opts?: NativeUiDialogOptions): Promise<string | undefined>;
	editor(title: string, prefill?: string, opts?: NativeUiDialogOptions): Promise<string | undefined>;
	openDecision(payload: Omit<DecisionOpenPayload, "requestId">, opts?: NativeUiDialogOptions): Promise<DecisionReplyPayload>;
	openView(kind: NativeViewKind, title: string, state: unknown, viewId?: string): { viewId: string; generation: number };
	patchView(viewId: string, patch: unknown): number;
	closeView(viewId: string, reason?: string): void;
	notify(message: string, type?: NotifyLevel): void;
	getNotifySeq?(): number;
	setStatus(key: string, text: string | undefined): void;
	setWorkingMessage(message?: string): void;
	setWorkingVisible(visible: boolean): void;
	setWorkingIndicator(options?: unknown): void;
	setHiddenThinkingLabel(label?: string): void;
	setWidget(key: string, content: string[] | ((...args: unknown[]) => unknown) | undefined, options?: NativeUiWidgetOptions): void;
	setFooter(factory: unknown): never;
	setHeader(factory: unknown): never;
	setTitle(title: string): void;
	custom<T>(_factory: unknown, _options?: unknown): Promise<T>;
	onTerminalInput(_handler: unknown): never;
	pasteToEditor(text: string): void;
	setEditorText(text: string): void;
	getEditorText(): string;
	readEditorText(signal?: AbortSignal): Promise<EditorReadTextReplyPayload>;
	addAutocompleteProvider(_factory: unknown): void;
	setEditorComponent(_factory: unknown): never;
	getEditorComponent(): undefined;
	readonly theme: unknown;
	getAllThemes(): { name: string; path: string | undefined }[];
	getTheme(_name: string): unknown;
	setTheme(_theme: unknown): { success: boolean; error?: string };
	getToolsExpanded(): boolean;
	setToolsExpanded(expanded: boolean): void;
}

export interface NativeUiBridge {
	isConnected(): boolean;
	sendDecisionOpen(payload: DecisionOpenPayload): void;
	sendDecisionDismiss(payload: DecisionClosePayload): void;
	sendEditorReadText(requestId: string): void;
	sendEditorSetText(text: string, paste: boolean): void;
	sendNotify(level: NotifyLevel, message: string): void;
	sendStatus(key: string, text: string | null): void;
	sendWidget(key: string, lines: string[] | null, placement: WidgetPlacement): void;
	sendWorking(visible: boolean, message?: string, hiddenThinkingLabel?: string): void;
	sendTitle(title: string): void;
	sendViewOpen(viewId: string, kind: NativeViewKind, title: string, generation: number, state: unknown): void;
	sendViewStatePatch(viewId: string, generation: number, patch: unknown): void;
	sendViewClose(viewId: string, reason?: string): void;
}

interface PendingDecision {
	resolve: (reply: DecisionReplyPayload) => void;
	timer?: ReturnType<typeof setTimeout>;
	cleanup?: () => void;
}

interface PendingEditorRead {
	resolve: (reply: EditorReadTextReplyPayload) => void;
	cleanup?: () => void;
}

export class NativeUiController {
	private readonly bridge: NativeUiBridge;
	private readonly pendingDecisions = new Map<string, PendingDecision>();
	private readonly pendingEditorReads = new Map<string, PendingEditorRead>();
	private readonly viewGenerations = new Map<string, number>();
	private readonly nextViewGeneration = new Map<string, number>();
	private notifySeq = 0;
	private workingVisible = true;
	private workingMessage: string | undefined;
	private hiddenThinkingLabel: string | undefined;
	private toolsExpanded = false;
	private uiGeneration = 0;
	private readonly trackedStatuses = new Map<string, { text: string; gen: number }>();
	private readonly trackedWidgets = new Map<string, { lines: string[]; placement: WidgetPlacement; gen: number }>();
	private extensionAdapter: NativeUiExtensionAdapter | undefined;
	readonly context: NativeExtensionUIContext;

	constructor(bridge: NativeUiBridge) {
		this.bridge = bridge;
		this.context = this.buildContext();
	}

	get uiBridge(): NativeUiBridge {
		return this.bridge;
	}

	attachExtensionAdapter(adapter: NativeUiExtensionAdapter | undefined): void {
		this.extensionAdapter = adapter;
	}

	handleDecisionReply(reply: DecisionReplyPayload): boolean {
		const pending = this.pendingDecisions.get(reply.requestId);
		if (!pending) return false;
		this.pendingDecisions.delete(reply.requestId);
		if (pending.timer) clearTimeout(pending.timer);
		pending.cleanup?.();
		pending.resolve(reply);
		return true;
	}

	handleEditorReadReply(reply: EditorReadTextReplyPayload): boolean {
		const pending = this.pendingEditorReads.get(reply.requestId);
		if (!pending) return false;
		this.pendingEditorReads.delete(reply.requestId);
		pending.cleanup?.();
		pending.resolve(reply);
		return true;
	}

	cancelAllPending(reason: string): void {
		const connected = this.bridge.isConnected();
		for (const [requestId, pending] of this.pendingDecisions) {
			if (pending.timer) clearTimeout(pending.timer);
			pending.cleanup?.();
			if (connected) {
				this.bridge.sendDecisionDismiss({ requestId, reason });
			}
			pending.resolve({ requestId, cancelled: true, confirmed: false });
		}
		this.pendingDecisions.clear();
		for (const [requestId, pending] of this.pendingEditorReads) {
			pending.cleanup?.();
			pending.resolve({ requestId, draftRev: 0, text: "", cancelled: true });
		}
		this.pendingEditorReads.clear();
		if (connected) {
			for (const viewId of this.viewGenerations.keys()) {
				this.bridge.sendViewClose(viewId, reason);
			}
		}
		this.viewGenerations.clear();
		this.workingVisible = false;
		this.workingMessage = undefined;
		this.hiddenThinkingLabel = undefined;
	}

	get pendingDecisionCount(): number {
		return this.pendingDecisions.size;
	}

	getViewGeneration(viewId: string): number | undefined {
		return this.viewGenerations.get(viewId);
	}

	attachBridgeRegistry(symbol: symbol, registry: unknown): void {
		Object.defineProperty(this.context, symbol, {
			value: registry,
			configurable: true,
			enumerable: true,
			writable: false,
		});
	}

	markTransitionStart(): number {
		return ++this.uiGeneration;
	}

	clearTrackedUiBefore(gen: number): void {
		const connected = this.bridge.isConnected();
		for (const [key, entry] of this.trackedStatuses) {
			if (entry.gen >= gen) continue;
			this.trackedStatuses.delete(key);
			if (connected) this.bridge.sendStatus(key, null);
		}
		for (const [key, entry] of this.trackedWidgets) {
			if (entry.gen >= gen) continue;
			this.trackedWidgets.delete(key);
			if (connected) this.bridge.sendWidget(key, null, entry.placement);
		}
	}

	replayTrackedUiSince(gen: number): void {
		const connected = this.bridge.isConnected();
		for (const [key, entry] of this.trackedStatuses) {
			if (entry.gen < gen) {
				this.trackedStatuses.delete(key);
			} else if (connected) {
				this.bridge.sendStatus(key, entry.text);
			}
		}
		for (const [key, entry] of this.trackedWidgets) {
			if (entry.gen < gen) {
				this.trackedWidgets.delete(key);
			} else if (connected) {
				this.bridge.sendWidget(key, entry.lines, entry.placement);
			}
		}
		if (connected) this.extensionAdapter?.replayComponentWidgets?.();
	}

	setWorkingState(visible: boolean, message?: string, hiddenThinkingLabel?: string): void {
		this.workingVisible = visible;
		this.workingMessage = message;
		this.hiddenThinkingLabel = hiddenThinkingLabel;
		this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
	}

	private openDecisionInternal(
		spec: Omit<DecisionOpenPayload, "requestId">,
		opts?: NativeUiDialogOptions,
	): Promise<DecisionReplyPayload> {
		const requestId = `dec-${randomUUID()}`;
		if (!this.bridge.isConnected() || opts?.signal?.aborted) {
			return Promise.resolve({ requestId, cancelled: true, confirmed: false });
		}
		const deadlineMs = opts?.timeout && opts.timeout > 0 ? Date.now() + opts.timeout : spec.deadlineMs;
		const payload: DecisionOpenPayload = {
			...spec,
			requestId,
			...(deadlineMs !== undefined ? { deadlineMs } : {}),
		};

		return new Promise<DecisionReplyPayload>((resolve) => {
			const entry: PendingDecision = { resolve };
			if (opts?.timeout && opts.timeout > 0) {
				entry.timer = setTimeout(() => {
					if (!this.pendingDecisions.delete(requestId)) return;
					entry.cleanup?.();
					if (this.bridge.isConnected()) {
						this.bridge.sendDecisionDismiss({ requestId, reason: "timeout" });
					}
					resolve({ requestId, timedOut: true, cancelled: true, confirmed: false });
				}, opts.timeout);
			}
			if (opts?.signal) {
				const onAbort = () => {
					if (!this.pendingDecisions.delete(requestId)) return;
					if (entry.timer) clearTimeout(entry.timer);
					if (this.bridge.isConnected()) {
						this.bridge.sendDecisionDismiss({ requestId, reason: "aborted" });
					}
					resolve({ requestId, cancelled: true, confirmed: false });
				};
				opts.signal.addEventListener("abort", onAbort, { once: true });
				entry.cleanup = () => opts.signal?.removeEventListener("abort", onAbort);
			}
			this.pendingDecisions.set(requestId, entry);
			this.bridge.sendDecisionOpen(payload);
		});
	}

	private readEditorTextInternal(signal?: AbortSignal): Promise<EditorReadTextReplyPayload> {
		const requestId = `ed-${randomUUID()}`;
		if (!this.bridge.isConnected() || signal?.aborted) {
			return Promise.resolve({ requestId, draftRev: 0, text: "", cancelled: true });
		}
		return new Promise<EditorReadTextReplyPayload>((resolve) => {
			const entry: PendingEditorRead = { resolve };
			if (signal) {
				const onAbort = () => {
					if (!this.pendingEditorReads.delete(requestId)) return;
					resolve({ requestId, draftRev: 0, text: "", cancelled: true });
				};
				signal.addEventListener("abort", onAbort, { once: true });
				entry.cleanup = () => signal.removeEventListener("abort", onAbort);
			}
			this.pendingEditorReads.set(requestId, entry);
			this.bridge.sendEditorReadText(requestId);
		});
	}

	private buildContext(): NativeExtensionUIContext {
		const self = this;
		return {
			mode: "native-ui",
			capabilities: NATIVE_UI_CAPABILITIES,
			select: async (title, options, opts) => {
				const reply = await this.openDecisionInternal(
					{
						kind: "select",
						title,
						options: options.map((label, idx) => ({ id: String(idx), label })),
						blockedKind: opts?.blockedKind ?? "question",
						cancellable: true,
					},
					opts,
				);
				if (reply.cancelled || reply.timedOut) return undefined;
				if (reply.value !== undefined && options.includes(reply.value)) return reply.value;
				if (reply.choiceId !== undefined) {
					const index = Number(reply.choiceId);
					if (Number.isInteger(index) && index >= 0 && index < options.length) return options[index];
					if (options.includes(reply.choiceId)) return reply.choiceId;
				}
				return undefined;
			},
			confirm: async (title, message, opts) => {
				const reply = await this.openDecisionInternal(
					{
						kind: "confirm",
						title,
						message,
						blockedKind: opts?.blockedKind ?? "permission",
						cancellable: true,
					},
					opts,
				);
				if (reply.cancelled || reply.timedOut) return false;
				return reply.confirmed === true;
			},
			input: async (title, placeholder, opts) => {
				const reply = await this.openDecisionInternal(
					{
						kind: "input",
						title,
						...(placeholder !== undefined ? { placeholder } : {}),
						blockedKind: opts?.blockedKind ?? "question",
						cancellable: true,
					},
					opts,
				);
				return reply.cancelled || reply.timedOut ? undefined : reply.value;
			},
			editor: async (title, prefill, opts) => {
				const reply = await this.openDecisionInternal(
					{
						kind: "editor",
						title,
						...(prefill !== undefined ? { prefill } : {}),
						blockedKind: opts?.blockedKind ?? "input",
						cancellable: true,
					},
					opts,
				);
				return reply.cancelled || reply.timedOut ? undefined : reply.value;
			},
			openDecision: (payload, opts) => this.openDecisionInternal(payload, opts),
			openView: (kind, title, state, customId) => {
				const viewId = customId ?? `view-${randomUUID()}`;
				const generation = (this.nextViewGeneration.get(viewId) ?? 0) + 1;
				this.nextViewGeneration.set(viewId, generation);
				this.viewGenerations.set(viewId, generation);
				this.bridge.sendViewOpen(viewId, kind, title, generation, state);
				return { viewId, generation };
			},
			patchView: (viewId, patch) => {
				let generation = this.viewGenerations.get(viewId);
				if (generation === undefined) {
					generation = (this.nextViewGeneration.get(viewId) ?? 0) + 1;
					this.nextViewGeneration.set(viewId, generation);
					this.viewGenerations.set(viewId, generation);
				}
				this.bridge.sendViewStatePatch(viewId, generation, patch);
				return generation;
			},
			closeView: (viewId, reason) => {
				this.viewGenerations.delete(viewId);
				this.bridge.sendViewClose(viewId, reason);
			},
			notify: (message, type = "info") => {
				this.notifySeq += 1;
				this.bridge.sendNotify(type, message);
			},
			getNotifySeq: () => this.notifySeq,
			setStatus: (key, text) => {
				if ((!key.startsWith("metis:") || key === "metis:telemetry") && key !== "codex-summary") {
					if (text === undefined) this.trackedStatuses.delete(key);
					else this.trackedStatuses.set(key, { text, gen: this.uiGeneration });
				}
				this.bridge.sendStatus(key, text ?? null);
			},
			setWorkingMessage: (message) => {
				this.workingMessage = message;
				this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
			},
			setWorkingVisible: (visible) => {
				this.workingVisible = visible;
				this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
			},
			setWorkingIndicator: () => {
			},
			setHiddenThinkingLabel: (label) => {
				this.hiddenThinkingLabel = label;
				this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
			},
			setWidget: (key, content, options) => {
				const placement: WidgetPlacement = options?.placement === "belowEditor" ? "below_editor" : "above_editor";
				if (typeof content === "function") {
					if (this.extensionAdapter) {
						this.trackedWidgets.delete(key);
						this.extensionAdapter.setComponentWidget(key, content, placement);
						return;
					}
					throw new NativeUiUnsupportedError(
						"setWidget(component)",
						"only string[] widgets are supported in mode \"native-ui\"",
					);
				}
				if (content === undefined && this.extensionAdapter) {
					this.trackedWidgets.delete(key);
					this.extensionAdapter.setComponentWidget(key, undefined, placement);
					return;
				}
				this.extensionAdapter?.setComponentWidget(key, undefined, placement, false);
				if (!content || content.length === 0) this.trackedWidgets.delete(key);
				else this.trackedWidgets.set(key, { lines: content, placement, gen: this.uiGeneration });
				this.bridge.sendWidget(key, content ?? null, placement);
			},
			setFooter: () => {
				throw new NativeUiUnsupportedError("setFooter");
			},
			setHeader: () => {
				throw new NativeUiUnsupportedError("setHeader");
			},
			setTitle: (title) => {
				this.bridge.sendTitle(title);
			},
			custom: <T>(factory: unknown, options?: unknown): Promise<T> => {
				if (this.extensionAdapter && typeof factory === "function") {
					return this.extensionAdapter.openCustomOverlay<T>(
						factory as (...args: unknown[]) => unknown,
						options,
					);
				}
				return Promise.reject(new NativeUiUnsupportedError("custom"));
			},
			onTerminalInput: () => {
				throw new NativeUiUnsupportedError("onTerminalInput");
			},
			pasteToEditor: (text) => {
				this.bridge.sendEditorSetText(text, true);
			},
			setEditorText: (text) => {
				this.bridge.sendEditorSetText(text, false);
			},
			getEditorText: () => "",
			readEditorText: (signal) => this.readEditorTextInternal(signal),
			addAutocompleteProvider: (factory) => {
				if (this.extensionAdapter && typeof factory === "function") {
					this.extensionAdapter.addAutocompleteProvider(factory as (...args: unknown[]) => unknown);
					return;
				}
				throw new NativeUiUnsupportedError("addAutocompleteProvider");
			},
			setEditorComponent: () => {
				throw new NativeUiUnsupportedError("setEditorComponent");
			},
			getEditorComponent: () => undefined,
			get theme() {
				return self.extensionAdapter?.getTheme();
			},
			getAllThemes: () => this.extensionAdapter?.listThemes() ?? [],
			getTheme: (name) => this.extensionAdapter?.getThemeByName(name),
			setTheme: () => ({ success: false, error: 'Theme rendering is owned by the native client in mode "native-ui"' }),
			getToolsExpanded: () => this.extensionAdapter?.getToolsExpanded?.() ?? this.toolsExpanded,
			setToolsExpanded: (expanded) => {
				this.toolsExpanded = expanded;
				this.extensionAdapter?.setToolsExpanded(expanded);
			},
		};
	}
}
