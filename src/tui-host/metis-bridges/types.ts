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

export const NATIVE_UI_MODE = "native-ui" as const;
export const METIS_BRIDGE_REGISTRY_SYMBOL = Symbol.for("metis-pi.native-bridge-registry.v1");

/** Runtime check compatible with both stock Pi 1.8.0 types and native-host patch 0039. */
export function isNativeUiMode(ctx: unknown): boolean {
	return Boolean(ctx && typeof ctx === "object" && (ctx as { mode?: unknown }).mode === NATIVE_UI_MODE);
}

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
}

export interface MetisBridge {
	readonly id: string;
	attach(host: MetisBridgeHost): void;
	onSessionTransition?(reason: string): Promise<void> | void;
	dispose?(reason: string): Promise<void> | void;
}
