import { readFileSync } from "node:fs";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import type { AppearanceAPI } from "../src/appearance/runtime.ts";
import { createEventProxy, lazyModule, lazyRequireSync } from "../src/lazy-extension.ts";
import {
	APPEARANCE_BRIDGE_ID,
	AppearanceMetricsBridge,
	type AppearanceEventBusLike,
} from "../src/tui-host/metis-bridges/appearance.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

type CommandHandler = (args: string, ctx: ExtensionContext) => Promise<void> | void;

const APPEARANCE_EVENTS = [
	"session_start",
	"session_shutdown",
	"agent_start",
	"turn_start",
	"agent_end",
	"agent_settled",
	"model_select",
	"thinking_level_select",
	"session_compact_failed",
	"session_tree",
	"session_compact",
	"ui_prompt_start",
	"ui_prompt_end",
	"tool_execution_start",
	"tool_execution_end",
	"message_start",
	"message_update",
	"message_end",
] as const;

const loadTuiEntryAsync = lazyModule(() => import("../src/appearance/tui-entry.ts"));
const loadTuiEntryMod = lazyRequireSync<{ default: (pi: AppearanceAPI) => void }>(
	import.meta.url,
	"../src/appearance/tui-entry.ts",
	typeof require === "function" ? require : undefined,
);

let cachedAppearanceVersion: string | undefined;
function readAppearanceVersion(): string | undefined {
	if (cachedAppearanceVersion !== undefined) return cachedAppearanceVersion || undefined;
	try {
		const raw = readFileSync(new URL("../package.json", import.meta.url), "utf8");
		const version = (JSON.parse(raw) as { version?: unknown }).version;
		cachedAppearanceVersion = typeof version === "string" && version.length > 0 ? version : "";
	} catch {
		cachedAppearanceVersion = "";
	}
	return cachedAppearanceVersion || undefined;
}

let cachedPiVersion: string | undefined;
function readPiVersion(): string | undefined {
	if (cachedPiVersion !== undefined) return cachedPiVersion || undefined;
	const candidates: (string | URL)[] = [];
	if (typeof process.argv[1] === "string" && process.argv[1].length > 0) {
		try {
			const entryUrl = new URL(`file://${process.argv[1]}`);
			candidates.push(
				new URL("../@earendil-works/pi-coding-agent/package.json", entryUrl),
				new URL("../../@earendil-works/pi-coding-agent/package.json", entryUrl),
				new URL("../package.json", entryUrl),
			);
		} catch {}
	}
	candidates.push(
		new URL("../node_modules/@earendil-works/pi-coding-agent/package.json", import.meta.url),
		new URL("../../@earendil-works/pi-coding-agent/package.json", import.meta.url),
	);
	for (const candidate of candidates) {
		try {
			const raw = readFileSync(candidate, "utf8");
			const parsed = JSON.parse(raw) as { name?: unknown; version?: unknown };
			if (parsed.name === "@earendil-works/pi-coding-agent" && typeof parsed.version === "string" && parsed.version.length > 0) {
				cachedPiVersion = parsed.version;
				return parsed.version;
			}
		} catch {}
	}
	cachedPiVersion = "";
	return undefined;
}

const CONDENSE_REWRITE_CUSTOM_TYPES = new Set([
	"context-prune-summary",
	"context-prune-reset",
	"context-prune-truncate",
]);

function readPreviousRequestTokens(sm: Record<string, unknown>): number | null | undefined {
	if (typeof sm.getLeafId !== "function" || typeof sm.getEntryMetadata !== "function") return undefined;
	let leaf = (sm.getLeafId as () => string | null)();
	let rewritten = false;
	for (let hops = 0; hops < 256 && leaf; hops += 1) {
		const entry = asRecord((sm.getEntryMetadata as (id: string) => unknown)(leaf));
		const type = typeof entry.type === "string" ? entry.type : "";
		if (!type || type === "compaction" || type === "branch_summary") break;
		leaf = typeof entry.parentId === "string" ? entry.parentId : null;
		const customType = typeof entry.customType === "string" ? entry.customType : "";
		if ((type === "custom" || type === "custom_message") && CONDENSE_REWRITE_CUSTOM_TYPES.has(customType)) {
			rewritten = true;
		}
		if (type !== "message") continue;
		const msg = asRecord(entry.message);
		if (msg.role !== "assistant" || msg.stopReason === "error" || msg.stopReason === "aborted") continue;
		const usage = asRecord(msg.usage);
		const total = typeof usage.totalTokens === "number" && Number.isFinite(usage.totalTokens) ? usage.totalTokens : 0;
		const sum =
			(typeof usage.input === "number" ? usage.input : 0) +
			(typeof usage.output === "number" ? usage.output : 0) +
			(typeof usage.cacheRead === "number" ? usage.cacheRead : 0) +
			(typeof usage.cacheWrite === "number" ? usage.cacheWrite : 0);
		const tokens = total > 0 ? total : sum;
		if (Number.isFinite(tokens) && tokens > 0) return rewritten ? tokens : undefined;
	}
	return rewritten ? null : undefined;
}

function asRecord(value: unknown): Record<string, unknown> {
	return value && typeof value === "object" ? (value as Record<string, unknown>) : {};
}

export default function codexAppearance(pi: AppearanceAPI): void {
	const fullApi = pi as Partial<ExtensionAPI> & AppearanceAPI;
	let mode: "uninitialized" | "native-ui" | "tui" = "uninitialized";
	let nativeBridge: AppearanceMetricsBridge | undefined;
	let stopNativeEvents: (() => void) | undefined;
	let unsubMessageUpdate: (() => void) | undefined;

	let tuiCommandHandler: CommandHandler | undefined;
	const tuiProxy = createEventProxy(fullApi as ExtensionAPI, {
		registerCommand: (name: string, options: { handler: CommandHandler }) => {
			if (name === "codex-ui") tuiCommandHandler = options.handler;
		},
	});
	let tuiLoaded = false;

	const ensureTuiLoaded = (): void => {
		if (tuiLoaded) return;
		tuiLoaded = true;
		loadTuiEntryMod().default(tuiProxy.pi as unknown as AppearanceAPI);
	};
	const ensureTuiLoadedAsync = async (): Promise<void> => {
		if (tuiLoaded) return;
		const mod = await loadTuiEntryAsync();
		if (tuiLoaded) return;
		tuiLoaded = true;
		mod.default(tuiProxy.pi as unknown as AppearanceAPI);
	};
	const hasHostModules = (): boolean =>
		Boolean((globalThis as Record<symbol, unknown>)[Symbol.for("pi.host-modules.v1")]);

	const resolveToolSource = (toolName: string): string | undefined => {
		try {
			const found = pi.getAllTools().find((t) => t?.name === toolName);
			const sourceInfo = asRecord(asRecord(found).sourceInfo);
			return typeof sourceInfo.source === "string" ? sourceInfo.source : undefined;
		} catch {
			return undefined;
		}
	};

	const handleNativeEvent = (eventName: string, event: unknown, ctx: unknown): void => {
		const bridge = nativeBridge;
		if (!bridge) return;
		const ev = asRecord(event);
		const c = asRecord(ctx);
		switch (eventName) {
			case "agent_start":
				bridge.onAgentStart();
				return;
			case "turn_start":
				bridge.onTurnStart();
				return;
			case "message_start":
				bridge.onMessageStart(ev.message as Record<string, unknown> | undefined);
				return;
			case "message_update":
				bridge.onMessageUpdate(ev as Parameters<AppearanceMetricsBridge["onMessageUpdate"]>[0]);
				return;
			case "message_end":
				bridge.onMessageEnd(ev.message as Record<string, unknown> | undefined);
				return;
			case "tool_execution_start":
				if (typeof ev.toolCallId === "string" && typeof ev.toolName === "string") {
					bridge.onToolExecutionStart({
						toolCallId: ev.toolCallId,
						parentToolCallId: typeof ev.parentToolCallId === "string" ? ev.parentToolCallId : undefined,
						toolName: ev.toolName,
						args: ev.args,
					});
				}
				return;
			case "tool_execution_end":
				if (typeof ev.toolCallId === "string" && typeof ev.toolName === "string") {
					bridge.onToolExecutionEnd({
						toolCallId: ev.toolCallId,
						toolName: ev.toolName,
						isError: ev.isError === true,
					});
				}
				return;
			case "ui_prompt_start":
				bridge.onUiPromptStart();
				return;
			case "ui_prompt_end":
				bridge.onUiPromptEnd();
				return;
			case "agent_end":
				bridge.onAgentEnd(Array.isArray(ev.messages) ? ev.messages : []);
				return;
			case "agent_settled":
				bridge.onAgentSettled({ aborted: ev.aborted === true });
				return;
			case "model_select":
				bridge.onModelSelect(
					(ev.model ?? c.model) as Record<string, unknown> | undefined,
					typeof c.thinkingLevel === "string" ? c.thinkingLevel : fullApi.getThinkingLevel?.(),
				);
				return;
			case "thinking_level_select":
				bridge.onModelSelect(
					c.model as Record<string, unknown> | undefined,
					typeof ev.level === "string"
						? ev.level
						: typeof c.thinkingLevel === "string"
							? c.thinkingLevel
							: fullApi.getThinkingLevel?.(),
				);
				return;
			case "session_tree":
			case "session_compact":
				bridge.onSessionStructureChange();
				return;
			case "session_shutdown":
				stopNativeEvents?.();
				stopNativeEvents = undefined;
				bridge.onSessionTransition("session_shutdown");
				nativeBridge = undefined;
				mode = "uninitialized";
				return;
			default:
				return;
		}
	};

	for (const eventName of APPEARANCE_EVENTS) {
		if (eventName === "session_start") {
			pi.on("session_start", (event, ctx) => {
				if (isNativeUiMode(ctx)) {
					mode = "native-ui";
					unsubMessageUpdate?.();
					unsubMessageUpdate = undefined;
					const bridge = ensureNativeBridge(
						(ctx as { ui?: unknown })?.ui,
						APPEARANCE_BRIDGE_ID,
						() => new AppearanceMetricsBridge(),
					) ?? new AppearanceMetricsBridge();
					nativeBridge = bridge;
					stopNativeEvents?.();
					stopNativeEvents = bridge.bindExtensionEvents(fullApi.events as AppearanceEventBusLike | undefined);
					const c = asRecord(ctx);
					const sm = asRecord(c.sessionManager);
					bridge.onSessionStart({
						appearanceVersion: readAppearanceVersion(),
						piVersion: readPiVersion(),
						sessionId: typeof sm.getSessionId === "function" ? (sm.getSessionId as () => string)() : undefined,
						cwd: typeof c.cwd === "string" ? c.cwd : undefined,
						model: c.model as Record<string, unknown> | undefined,
						thinkingLevel: typeof c.thinkingLevel === "string" ? c.thinkingLevel : fullApi.getThinkingLevel?.(),
						getContextUsage: typeof c.getContextUsage === "function" ? () => (c.getContextUsage as () => unknown)() : undefined,
						getPreviousRequestTokens: () => readPreviousRequestTokens(sm),
						getContextUsageStamp: () => {
							const sid = typeof sm.getSessionId === "function" ? (sm.getSessionId as () => string)() : "";
							const leaf = typeof sm.getLeafId === "function" ? String((sm.getLeafId as () => string | null)() ?? "") : "";
							const gen = typeof sm.getStoreGeneration === "function" ? String((sm.getStoreGeneration as () => number)()) : "0";
							const ep = typeof sm.getBranchViewEpoch === "function" ? String((sm.getBranchViewEpoch as () => number)()) : "0";
							return `${sid}\0${leaf}\0${gen}\0${ep}`;
						},
						getSessionUsageRollup:
							typeof sm.getIndexedRollup === "function" && typeof sm.getPostIndexMetadata === "function"
								? () => {
										const rollup = (sm.getIndexedRollup as () => {
											input: number;
											output: number;
											cacheRead: number;
											cacheWrite: number;
											cost?: number;
										} | undefined)();
										if (!rollup) return undefined;
										const postIndexEntries = (sm.getPostIndexMetadata as () => unknown[])();
										const hotTailEntries =
											typeof sm.getHotTailMetadata === "function"
												? (sm.getHotTailMetadata as () => unknown[])()
												: undefined;
										return { rollup, postIndexEntries, hotTailEntries };
									}
								: undefined,
						getSessionEntries:
							typeof sm.getEntriesMetadata === "function"
								? () => (sm.getEntriesMetadata as () => unknown[])()
								: typeof sm.getEntries === "function"
									? () => (sm.getEntries as () => unknown[])()
									: undefined,
						getToolSource: resolveToolSource,
					});
					return;
				}
				mode = "tui";
				if (!tuiLoaded && hasHostModules()) {
					return ensureTuiLoadedAsync().then(() => tuiProxy.run("session_start", event, ctx)) as never;
				}
				ensureTuiLoaded();
				return tuiProxy.run("session_start", event, ctx) as never;
			});
			continue;
		}
		const unsub = pi.on(eventName as never, (event: unknown, ctx: unknown) => {
			if (mode === "native-ui") {
				handleNativeEvent(eventName, event, ctx);
				return;
			}
			if (mode === "tui") {
				return tuiProxy.run(eventName, event, ctx);
			}
			return undefined;
		});
		if (eventName === "message_update" && typeof unsub === "function") {
			unsubMessageUpdate = unsub as () => void;
		}
	}

	fullApi.registerCommand?.("codex-ui", {
		description: "metis-pi capability diagnostics",
		async handler(args, ctx) {
			if (isNativeUiMode(ctx) || mode === "native-ui") {
				const snap = nativeBridge?.getSnapshot();
				const ctxUsage = snap?.contextUsage;
				const pct = ctxUsage?.percent !== null && ctxUsage?.percent !== undefined
					? ctxUsage.percent.toFixed(1)
					: "0.0";
				const lines = [
					"metis-pi native-ui diagnostics",
					"mode: native-ui (zero pi-tui imports, zero prototype patches)",
					`model: ${snap?.model ? `${snap.model.provider}/${snap.model.id}` : "none"} (thinking: ${snap?.model?.thinkingLevel ?? "off"})`,
					`activity: ${snap?.activity?.phase ?? "idle"}`,
					`context: ${ctxUsage?.tokens ?? 0}/${ctxUsage?.contextWindow ?? 0} (${pct}%)`,
					`active tools: ${snap?.activeTools?.length ?? 0}`,
				];
				ctx.ui.notify(lines.join("\n"), "info");
				return;
			}
			if (!tuiLoaded && hasHostModules()) {
				await ensureTuiLoadedAsync();
			} else {
				ensureTuiLoaded();
			}
			await tuiCommandHandler?.(args, ctx);
		},
	});
}
