import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import type { AppearanceAPI } from "../src/appearance/runtime.ts";
import {
	APPEARANCE_BRIDGE_ID,
	AppearanceMetricsBridge,
	getNativeBridgeRegistry,
	isNativeUiMode,
	type AppearanceEventBusLike,
} from "../src/tui-host/metis-bridges/index.ts";

type EventHandler = (event: unknown, ctx: unknown) => unknown;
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

let cachedTuiEntry: ((pi: AppearanceAPI) => void) | undefined;
function loadTuiEntrySync(): (pi: AppearanceAPI) => void {
	if (!cachedTuiEntry) {
		const req = createRequire(import.meta.url);
		const mod = req("../src/appearance/tui-entry.ts") as { default: (pi: AppearanceAPI) => void };
		cachedTuiEntry = mod.default;
	}
	return cachedTuiEntry;
}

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

function asRecord(value: unknown): Record<string, unknown> {
	return value && typeof value === "object" ? (value as Record<string, unknown>) : {};
}

export default function codexAppearance(pi: AppearanceAPI): void {
	const fullApi = pi as Partial<ExtensionAPI> & AppearanceAPI;
	let mode: "uninitialized" | "native-ui" | "tui" = "uninitialized";
	let nativeBridge: AppearanceMetricsBridge | undefined;
	let stopNativeEvents: (() => void) | undefined;

	const tuiHandlers = new Map<string, EventHandler[]>();
	let tuiCommandHandler: CommandHandler | undefined;
	let tuiLoaded = false;

	const ensureTuiLoaded = (): void => {
		if (tuiLoaded) return;
		tuiLoaded = true;
		const proxy = new Proxy(fullApi, {
			get(target, prop, receiver) {
				if (prop === "on") {
					return (event: string, handler: EventHandler) => {
						const list = tuiHandlers.get(event) ?? [];
						list.push(handler);
						tuiHandlers.set(event, list);
						return () => {
							const idx = list.indexOf(handler);
							if (idx >= 0) list.splice(idx, 1);
						};
					};
				}
				if (prop === "registerCommand") {
					return (name: string, options: { handler: CommandHandler }) => {
						if (name === "codex-ui") tuiCommandHandler = options.handler;
					};
				}
				return Reflect.get(target, prop, receiver);
			},
		});
		loadTuiEntrySync()(proxy);
	};

	const runTuiHandlers = (eventName: string, event: unknown, ctx: unknown): unknown => {
		const list = tuiHandlers.get(eventName);
		if (!list || list.length === 0) return undefined;
		let pending: Promise<unknown> | undefined;
		for (const handler of list) {
			const res = handler(event, ctx);
			if (res && typeof (res as Promise<unknown>).then === "function") {
				pending = pending ? pending.then(() => res) : (res as Promise<unknown>);
			}
		}
		return pending;
	};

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
					// Pure-data native-ui mode: NEVER import @earendil-works/pi-tui or install prototype patches.
					mode = "native-ui";
					const registry = getNativeBridgeRegistry((ctx as { ui?: unknown })?.ui);
					let bridge = registry?.get<AppearanceMetricsBridge>(APPEARANCE_BRIDGE_ID);
					if (!bridge) {
						bridge = new AppearanceMetricsBridge();
						registry?.register(bridge);
					}
					nativeBridge = bridge;
					stopNativeEvents?.();
					stopNativeEvents = bridge.bindExtensionEvents(fullApi.events as AppearanceEventBusLike | undefined);
					const c = asRecord(ctx);
					const sm = asRecord(c.sessionManager);
					bridge.onSessionStart({
						appearanceVersion: readAppearanceVersion(),
						sessionId: typeof sm.getSessionId === "function" ? (sm.getSessionId as () => string)() : undefined,
						cwd: typeof c.cwd === "string" ? c.cwd : undefined,
						model: c.model as Record<string, unknown> | undefined,
						thinkingLevel: typeof c.thinkingLevel === "string" ? c.thinkingLevel : fullApi.getThinkingLevel?.(),
						getContextUsage: typeof c.getContextUsage === "function" ? () => (c.getContextUsage as () => unknown)() : undefined,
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
				ensureTuiLoaded();
				return runTuiHandlers("session_start", event, ctx) as never;
			});
			continue;
		}
		pi.on(eventName as never, (event: unknown, ctx: unknown) => {
			if (mode === "native-ui") {
				handleNativeEvent(eventName, event, ctx);
				return;
			}
			if (mode === "tui") {
				return runTuiHandlers(eventName, event, ctx);
			}
			return undefined;
		});
	}

	fullApi.registerCommand?.("codex-ui", {
		description: "metis-pi capability diagnostics",
		async handler(args, ctx) {
			if (isNativeUiMode(ctx) || mode === "native-ui") {
				const snap = nativeBridge?.getSnapshot();
				const lines = [
					"metis-pi native-ui diagnostics",
					"mode: native-ui (zero pi-tui imports, zero prototype patches)",
					`model: ${snap?.model?.id ?? "none"}`,
					`activity: ${snap?.activity.phase ?? "idle"}`,
				];
				ctx.ui.notify(lines.join("\n"), "info");
				return;
			}
			ensureTuiLoaded();
			await tuiCommandHandler?.(args, ctx);
		},
	});
}
