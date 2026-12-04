export const NATIVE_UI_MODE = "native-ui" as const;
export const METIS_BRIDGE_REGISTRY_SYMBOL = Symbol.for("metis-pi.native-bridge-registry.v1");

/** Runtime check compatible with both stock Pi 1.8.0 types and native-host patch 0039. */
export function isNativeUiMode(ctx: unknown): boolean {
	return Boolean(ctx && typeof ctx === "object" && (ctx as { mode?: unknown }).mode === NATIVE_UI_MODE);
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
