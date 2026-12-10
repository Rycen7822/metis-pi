import type { ActionPayload, CompletionQueryPayload, CompletionResultPayload, NativeViewKind } from "../protocol-types.ts";
import type { BridgeActionContext, MetisBridge, MetisBridgeHost } from "./types.ts";

/** Coded bridge action error surfaced verbatim to the Rust client via protocol `response.error.code`. */
export class BridgeActionError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "BridgeActionError";
		this.code = code;
	}
}

export function asPayloadRecord(payload: unknown): Record<string, unknown> {
	return payload && typeof payload === "object" ? (payload as Record<string, unknown>) : {};
}

export function truncateUtf8(text: string, maxBytes: number): string {
	if (Buffer.byteLength(text, "utf8") <= maxBytes) return text;
	let lo = 0;
	let hi = text.length;
	while (lo < hi) {
		const mid = (lo + hi + 1) >> 1;
		if (Buffer.byteLength(text.slice(0, mid), "utf8") <= maxBytes) lo = mid;
		else hi = mid - 1;
	}
	if (lo > 0 && text.charCodeAt(lo - 1) >= 0xd800 && text.charCodeAt(lo - 1) <= 0xdbff) lo -= 1;
	return text.slice(0, lo);
}

export function registerInMap<K, V>(map: Map<K, V>, key: K, value: V): () => void {
	map.set(key, value);
	return () => {
		if (map.get(key) === value) map.delete(key);
	};
}

export function emptyCompletionResult(query: CompletionQueryPayload): CompletionResultPayload {
	return {
		draftRev: query.draftRev,
		coordUnit: query.coordUnit,
		replaceStart: query.cursor,
		replaceEnd: query.cursor,
		items: [],
	};
}

export interface ViewSlotHost<K extends NativeViewKind = NativeViewKind> {
	openView(kind: K, title: string, state: unknown, viewId?: string): { viewId: string; generation: number };
	patchView(viewId: string, patch: unknown): number;
	closeView(viewId: string, reason?: string): void;
}

export class ManagedViewSlot<K extends NativeViewKind> {
	private openFlag = false;
	readonly viewId: string;
	readonly kind: K;
	readonly title: string;

	constructor(viewId: string, kind: K, title: string) {
		this.viewId = viewId;
		this.kind = kind;
		this.title = title;
	}

	get isOpen(): boolean {
		return this.openFlag;
	}

	openOrPatch<T>(host: ViewSlotHost<K> | undefined, buildState: () => T): T {
		const wasOpen = this.openFlag;
		this.openFlag = true;
		const state = buildState();
		if (!wasOpen) {
			host?.openView(this.kind, this.title, state, this.viewId);
		} else {
			host?.patchView(this.viewId, state);
		}
		return state;
	}

	patchIfOpen(host: ViewSlotHost<K> | undefined, buildState: () => unknown): void {
		if (!this.openFlag || !host) return;
		host.patchView(this.viewId, buildState());
	}

	close(host: ViewSlotHost<K> | undefined, reason = "user_closed"): void {
		if (!this.openFlag) return;
		this.openFlag = false;
		host?.closeView(this.viewId, reason);
	}
}

export abstract class SingleViewBridge<TController, K extends NativeViewKind> implements MetisBridge {
	readonly id: string;
	protected host: MetisBridgeHost | undefined;
	protected controller: TController | undefined;
	protected readonly view: ManagedViewSlot<K>;
	private unregisterAction: (() => void) | undefined;

	constructor(id: string, viewId: string, kind: K, title: string, controller?: TController) {
		this.id = id;
		this.view = new ManagedViewSlot(viewId, kind, title);
		this.controller = controller;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
		this.unregisterAction?.();
		this.unregisterAction = host.registerActionHandler(this.view.viewId, (action, ctx) =>
			this.handleAction(action, ctx),
		);
	}

	setController(controller: TController | undefined): void {
		this.controller = controller;
	}

	abstract close(reason?: string): void;

	onSessionTransition(reason: string): void {
		this.close(reason);
	}

	dispose(reason: string): void {
		this.onSessionTransition(reason);
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		this.host = undefined;
	}

	protected abstract handleAction(action: ActionPayload, ctx: BridgeActionContext): unknown;
}
