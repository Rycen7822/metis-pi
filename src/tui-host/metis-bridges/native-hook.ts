export const NATIVE_UI_MODE = "native-ui" as const;
export const METIS_BRIDGE_REGISTRY_SYMBOL = Symbol.for("metis-pi.native-bridge-registry.v1");
const NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL = Symbol.for("metis-pi.native-ui-host-active-count.v1");

/** Runtime check compatible with both stock Pi 1.8.0 types and native-host patch 0039. */
export function isNativeUiMode(ctx: unknown): boolean {
	return Boolean(ctx && typeof ctx === "object" && (ctx as { mode?: unknown }).mode === NATIVE_UI_MODE);
}

/**
 * Acquires a process-level native-ui host lease (shared across ESM/jiti module realms via global symbol).
 * Extensions that run at factory load time without an `ExtensionContext` (e.g. `extensions/skill-entry.ts`)
 * check `isNativeUiHostActive()` to stay inert under `mode: "native-ui"` without relying on env vars.
 */
export function acquireNativeUiHostLease(): () => void {
	const store = globalThis as Record<symbol, unknown>;
	const current = typeof store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] === "number"
		? (store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] as number)
		: 0;
	store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] = current + 1;
	let released = false;
	return () => {
		if (released) return;
		released = true;
		const count = typeof store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] === "number"
			? (store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] as number)
			: 0;
		store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] = Math.max(0, count - 1);
	};
}

/** Returns true while a `NativeHostServer` is active in this process (or `METIS_NATIVE_UI=1` is set). */
export function isNativeUiHostActive(): boolean {
	const store = globalThis as Record<symbol, unknown>;
	const count = typeof store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] === "number"
		? (store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] as number)
		: 0;
	return count > 0 || process.env["METIS_NATIVE_UI"] === "1";
}

export interface NativeBridgeRegistryLookup {
	get<T = unknown>(id: string): T | undefined;
	register(bridge: unknown): () => void;
}

export function getNativeBridgeRegistryLookup(ui: unknown): NativeBridgeRegistryLookup | undefined {
	if (!ui || typeof ui !== "object") return undefined;
	const value = (ui as Record<symbol, unknown>)[METIS_BRIDGE_REGISTRY_SYMBOL];
	if (!value || typeof value !== "object") return undefined;
	const candidate = value as Partial<NativeBridgeRegistryLookup>;
	if (typeof candidate.get !== "function" || typeof candidate.register !== "function") return undefined;
	return candidate as NativeBridgeRegistryLookup;
}

/** Looks up or lazily constructs and registers a bridge on the active native-ui registry. */
export function ensureNativeBridge<T extends { id: string }>(
	ui: unknown,
	id: string,
	create: () => T,
): T | undefined {
	const registry = getNativeBridgeRegistryLookup(ui);
	if (!registry) return undefined;
	let bridge = registry.get<T>(id);
	if (!bridge) {
		bridge = create();
		registry.register(bridge);
	}
	return bridge;
}
