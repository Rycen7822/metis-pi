import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { HeadlessTheme, listAvailableThemeFiles, loadHeadlessTheme } from "./headless-theme.ts";
import {
	canonicalKeybindingAction,
	loadEffectivePiKeybindings,
	matchVtDataToKeyId,
} from "./keybindings-config.ts";
import { emptyCompletionResult } from "./metis-bridges/bridge-helpers.ts";
import { utf16ToUtf8ByteOffset, utf8ByteOffsetToUtf16 } from "./metis-bridges/completions.ts";
import type { MetisBridgeRegistry } from "./metis-bridges/registry.ts";
import type { NativeExtensionUIContext, NativeUiBridge } from "./native-ui-context.ts";
import type {
	CompletionItem,
	CompletionQueryPayload,
	CompletionResultPayload,
	WidgetPlacement,
} from "./protocol-types.ts";

export { HeadlessTheme, listAvailableThemeFiles, loadHeadlessTheme };

export interface ExtensionComponentLike {
	render(width: number): string[];
	handleInput?(data: string): void;
	handleMouse?(event: unknown): unknown;
	invalidate?(): void;
	dispose?(): void;
}

export interface ToolRendererDefLike {
	renderCall?(args: unknown, theme: HeadlessTheme, context: Record<string, unknown>): ExtensionComponentLike | undefined;
	renderResult?(
		result: unknown,
		options: { expanded: boolean; isPartial: boolean },
		theme: HeadlessTheme,
		context: Record<string, unknown>,
	): ExtensionComponentLike | undefined;
	renderShell?: "default" | "self";
}

export type MessageRendererFnLike = (
	message: Record<string, unknown>,
	options: {
		expanded: boolean;
		outputPad: number;
		keyText: (id: string) => string;
		keyHint: (id: string, desc: string) => string;
	},
	theme: HeadlessTheme,
) => ExtensionComponentLike | undefined;

export interface RegisteredToolLike {
	definition?: ToolRendererDefLike & { name?: string };
	sourceInfo?: { source?: string; path?: string };
}

export interface ExtensionRunnerLike {
	getAllRegisteredTools?(): RegisteredToolLike[];
	getToolDefinition?(toolName: string): (ToolRendererDefLike & { sourceInfo?: { source?: string; path?: string } }) | undefined;
	resolveToolRenderers?(toolName: string, base: () => unknown): ToolRendererDefLike | undefined;
	getMessageRenderer?(customType: string): MessageRendererFnLike | undefined;
}

export function resolveMetisPackageRoots(moduleUrl: string = import.meta.url): string[] {
	const roots: string[] = [];
	const pushUnique = (dir: string | undefined) => {
		if (!dir) return;
		const norm = path.resolve(dir);
		if (!roots.includes(norm)) roots.push(norm);
	};
	const envRoot = process.env.METIS_PACKAGE_ROOT?.trim();
	if (envRoot) pushUnique(envRoot);
	const hereDir = path.dirname(fileURLToPath(moduleUrl));
	try {
		const raw = readFileSync(path.join(hereDir, "metis-package-root.txt"), "utf8").trim();
		if (raw) pushUnique(raw);
	} catch {}
	pushUnique(path.resolve(hereDir, "../../metis-pkg"));
	pushUnique(path.resolve(hereDir, "../.."));
	pushUnique(path.resolve(hereDir, "../../.."));
	return roots;
}

const NATIVE_FAST_PATH_TOOLS = new Set([
	"read",
	"edit",
	"apply_patch",
	"write",
	"bash",
	"powershell",
	"exec_command",
	"exec-command",
	"write_stdin",
	"find",
	"fffind",
	"grep",
	"ffgrep",
	"ls",
	"codemode",
	"tool_search",
	"tool-search",
	"neural_search",
	"neural-search",
	"session_recall",
	"session-recall",
	"session_search",
	"session_query",
	"web_access",
	"web-access",
	"web_search",
	"fetch_content",
	"get_search_content",
	"source_check",
	"condense",
	"context_prune",
	"context_tree_query",
	"change_reasoning",
	"subagents",
	"subagent",
]);

const NATIVE_OWNED_CUSTOM_MESSAGE_TYPES = new Set([
	"goal-continuation",
	"goal-agent-edit",
	"goal-agent-resume",
	"goal-openai-safety-recovery",
	"goal-judge-summary",
	"context-prune-summary",
	"context-prune-reset",
	"context-prune-truncate",
]);

function isNativeFastPathTool(toolName: string): boolean {
	const lower = toolName.toLowerCase();
	return NATIVE_FAST_PATH_TOOLS.has(lower) || lower.startsWith("subagents_") || lower.startsWith("pi_");
}

function isNativeOwnedToolSource(sourceInfo?: { source?: string; path?: string }): boolean {
	const src = sourceInfo?.source;
	if (!src || src === "builtin") return true;
	const p = sourceInfo?.path;
	if (typeof p === "string") {
		const caseInsensitive = process.platform === "win32";
		const normRaw = path.normalize(p);
		const norm = caseInsensitive ? normRaw.toLowerCase() : normRaw;
		for (const root of resolveMetisPackageRoots()) {
			for (const sub of ["extensions", path.join("src", "extensions-bundle")]) {
				const dirRaw = `${path.normalize(path.join(root, sub))}${path.sep}`;
				const dir = caseInsensitive ? dirRaw.toLowerCase() : dirRaw;
				if (norm.startsWith(dir)) return true;
			}
		}
	}
	return false;
}

const DEFAULT_KEYBINDING_TEXT: Record<string, string> = {
	"app.tools.expand": "ctrl+o",
	"app.thinking.toggle": "ctrl+t",
	"app.interrupt": "esc",
	"tui.select.confirm": "enter",
	"tui.select.cancel": "esc",
	"tui.select.up": "up",
	"tui.select.down": "down",
};

const KEYBINDING_MATCH_SEQUENCES: Record<string, readonly string[]> = {
	"tui.select.up": ["\x1b[A", "\x10"],
	"tui.select.down": ["\x1b[B", "\x0e"],
	"tui.select.confirm": ["\r", "\n"],
	"tui.select.cancel": ["\x1b", "\x03"],
	"tui.select.pageUp": ["\x1b[5~"],
	"tui.select.pageDown": ["\x1b[6~"],
	"tui.editor.submit": ["\r", "\n"],
	"tui.editor.newLine": ["\x1b\r", "\x1b\n"],
	"tui.editor.deleteCharBackward": ["\x7f", "\x08"],
	"tui.editor.cursorLeft": ["\x1b[D", "\x02"],
	"tui.editor.cursorRight": ["\x1b[C", "\x06"],
	"tui.editor.cursorLineStart": ["\x01", "\x1b[H"],
	"tui.editor.cursorLineEnd": ["\x05", "\x1b[F"],
	"tui.input.tab": ["\t"],
	"tui.input.shiftTab": ["\x1b[Z"],
	"app.interrupt": ["\x1b"],
	"app.tools.expand": ["\x0f"],
	"app.thinking.toggle": ["\x14"],
};

const ANSI_STRIP_RE = /\x1b(?:\[[0-9:;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;

function charDisplayWidth(cp: number): number {
	if (cp < 0x20 || cp === 0x7f) return 0;
	if (
		(cp >= 0x1100 && cp <= 0x115f) ||
		(cp >= 0x2e80 && cp <= 0x303e) ||
		(cp >= 0x3041 && cp <= 0x33ff) ||
		(cp >= 0x3400 && cp <= 0x4dbf) ||
		(cp >= 0x4e00 && cp <= 0x9fff) ||
		(cp >= 0xac00 && cp <= 0xd7a3) ||
		(cp >= 0xf900 && cp <= 0xfaff) ||
		(cp >= 0xfe10 && cp <= 0xfe6f) ||
		(cp >= 0xff01 && cp <= 0xff60) ||
		(cp >= 0x1f300 && cp <= 0x1faff)
	) {
		return 2;
	}
	return 1;
}

function visibleWidth(text: string): number {
	const clean = text.replace(ANSI_STRIP_RE, "");
	let w = 0;
	for (const ch of clean) {
		w += charDisplayWidth(ch.codePointAt(0) ?? 0);
	}
	return w;
}

function applyBgFill(line: string, width: number, padX: number, bgAnsi: string): string {
	const padStr = " ".repeat(padX);
	const vis = visibleWidth(line);
	const trail = Math.max(0, width - padX - vis);
	const body = `${padStr}${line}${" ".repeat(trail)}`;
	if (!bgAnsi) return body;
	const patched = body.replaceAll("\x1b[49m", bgAnsi).replaceAll("\x1b[0m", `\x1b[0m${bgAnsi}`);
	return `${bgAnsi}${patched}\x1b[0m`;
}

function flattenRenderedLines(raw: unknown, cap: number, out: string[] = []): string[] {
	if (!Array.isArray(raw)) return out;
	for (const item of raw) {
		if (out.length >= cap) break;
		for (const part of String(item).split(/\r?\n/)) {
			out.push(part);
			if (out.length >= cap) break;
		}
	}
	return out;
}

function renderOverlayLines(comp: ExtensionComponentLike, width: number): string[] {
	try {
		const raw = comp.render(width);
		return Array.isArray(raw) ? raw.slice(0, 256).map(String) : [];
	} catch {
		return [];
	}
}

function makeKeybindingsAdapter() {
	const effective = loadEffectivePiKeybindings();
	return {
		matches(data: string, keybinding: string): boolean {
			const action = canonicalKeybindingAction(keybinding);
			const keys = effective[action];
			if (keys) return keys.some((k) => matchVtDataToKeyId(data, k));
			const seqs = KEYBINDING_MATCH_SEQUENCES[keybinding];
			return seqs ? seqs.includes(data) : false;
		},
		getKeys(keybinding: string): string[] {
			const action = canonicalKeybindingAction(keybinding);
			if (Object.hasOwn(effective, action)) return [...(effective[action] ?? [])];
			const text = DEFAULT_KEYBINDING_TEXT[keybinding];
			return text ? [text] : [];
		},
		getEffectiveConfig(): Record<string, string[]> {
			return { ...effective };
		},
	};
}

interface MountedComponentWidget {
	key: string;
	placement: WidgetPlacement;
	component: ExtensionComponentLike;
	pendingTimer?: ReturnType<typeof setTimeout>;
}

interface MountedCustomOverlay {
	viewId: string;
	title: string;
	overlay: boolean;
	overlayOptions?: unknown;
	hidden: boolean;
	width: number;
	component?: ExtensionComponentLike;
	pendingTimer?: ReturnType<typeof setTimeout>;
	unregisterAction?: () => void;
	finish: (value: unknown) => void;
}

interface AutocompleteProviderLike {
	getSuggestions?(
		lines: string[],
		cursorLine: number,
		cursorCol: number,
		options?: { signal?: AbortSignal; force?: boolean },
	):
		| Promise<{ items: Array<{ value: string; label?: string; description?: string }>; prefix?: string } | null>
		| { items: Array<{ value: string; label?: string; description?: string }>; prefix?: string }
		| null;
	applyCompletion?: (...args: unknown[]) => unknown;
}

export interface ExtensionRenderHostOptions {
	getRunner: () => ExtensionRunnerLike | undefined;
	getCwd: () => string;
	getThemeName?: () => string | undefined;
	getEntryById?: (entryId: string) => unknown;
	findToolArgs?: (toolCallId: string) => unknown;
	themeSearchDirs: readonly string[];
	ui: NativeExtensionUIContext;
	uiBridge: NativeUiBridge;
	bridges: MetisBridgeRegistry;
}

const MAX_RENDER_CACHE = 256;
const MAX_TOOL_ARGS_CACHE = 512;
const MAX_COLLAPSED_LINES = 256;
const MAX_EXPANDED_LINES = 4096;
const MAX_WIDGET_LINES = 32;

function createEmptyAutocompleteProvider(): AutocompleteProviderLike {
	return {
		getSuggestions: () => null,
		applyCompletion: (lines, cursorLine, cursorCol) => ({ lines, cursorLine, cursorCol }),
	};
}

export class ExtensionRenderHost {
	private readonly opts: ExtensionRenderHostOptions;
	private theme: HeadlessTheme;
	private readonly themeProxy: HeadlessTheme;
	private viewportWidth = 120;
	private widgetWidth = 120;
	private viewportHeight = 40;
	private toolsExpanded = false;
	private readonly renderCache = new Map<string, string[]>();
	private readonly toolArgsById = new Map<string, { toolName: string; args: unknown }>();
	private readonly componentWidgets = new Map<string, MountedComponentWidget>();
	private readonly customOverlays = new Map<string, MountedCustomOverlay>();
	private autocompleteProvider: AutocompleteProviderLike = createEmptyAutocompleteProvider();
	private autocompleteRegistered = false;
	private unregisterRenderAction: (() => void) | undefined;
	private unregisterLifecycleBridge: (() => void) | undefined;
	private disposed = false;

	constructor(opts: ExtensionRenderHostOptions) {
		this.opts = opts;
		this.theme = loadHeadlessTheme(opts.getThemeName?.(), opts.themeSearchDirs);
		this.themeProxy = new Proxy(this.theme, {
			get: (_target, prop) => {
				const val = Reflect.get(this.theme, prop, this.theme);
				return typeof val === "function" ? val.bind(this.theme) : val;
			},
			getOwnPropertyDescriptor: (_target, prop) => Reflect.getOwnPropertyDescriptor(this.theme, prop),
			ownKeys: () => Reflect.ownKeys(this.theme),
			has: (_target, prop) => Reflect.has(this.theme, prop),
			getPrototypeOf: () => Object.getPrototypeOf(this.theme),
		});
		this.unregisterRenderAction = opts.bridges.registerActionHandler("ext_render", async (action) => {
			return this.handleRenderAction(action.kind, action.payload);
		});
		this.unregisterLifecycleBridge = opts.bridges.register({
			id: "ext_render_lifecycle",
			attach() {},
			onSessionTransition: () => {
				this.settleCustomOverlays();
				this.clearComponentWidgets();
				this.autocompleteProvider = createEmptyAutocompleteProvider();
			},
		});
	}

	get currentTheme(): HeadlessTheme {
		return this.themeProxy;
	}

	get currentWidth(): number {
		return this.viewportWidth;
	}

	get isToolsExpanded(): boolean {
		return this.toolsExpanded;
	}

	refreshTheme(themeName?: string, force: boolean = false): void {
		const nextName = themeName ?? this.opts.getThemeName?.();
		if (!force && nextName && nextName === this.theme.name) return;
		this.theme = loadHeadlessTheme(nextName, this.opts.themeSearchDirs);
		this.renderCache.clear();
		this.rerenderAllComponentWidgets(true);
		this.rerenderAllCustomOverlays(true);
	}

	listThemes(): { name: string; path: string | undefined }[] {
		return listAvailableThemeFiles(this.opts.themeSearchDirs);
	}

	getThemeByName(name: string): HeadlessTheme | undefined {
		return loadHeadlessTheme(name, this.opts.themeSearchDirs);
	}

	recordToolArgs(toolCallId: string, toolName: string, args: unknown): void {
		if (!toolCallId) return;
		this.toolArgsById.delete(toolCallId);
		this.toolArgsById.set(toolCallId, { toolName, args });
		if (this.toolArgsById.size > MAX_TOOL_ARGS_CACHE) {
			const oldest = this.toolArgsById.keys().next().value;
			if (oldest !== undefined) this.toolArgsById.delete(oldest);
		}
	}

	recordAssistantEntryToolCalls(entry: unknown): void {
		if (!entry || typeof entry !== "object") return;
		const msg = (entry as { message?: unknown }).message;
		if (!msg || typeof msg !== "object") return;
		const content = (msg as { content?: unknown }).content;
		if (!Array.isArray(content)) return;
		for (const block of content) {
			if (!block || typeof block !== "object") continue;
			const rec = block as { type?: unknown; id?: unknown; name?: unknown; arguments?: unknown };
			if (rec.type === "toolCall" && typeof rec.id === "string" && typeof rec.name === "string") {
				this.recordToolArgs(rec.id, rec.name, rec.arguments ?? {});
			}
		}
	}

	private resolveCustomToolDef(toolName: string): ToolRendererDefLike | undefined {
		const runner = this.opts.getRunner();
		if (!runner) return undefined;
		const registered = runner.getAllRegisteredTools?.().find((t) => t?.definition?.name === toolName);
		const baseDef = registered?.definition ?? runner.getToolDefinition?.(toolName);
		const sourceInfo =
			registered?.sourceInfo ??
			(baseDef as { sourceInfo?: { source?: string; path?: string } } | undefined)?.sourceInfo;
		const baseForResolver =
			isNativeFastPathTool(toolName) && isNativeOwnedToolSource(sourceInfo) ? undefined : baseDef;
		const resolved = runner.resolveToolRenderers
			? runner.resolveToolRenderers(toolName, () => baseForResolver)
			: baseForResolver;
		if (!resolved || typeof resolved !== "object") return undefined;
		if (typeof resolved.renderCall !== "function" && typeof resolved.renderResult !== "function") {
			return undefined;
		}
		return resolved;
	}

	hasCustomToolRenderer(toolName: string): boolean {
		return this.resolveCustomToolDef(toolName) !== undefined;
	}

	hasCustomMessageRenderer(customType: string): boolean {
		if (NATIVE_OWNED_CUSTOM_MESSAGE_TYPES.has(customType)) return false;
		return typeof this.opts.getRunner()?.getMessageRenderer?.(customType) === "function";
	}

	private makeKeyText(): (id: string) => string {
		const effective = loadEffectivePiKeybindings();
		return (id: string) => {
			const keys = effective[id];
			if (Array.isArray(keys) && keys.length > 0 && keys[0]) return keys[0];
			return DEFAULT_KEYBINDING_TEXT[id] ?? id;
		};
	}

	private makeKeyHint(): (id: string, desc: string) => string {
		const kt = this.makeKeyText();
		return (id: string, desc: string) => `${this.theme.fg("dim", kt(id))} ${this.theme.fg("muted", desc)}`;
	}

	private putCache(key: string, lines: string[]): string[] {
		this.renderCache.delete(key);
		this.renderCache.set(key, lines);
		if (this.renderCache.size > MAX_RENDER_CACHE) {
			const oldest = this.renderCache.keys().next().value;
			if (oldest !== undefined) this.renderCache.delete(oldest);
		}
		return lines;
	}

	private createVirtualTui(onRequestRender: () => void) {
		const selfHost = this;
		return {
			requestRender: onRequestRender,
			terminal: {
				get columns() {
					return selfHost.viewportWidth;
				},
				get rows() {
					return selfHost.viewportHeight;
				},
			},
		};
	}

	renderTool(input: {
		toolCallId: string;
		toolName: string;
		args?: unknown;
		result?: { content?: unknown; details?: unknown };
		isError: boolean;
		isPartial: boolean;
		durationMs?: number;
		width?: number;
		expanded?: boolean;
		cacheKey?: string;
	}): string[] | undefined {
		const def = this.resolveCustomToolDef(input.toolName);
		if (!def) return undefined;
		const width = Math.max(20, Math.floor(input.width ?? this.viewportWidth));
		const expanded = input.expanded ?? this.toolsExpanded;
		const cacheKey =
			!input.isPartial && input.cacheKey
				? `tool|${input.cacheKey}|${width}|${expanded ? 1 : 0}|${this.theme.name}`
				: undefined;
		if (cacheKey) {
			const cached = this.renderCache.get(cacheKey);
			if (cached) return cached;
		}

		const recorded = this.toolArgsById.get(input.toolCallId);
		const args =
			input.args !== undefined
				? input.args
				: (recorded?.args ?? this.opts.findToolArgs?.(input.toolCallId) ?? {});
		const outputPad = 1;
		const shell = def.renderShell ?? "default";
		const innerWidth = shell === "self" ? width : Math.max(1, width - outputPad * 2);
		const ctx: Record<string, unknown> = {
			args,
			toolCallId: input.toolCallId,
			invalidate: () => {},
			state: {},
			cwd: this.opts.getCwd(),
			executionStarted: true,
			argsComplete: !input.isPartial,
			argsReceived: true,
			isPartial: input.isPartial,
			expanded,
			showImages: false,
			isError: input.isError,
			durationMs: input.isPartial ? undefined : input.durationMs,
			outputPad,
			keyText: this.makeKeyText(),
			keyHint: this.makeKeyHint(),
		};

		const cap = expanded ? MAX_EXPANDED_LINES : MAX_COLLAPSED_LINES;
		const rawLines: string[] = [];
		try {
			if (typeof def.renderCall === "function") {
				const callComp = def.renderCall(args, this.theme, ctx);
				if (callComp && typeof callComp.render === "function") {
					flattenRenderedLines(callComp.render(innerWidth), cap, rawLines);
				}
			}
		} catch {}

		if (input.result && rawLines.length < cap) {
			try {
				if (typeof def.renderResult === "function") {
					const normalizedResult = {
						content: Array.isArray(input.result.content) ? input.result.content : [],
						details: input.result.details,
					};
					const resComp = def.renderResult(normalizedResult, { expanded, isPartial: input.isPartial }, this.theme, ctx);
					if (resComp && typeof resComp.render === "function") {
						flattenRenderedLines(resComp.render(innerWidth), cap, rawLines);
					}
				}
			} catch {}
		}

		if (rawLines.length === 0) return undefined;
		let finalLines: string[];
		if (shell === "self") {
			finalLines = rawLines;
		} else {
			const bgToken = input.isPartial ? "toolPendingBg" : input.isError ? "toolErrorBg" : "toolSuccessBg";
			const bgAnsi = this.theme.getBgAnsi(bgToken);
			const blank = applyBgFill("", width, outputPad, bgAnsi);
			finalLines = [blank, ...rawLines.map((l) => applyBgFill(l, width, outputPad, bgAnsi)), blank];
		}
		return cacheKey ? this.putCache(cacheKey, finalLines) : finalLines;
	}

	renderCustomMessage(input: {
		entryId: string;
		customType: string;
		content: unknown;
		details?: unknown;
		timestamp?: string;
		width?: number;
		expanded?: boolean;
	}): string[] | undefined {
		if (NATIVE_OWNED_CUSTOM_MESSAGE_TYPES.has(input.customType)) return undefined;
		const renderer = this.opts.getRunner()?.getMessageRenderer?.(input.customType);
		if (typeof renderer !== "function") return undefined;
		const width = Math.max(20, Math.floor(input.width ?? this.viewportWidth));
		const expanded = input.expanded ?? this.toolsExpanded;
		const cacheKey = `msg|${input.entryId}|${width}|${expanded ? 1 : 0}|${this.theme.name}`;
		const cached = this.renderCache.get(cacheKey);
		if (cached) return cached;

		const message: Record<string, unknown> = {
			role: "custom",
			customType: input.customType,
			content: input.content,
			display: true,
			details: input.details,
			timestamp: input.timestamp ? Date.parse(input.timestamp) || Date.now() : Date.now(),
		};
		try {
			const comp = renderer(
				message,
				{ expanded, outputPad: 1, keyText: this.makeKeyText(), keyHint: this.makeKeyHint() },
				this.theme,
			);
			if (!comp || typeof comp.render !== "function") return undefined;
			const cap = expanded ? MAX_EXPANDED_LINES : MAX_COLLAPSED_LINES;
			const flat = flattenRenderedLines(comp.render(width), cap);
			return flat.length > 0 ? this.putCache(cacheKey, flat) : undefined;
		} catch {
			return undefined;
		}
	}

	private renderHistoryEntry(
		entry: unknown,
		entryId: string,
		opts?: {
			width?: number;
			expanded?: boolean;
			findToolArgs?: (toolCallId: string) => unknown;
			recordAssistantCalls?: boolean;
		},
	): string[] | undefined {
		if (!entry || typeof entry !== "object") return undefined;
		const rec = entry as Record<string, unknown>;
		if (rec.type === "message") {
			const msg = rec.message as Record<string, unknown> | undefined;
			if (msg?.role === "assistant") {
				if (opts?.recordAssistantCalls) this.recordAssistantEntryToolCalls(entry);
				return undefined;
			}
			if (msg?.role === "toolResult" && typeof msg.toolName === "string") {
				const toolCallId = typeof msg.toolCallId === "string" ? msg.toolCallId : entryId;
				const scannedArgs = this.toolArgsById.has(toolCallId) ? undefined : opts?.findToolArgs?.(toolCallId);
				if (scannedArgs !== undefined) {
					this.recordToolArgs(toolCallId, msg.toolName, scannedArgs);
				}
				return this.renderTool({
					toolCallId,
					toolName: msg.toolName,
					...(scannedArgs !== undefined ? { args: scannedArgs } : {}),
					result: { content: msg.content, details: msg.details },
					isError: Boolean(msg.isError),
					isPartial: false,
					durationMs: typeof msg.durationMs === "number" ? msg.durationMs : undefined,
					width: opts?.width,
					expanded: opts?.expanded,
					cacheKey: entryId,
				});
			}
			return undefined;
		}
		if (rec.type === "custom_message" && typeof rec.customType === "string") {
			return this.renderCustomMessage({
				entryId,
				customType: rec.customType,
				content: rec.content,
				details: rec.details,
				timestamp: typeof rec.timestamp === "string" ? rec.timestamp : undefined,
				width: opts?.width,
				expanded: opts?.expanded,
			});
		}
		return undefined;
	}

	enrichHistoryBody(
		entry: unknown,
		entryId: string,
		findToolArgs?: (toolCallId: string) => unknown,
	): { body: unknown; renderedLines?: string[] } {
		const lines = this.renderHistoryEntry(entry, entryId, { findToolArgs, recordAssistantCalls: true });
		if (lines && lines.length > 0 && entry && typeof entry === "object") {
			return {
				body: {
					...(entry as Record<string, unknown>),
					__metisRenderedLines: lines,
					__metisRenderedWidth: this.viewportWidth,
				},
				renderedLines: lines,
			};
		}
		return { body: entry };
	}

	setComponentWidget(
		key: string,
		factory: ((tui: unknown, theme: HeadlessTheme) => ExtensionComponentLike) | undefined,
		placement: WidgetPlacement,
		sendClear = true,
	): void {
		const prev = this.componentWidgets.get(key);
		if (prev) {
			if (prev.pendingTimer) clearTimeout(prev.pendingTimer);
			try {
				prev.component.dispose?.();
			} catch {}
			this.componentWidgets.delete(key);
		}
		if (!factory) {
			if (sendClear) this.opts.uiBridge.sendWidget(key, null, placement);
			return;
		}
		const mounted: MountedComponentWidget = {
			key,
			placement,
			component: { render: () => [] },
		};
		const isMounted = () => !this.disposed && this.componentWidgets.get(key) === mounted;
		const virtualTui = this.createVirtualTui(() => {
			if (!isMounted() || mounted.pendingTimer) return;
			mounted.pendingTimer = setTimeout(() => {
				mounted.pendingTimer = undefined;
				if (!isMounted()) return;
				this.pushComponentWidget(mounted);
			}, 16);
			mounted.pendingTimer.unref?.();
		});
		try {
			const comp = factory(virtualTui, this.themeProxy);
			if (!comp || typeof comp.render !== "function") {
				this.opts.uiBridge.sendWidget(key, null, placement);
				return;
			}
			mounted.component = comp;
			this.componentWidgets.set(key, mounted);
			this.pushComponentWidget(mounted);
		} catch (err) {
			this.opts.ui.notify(
				`Widget "${key}" failed: ${err instanceof Error ? err.message : String(err)}`,
				"warning",
			);
		}
	}

	private pushComponentWidget(mounted: MountedComponentWidget): void {
		if (this.disposed || this.componentWidgets.get(mounted.key) !== mounted) return;
		try {
			const normalized = flattenRenderedLines(mounted.component.render(this.widgetWidth), MAX_WIDGET_LINES);
			if (this.disposed || this.componentWidgets.get(mounted.key) !== mounted) return;
			this.opts.uiBridge.sendWidget(mounted.key, normalized.length > 0 ? normalized : null, mounted.placement);
		} catch {}
	}

	replayComponentWidgets(): void {
		this.rerenderAllComponentWidgets();
	}

	private rerenderAllComponentWidgets(invalidate: boolean = false): void {
		for (const mounted of this.componentWidgets.values()) {
			if (invalidate) {
				try {
					mounted.component.invalidate?.();
				} catch {}
			}
			this.pushComponentWidget(mounted);
		}
	}

	private clearComponentWidgets(): void {
		for (const [key, mounted] of [...this.componentWidgets.entries()]) {
			if (mounted.pendingTimer) clearTimeout(mounted.pendingTimer);
			try {
				mounted.component.dispose?.();
			} catch {}
			this.componentWidgets.delete(key);
			this.opts.uiBridge.sendWidget(key, null, mounted.placement);
		}
	}

	private computeOverlayWidth(overlay: boolean, overlayOptions: unknown): number {
		const resolved =
			typeof overlayOptions === "function" ? (overlayOptions as () => unknown)() : overlayOptions;
		const rec = resolved && typeof resolved === "object" ? (resolved as Record<string, unknown>) : undefined;
		const spec = rec?.width;
		let w = overlay ? Math.min(this.viewportWidth, 84) : this.viewportWidth;
		if (typeof spec === "number" && Number.isFinite(spec)) {
			w = Math.floor(spec);
		} else if (typeof spec === "string" && spec.endsWith("%")) {
			const pct = Number.parseFloat(spec.slice(0, -1));
			if (Number.isFinite(pct) && pct > 0) w = Math.floor((this.viewportWidth * pct) / 100);
		}
		return Math.max(20, Math.min(this.viewportWidth, w));
	}

	private pushOverlayPatch(mounted: MountedCustomOverlay): void {
		if (!mounted.component) return;
		mounted.width = this.computeOverlayWidth(mounted.overlay, mounted.overlayOptions);
		const lines = renderOverlayLines(mounted.component, mounted.width);
		this.opts.ui.patchView(mounted.viewId, {
			lines,
			width: mounted.width,
			overlay: mounted.overlay,
			hidden: mounted.hidden,
		});
	}

	openCustomOverlay<T>(
		factory: (
			tui: unknown,
			theme: HeadlessTheme,
			keybindings: unknown,
			done: (result: T) => void,
		) => ExtensionComponentLike | Promise<ExtensionComponentLike>,
		options?: {
			overlay?: boolean;
			overlayOptions?: unknown;
			onHandle?: (handle: {
				hide(): void;
				setHidden(hidden: boolean): void;
				isHidden(): boolean;
				focus(): void;
				unfocus(): void;
				isFocused(): boolean;
			}) => void;
		},
	): Promise<T> {
		const viewId = `ext-custom-${randomUUID().slice(0, 8)}`;
		const overlay = Boolean(options?.overlay);
		return new Promise<T>((resolve, reject) => {
			let settled = false;
			const mounted: MountedCustomOverlay = {
				viewId,
				title: "Extension",
				overlay,
				overlayOptions: options?.overlayOptions,
				hidden: false,
				width: this.computeOverlayWidth(overlay, options?.overlayOptions),
				finish: (value: unknown) => {
					if (settled) return;
					settled = true;
					if (mounted.pendingTimer) clearTimeout(mounted.pendingTimer);
					mounted.unregisterAction?.();
					this.customOverlays.delete(viewId);
					try {
						mounted.component?.dispose?.();
					} catch {}
					this.opts.ui.closeView(viewId, "done");
					resolve(value as T);
				},
			};

			const renderNow = () => {
				if (!settled) this.pushOverlayPatch(mounted);
			};

			const virtualTui = this.createVirtualTui(() => {
				if (settled || mounted.pendingTimer) return;
				mounted.pendingTimer = setTimeout(() => {
					mounted.pendingTimer = undefined;
					renderNow();
				}, 16);
				mounted.pendingTimer.unref?.();
			});

			const done = (result: T) => mounted.finish(result);
			if (this.disposed) {
				mounted.finish(undefined);
				return;
			}
			this.customOverlays.set(viewId, mounted);
			Promise.resolve()
				.then(() => factory(virtualTui, this.themeProxy, makeKeybindingsAdapter(), done))
				.then((comp) => {
					if (settled || this.disposed) {
						comp?.dispose?.();
						return;
					}
					mounted.component = comp;
					this.opts.ui.openView(
						"ext_custom",
						mounted.title,
						{
							lines: renderOverlayLines(comp, mounted.width),
							width: mounted.width,
							overlay: mounted.overlay,
							hidden: mounted.hidden,
						},
						viewId,
					);
					mounted.unregisterAction = this.opts.bridges.registerActionHandler(viewId, (action) => {
						if (settled) return { ok: false };
						const p = (action.payload ?? {}) as Record<string, unknown>;
						if (action.kind === "input" && typeof p.data === "string") {
							try {
								mounted.component?.handleInput?.(p.data);
							} catch {}
							renderNow();
							return { ok: true };
						}
						if (action.kind === "mouse") {
							try {
								mounted.component?.handleMouse?.(p);
							} catch {}
							renderNow();
							return { ok: true };
						}
						if (action.kind === "resize") {
							if (typeof p.width === "number" && p.width >= 20) this.viewportWidth = Math.floor(p.width);
							if (typeof p.height === "number" && p.height >= 8) this.viewportHeight = Math.floor(p.height);
							renderNow();
							return { ok: true };
						}
						if (action.kind === "close") {
							mounted.finish(undefined);
							return { ok: true };
						}
						return { ok: false };
					});
					options?.onHandle?.({
						hide: () => mounted.finish(undefined),
						setHidden: (h: boolean) => {
							mounted.hidden = Boolean(h);
							renderNow();
						},
						isHidden: () => mounted.hidden,
						focus: () => {},
						unfocus: () => {},
						isFocused: () => !mounted.hidden,
					});
				})
				.catch((err) => {
					if (!settled) {
						settled = true;
						if (mounted.pendingTimer) clearTimeout(mounted.pendingTimer);
						mounted.unregisterAction?.();
						this.customOverlays.delete(viewId);
						reject(err);
					}
				});
		});
	}

	private rerenderAllCustomOverlays(invalidate: boolean = false): void {
		for (const mounted of this.customOverlays.values()) {
			if (invalidate) {
				try {
					mounted.component?.invalidate?.();
				} catch {}
			}
			this.pushOverlayPatch(mounted);
		}
	}

	addAutocompleteProvider(factory: (current: AutocompleteProviderLike) => AutocompleteProviderLike): void {
		this.autocompleteProvider = factory(this.autocompleteProvider);
		if (this.autocompleteRegistered) return;
		this.autocompleteRegistered = true;
		this.opts.bridges.registerCompletionProvider({
			id: "ext-autocomplete",
			priority: 5,
			query: async (query: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload> => {
				const isUtf8 = query.coordUnit === "utf8_byte";
				const cursorUtf16 = isUtf8
					? utf8ByteOffsetToUtf16(query.lineText, query.cursor)
					: Math.max(0, Math.min(query.lineText.length, query.cursor));
				const res = await this.autocompleteProvider.getSuggestions?.([query.lineText], 0, cursorUtf16, {
					signal,
				});
				if (!res || !Array.isArray(res.items) || res.items.length === 0) {
					return emptyCompletionResult(query);
				}
				const prefixLen = typeof res.prefix === "string" ? res.prefix.length : query.prefix.length;
				const toCoord = (u16: number) => (isUtf8 ? utf16ToUtf8ByteOffset(query.lineText, u16) : u16);
				const replaceStart = toCoord(Math.max(0, cursorUtf16 - prefixLen));
				const replaceEnd = toCoord(cursorUtf16);
				const items: CompletionItem[] = res.items.slice(0, query.limit || 50).map((it) => ({
					value: String(it.value),
					label: String(it.label ?? it.value),
					...(typeof it.description === "string" ? { description: it.description } : {}),
				}));
				return {
					draftRev: query.draftRev,
					coordUnit: query.coordUnit,
					replaceStart,
					replaceEnd,
					items,
				};
			},
		});
	}

	setToolsExpanded(expanded: boolean): void {
		this.toolsExpanded = expanded;
		this.opts.uiBridge.sendStatus("metis:tools-expanded", expanded ? "1" : "0");
	}

	private handleRenderAction(name: string, payload: unknown): Record<string, unknown> {
		const p = payload && typeof payload === "object" ? (payload as Record<string, unknown>) : {};
		if (name === "set_viewport") {
			const nextW = typeof p.width === "number" && p.width >= 20 ? Math.floor(p.width) : this.viewportWidth;
			const nextWidgetW =
				typeof p.widgetWidth === "number" && p.widgetWidth >= 20 ? Math.floor(p.widgetWidth) : nextW;
			const nextH = typeof p.height === "number" && p.height >= 8 ? Math.floor(p.height) : this.viewportHeight;
			const widthChanged = nextW !== this.viewportWidth || nextWidgetW !== this.widgetWidth;
			this.viewportWidth = nextW;
			this.widgetWidth = nextWidgetW;
			this.viewportHeight = nextH;
			if (typeof p.toolsExpanded === "boolean") this.toolsExpanded = p.toolsExpanded;
			if (widthChanged) {
				this.rerenderAllComponentWidgets();
				this.rerenderAllCustomOverlays();
			}
			return { width: this.viewportWidth, widgetWidth: this.widgetWidth, height: this.viewportHeight };
		}
		if (name === "render_entries") {
			const width = typeof p.width === "number" && p.width >= 20 ? Math.floor(p.width) : this.viewportWidth;
			const expanded = typeof p.expanded === "boolean" ? p.expanded : this.toolsExpanded;
			this.viewportWidth = width;
			this.toolsExpanded = expanded;
			const items = Array.isArray(p.items) ? (p.items as Array<Record<string, unknown>>) : [];
			const rendered: Record<string, string[]> = {};
			for (const item of items.slice(0, 64)) {
				const id = typeof item.id === "string" ? item.id : "";
				if (!id) continue;
				const entryId = typeof item.entryId === "string" ? item.entryId : id;
				const entry = this.opts.getEntryById?.(entryId);
				const lines = this.renderHistoryEntry(entry, entryId, { width, expanded });
				if (lines && lines.length > 0) rendered[id] = lines;
			}
			return { rendered, width, expanded };
		}
		return {};
	}

	settleCustomOverlays(): void {
		for (const ov of [...this.customOverlays.values()]) {
			ov.finish(undefined);
		}
		this.customOverlays.clear();
	}

	dispose(reason = "dispose"): void {
		this.disposed = true;
		this.unregisterRenderAction?.();
		this.unregisterRenderAction = undefined;
		this.unregisterLifecycleBridge?.();
		this.unregisterLifecycleBridge = undefined;
		for (const w of this.componentWidgets.values()) {
			if (w.pendingTimer) clearTimeout(w.pendingTimer);
			try {
				w.component.dispose?.();
			} catch {}
		}
		this.componentWidgets.clear();
		this.settleCustomOverlays();
		this.renderCache.clear();
		void reason;
	}
}
