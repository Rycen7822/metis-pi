import type { NativeExtensionUIContext, NativeUiDialogOptions } from "../native-ui-context.ts";
import type {
	ActionPayload,
	BlockDeltaPayload,
	CompletionQueryPayload,
	CompletionResultPayload,
	DecisionOpenPayload,
	NativeViewKind,
	NotifyLevel,
	RunSettledPayload,
	RunStartedPayload,
	ToolFinishedPayload,
	ToolPreviewPayload,
	ToolStartedPayload,
} from "../protocol-types.ts";
import {
	METIS_BRIDGE_REGISTRY_SYMBOL,
	type BridgeActionHandler,
	type CancellableOpHandler,
	type CompletionSourceProvider,
	type MetisBridge,
	type MetisBridgeHost,
} from "./types.ts";

export interface MetisBridgeRegistryOptions {
	readonly ui: NativeExtensionUIContext;
	getViewGeneration(viewId: string): number | undefined;
	getSessionEpoch(): number;
	setWorking(visible: boolean, message?: string, hiddenThinkingLabel?: string): void;
	emitStreamStarted(payload: RunStartedPayload): void;
	emitBlockDelta(payload: BlockDeltaPayload): void;
	emitToolStarted(payload: ToolStartedPayload): void;
	emitToolPreview(payload: ToolPreviewPayload): void;
	emitToolFinished(payload: ToolFinishedPayload): void;
	emitRunSettled(payload: RunSettledPayload): void;
}

export class StaleViewActionError extends Error {
	readonly code = "STALE_GENERATION" as const;
	constructor(target: string, received: number, expected: number) {
		super(`Stale action for "${target}": generation ${received} !== active ${expected}`);
		this.name = "StaleViewActionError";
	}
}

/**
 * Pluggable registry binding pure-data Metis domain bridges to `NativeHostServer`.
 * Zero `@earendil-works/pi-tui` imports; every registration returns a clean disposer.
 */
export class MetisBridgeRegistry {
	private readonly bridges = new Map<string, MetisBridge>();
	private readonly actionHandlers = new Map<string, BridgeActionHandler>();
	private readonly cancellableOps = new Map<string, CancellableOpHandler>();
	private readonly completionProviders = new Map<string, CompletionSourceProvider>();
	readonly host: MetisBridgeHost;

	constructor(options: MetisBridgeRegistryOptions) {
		this.host = {
			ui: options.ui,
			openView: (kind: NativeViewKind, title: string, state: unknown, viewId?: string) =>
				options.ui.openView(kind, title, state, viewId),
			patchView: (viewId: string, patch: unknown) => options.ui.patchView(viewId, patch),
			closeView: (viewId: string, reason?: string) => options.ui.closeView(viewId, reason),
			getViewGeneration: (viewId: string) => options.getViewGeneration(viewId),
			openDecision: (payload: Omit<DecisionOpenPayload, "requestId">, opts?: NativeUiDialogOptions) =>
				options.ui.openDecision(payload, opts),
			setStatus: (key: string, text: string | undefined) => options.ui.setStatus(key, text),
			setWidget: (key: string, lines: string[] | undefined, placement?: "aboveEditor" | "belowEditor") =>
				options.ui.setWidget(key, lines, placement ? { placement } : undefined),
			setWorking: (visible: boolean, message?: string, hiddenThinkingLabel?: string) =>
				options.setWorking(visible, message, hiddenThinkingLabel),
			notify: (level: NotifyLevel, message: string) => options.ui.notify(message, level),
			emitStreamStarted: (payload) => options.emitStreamStarted(payload),
			emitBlockDelta: (payload) => options.emitBlockDelta(payload),
			emitToolStarted: (payload) => options.emitToolStarted(payload),
			emitToolPreview: (payload) => options.emitToolPreview(payload),
			emitToolFinished: (payload) => options.emitToolFinished(payload),
			emitRunSettled: (payload) => options.emitRunSettled(payload),
			registerActionHandler: (target, handler) => this.registerActionHandler(target, handler),
			registerCancellableOp: (opId, onCancel) => this.registerCancellableOp(opId, onCancel),
			registerCompletionProvider: (provider) => this.registerCompletionProvider(provider),
			getSessionEpoch: () => options.getSessionEpoch(),
		};
	}

	register<T extends MetisBridge>(bridge: T): () => void {
		const previous = this.bridges.get(bridge.id);
		if (previous && previous !== bridge) {
			void previous.dispose?.("replaced");
		}
		this.bridges.set(bridge.id, bridge);
		bridge.attach(this.host);
		return () => {
			if (this.bridges.get(bridge.id) === bridge) {
				this.bridges.delete(bridge.id);
				void bridge.dispose?.("unregistered");
			}
		};
	}

	get<T extends MetisBridge>(id: string): T | undefined {
		return this.bridges.get(id) as T | undefined;
	}

	listBridgeIds(): string[] {
		return [...this.bridges.keys()];
	}

	registerActionHandler(target: string, handler: BridgeActionHandler): () => void {
		this.actionHandlers.set(target, handler);
		return () => {
			if (this.actionHandlers.get(target) === handler) {
				this.actionHandlers.delete(target);
			}
		};
	}

	registerCancellableOp(opId: string, onCancel: CancellableOpHandler): () => void {
		this.cancellableOps.set(opId, onCancel);
		return () => {
			if (this.cancellableOps.get(opId) === onCancel) {
				this.cancellableOps.delete(opId);
			}
		};
	}

	registerCompletionProvider(provider: CompletionSourceProvider): () => void {
		this.completionProviders.set(provider.id, provider);
		return () => {
			if (this.completionProviders.get(provider.id) === provider) {
				this.completionProviders.delete(provider.id);
			}
		};
	}

	hasCompletionProviders(): boolean {
		return this.completionProviders.size > 0;
	}

	get activeCancellableOpIds(): string[] {
		return [...this.cancellableOps.keys()];
	}

	async dispatchAction(action: ActionPayload, signal: AbortSignal): Promise<{ handled: boolean; result?: unknown }> {
		const handler = this.actionHandlers.get(action.target);
		if (!handler) return { handled: false };
		const currentGeneration = this.host.getViewGeneration(action.target);
		if (currentGeneration !== undefined && action.generation > 0 && action.generation !== currentGeneration) {
			throw new StaleViewActionError(action.target, action.generation, currentGeneration);
		}
		const result = await handler(action, { signal, currentGeneration });
		return { handled: true, result };
	}

	async cancelOp(opId: string, reason = "cancelled"): Promise<boolean> {
		const handler = this.cancellableOps.get(opId);
		if (!handler) return false;
		this.cancellableOps.delete(opId);
		await handler(reason);
		return true;
	}

	async queryCompletions(
		query: CompletionQueryPayload,
		signal: AbortSignal,
		fallback?: (query: CompletionQueryPayload, signal: AbortSignal) => Promise<CompletionResultPayload>,
	): Promise<CompletionResultPayload> {
		const providers = [...this.completionProviders.values()].sort((a, b) => (b.priority ?? 0) - (a.priority ?? 0));
		for (const provider of providers) {
			if (signal.aborted) break;
			const result = await provider.query(query, signal);
			if (signal.aborted) break;
			if (result && result.items.length > 0) return result;
		}
		if (!signal.aborted && fallback) {
			return fallback(query, signal);
		}
		return {
			draftRev: query.draftRev,
			coordUnit: query.coordUnit,
			replaceStart: query.cursor,
			replaceEnd: query.cursor,
			items: [],
		};
	}

	async onSessionTransition(reason: string): Promise<void> {
		for (const [opId, handler] of [...this.cancellableOps.entries()]) {
			this.cancellableOps.delete(opId);
			try {
				await handler(reason);
			} catch {
				// Transition cleanup must not abort sibling bridge cleanup.
			}
		}
		for (const bridge of this.bridges.values()) {
			try {
				await bridge.onSessionTransition?.(reason);
			} catch {
				// Best-effort bridge reset on session switch.
			}
		}
	}

	async dispose(reason: string): Promise<void> {
		await this.onSessionTransition(reason);
		for (const bridge of [...this.bridges.values()]) {
			try {
				await bridge.dispose?.(reason);
			} catch {
				// Ignore teardown errors during shutdown.
			}
		}
		this.bridges.clear();
		this.actionHandlers.clear();
		this.cancellableOps.clear();
		this.completionProviders.clear();
	}
}

export function getNativeBridgeRegistry(ui: unknown): MetisBridgeRegistry | undefined {
	if (!ui || typeof ui !== "object") return undefined;
	const value = (ui as Record<symbol, unknown>)[METIS_BRIDGE_REGISTRY_SYMBOL];
	return value instanceof MetisBridgeRegistry ? value : undefined;
}
