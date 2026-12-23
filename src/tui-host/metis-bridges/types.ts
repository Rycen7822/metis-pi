import type { NativeExtensionUIContext, NativeUiDialogOptions } from "../native-ui-context.ts";
import type {
	ActionPayload,
	BlockDeltaPayload,
	CompletionQueryPayload,
	CompletionResultPayload,
	DecisionOpenPayload,
	DecisionReplyPayload,
	NativeViewKind,
	NotifyLevel,
	RunSettledPayload,
	RunStartedPayload,
	ToolFinishedPayload,
	ToolPreviewPayload,
	ToolStartedPayload,
} from "../protocol-types.ts";

export {
	METIS_BRIDGE_REGISTRY_SYMBOL,
	NATIVE_UI_MODE,
	acquireNativeUiHostLease,
	ensureNativeBridge,
	getNativeBridgeRegistryLookup,
	isNativeUiHostActive,
	isNativeUiMode,
	type NativeBridgeRegistryLookup,
} from "./native-hook.ts";

export interface BridgeActionContext {
	readonly signal: AbortSignal;
	readonly currentGeneration: number | undefined;
}

export type BridgeActionHandler = (action: ActionPayload, ctx: BridgeActionContext) => Promise<unknown> | unknown;
export type CancellableOpHandler = (reason: string) => Promise<void> | void;

export interface CompletionSourceProvider {
	readonly id: string;
	readonly priority?: number;
	query(query: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload | null> | CompletionResultPayload | null;
}

export interface MetisBridgeHost {
	readonly ui: NativeExtensionUIContext;
	openView(kind: NativeViewKind, title: string, state: unknown, viewId?: string): { viewId: string; generation: number };
	patchView(viewId: string, patch: unknown): number;
	closeView(viewId: string, reason?: string): void;
	getViewGeneration(viewId: string): number | undefined;
	openDecision(payload: Omit<DecisionOpenPayload, "requestId">, opts?: NativeUiDialogOptions): Promise<DecisionReplyPayload>;
	setStatus(key: string, text: string | undefined): void;
	setWidget(key: string, lines: string[] | undefined, placement?: "aboveEditor" | "belowEditor"): void;
	setWorking(visible: boolean, message?: string, hiddenThinkingLabel?: string): void;
	notify(level: NotifyLevel, message: string): void;
	emitStreamStarted(payload: RunStartedPayload): void;
	emitBlockDelta(payload: BlockDeltaPayload): void;
	emitToolStarted(payload: ToolStartedPayload): void;
	emitToolPreview(payload: ToolPreviewPayload): void;
	emitToolFinished(payload: ToolFinishedPayload): void;
	emitRunSettled(payload: RunSettledPayload): void;
	registerActionHandler(target: string, handler: BridgeActionHandler): () => void;
	registerCancellableOp(opId: string, onCancel: CancellableOpHandler): () => void;
	registerCompletionProvider(provider: CompletionSourceProvider): () => void;
	getSessionEpoch(): number;
	getBillingLabel?(): string | undefined;
}

export interface MetisBridge {
	readonly id: string;
	attach(host: MetisBridgeHost): void;
	onSessionTransition?(reason: string): Promise<void> | void;
	dispose?(reason: string): Promise<void> | void;
}
