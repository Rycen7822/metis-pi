#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, readdirSync, realpathSync } from "node:fs";
import { appendFile, readFile, unlink } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { matchSkillContext } from "../skills/input.ts";
import { registerGlobalSessionStoreBridge } from "../session-store/index.ts";
import { NativeAuthController, type PiAuthRuntimeLike } from "./auth-ops.ts";
import { ExtensionRenderHost, type ExtensionRunnerLike } from "./ext-render.ts";
import { loadEffectivePiKeybindings, normalizeKeyId } from "./keybindings-config.ts";
import { extractToolLivePreview, summarizeToolArgsFor } from "./stream-helpers.ts";
import type {
	HeadlessSessionAdapter,
	HeadlessSessionEvent,
	HostBootstrapContext,
	SessionAppendNotification,
} from "./host-server.ts";
import type { MetisBridgeRegistry } from "./metis-bridges/registry.ts";
import type { NativeExtensionUIContext, NativeUiController } from "./native-ui-context.ts";
import { type NativeHostCliArgs, parseNativeHostArgs, startNativeHost } from "./launch.ts";
import { utf16ToUtf8ByteOffset, utf8ByteOffsetToUtf16 } from "./metis-bridges/completions.ts";
import type {
	AttachmentRef,
	CompletionItem,
	CompletionQueryPayload,
	CompletionResultPayload,
	DiagnosticItem,
	TurnPromptPayload,
} from "./protocol-types.ts";

interface PiEntryAppendedEvent {
	entry: {
		id: string;
		parentId?: string | null;
		type: string;
		message?: unknown;
		customType?: string;
		display?: boolean;
	};
	durability: "memory" | "written" | "synced";
	clientSubmissionId?: string;
}

interface PiSessionManagerLike {
	getSessionId(): string;
	getLeafId(): string | null;
	getCwd?(): string;
	getSessionDir?(): string;
	getSessionFile?(): string | undefined;
	getCustomSessionDir?(): string | undefined;
	getEntryMetadata(id: string): unknown;
	getEntriesMetadata(): unknown[];
	getBranchMetadata(fromId?: string | null): unknown[];
	getActiveWindowBranch?(fromId?: string): { path: unknown[]; stoppedAtHotTail: boolean };
	getRawLineByteLength?(id: string): number | undefined;
	readRawLineSlice?(
		id: string,
		byteOffset: number,
		maxBytes: number,
	): { bytes: Buffer; totalBytes: number; eof: boolean } | undefined;
	getEntryForScan?(id: string): unknown;
	getEntry?(id: string): unknown;
	getLabel?(id: string): string | undefined;
	getStoreGeneration?(): number;
	getBranchViewEpoch?(): number;
	onEntryAppended?(listener: (event: PiEntryAppendedEvent) => void): () => void;
	appendSessionInfo?(name: string): void;
	appendLabelChange?(targetId: string, label: string | undefined): string;
}

interface PiImageContent {
	type: "image";
	data: string;
	mimeType: string;
}

interface PiRegisteredCommandLike {
	name: string;
	invocationName?: string;
	description?: string;
	argumentHint?: string;
	getArgumentCompletions?: (
		argumentPrefix: string,
	) =>
		| Array<{ value: string; label?: string; description?: string }>
		| null
		| undefined
		| Promise<Array<{ value: string; label?: string; description?: string }> | null | undefined>;
}

export interface PiAgentSessionLike {
	readonly sessionManager: PiSessionManagerLike;
	readonly model?: { provider?: string; id?: string; name?: string; reasoning?: boolean };
	readonly isStreaming?: boolean;
	readonly extensionRunner?: {
		getRegisteredCommands?(): readonly PiRegisteredCommandLike[];
		getShortcuts?(resolvedKeybindings?: Record<string, string[]>):
			| ReadonlyMap<string, { description?: string; handler?: (ctx: unknown) => Promise<void> | void }>
			| Record<string, { description?: string; handler?: (ctx: unknown) => Promise<void> | void }>;
		createContext?(): unknown;
		emitUserBash?(event: { type: "user_bash"; command: string; excludeFromContext: boolean; cwd: string }): Promise<{
			result?: unknown;
			operations?: unknown;
		} | undefined>;
	};
	readonly promptTemplates?: ReadonlyArray<{ name: string; description?: string }>;
	readonly resourceLoader?: {
		getSkills?(): { skills?: ReadonlyArray<{ name: string; description?: string }> };
	};
	subscribe(listener: (event: Record<string, unknown>) => void): () => void;
	bindExtensions(bindings: { uiContext: unknown; mode: "native-ui"; uiCapabilities?: readonly string[] }): Promise<void>;
	prompt(
		text: string,
		options?: {
			images?: PiImageContent[];
			expandPromptTemplates?: boolean;
			streamingBehavior?: "steer" | "followUp";
			preflightResult?: (result: "handled" | "queued" | "started") => void;
			clientSubmissionId?: string;
		},
	): Promise<void>;
	steer?(text: string, images?: PiImageContent[]): Promise<void>;
	followUp?(text: string, images?: PiImageContent[]): Promise<void>;
	clearQueue?(): { steering: string[]; followUp: string[] } | void;
	abort(): Promise<void>;
	abortCompaction?(): void;
	abortRetry?(): void;
	readonly isCompacting?: boolean;
	compact?(customInstructions?: string): Promise<unknown>;
	executeBash?(
		command: string,
		onChunk?: (chunk: string) => void,
		options?: { excludeFromContext?: boolean; signal?: AbortSignal },
	): Promise<unknown>;
	abortBash?(): void;
	setModel?(model: unknown, options?: { persist?: boolean }): Promise<void>;
	cycleModel?(direction?: "forward" | "backward"): Promise<unknown>;
	readonly thinkingLevel?: string;
	getThinkingLevel?(): string;
	getAvailableThinkingLevels?(): readonly string[];
	setThinkingLevel?(level: string, options?: { persist?: boolean }): void;
	cycleThinkingLevel?(): unknown;
	readonly sessionName?: string;
	readonly scopedModels?: ReadonlyArray<{ model: PiModelLike; thinkingLevel?: string }>;
	setScopedModels?(scopedModels: Array<{ model: PiModelLike; thinkingLevel?: string }>): void;
	exportToHtml?(outputPath?: string, options?: { themeName?: string }): Promise<string>;
	exportToJsonl?(outputPath?: string): string;
	navigateTree?(targetId: string, options?: Record<string, unknown>): Promise<unknown>;
	getUserMessagesForForking?(): Array<{ entryId: string; text: string }>;
	getSessionStats?(): unknown;
	getContextUsage?(): { tokens?: number; contextWindow?: number; percent?: number } | undefined;
	reload?(options?: { beforeSessionStart?: () => Promise<void> | void }): Promise<void>;
}

export interface PiModelLike {
	provider: string;
	id: string;
	name?: string;
	contextWindow?: number;
	reasoning?: boolean;
	cost?: { input?: number; output?: number; cacheRead?: number; cacheWrite?: number };
}

export interface PiModelRuntimeLike extends PiAuthRuntimeLike {
	ensureAllBuiltinsLoaded?(): Promise<void>;
	getAvailable?(): Promise<readonly PiModelLike[]>;
	getAvailableSnapshot?(): readonly PiModelLike[];
	getAllModels?(): readonly PiModelLike[];
	getModel?(providerId: string, modelId: string): PiModelLike | undefined;
	refresh?(options?: { allowNetwork?: boolean; providers?: readonly string[]; signal?: AbortSignal }): Promise<unknown>;
}

export interface PiSettingsManagerLike {
	isProjectTrusted?(): boolean;
	setProjectTrusted?(trusted: boolean): void;
	getOrCreateDeviceId?(): string;
	getSettings?(): Record<string, unknown>;
	applyOverrides?(overrides: Record<string, unknown>): void;
	flush?(): Promise<void>;
	getCompactionEnabled?(): boolean;
	setCompactionEnabled?(enabled: boolean): void;
	getRetryEnabled?(): boolean;
	setRetryEnabled?(enabled: boolean): void;
	getHideThinkingBlock?(): boolean;
	setHideThinkingBlock?(hide: boolean): void;
	getShowImages?(): boolean;
	setShowImages?(show: boolean): void;
	getImageAutoResize?(): boolean;
	setImageAutoResize?(enabled: boolean): void;
	getBlockImages?(): boolean;
	setBlockImages?(blocked: boolean): void;
	getEnableSkillCommands?(): boolean;
	setEnableSkillCommands?(enabled: boolean): void;
	getFullscreenCopyOnSelect?(): boolean;
	setFullscreenCopyOnSelect?(enabled: boolean): void;
	getShowHardwareCursor?(): boolean;
	setShowHardwareCursor?(enabled: boolean): void;
	getEditorPaddingX?(): number;
	setEditorPaddingX?(padding: number): void;
	getAutocompleteMaxVisible?(): number;
	setAutocompleteMaxVisible?(maxVisible: number): void;
	setFullscreenScrollbar?(mode: string): void;
	getDoubleEscapeAction?(): string;
	setDoubleEscapeAction?(action: string): void;
	getTheme?(): string | undefined;
	setTheme?(theme: string): void;
	getSteeringMode?(): string;
	setSteeringMode?(mode: string): void;
	getFollowUpMode?(): string;
	setFollowUpMode?(mode: string): void;
	getExternalEditor?(): string | undefined;
	setExternalEditor?(editor: string): void;
	getEnabledModels?(): string[] | undefined;
	setEnabledModels?(patterns: string[] | undefined): void;
}

export interface PiRuntimeLike {
	readonly session: PiAgentSessionLike;
	readonly services: {
		settingsManager: PiSettingsManagerLike;
		modelRuntime?: PiModelRuntimeLike;
	};
	setRebindSession?(fn?: (session: PiAgentSessionLike) => Promise<void>): void;
	newSession?(): Promise<{ cancelled: boolean }>;
	switchSession?(sessionPath: string): Promise<{ cancelled: boolean }>;
	importFromJsonl?(inputPath: string, cwdOverride?: string): Promise<{ cancelled: boolean }>;
	fork?(entryId: string, options?: { position?: "before" | "at" }): Promise<{ cancelled: boolean; selectedText?: string }>;
	dispose(): Promise<void>;
}

export interface PiSessionInfoLike {
	id: string;
	path: string;
	cwd: string;
	name?: string;
	modified?: Date | string | number;
	messageCount: number;
	firstMessage: string;
	parentSessionPath?: string;
}

export type PiSessionLister = (
	cwd: string,
	sessionDir?: string,
	signal?: AbortSignal,
) => Promise<readonly PiSessionInfoLike[]>;

export interface StartupPromptSpec {
	text?: string;
	images?: PiImageContent[];
	extraMessages?: string[];
}

export type PiScopedModelEntry = { model: PiModelLike; thinkingLevel?: string };
export type PiModelScopeResolver = (
	patterns: string[],
	modelRuntime: PiModelRuntimeLike,
) => Promise<{ scopedModels: readonly PiScopedModelEntry[] }>;

export interface AdaptRuntimeOptions {
	listSessions?: PiSessionLister;
	listAllSessions?: PiSessionLister;
	sessionDir?: string;
	initialPrompt?: StartupPromptSpec;
	sendAuthResult?: HostBootstrapContext["sendAuthResult"];
	persistProjectTrust?: (cwd: string, trusted: boolean) => void;
	setProjectTrust?: (cwd: string, trusted: boolean, remember?: boolean) => Promise<boolean>;
	resolveModelScope?: PiModelScopeResolver;
	uiController?: NativeUiController;
	bridges?: MetisBridgeRegistry;
	agentDir?: string;
}

const RESUME_PAGE_MAX_BYTES = 64 * 1024;
const RESUME_PAGE_MIN_BYTES = 4 * 1024;

interface PiParsedArgsLike {
	messages?: string[];
	fileArgs?: string[];
}

interface PiHeadlessModule {
	bootstrapNativeHostRuntime(
		cliArgs: string[],
		options: { cwd?: string; prompter: Record<string, unknown> },
	): Promise<{
		runtime: PiRuntimeLike;
		sessionDir?: string;
		parsed?: PiParsedArgsLike;
		startupDiagnostics?: Array<{ type: "error" | "warning" | "info"; message: string }>;
		setProjectTrust?(cwd: string, trusted: boolean, remember?: boolean): Promise<boolean>;
	}>;
	SessionManager?: {
		list(
			cwd: string,
			sessionDir?: string,
			onProgress?: unknown,
			signal?: AbortSignal,
			options?: { includeMessageText?: boolean },
		): Promise<PiSessionInfoLike[]>;
		listAll?(
			sessionDirOrOnProgress?: string | unknown,
			onProgressOrSignal?: unknown,
			signal?: AbortSignal,
			options?: { includeMessageText?: boolean },
		): Promise<PiSessionInfoLike[]>;
	};
	prepareInitialMessage?(
		parsed: PiParsedArgsLike,
	): Promise<{ initialMessage?: string; initialImages?: PiImageContent[] }>;
	ProjectTrustStore?: new (agentDir?: string) => {
		set?(cwd: string, trusted: boolean): void;
		trust?(cwd: string): void;
		deny?(cwd: string): void;
		revoke?(cwd: string): void;
	};
	getAgentDir?(): string;
	resolveModelScopeWithDiagnostics?: PiModelScopeResolver;
}

const THINKING_LEVEL_SUFFIXES = new Set(["off", "minimal", "low", "medium", "high", "xhigh", "max"]);
const THINKING_LEVEL_LIST = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;

function stripSurroundingQuotes(raw: string): string {
	const t = raw.trim();
	if (t.length >= 2 && ((t.startsWith('"') && t.endsWith('"')) || (t.startsWith("'") && t.endsWith("'")))) {
		return t.slice(1, -1).trim();
	}
	return t;
}

const BUILTIN_SLASH_COMMAND_CATALOG: ReadonlyArray<{
	name: string;
	description: string;
	argumentHint?: string;
}> = [
	{ name: "settings", description: "Open settings menu" },
	{ name: "model", description: "Select model (opens selector UI)", argumentHint: "<provider/model>" },
	{ name: "tree", description: "Navigate session tree (switch branches)" },
	{ name: "thinking", description: "Set thinking level", argumentHint: "<level>" },
	{ name: "scoped-models", description: "Enable/disable models for Ctrl+P cycling" },
	{ name: "export", description: "Export session (HTML default, or specify path: .html/.jsonl)" },
	{ name: "import", description: "Import a JSONL session, preserving its ID and working directory" },
	{ name: "share", description: "Share session info / export path" },
	{ name: "bug", description: "Report an issue or inspect diagnostics", argumentHint: "<description>" },
	{ name: "copy", description: "Copy last agent message to clipboard" },
	{ name: "name", description: "Set session display name" },
	{ name: "session", description: "Show session info and stats" },
	{ name: "changelog", description: "Show changelog entries" },
	{ name: "hotkeys", description: "Show all keyboard shortcuts" },
	{ name: "fork", description: "Create a new fork from a previous user message" },
	{ name: "clone", description: "Duplicate the current session at the current position" },
	{ name: "trust", description: "Save project trust decision for future sessions" },
	{ name: "login", description: "Configure provider authentication", argumentHint: "<provider>" },
	{ name: "logout", description: "Remove provider authentication" },
	{ name: "new", description: "Start a new session" },
	{ name: "compact", description: "Manually compact the session context" },
	{ name: "resume", description: "Resume another session" },
	{ name: "reload", description: "Reload keybindings, extensions, skills, prompts, themes, and context files" },
	{ name: "hibernate", description: "Hibernate Node backend (0 MiB idle RAM)" },
	{ name: "debug", description: "Show native TUI and session diagnostics" },
	{ name: "quit", description: "Quit metis" },
	{ name: "exit", description: "Quit metis" },
];

function formatSlashDescription(description?: string, argumentHint?: string): string | undefined {
	const desc = description?.trim() ?? "";
	const hint = argumentHint?.trim() ?? "";
	if (hint && desc) return `${hint} — ${desc}`;
	return hint || desc || undefined;
}

function fuzzyScoreQuery(needleLower: string, textLower: string): number | null {
	if (needleLower.length === 0) return 0;
	if (needleLower.length > textLower.length) return null;
	const positions: number[] = [];
	let last = -1;
	for (let i = 0; i < needleLower.length; i += 1) {
		const idx = textLower.indexOf(needleLower[i]!, last + 1);
		if (idx === -1) return null;
		positions.push(idx);
		last = idx;
	}
	const scoreAt = (pos: readonly number[]) => {
		let score = 0;
		let prev = -1;
		let run = 0;
		for (const p of pos) {
			if (prev === p - 1) {
				run += 1;
				score -= run * 5;
			} else {
				run = 0;
				if (prev >= 0) score += (p - prev - 1) * 2;
			}
			if (p === 0 || /[\s\-_./:]/.test(textLower[p - 1]!)) score -= 10;
			score += p * 0.1;
			prev = p;
		}
		return score;
	};
	let best = scoreAt(positions);
	for (let start = textLower.indexOf(needleLower); start !== -1; start = textLower.indexOf(needleLower, start + 1)) {
		const contig = positions.map((_, k) => start + k);
		best = Math.min(best, scoreAt(contig));
	}
	if (needleLower === textLower) best -= 100;
	return best;
}

function fuzzyFilterSlash<T>(items: readonly T[], query: string, getText: (item: T) => string): T[] {
	const tokens = query.trim().toLowerCase().split(/[\s/]+/).filter(Boolean);
	if (tokens.length === 0) return [...items];
	const scored: Array<{ item: T; score: number }> = [];
	for (const item of items) {
		const textLower = getText(item).toLowerCase();
		let total = 0;
		let ok = true;
		for (const tok of tokens) {
			const s = fuzzyScoreQuery(tok, textLower);
			if (s === null) {
				ok = false;
				break;
			}
			total += s;
		}
		if (ok) scored.push({ item, score: total });
	}
	scored.sort((a, b) => a.score - b.score);
	return scored.map((entry) => entry.item);
}

function splitModelThinkingSuffix(pattern: string): { base: string; thinkingLevel?: string } {
	const idx = pattern.lastIndexOf(":");
	if (idx <= 0) return { base: pattern };
	const suffix = pattern.slice(idx + 1).trim();
	if (!THINKING_LEVEL_SUFFIXES.has(suffix)) return { base: pattern };
	return { base: pattern.slice(0, idx), thinkingLevel: suffix };
}

function globMatchesModel(value: string, pattern: string): boolean {
	if (!pattern.includes("*") && !pattern.includes("?")) {
		return value.toLowerCase() === pattern.toLowerCase();
	}
	const escaped = pattern.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
	return new RegExp(`^${escaped}$`, "i").test(value);
}

function resolveModelScopeFallback(
	patterns: readonly string[],
	available: readonly PiModelLike[],
): PiScopedModelEntry[] {
	const resolved: PiScopedModelEntry[] = [];
	const seen = new Set<string>();
	for (const pattern of patterns) {
		const { base, thinkingLevel } = splitModelThinkingSuffix(pattern.trim());
		if (!base) continue;
		for (const model of available) {
			const ref = `${model.provider}/${model.id}`;
			if (seen.has(ref)) continue;
			if (globMatchesModel(ref, base) || globMatchesModel(model.id, base)) {
				seen.add(ref);
				resolved.push({ model, ...(thinkingLevel ? { thinkingLevel } : {}) });
			}
		}
	}
	return resolved;
}

class UnsupportedControlOpError extends Error {
	readonly code = "UNSUPPORTED_MESSAGE" as const;
	constructor(op: string) {
		super(`Unsupported native-host control operation: "${op}"`);
		this.name = "UnsupportedControlOpError";
	}
}

function resolvePairedPiModuleUrl(relPath: string, baseUrl: string = import.meta.url): string | undefined {
	const candidates = [
		new URL(`../@earendil-works/pi-coding-agent/dist/${relPath}`, baseUrl),
		new URL(`../../../node_modules/@earendil-works/pi-coding-agent/dist/${relPath}`, baseUrl),
	];
	for (const url of candidates) {
		if (existsSync(fileURLToPath(url))) return url.href;
	}
	return undefined;
}

export function resolvePairedPiNativeHostUrl(baseUrl: string = import.meta.url): string | undefined {
	return resolvePairedPiModuleUrl("modes/native-host/index.js", baseUrl);
}

async function loadPiHeadlessModule(): Promise<PiHeadlessModule> {
	const headlessUrl = resolvePairedPiModuleUrl("headless.js", import.meta.url);
	if (headlessUrl) {
		const mod = (await import(headlessUrl)) as Partial<PiHeadlessModule>;
		if (typeof mod.bootstrapNativeHostRuntime === "function") return mod as PiHeadlessModule;
	}
	try {
		const mod = (await import("@earendil-works/pi-coding-agent/headless")) as unknown as Partial<PiHeadlessModule>;
		if (typeof mod.bootstrapNativeHostRuntime === "function") return mod as PiHeadlessModule;
	} catch {}
	const pairedUrl = resolvePairedPiNativeHostUrl(import.meta.url);
	const specifier = pairedUrl ?? "@earendil-works/pi-coding-agent/native-host";
	const mod = (await import(specifier)) as Partial<PiHeadlessModule>;
	if (typeof mod.bootstrapNativeHostRuntime !== "function") {
		throw new Error(`Paired Pi native-host module missing bootstrapNativeHostRuntime: ${specifier}`);
	}
	return mod as PiHeadlessModule;
}

function firstLinePreview(text: string | undefined, maxChars: number): string {
	if (!text) return "";
	const line = text.trim().split(/\r?\n/, 1)[0]?.trim() ?? "";
	if (line.length <= maxChars) return line;
	return `${line.slice(0, Math.max(1, maxChars - 1))}…`;
}

function toEpochMs(value: Date | string | number | undefined): number {
	if (value instanceof Date) return value.getTime();
	if (typeof value === "number" && Number.isFinite(value)) return value;
	if (typeof value === "string") {
		const parsed = Date.parse(value);
		return Number.isFinite(parsed) ? parsed : 0;
	}
	return 0;
}

async function deleteSessionFileOnDisk(sessionPath: string): Promise<void> {
	const trashArgs = sessionPath.startsWith("-") ? ["--", sessionPath] : [sessionPath];
	const trashRes = spawnSync("trash", trashArgs, { encoding: "utf-8" });
	if (trashRes.status === 0 || !existsSync(sessionPath)) return;
	await unlink(sessionPath);
}

async function renameSessionFileOnDisk(sessionPath: string, name: string): Promise<void> {
	let parentId: string | null = null;
	try {
		const raw = await readFile(sessionPath, "utf8");
		const lines = raw.trimEnd().split("\n");
		for (let i = lines.length - 1; i >= 0; i--) {
			const line = lines[i]?.trim();
			if (!line) continue;
			const parsed = JSON.parse(line) as { type?: unknown; id?: unknown };
			if (parsed.type !== "session" && typeof parsed.id === "string" && parsed.id.length > 0) {
				parentId = parsed.id;
				break;
			}
		}
	} catch {}
	const entry = {
		type: "session_info",
		id: randomUUID().slice(0, 8),
		parentId,
		timestamp: new Date().toISOString(),
		name: name.trim(),
	};
	await appendFile(sessionPath, `${JSON.stringify(entry)}\n`, "utf8");
}

function encodeBootResumeMeta(s: PiSessionInfoLike, resolvedCwd: string): string {
	const preview = firstLinePreview(s.firstMessage, 72);
	const payload: Record<string, unknown> = {
		m: s.messageCount,
		t: toEpochMs(s.modified),
		l: !s.cwd || path.resolve(s.cwd) === resolvedCwd,
	};
	if (s.name?.trim()) payload.n = s.name.trim();
	if (preview) payload.p = preview;
	if (s.cwd) payload.c = s.cwd;
	if (s.parentSessionPath) payload.r = s.parentSessionPath;
	return JSON.stringify(payload);
}

export function createBootPrompter(
	ctx: HostBootstrapContext,
	listSessions?: PiSessionLister,
	listAllSessions?: PiSessionLister,
	onBootCancelled?: (message: string) => void,
) {
	return {
		createProjectTrustContext({ cwd }: { cwd: string }) {
			return {
				cwd,
				mode: "native-ui" as const,
				hasUI: true,
				ui: {
					select: async (title: string, options: string[]) => {
						const reply = await ctx.requestBootDecision({
							kind: "trust",
							cwd,
							title,
							blockedKind: "permission",
							options: options.map((label, idx) => ({ id: String(idx), label })),
						});
						if (!reply.accepted || reply.choiceId === undefined) return undefined;
						return options[Number(reply.choiceId)];
					},
					confirm: async (title: string, message: string) => {
						const reply = await ctx.requestBootDecision({
							kind: "trust",
							cwd,
							title,
							message,
							blockedKind: "permission",
							options: [
								{ id: "allow", label: "Allow" },
								{ id: "deny", label: "Deny" },
							],
						});
						return reply.accepted && reply.choiceId === "allow";
					},
					input: async () => undefined,
					notify: (message: string, type?: "info" | "warning" | "error") => {
						ctx.uiContext.notify(message, type ?? "info");
					},
				},
			};
		},
		confirmCrossProjectFork: async (sourceCwd: string, _sourcePath: string, currentCwd: string) => {
			const reply = await ctx.requestBootDecision({
				kind: "cross_project_session",
				cwd: currentCwd,
				title: `Fork session from ${sourceCwd}?`,
				options: [
					{ id: "fork", label: "Fork into current directory" },
					{ id: "cancel", label: "Cancel" },
				],
			});
			return reply.accepted && reply.choiceId === "fork";
		},
		resolveMissingSessionCwd: async (issue: { sessionCwd: string; fallbackCwd: string }) => {
			const reply = await ctx.requestBootDecision({
				kind: "missing_cwd",
				cwd: issue.fallbackCwd,
				title: `Session directory missing: ${issue.sessionCwd}`,
				options: [
					{ id: "continue", label: `Continue in ${issue.fallbackCwd}` },
					{ id: "fork", label: `Fork into ${issue.fallbackCwd}` },
					{ id: "cancel", label: "Cancel" },
				],
			});
			if (!reply.accepted) return undefined;
			if (reply.choiceId === "continue" || reply.choiceId === "fork") return reply.choiceId;
			return undefined;
		},
		selectResumeSession: async (cwd: string, sessionDir?: string) => {
			const resolvedCwd = path.resolve(cwd);
			let scope: "local" | "all" = "local";
			let localSessions: PiSessionInfoLike[] = listSessions ? [...(await listSessions(cwd, sessionDir))] : [];
			let allSessions: PiSessionInfoLike[] | undefined;
			if (localSessions.length === 0 && !listAllSessions) {
				ctx.uiContext.notify("No sessions found to resume", "warning");
				onBootCancelled?.("No sessions found to resume");
				return undefined;
			}
			let pageStarts: number[] = [0];
			let pageIdx = 0;
			for (;;) {
				const sessions = scope === "all" ? (allSessions ?? localSessions) : localSessions;
				const start = pageStarts[pageIdx] ?? 0;
				const options: Array<{ id: string; label: string; description?: string }> = [];
				let usedBytes = 0;
				const budget = RESUME_PAGE_MAX_BYTES - 1024;
				if (pageIdx > 0) {
					const prevOpt = { id: `__prev__:${pageIdx - 1}`, label: "← Previous sessions" };
					options.push(prevOpt);
					usedBytes += Buffer.byteLength(JSON.stringify(prevOpt), "utf8") + 2;
				}
				let nextStart = start;
				while (nextStart < sessions.length) {
					const s = sessions[nextStart]!;
					const name = s.name?.trim();
					const preview = firstLinePreview(s.firstMessage, 72);
					const description = encodeBootResumeMeta(s, resolvedCwd);
					const opt = { id: s.path, label: name || preview || s.id, description };
					const itemBytes = Buffer.byteLength(JSON.stringify(opt), "utf8") + 2;
					if (nextStart > start && usedBytes + itemBytes > budget) break;
					options.push(opt);
					usedBytes += itemBytes;
					nextStart += 1;
				}
				if (nextStart < sessions.length) {
					options.push({
						id: `__more__:${nextStart}`,
						label: `More sessions (${sessions.length - nextStart} remaining) →`,
						description: `Showing ${start + 1}-${nextStart} of ${sessions.length}`,
					});
				}
				const reply = await ctx.requestBootDecision({
					kind: "resume",
					cwd,
					title:
						sessions.length > nextStart || pageIdx > 0
							? `Resume session (${start + 1}-${nextStart} of ${sessions.length})`
							: "Resume session",
					message: `scope:${scope}`,
					options,
				});
				if (!reply.accepted || !reply.choiceId) {
					onBootCancelled?.("No session selected");
					return undefined;
				}
				if (reply.choiceId === "__scope__:all" && listAllSessions) {
					scope = "all";
					allSessions ??= [...(await listAllSessions(cwd, sessionDir))];
					pageStarts = [0];
					pageIdx = 0;
					continue;
				}
				if (reply.choiceId === "__scope__:local") {
					scope = "local";
					pageStarts = [0];
					pageIdx = 0;
					continue;
				}
				if (reply.choiceId.startsWith("__delete__:")) {
					const targetPath = reply.choiceId.slice("__delete__:".length);
					try {
						await deleteSessionFileOnDisk(targetPath);
						localSessions = localSessions.filter((s) => s.path !== targetPath);
						if (allSessions) allSessions = allSessions.filter((s) => s.path !== targetPath);
					} catch (err) {
						ctx.uiContext.notify(err instanceof Error ? err.message : String(err), "error");
					}
					pageStarts = [0];
					pageIdx = 0;
					continue;
				}
				if (reply.choiceId.startsWith("__more__:")) {
					const nextOff = Number(reply.choiceId.slice("__more__:".length));
					if (!Number.isInteger(nextOff) || nextOff <= start || nextOff >= sessions.length) return undefined;
					pageIdx += 1;
					pageStarts[pageIdx] = nextOff;
					continue;
				}
				if (reply.choiceId.startsWith("__prev__:")) {
					const prevPage = Number(reply.choiceId.slice("__prev__:".length));
					if (!Number.isInteger(prevPage) || prevPage < 0 || prevPage >= pageIdx) return undefined;
					pageIdx = prevPage;
					continue;
				}
				return reply.choiceId;
			}
		},
	};
}

function adaptSessionManager(
	getSm: () => PiSessionManagerLike,
	resolveLiveId?: (entry: PiEntryAppendedEvent["entry"], clientSubmissionId?: string) => string | undefined,
): HeadlessSessionAdapter["sessionManager"] {
	return {
		getSessionId: () => getSm().getSessionId(),
		getLeafId: () => getSm().getLeafId(),
		getCwd: () => getSm().getCwd?.(),
		getEntryMetadata: (id) => getSm().getEntryMetadata(id) as never,
		getEntriesMetadata: () => getSm().getEntriesMetadata() as never,
		getBranchMetadata: (fromId) => getSm().getBranchMetadata(fromId) as never,
		getActiveWindowBranch: (fromId) => getSm().getActiveWindowBranch?.(fromId ?? undefined) as never,
		getRawLineByteLength: (id) => getSm().getRawLineByteLength?.(id),
		readRawLineSlice: (id, off, max) => getSm().readRawLineSlice?.(id, off, max),
		getEntryForScan: (id) => getSm().getEntryForScan?.(id) as never,
		getEntry: (id) => getSm().getEntry?.(id) as never,
		getLabel: (id) => getSm().getLabel?.(id),
		getStoreGeneration: () => getSm().getStoreGeneration?.() ?? 0,
		getBranchViewEpoch: () => getSm().getBranchViewEpoch?.() ?? 0,
		onEntryAppended(listener: (info: SessionAppendNotification) => void) {
			const sm = getSm();
			if (!sm.onEntryAppended) return () => {};
			return sm.onEntryAppended((ev) => {
				const liveId = resolveLiveId?.(ev.entry, ev.clientSubmissionId);
				listener({
					entryId: ev.entry.id,
					parentId: ev.entry.parentId ?? null,
					entryType: ev.entry.type,
					durability: ev.durability,
					...(liveId !== undefined ? { liveId } : {}),
					message: ev.entry.message,
				});
			});
		},
	};
}

async function loadPromptImages(req: TurnPromptPayload): Promise<PiImageContent[] | undefined> {
	const extra = req as TurnPromptPayload & { attachments?: AttachmentRef[] };
	const refs = req.images ?? extra.attachments;
	if (!Array.isArray(refs) || refs.length === 0) return undefined;
	const validRefs = refs.filter((ref): ref is AttachmentRef & { path: string } => Boolean(ref?.path));
	if (validRefs.length === 0) return undefined;
	return Promise.all(
		validRefs.map(async (ref): Promise<PiImageContent> => {
			const bytes = await readFile(ref.path);
			return {
				type: "image",
				data: bytes.toString("base64"),
				mimeType: ref.mimeType || "image/png",
			};
		}),
	);
}

function extractOpParams(payload: unknown): Record<string, unknown> {
	const data = (payload ?? {}) as Record<string, unknown>;
	if (data.params && typeof data.params === "object") {
		return { ...data, ...(data.params as Record<string, unknown>) };
	}
	return data;
}

async function resolveAvailableModels(modelRuntime: PiModelRuntimeLike | undefined): Promise<readonly PiModelLike[]> {
	if (!modelRuntime) return [];
	await modelRuntime.ensureAllBuiltinsLoaded?.();
	if (typeof modelRuntime.getAvailable === "function") {
		try {
			return await modelRuntime.getAvailable();
		} catch {
			if (typeof modelRuntime.getAvailableSnapshot === "function") {
				return modelRuntime.getAvailableSnapshot();
			}
			return [];
		}
	}
	if (typeof modelRuntime.getAvailableSnapshot === "function") {
		return modelRuntime.getAvailableSnapshot();
	}
	if (typeof modelRuntime.getAllModels === "function") {
		return modelRuntime.getAllModels();
	}
	return [];
}

function readHostSettings(sm: PiSettingsManagerLike): Record<string, boolean | number | string> {
	const out: Record<string, boolean | number | string> = {};
	const setIf = (key: string, val: unknown) => {
		if (
			typeof val === "boolean" ||
			typeof val === "string" ||
			(typeof val === "number" && Number.isFinite(val))
		) {
			out[key] = val;
		}
	};
	setIf("compactionEnabled", sm.getCompactionEnabled?.());
	setIf("retryEnabled", sm.getRetryEnabled?.());
	setIf("hideThinkingBlock", sm.getHideThinkingBlock?.());
	setIf("showImages", sm.getShowImages?.());
	setIf("imageAutoResize", sm.getImageAutoResize?.());
	setIf("blockImages", sm.getBlockImages?.());
	setIf("enableSkillCommands", sm.getEnableSkillCommands?.());
	setIf("fullscreenCopyOnSelect", sm.getFullscreenCopyOnSelect?.());
	const explicitHwCursor = sm.getSettings?.()?.showHardwareCursor;
	if (typeof explicitHwCursor === "boolean") setIf("showHardwareCursor", explicitHwCursor);
	else if (process.env.PI_HARDWARE_CURSOR === "1" || (!sm.getSettings && sm.getShowHardwareCursor?.())) {
		setIf("showHardwareCursor", true);
	}
	setIf("editorPaddingX", sm.getEditorPaddingX?.());
	setIf("autocompleteMaxVisible", sm.getAutocompleteMaxVisible?.());
	setIf("doubleEscapeAction", sm.getDoubleEscapeAction?.());
	setIf("theme", sm.getTheme?.());
	setIf("steeringMode", sm.getSteeringMode?.());
	setIf("followUpMode", sm.getFollowUpMode?.());
	setIf("externalEditor", sm.getExternalEditor?.());
	if (Object.keys(out).length === 0 && sm.getSettings) {
		for (const [k, v] of Object.entries(sm.getSettings())) setIf(k, v);
	}
	return out;
}

async function applyHostSettingsPatch(sm: PiSettingsManagerLike, patch: Record<string, unknown>): Promise<void> {
	for (const [key, val] of Object.entries(patch)) {
		if (key === "compactionEnabled" && typeof val === "boolean") sm.setCompactionEnabled?.(val);
		else if (key === "retryEnabled" && typeof val === "boolean") sm.setRetryEnabled?.(val);
		else if (key === "hideThinkingBlock" && typeof val === "boolean") sm.setHideThinkingBlock?.(val);
		else if (key === "showImages" && typeof val === "boolean") sm.setShowImages?.(val);
		else if (key === "imageAutoResize" && typeof val === "boolean") sm.setImageAutoResize?.(val);
		else if (key === "blockImages" && typeof val === "boolean") sm.setBlockImages?.(val);
		else if (key === "enableSkillCommands" && typeof val === "boolean") sm.setEnableSkillCommands?.(val);
		else if (key === "fullscreenCopyOnSelect" && typeof val === "boolean") sm.setFullscreenCopyOnSelect?.(val);
		else if (key === "showHardwareCursor" && typeof val === "boolean") sm.setShowHardwareCursor?.(val);
		else if (key === "editorPaddingX" && typeof val === "number") sm.setEditorPaddingX?.(val);
		else if (key === "autocompleteMaxVisible" && typeof val === "number") sm.setAutocompleteMaxVisible?.(val);
		else if (key === "doubleEscapeAction" && typeof val === "string") sm.setDoubleEscapeAction?.(val);
		else if (key === "theme" && typeof val === "string") sm.setTheme?.(val);
		else if (key === "steeringMode" && typeof val === "string") sm.setSteeringMode?.(val);
		else if (key === "followUpMode" && typeof val === "string") sm.setFollowUpMode?.(val);
		else if (key === "externalEditor" && typeof val === "string") sm.setExternalEditor?.(val);
		else if (key === "ui.thinkingMode" && typeof val === "string") sm.setHideThinkingBlock?.(val === "hidden");
		else if (key === "ui.scrollbar" && typeof val === "string") sm.setFullscreenScrollbar?.(val);
		else if (!key.startsWith("ui.") && !key.startsWith("footer.")) sm.applyOverrides?.({ [key]: val });
	}
	await sm.flush?.();
}

function serializeModelChoice(m: PiModelLike, current?: { provider?: string; id?: string }) {
	const isCurrent = Boolean(current && current.provider === m.provider && current.id === m.id);
	return {
		provider: m.provider,
		modelId: m.id,
		displayName: m.name ?? m.id,
		...(typeof m.contextWindow === "number" ? { contextWindow: m.contextWindow } : {}),
		...(typeof m.reasoning === "boolean" ? { reasoning: m.reasoning } : {}),
		...(m.cost ? { cost: m.cost } : {}),
		...(typeof m.cost?.input === "number" ? { inputCostPerM: m.cost.input } : {}),
		...(typeof m.cost?.output === "number" ? { outputCostPerM: m.cost.output } : {}),
		isCurrent,
	};
}

export function adaptRuntimeToAdapter(
	runtime: PiRuntimeLike,
	startupDiagnostics: DiagnosticItem[],
	options: AdaptRuntimeOptions = {},
): HeadlessSessionAdapter {
	const currentSession = () => runtime.session;
	let currentRunId: string | undefined;
	let runStartedEmittedForId: string | undefined;
	let assistantMsgSeq = 0;
	let currentAssistantLiveId: string | undefined;
	let boundUiContext: NativeExtensionUIContext | undefined;
	let compactionInFlight: Promise<unknown> | undefined;
	let startupPromptConsumed = false;
	const clearCompactionIndicator = () => {
		boundUiContext?.setStatus("metis:compaction-active", undefined);
		if (currentRunId) {
			boundUiContext?.setWorkingMessage("Working");
			boundUiContext?.setWorkingVisible(true);
		} else {
			boundUiContext?.setWorkingMessage(undefined);
			boundUiContext?.setWorkingVisible(false);
		}
	};
	let retryCountdownTimer: ReturnType<typeof setInterval> | undefined;
	const stopRetryTimer = () => {
		if (retryCountdownTimer) {
			clearInterval(retryCountdownTimer);
			retryCountdownTimer = undefined;
		}
	};
	const clearRetryIndicator = () => {
		stopRetryTimer();
		boundUiContext?.setStatus("metis:retry-active", undefined);
		if (currentRunId) {
			boundUiContext?.setWorkingMessage("Working");
			boundUiContext?.setWorkingVisible(true);
		} else {
			boundUiContext?.setWorkingMessage(undefined);
			boundUiContext?.setWorkingVisible(false);
		}
	};
	const startRetryCountdown = (prefix: string, delayMs: number) => {
		stopRetryTimer();
		let remainingSec = Math.max(1, Math.ceil(delayMs / 1000));
		const push = () => {
			boundUiContext?.setStatus("metis:retry-active", "1");
			boundUiContext?.setWorkingMessage(`${prefix} in ${remainingSec}s…`);
			boundUiContext?.setWorkingVisible(true);
		};
		push();
		retryCountdownTimer = setInterval(() => {
			remainingSec = Math.max(0, remainingSec - 1);
			if (remainingSec <= 0) {
				stopRetryTimer();
				return;
			}
			push();
		}, 1000);
	};
	const pendingAssistantLiveIds: string[] = [];
	const pendingClientPrompts: Array<{ liveId: string; text: string }> = [];
	const sessionPathById = new Map<string, string>();
	const cachedSessionLists = new Map<string, { expiresAt: number; sessions: readonly PiSessionInfoLike[] }>();
	type SlashCommandEntry = {
		name: string;
		lowerName: string;
		description?: string;
		getArgumentCompletions?: PiRegisteredCommandLike["getArgumentCompletions"];
	};
	let cachedSlashCommands:
		| {
				session: PiAgentSessionLike;
				extRunner: PiAgentSessionLike["extensionRunner"];
				templates: PiAgentSessionLike["promptTemplates"];
				resourceLoader: PiAgentSessionLike["resourceLoader"];
				commands: Map<string, SlashCommandEntry>;
				list: SlashCommandEntry[];
		  }
		| undefined;
	const invalidateSlashCommandCache = () => {
		cachedSlashCommands = undefined;
	};
	const getSlashCommands = (session: PiAgentSessionLike) => {
		if (
			cachedSlashCommands &&
			cachedSlashCommands.session === session &&
			cachedSlashCommands.extRunner === session.extensionRunner &&
			cachedSlashCommands.templates === session.promptTemplates &&
			cachedSlashCommands.resourceLoader === session.resourceLoader
		) {
			return cachedSlashCommands;
		}
		const commands = new Map<string, SlashCommandEntry>();
		for (const builtin of BUILTIN_SLASH_COMMAND_CATALOG) {
			const desc = formatSlashDescription(builtin.description, builtin.argumentHint);
			commands.set(builtin.name, {
				name: builtin.name,
				lowerName: builtin.name.toLowerCase(),
				...(desc ? { description: desc } : {}),
			});
		}
		for (const tpl of session.promptTemplates ?? []) {
			if (tpl.name && !commands.has(tpl.name)) {
				commands.set(tpl.name, {
					name: tpl.name,
					lowerName: tpl.name.toLowerCase(),
					...(tpl.description ? { description: tpl.description } : {}),
				});
			}
		}
		for (const extCmd of session.extensionRunner?.getRegisteredCommands?.() ?? []) {
			const name = extCmd.invocationName || extCmd.name;
			if (!name) continue;
			const desc = formatSlashDescription(extCmd.description, extCmd.argumentHint);
			if (!commands.has(name)) {
				commands.set(name, {
					name,
					lowerName: name.toLowerCase(),
					...(desc ? { description: desc } : {}),
					...(extCmd.getArgumentCompletions ? { getArgumentCompletions: extCmd.getArgumentCompletions } : {}),
				});
			} else if (extCmd.getArgumentCompletions) {
				const existing = commands.get(name)!;
				existing.getArgumentCompletions = extCmd.getArgumentCompletions;
			}
		}
		for (const skill of session.resourceLoader?.getSkills?.().skills ?? []) {
			const name = `skill:${skill.name}`;
			if (skill.name && !commands.has(name)) {
				commands.set(name, {
					name,
					lowerName: name.toLowerCase(),
					...(skill.description ? { description: skill.description } : {}),
				});
			}
		}
		cachedSlashCommands = {
			session,
			extRunner: session.extensionRunner,
			templates: session.promptTemplates,
			resourceLoader: session.resourceLoader,
			commands,
			list: [...commands.values()],
		};
		return cachedSlashCommands;
	};
	const invalidateSessionListCache = () => {
		cachedSessionLists.clear();
		pendingClientPrompts.length = 0;
		invalidateSlashCommandCache();
	};
	const extractUserText = (message: { content?: unknown }): string => {
		if (typeof message.content === "string") return message.content;
		if (Array.isArray(message.content)) {
			return message.content
				.filter((b): b is { type?: unknown; text?: unknown } => Boolean(b && typeof b === "object"))
				.filter((b) => b.type === "text" && typeof b.text === "string")
				.map((b) => b.text as string)
				.join("\n");
		}
		return "";
	};
	const removePendingPrompt = (liveId: string | undefined) => {
		if (!liveId) return;
		const idx = pendingClientPrompts.findIndex((p) => p.liveId === liveId);
		if (idx >= 0) pendingClientPrompts.splice(idx, 1);
	};
	const auth = new NativeAuthController({
		getModelRuntime: () => runtime.services.modelRuntime,
		getUiContext: () => boundUiContext,
		getDeviceId: runtime.services.settingsManager.getOrCreateDeviceId
			? () => runtime.services.settingsManager.getOrCreateDeviceId!()
			: undefined,
		onAuthenticated: async (providerId) => {
			const session = currentSession();
			const mr = runtime.services.modelRuntime;
			await mr?.refresh?.({ providers: [providerId], signal: AbortSignal.timeout(15_000) }).catch(() => {});
			if (!session.model && session.setModel) {
				const available = await resolveAvailableModels(mr);
				const first = available.find((m) => m.provider === providerId);
				if (first) {
					await session.setModel(first);
					return serializeModelChoice(first, first);
				}
			}
			return undefined;
		},
		onAsyncFinish: options.sendAuthResult
			? (loginId, ok, result, error) => {
					options.sendAuthResult!(
						loginId,
						ok,
						result,
						ok ? undefined : { code: "AUTH_ERROR", message: error ?? "Authentication failed" },
					);
				}
			: undefined,
	});
	const listAvailableSessions = async (
		scope: "local" | "all",
		forceRefresh: boolean = false,
		signal?: AbortSignal,
	): Promise<readonly PiSessionInfoLike[]> => {
		const lister = scope === "all" ? (options.listAllSessions ?? options.listSessions) : options.listSessions;
		if (!lister) return [];
		const sm = currentSession().sessionManager;
		const cwd = sm.getCwd?.() ?? process.cwd();
		const dir = sm.getCustomSessionDir ? sm.getCustomSessionDir() : options.sessionDir;
		const key = `${scope}\0${cwd}\0${dir ?? ""}`;
		const now = Date.now();
		const cached = cachedSessionLists.get(key);
		if (!forceRefresh && cached && cached.expiresAt > now) {
			return cached.sessions;
		}
		const sessions = await lister(cwd, dir, signal);
		cachedSessionLists.set(key, { expiresAt: now + 30_000, sessions });
		for (const s of sessions) {
			sessionPathById.set(s.id, s.path);
			sessionPathById.set(s.path, s.path);
		}
		return sessions;
	};
	let pendingPromptStarter: ((result: "handled" | "queued" | "started") => void) | undefined;
	const startPromptRun = (
		text: string,
		images?: PiImageContent[],
		expandTemplates?: boolean,
		streamingBehavior?: "steer" | "followUp",
		submitLiveId?: string,
	): {
		ack: Promise<{ disposition: "started" | "queued" | "handled" | "error"; runId?: string; error?: string }>;
		done: Promise<void>;
	} => {
		const session = currentSession();
		const candidateRunId = `run-${randomUUID().slice(0, 8)}`;
		let settled = false;
		let startedRun = false;
		if (submitLiveId) {
			pendingClientPrompts.push({ liveId: submitLiveId, text });
		}
		let resolveAck!: (ack: {
			disposition: "started" | "queued" | "handled" | "error";
			runId?: string;
			error?: string;
		}) => void;
		const ack = new Promise<{
			disposition: "started" | "queued" | "handled" | "error";
			runId?: string;
			error?: string;
		}>((resolve) => {
			resolveAck = resolve;
		});
		const finishPreflight = (result: "handled" | "queued" | "started") => {
			if (settled) return;
			settled = true;
			if (pendingPromptStarter === finishPreflight) pendingPromptStarter = undefined;
			if (result === "handled") {
				removePendingPrompt(submitLiveId);
				resolveAck({ disposition: result });
			} else if (result === "started") {
				startedRun = true;
				currentRunId = candidateRunId;
				resolveAck({ disposition: "started", runId: candidateRunId });
			} else {
				resolveAck({ disposition: result });
			}
		};
		pendingPromptStarter = finishPreflight;
		const promptOptions = {
			...(images && images.length > 0 ? { images } : {}),
			...(expandTemplates !== undefined ? { expandPromptTemplates: expandTemplates } : {}),
			...(streamingBehavior ? { streamingBehavior } : {}),
			...(submitLiveId ? { clientSubmissionId: submitLiveId } : {}),
			preflightResult: finishPreflight,
		};
		const done = Promise.resolve()
			.then(() => session.prompt(text, promptOptions))
			.then(() => {
				if (!settled) {
					finishPreflight("started");
				}
			})
			.catch((error: unknown) => {
				const message = error instanceof Error ? error.message : String(error);
				if (!settled) {
					settled = true;
					if (pendingPromptStarter === finishPreflight) pendingPromptStarter = undefined;
					removePendingPrompt(submitLiveId);
					resolveAck({ disposition: "error", error: message });
					return;
				}
				if (!startedRun || currentRunId !== candidateRunId) return;
				currentRunId = undefined;
				runStartedEmittedForId = undefined;
				assistantMsgSeq = 0;
				currentAssistantLiveId = undefined;
				pendingAssistantLiveIds.length = 0;
				emitEvent({
					type: "agent_settled",
					runId: candidateRunId,
					aborted: false,
					error: message,
				});
			});
		return { ack, done };
	};
	const allocateAssistantLiveId = (): string => {
		currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
		assistantMsgSeq += 1;
		const liveId = `${currentRunId}:msg:${assistantMsgSeq}`;
		currentAssistantLiveId = liveId;
		pendingAssistantLiveIds.push(liveId);
		return liveId;
	};
	const resolveLiveId = (
		entry: PiEntryAppendedEvent["entry"],
		clientSubmissionId?: string,
	): string | undefined => {
		if (clientSubmissionId) {
			removePendingPrompt(clientSubmissionId);
			return clientSubmissionId;
		}
		if (entry.type === "custom_message" && entry.display !== false) {
			const customType = typeof entry.customType === "string" && entry.customType ? entry.customType : "custom";
			return `external-custom:${customType}`;
		}
		if (entry.type !== "message" || !entry.message || typeof entry.message !== "object") return undefined;
		const msg = entry.message as { role?: unknown; toolCallId?: unknown; content?: unknown };
		if (msg.role === "user") {
			const entryText = extractUserText(msg).trim();
			let idx = pendingClientPrompts.findIndex((p) => {
				const raw = p.text.trim();
				return raw === entryText || (raw.length > 0 && entryText.startsWith(`${raw}\n\n`));
			});
			if (idx < 0 && entryText.length > 0) {
				idx = pendingClientPrompts.findIndex((p) => p.text.trimStart().startsWith("/"));
			}
			if (idx >= 0) {
				return pendingClientPrompts.splice(idx, 1)[0]!.liveId;
			}
			return `external-user:${entry.id}`;
		}
		if (msg.role === "assistant") {
			const liveId = pendingAssistantLiveIds.shift();
			if (liveId && currentAssistantLiveId === liveId) {
				currentAssistantLiveId = undefined;
			}
			return liveId;
		}
		if (msg.role === "toolResult" && typeof msg.toolCallId === "string" && msg.toolCallId.length > 0) {
			return msg.toolCallId;
		}
		return undefined;
	};
	const boundSessions = new WeakSet<PiAgentSessionLike>();
	let lastScopedSnapshot: { orderedEnabledRefs: string[]; thinkingByRef: Map<string, string> } | undefined;
	const resolveActiveScopedModels = async (
		session: PiAgentSessionLike,
		available: readonly PiModelLike[],
	): Promise<{ hasScope: boolean; entries: readonly PiScopedModelEntry[] }> => {
		const activeScoped = session.scopedModels ?? [];
		if (activeScoped.length > 0) return { hasScope: true, entries: activeScoped };
		const enabledPatterns = runtime.services.settingsManager.getEnabledModels?.();
		if (!enabledPatterns || enabledPatterns.length === 0) return { hasScope: false, entries: [] };
		if (options.resolveModelScope && runtime.services.modelRuntime) {
			const res = await options.resolveModelScope(enabledPatterns, runtime.services.modelRuntime);
			return { hasScope: true, entries: res.scopedModels };
		}
		return { hasScope: true, entries: resolveModelScopeFallback(enabledPatterns, available) };
	};
	const listeners = new Set<(event: HeadlessSessionEvent) => void>();
	const emitEvent = (event: HeadlessSessionEvent) => {
		for (const listener of listeners) listener(event);
	};
	const themeSearchDirs: string[] = [];
	if (options.agentDir) themeSearchDirs.push(path.join(options.agentDir, "themes"));
	const piThemeUrl = resolvePairedPiModuleUrl("modes/interactive/theme/dark.json", import.meta.url);
	if (piThemeUrl) themeSearchDirs.push(path.dirname(fileURLToPath(piThemeUrl)));
	const findToolArgsFromSession = (toolCallId: string): unknown => {
		const sm = currentSession().sessionManager;
		const branch = sm.getBranchMetadata?.() ?? sm.getEntriesMetadata?.() ?? [];
		for (let i = branch.length - 1; i >= 0 && i >= branch.length - 200; i--) {
			const meta = branch[i] as { id?: unknown; type?: unknown; message?: { role?: unknown } } | undefined;
			if (!meta || meta.type !== "message" || meta.message?.role !== "assistant" || typeof meta.id !== "string") {
				continue;
			}
			const raw = (sm.getEntryForScan?.(meta.id) ?? sm.getEntry?.(meta.id)) as
				| { message?: { content?: unknown } }
				| undefined;
			const content = raw?.message?.content;
			if (!Array.isArray(content)) continue;
			for (const block of content) {
				if (
					block &&
					typeof block === "object" &&
					(block as { type?: unknown }).type === "toolCall" &&
					(block as { id?: unknown }).id === toolCallId
				) {
					return (block as { arguments?: unknown }).arguments ?? {};
				}
			}
		}
		return undefined;
	};
	const extRender =
		options.uiController && options.bridges
			? new ExtensionRenderHost({
					getRunner: () => currentSession().extensionRunner as ExtensionRunnerLike | undefined,
					getCwd: () => currentSession().sessionManager.getCwd?.() ?? process.cwd(),
					getThemeName: () => runtime.services.settingsManager.getTheme?.(),
					getEntryById: (entryId) => {
						const sm = currentSession().sessionManager;
						return sm.getEntryForScan?.(entryId) ?? sm.getEntry?.(entryId);
					},
					findToolArgs: findToolArgsFromSession,
					themeSearchDirs,
					ui: options.uiController.context,
					uiBridge: options.uiController.uiBridge,
					bridges: options.bridges,
				})
			: undefined;
	if (extRender && options.uiController) {
		options.uiController.attachExtensionAdapter({
			getTheme: () => extRender.currentTheme,
			getThemeByName: (name) => extRender.getThemeByName(name),
			listThemes: () => extRender.listThemes(),
			setComponentWidget: (key, factory, placement) =>
				extRender.setComponentWidget(key, factory as never, placement),
			openCustomOverlay: (factory, opts) => extRender.openCustomOverlay(factory as never, opts as never),
			addAutocompleteProvider: (factory) => extRender.addAutocompleteProvider(factory as never),
			getToolsExpanded: () => extRender.isToolsExpanded,
			setToolsExpanded: (expanded) => extRender.setToolsExpanded(expanded),
		});
	}
	const reloadSession = async (target: PiAgentSessionLike) => {
		const gen = options.uiController?.markTransitionStart();
		await target.reload?.({
			beforeSessionStart: () => {
				if (gen !== undefined) options.uiController?.clearTrackedUiBefore(gen);
			},
		});
	};
	const ensureBound = async (
		target: PiAgentSessionLike,
		uiContext: unknown,
		mode: "native-ui",
		uiCapabilities?: readonly string[],
	) => {
		if (boundSessions.has(target)) return;
		boundSessions.add(target);
		await target.bindExtensions({ uiContext, mode, uiCapabilities });
	};

	return {
		sessionManager: adaptSessionManager(() => currentSession().sessionManager, resolveLiveId),
		get hasModel() {
			return Boolean(currentSession().model);
		},
		get projectTrusted() {
			return Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
		},
		diagnostics: startupDiagnostics,
		subscribe(listener: (event: HeadlessSessionEvent) => void) {
			listeners.add(listener);
			let lastAssistantStopReason: string | undefined;
			let lastAssistantError: string | undefined;
			const toolStartTimes = new Map<string, number>();
			const nonEmptyString = (v: unknown): string | undefined => (typeof v === "string" && v ? v : undefined);
			const unsub = currentSession().subscribe((ev) => {
				const type = String(ev.type ?? "");
				if (type === "agent_start") {
					lastAssistantStopReason = undefined;
					lastAssistantError = undefined;
					if (!currentRunId) {
						if (pendingPromptStarter) {
							pendingPromptStarter("started");
						}
						currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
					}
					if (runStartedEmittedForId !== currentRunId) {
						runStartedEmittedForId = currentRunId;
						assistantMsgSeq = 0;
						currentAssistantLiveId = undefined;
						pendingAssistantLiveIds.length = 0;
						listener({ type: "agent_start", runId: currentRunId });
					} else {
						currentAssistantLiveId = undefined;
					}
				} else if (type === "message_start") {
					const msg = ev.message as { role?: unknown } | undefined;
					if (msg?.role === "assistant") {
						lastAssistantStopReason = undefined;
						lastAssistantError = undefined;
						const liveId = allocateAssistantLiveId();
						listener({ type: "message_start", runId: currentRunId, liveId, role: "assistant" });
					}
				} else if (type === "message_end") {
					const msg = ev.message as { role?: unknown; stopReason?: unknown; errorMessage?: unknown } | undefined;
					if (msg?.role === "assistant") {
						const stopReason = typeof msg.stopReason === "string" && msg.stopReason ? msg.stopReason : undefined;
						const errorMessage =
							typeof msg.errorMessage === "string" && msg.errorMessage ? msg.errorMessage : undefined;
						lastAssistantStopReason = stopReason;
						lastAssistantError =
							stopReason === "error" || (errorMessage && stopReason !== "aborted")
								? (errorMessage ?? "Assistant request failed")
								: undefined;
					}
				} else if (type === "message_update") {
					const ame = ev.assistantMessageEvent as
						| {
								type?: string;
								delta?: string;
								contentIndex?: number;
								toolCall?: { name?: unknown };
								partial?: { content?: Array<Record<string, unknown>> };
						  }
						| undefined;
					const ameType = ame?.type;
					if (ame && (ameType === "text_delta" || ameType === "thinking_delta") && typeof ame.delta === "string") {
						const liveId = currentAssistantLiveId ?? allocateAssistantLiveId();
						listener({
							type: "message_update",
							runId: currentRunId,
							liveId,
							partId: String(ame.contentIndex ?? 0),
							blockKind: ameType === "thinking_delta" ? "thinking" : "text",
							delta: ame.delta,
						});
					} else if (ame && ameType === "toolcall_delta") {
						if (typeof ame.delta === "string" && ame.delta.length > 0) {
							listener({
								type: "message_update",
								runId: currentRunId,
								liveId: currentAssistantLiveId,
								blockKind: "toolcall",
								toolcallDeltaChars: ame.delta.length,
							});
						}
						const idx = typeof ame.contentIndex === "number" ? ame.contentIndex : -1;
						const tc = idx >= 0 ? ame.partial?.content?.[idx] : undefined;
						const tcName = typeof tc?.name === "string" ? tc.name : "";
						const tcId = typeof tc?.id === "string" && tc.id ? tc.id : idx >= 0 ? `tc-live-${idx}` : "";
						const lowerTc = tcName.toLowerCase();
						if (tcId && (lowerTc === "write" || lowerTc === "codemode")) {
							const args = tc?.arguments;
							const livePreview = extractToolLivePreview(tcName, args);
							const argsSummary = summarizeToolArgsFor(tcName, args);
							if (livePreview || argsSummary) {
								listener({
									type: "tool_args_received",
									runId: currentRunId,
									toolCallId: tcId,
									toolName: tcName,
									...(argsSummary ? { argsSummary } : {}),
								});
								if (livePreview) {
									listener({
										type: "tool_execution_update",
										runId: currentRunId,
										toolCallId: tcId,
										toolName: tcName,
										previewText: livePreview,
									});
								}
							}
						}
					} else if (
						ame &&
						(ameType === "thinking_start" ||
							ameType === "thinking_end" ||
							ameType === "text_start" ||
							ameType === "text_end" ||
							ameType === "toolcall_start" ||
							ameType === "toolcall_end")
					) {
						listener({
							type: "message_update",
							runId: currentRunId,
							liveId: currentAssistantLiveId,
							assistantMessageEvent: ame,
							message: ev.message as Record<string, unknown> | undefined,
						});
					}
				} else if (type === "tool_execution_start") {
					const toolCallId = String(ev.toolCallId ?? "");
					const parentToolCallId = nonEmptyString(ev.parentToolCallId);
					if (toolCallId) toolStartTimes.set(toolCallId, Date.now());
					listener({
						type: "tool_execution_start",
						runId: currentRunId,
						toolCallId,
						...(parentToolCallId ? { parentToolCallId } : {}),
						toolName: String(ev.toolName ?? ""),
						args: ev.args,
					});
				} else if (type === "tool_execution_update") {
					const parentToolCallId = nonEmptyString(ev.parentToolCallId);
					const toolName = nonEmptyString(ev.toolName);
					listener({
						type: "tool_execution_update",
						runId: currentRunId,
						toolCallId: String(ev.toolCallId ?? ""),
						...(parentToolCallId ? { parentToolCallId } : {}),
						...(toolName ? { toolName } : {}),
						partialResult: ev.partialResult,
					});
				} else if (type === "tool_execution_end") {
					const toolCallId = String(ev.toolCallId ?? "");
					const parentToolCallId = nonEmptyString(ev.parentToolCallId);
					const startedAt = toolCallId ? toolStartTimes.get(toolCallId) : undefined;
					if (toolCallId) toolStartTimes.delete(toolCallId);
					const durationMs =
						typeof ev.durationMs === "number" && Number.isFinite(ev.durationMs)
							? Math.max(0, Math.round(ev.durationMs))
							: startedAt !== undefined
								? Math.max(0, Date.now() - startedAt)
								: undefined;
					listener({
						type: "tool_execution_end",
						runId: currentRunId,
						toolCallId,
						...(parentToolCallId ? { parentToolCallId } : {}),
						toolName: String(ev.toolName ?? ""),
						isError: Boolean(ev.isError),
						result: ev.result,
						...(durationMs !== undefined ? { durationMs } : {}),
					});
				} else if (type === "turn_end") {
					listener({
						type: "turn_end",
						messages: Array.isArray(ev.messages) ? ev.messages : undefined,
						toolResults: Array.isArray(ev.toolResults) ? ev.toolResults : undefined,
					});
				} else if (type === "agent_end") {
					listener({
						type: "agent_end",
						messages: Array.isArray(ev.messages) ? ev.messages : undefined,
						willRetry: Boolean(ev.willRetry),
					});
				} else if (type === "queue_update") {
					listener({
						type: "queue_update",
						steering: Array.isArray(ev.steering) ? ev.steering.map(String) : [],
						followUp: Array.isArray(ev.followUp) ? ev.followUp.map(String) : [],
					});
				} else if (type === "agent_settled") {
					const settledRunId = currentRunId;
					const aborted = Boolean(ev.aborted);
					const stopReason = typeof ev.stopReason === "string" ? ev.stopReason : lastAssistantStopReason;
					const error =
						typeof ev.error === "string"
							? ev.error
							: !aborted && stopReason !== "aborted"
								? lastAssistantError
								: undefined;
					currentRunId = undefined;
					runStartedEmittedForId = undefined;
					assistantMsgSeq = 0;
					toolStartTimes.clear();
					currentAssistantLiveId = undefined;
					pendingAssistantLiveIds.length = 0;
					lastAssistantStopReason = undefined;
					lastAssistantError = undefined;
					listener({
						type: "agent_settled",
						runId: settledRunId,
						aborted,
						willRetry: Boolean(ev.willRetry),
						...(stopReason ? { stopReason } : {}),
						...(error ? { error } : {}),
					});
				} else if (type === "compaction_start") {
					const reason = typeof ev.reason === "string" ? ev.reason : "manual";
					const label =
						reason === "overflow"
							? "Context overflow detected, Auto-compacting…"
							: reason === "manual"
								? "Compacting context…"
								: "Auto-compacting…";
					boundUiContext?.setStatus("metis:compaction-active", "1");
					boundUiContext?.setWorkingMessage(label);
					boundUiContext?.setWorkingVisible(true);
				} else if (type === "compaction_end") {
					clearCompactionIndicator();
					const reason = typeof ev.reason === "string" ? ev.reason : "manual";
					if (ev.aborted) {
						boundUiContext?.notify(
							reason === "manual" ? "Compaction cancelled" : "Auto-compaction cancelled",
							"warning",
						);
					} else if (typeof ev.errorMessage === "string" && ev.errorMessage.trim().length > 0) {
						boundUiContext?.notify(ev.errorMessage, "error");
					} else if (ev.result && typeof ev.result === "object") {
						const resObj = ev.result as Record<string, unknown>;
						const usage = resObj.usage as Record<string, unknown> | undefined;
						if (usage && typeof usage === "object") {
							const total =
								(typeof usage.totalTokens === "number" ? usage.totalTokens : 0) ||
								(typeof usage.input === "number" ? usage.input : 0) +
									(typeof usage.output === "number" ? usage.output : 0) +
									(typeof usage.cacheRead === "number" ? usage.cacheRead : 0) +
									(typeof usage.cacheWrite === "number" ? usage.cacheWrite : 0);
							const costObj = usage.cost as Record<string, unknown> | undefined;
							const costTotal = typeof costObj?.total === "number" ? costObj.total : 0;
							if (total > 0) {
								const costPart = costTotal > 0 ? ` (~$${costTotal.toFixed(4)})` : "";
								boundUiContext?.notify(
									`Compaction: ${total.toLocaleString("en-US")} tokens billed${costPart}`,
									"info",
								);
							}
						}
					}
				} else if (type === "auto_retry_start") {
					const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
					const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
					const delayMs = typeof ev.delayMs === "number" ? ev.delayMs : 1000;
					startRetryCountdown(`Retrying (${attempt}/${maxAttempts})`, delayMs);
				} else if (type === "auto_retry_end") {
					clearRetryIndicator();
					if (ev.success === false) {
						const attempts = typeof ev.attempt === "number" ? ev.attempt : 1;
						const errMsg = typeof ev.finalError === "string" && ev.finalError ? ev.finalError : "Unknown error";
						boundUiContext?.notify(`Retry failed after ${attempts} attempts: ${errMsg}`, "error");
					}
				} else if (type === "summarization_retry_scheduled") {
					const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
					const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
					const delayMs = typeof ev.delayMs === "number" ? ev.delayMs : 1000;
					const label = ev.operation === "branch_summary" ? "Retrying branch summary" : "Retrying compaction";
					startRetryCountdown(`${label} (${attempt}/${maxAttempts})`, delayMs);
				} else if (type === "summarization_retry_attempt_start") {
					const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
					const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
					stopRetryTimer();
					const label =
						ev.operation === "branch_summary"
							? `Summarizing branch… (attempt ${attempt}/${maxAttempts})`
							: `Compacting context… (attempt ${attempt}/${maxAttempts})`;
					boundUiContext?.setStatus("metis:compaction-active", "1");
					boundUiContext?.setWorkingMessage(label);
					boundUiContext?.setWorkingVisible(true);
				} else if (type === "summarization_retry_finished") {
					clearCompactionIndicator();
					clearRetryIndicator();
				}
			});
			return () => {
				listeners.delete(listener);
				unsub();
			};
		},
		async bindExtensions(uiContext, mode) {
			boundUiContext = uiContext;
			runtime.setRebindSession?.(async (nextSession) => {
				stopRetryTimer();
				compactionInFlight = undefined;
				currentRunId = undefined;
				runStartedEmittedForId = undefined;
				assistantMsgSeq = 0;
				currentAssistantLiveId = undefined;
				pendingAssistantLiveIds.length = 0;
				invalidateSlashCommandCache();
				await ensureBound(nextSession, uiContext, mode, uiContext.capabilities);
			});
			await ensureBound(currentSession(), uiContext, mode, uiContext.capabilities);
		},
		async onReady() {
			if (startupPromptConsumed || !options.initialPrompt) return;
			startupPromptConsumed = true;
			const runStartup = async (promptText: string, promptImages?: PiImageContent[]) => {
				const { ack, done } = startPromptRun(promptText, promptImages);
				const res = await ack;
				if (res.disposition === "error") {
					boundUiContext?.notify(res.error ?? "Failed to submit startup prompt", "error");
					return;
				}
				await done;
			};
			const { text, images, extraMessages } = options.initialPrompt;
			if ((text && text.length > 0) || (images && images.length > 0)) {
				await runStartup(text ?? "", images);
			}
			for (const msg of extraMessages ?? []) {
				if (msg.length > 0) await runStartup(msg);
			}
		},
		async prompt(req: TurnPromptPayload, _signal: AbortSignal, requestId?: string) {
			const images = await loadPromptImages(req);
			const reqMode = (req as TurnPromptPayload & { mode?: string }).mode;
			const streamingBehavior = reqMode === "steer" ? "steer" : "followUp";
			const submitLiveId = requestId ? `local-${requestId}` : undefined;
			const { ack, done } = startPromptRun(req.text, images, req.expandTemplates, streamingBehavior, submitLiveId);
			void done;
			return ack;
		},
		async steer(req) {
			const images = await loadPromptImages(req);
			const sess = currentSession();
			if (sess.prompt) {
				await sess.prompt(req.text, {
					images,
					streamingBehavior: "steer",
					...(req.expandTemplates !== undefined ? { expandPromptTemplates: req.expandTemplates } : {}),
				});
				return;
			}
			await sess.steer?.(req.text, images);
		},
		async followUp(req) {
			const images = await loadPromptImages(req);
			const sess = currentSession();
			if (sess.prompt) {
				await sess.prompt(req.text, {
					images,
					streamingBehavior: "followUp",
					...(req.expandTemplates !== undefined ? { expandPromptTemplates: req.expandTemplates } : {}),
				});
				return;
			}
			await sess.followUp?.(req.text, images);
		},
		async clearQueue() {
			const cleared = currentSession().clearQueue?.();
			return cleared ?? { steering: [], followUp: [] };
		},
		async abort() {
			await currentSession().abort();
			currentSession().abortCompaction?.();
			currentSession().abortRetry?.();
		},
		async abortCompaction() {
			currentSession().abortCompaction?.();
		},
		async abortRetry() {
			currentSession().abortRetry?.();
		},
		async compact(customInstructions) {
			const session = currentSession();
			if (compactionInFlight || session.isCompacting) {
				boundUiContext?.notify("Compaction is already in progress (press Esc to cancel)", "info");
				return { cancelled: true };
			}
			const task = Promise.resolve(session.compact?.(customInstructions));
			compactionInFlight = task;
			try {
				const res = await task;
				if (res && typeof res === "object" && (res as Record<string, unknown>).aborted === true) {
					return { cancelled: true };
				}
				return res;
			} finally {
				if (compactionInFlight === task) compactionInFlight = undefined;
				clearCompactionIndicator();
			}
		},
		async runBash(command, excludeFromContext, signal) {
			const sess = currentSession();
			const userBashResult = await sess.extensionRunner?.emitUserBash?.({
				type: "user_bash",
				command,
				excludeFromContext,
				cwd: sess.sessionManager.getCwd?.() ?? process.cwd(),
			});
			if (userBashResult?.result !== undefined) {
				return userBashResult.result;
			}
			return sess.executeBash?.(
				command,
				(chunk) => {
					if (chunk) boundUiContext?.setStatus("metis:bash-chunk", chunk.slice(-2048));
				},
				{ excludeFromContext, signal },
			);
		},
		async abortBash() {
			currentSession().abortBash?.();
		},
		async handleControlOp(type, payload, signal) {
			const session = currentSession();
			const params = extractOpParams(payload);
			const listSerializedModels = async () => {
				const models = await resolveAvailableModels(runtime.services.modelRuntime);
				const scoped = await resolveActiveScopedModels(session, models);
				return {
					models: models.map((m) => serializeModelChoice(m, session.model)),
					...(scoped.hasScope ? { scopedModels: scoped.entries.map((e) => `${e.model.provider}/${e.model.id}`) } : {}),
				};
			};
			const runReplaceOp = async (res: { cancelled: boolean; selectedText?: string }) => ({
				...res,
				replaced: !res.cancelled,
			});

			switch (type) {
				case "models.list":
					return listSerializedModels();
				case "models.refresh":
					lastScopedSnapshot = undefined;
					await runtime.services.modelRuntime?.refresh?.();
					return listSerializedModels();
				case "model.set": {
					if (!session.setModel) throw new UnsupportedControlOpError(type);
					const provider = typeof params.provider === "string" ? params.provider : "";
					const modelId = typeof params.modelId === "string" ? params.modelId : "";
					const models = await resolveAvailableModels(runtime.services.modelRuntime);
					const found =
						models.find((m) => m.provider === provider && m.id === modelId) ??
						runtime.services.modelRuntime?.getModel?.(provider, modelId);
					if (!found) throw new Error(`Model not found: ${provider}/${modelId}`);
					await session.setModel(found, params.persist === true ? { persist: true } : undefined);
					return serializeModelChoice(found, found);
				}
				case "model.cycle": {
					if (!session.cycleModel) throw new UnsupportedControlOpError(type);
					const dir = params.direction === "backward" ? "backward" : "forward";
					return (await session.cycleModel(dir)) ?? { unchanged: true };
				}
				case "thinking.set": {
					if (typeof params.level !== "string" || !session.setThinkingLevel) throw new UnsupportedControlOpError(type);
					session.setThinkingLevel(params.level, params.persist === true ? { persist: true } : undefined);
					const actual = session.getThinkingLevel?.() ?? session.thinkingLevel ?? params.level;
					return { level: actual };
				}
				case "scoped_models.get": {
					const available = await resolveAvailableModels(runtime.services.modelRuntime);
					const { hasScope, entries } = await resolveActiveScopedModels(session, available);
					const availableByRef = new Map<string, PiModelLike>(available.map((m) => [`${m.provider}/${m.id}`, m]));
					const orderedEnabledRefs: string[] = [];
					const enabledSet = new Set<string>();
					const thinkingByRef = new Map<string, string>();
					if (hasScope) {
						for (const entry of entries) {
							const ref = `${entry.model.provider}/${entry.model.id}`;
							if (!availableByRef.has(ref) || enabledSet.has(ref)) continue;
							enabledSet.add(ref);
							orderedEnabledRefs.push(ref);
							if (entry.thinkingLevel) thinkingByRef.set(ref, entry.thinkingLevel);
						}
					} else {
						for (const m of available) {
							const ref = `${m.provider}/${m.id}`;
							enabledSet.add(ref);
							orderedEnabledRefs.push(ref);
						}
					}
					lastScopedSnapshot = { orderedEnabledRefs: [...orderedEnabledRefs], thinkingByRef };
					const orderedModels = hasScope
						? [
								...orderedEnabledRefs.map((ref) => availableByRef.get(ref)!),
								...available.filter((m) => !enabledSet.has(`${m.provider}/${m.id}`)),
							]
						: available;
					return {
						models: orderedModels.map((m) => {
							const ref = `${m.provider}/${m.id}`;
							return {
								provider: m.provider,
								modelId: m.id,
								enabled: enabledSet.has(ref),
							};
						}),
					};
				}
				case "scoped_models.set": {
					const rawModels = Array.isArray(params.models)
						? params.models.filter((m): m is string => typeof m === "string" && m.trim().length > 0)
						: [];
					const available = await resolveAvailableModels(runtime.services.modelRuntime);
					const modelByRef = new Map<string, PiModelLike>();
					const modelById = new Map<string, PiModelLike>();
					for (const m of available) {
						modelByRef.set(`${m.provider}/${m.id}`, m);
						if (!modelById.has(m.id)) modelById.set(m.id, m);
					}
					const nextRefs = new Set<string>();
					const explicitThinking = new Map<string, string>();
					const orderedTargets: Array<{ ref: string; model?: PiModelLike; raw: string }> = [];
					for (const raw of rawModels) {
						const { base, thinkingLevel } = splitModelThinkingSuffix(raw.trim());
						const model = modelByRef.get(base) ?? modelById.get(base);
						const ref = model ? `${model.provider}/${model.id}` : base;
						if (nextRefs.has(ref)) continue;
						nextRefs.add(ref);
						if (thinkingLevel) explicitThinking.set(ref, thinkingLevel);
						orderedTargets.push({ ref, model, raw: raw.trim() });
					}
					const nextOrderedRefs = orderedTargets.map((item) => item.ref);
					const sameOrderAndThinking =
						lastScopedSnapshot !== undefined &&
						nextOrderedRefs.length === lastScopedSnapshot.orderedEnabledRefs.length &&
						nextOrderedRefs.every((ref, idx) => ref === lastScopedSnapshot!.orderedEnabledRefs[idx]) &&
						[...explicitThinking.entries()].every(([ref, lvl]) => lastScopedSnapshot!.thinkingByRef.get(ref) === lvl);
					if (sameOrderAndThinking) {
						return { models: rawModels, unchanged: true };
					}
					const thinkingByRef = new Map<string, string>(lastScopedSnapshot?.thinkingByRef);
					if (thinkingByRef.size === 0) {
						const active = await resolveActiveScopedModels(session, available);
						for (const entry of active.entries) {
							if (entry.thinkingLevel) {
								thinkingByRef.set(`${entry.model.provider}/${entry.model.id}`, entry.thinkingLevel);
							}
						}
					}
					const persistedPatterns: string[] = [];
					const nextScoped: PiScopedModelEntry[] = [];
					const nextThinkingByRef = new Map<string, string>();
					for (const item of orderedTargets) {
						const thinking = explicitThinking.get(item.ref) ?? thinkingByRef.get(item.ref);
						if (thinking) nextThinkingByRef.set(item.ref, thinking);
						persistedPatterns.push(thinking ? `${item.ref}:${thinking}` : item.ref);
						if (item.model) {
							nextScoped.push({ model: item.model, ...(thinking ? { thinkingLevel: thinking } : {}) });
						}
					}
					const allInDefaultOrder =
						available.length > 0 &&
						nextOrderedRefs.length === available.length &&
						available.every((m, idx) => nextOrderedRefs[idx] === `${m.provider}/${m.id}`) &&
						nextThinkingByRef.size === 0;
					const smgr = runtime.services.settingsManager;
					const storedPatterns = persistedPatterns.length === 0 || allInDefaultOrder ? undefined : persistedPatterns;
					smgr.setEnabledModels?.(storedPatterns);
					await smgr.flush?.();
					if (session.setScopedModels) {
						session.setScopedModels(storedPatterns ? nextScoped : []);
					}
					lastScopedSnapshot = {
						orderedEnabledRefs: storedPatterns
							? nextOrderedRefs
							: available.map((m) => `${m.provider}/${m.id}`),
						thinkingByRef: nextThinkingByRef,
					};
					return { models: storedPatterns ?? [] };
				}
				case "thinking.cycle": {
					if (!session.cycleThinkingLevel) throw new UnsupportedControlOpError(type);
					const level = session.cycleThinkingLevel();
					return { level: level ?? null, supported: level !== undefined };
				}
				case "session.list": {
					const cwd = session.sessionManager.getCwd?.() ?? process.cwd();
					const resolvedCwd = path.resolve(cwd);
					const scope: "local" | "all" =
						params.scope === "global" || params.scope === "all" ? "all" : "local";
					const rawCursor = typeof params.cursor === "string" ? Number(params.cursor) : Number(params.offset ?? 0);
					const start = Number.isInteger(rawCursor) && rawCursor >= 0 ? rawCursor : 0;
					const sessions = await listAvailableSessions(scope, start === 0, signal);
					const clampedStart = Math.min(start, sessions.length);
					const requestedBytes = typeof params.maxBytes === "number" ? Math.floor(params.maxBytes) : RESUME_PAGE_MAX_BYTES;
					const byteBudget = Math.min(Math.max(requestedBytes, RESUME_PAGE_MIN_BYTES), RESUME_PAGE_MAX_BYTES);
					const page: Array<Record<string, unknown>> = [];
					let usedBytes = 256;
					let next = clampedStart;
					while (next < sessions.length) {
						const s = sessions[next]!;
						const item = {
							sessionId: s.id,
							id: s.id,
							path: s.path,
							cwd: s.cwd,
							...(s.name ? { name: s.name } : {}),
							...(s.parentSessionPath ? { parentSessionPath: s.parentSessionPath } : {}),
							updatedAtMs: toEpochMs(s.modified),
							messageCount: s.messageCount,
							preview: firstLinePreview(s.firstMessage, 120) || s.id,
							isLocal: !s.cwd || path.resolve(s.cwd) === resolvedCwd,
						};
						const itemBytes = Buffer.byteLength(JSON.stringify(item), "utf8") + 2;
						if (page.length > 0 && usedBytes + itemBytes > byteBudget) break;
						page.push(item);
						usedBytes += itemBytes;
						next += 1;
					}
					const hasMore = next < sessions.length;
					return {
						scope: scope === "all" ? "global" : "local",
						sessions: page,
						total: sessions.length,
						hasMore,
						...(hasMore ? { nextCursor: String(next) } : {}),
						currentSessionPath: session.sessionManager.getSessionFile?.(),
						capabilities: { rename: true, delete: true },
					};
				}
				case "session.rename":
				case "session.delete": {
					const targetId = typeof params.sessionId === "string" ? params.sessionId : "";
					let targetPath = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : undefined;
					if (!targetPath && targetId) targetPath = sessionPathById.get(targetId);
					const currentPath = session.sessionManager.getSessionFile?.();
					const isCurrent = Boolean(
						currentPath &&
							((targetPath && path.resolve(currentPath) === path.resolve(targetPath)) ||
								(targetId && targetId === session.sessionManager.getSessionId())),
					);
					if (type === "session.rename") {
						const nextName = typeof params.name === "string" ? params.name.trim() : "";
						if (isCurrent) {
							session.sessionManager.appendSessionInfo?.(nextName);
						} else if (targetPath && existsSync(targetPath)) {
							await renameSessionFileOnDisk(targetPath, nextName);
						} else {
							throw new Error(`Session not found: ${targetId}`);
						}
						invalidateSessionListCache();
						return { ok: true, name: nextName };
					}
					if (isCurrent) throw new Error("Cannot delete the currently active session");
					if (!targetPath || !existsSync(targetPath)) throw new Error(`Session not found: ${targetId}`);
					await deleteSessionFileOnDisk(targetPath);
					invalidateSessionListCache();
					return { ok: true, deleted: targetPath };
				}
				case "session.new":
					if (!runtime.newSession) throw new UnsupportedControlOpError(type);
					lastScopedSnapshot = undefined;
					invalidateSessionListCache();
					return runReplaceOp(await runtime.newSession());
				case "session.switch": {
					if (!runtime.switchSession) throw new UnsupportedControlOpError(type);
					let targetPath = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : undefined;
					if (!targetPath && typeof params.sessionId === "string" && params.sessionId) {
						targetPath = sessionPathById.get(params.sessionId);
						if (!targetPath) {
							const listed = await listAvailableSessions("local", true, signal);
							targetPath = listed.find((s) => s.id === params.sessionId || s.path === params.sessionId)?.path;
						}
						if (!targetPath && options.listAllSessions) {
							const listedAll = await listAvailableSessions("all", true, signal);
							targetPath = listedAll.find((s) => s.id === params.sessionId || s.path === params.sessionId)?.path;
						}
					}
					if (!targetPath) throw new Error(`Session not found: ${String(params.sessionId ?? "")}`);
					lastScopedSnapshot = undefined;
					invalidateSessionListCache();
					return runReplaceOp(await runtime.switchSession(targetPath));
				}
				case "session.import_jsonl": {
					if (!runtime.importFromJsonl) throw new UnsupportedControlOpError(type);
					const inputPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
					if (!inputPath) throw new Error("Usage: /import <path.jsonl>");
					const cwdOverride = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
					if (params.confirm === true && params.confirmed !== true && boundUiContext) {
						const existing = session.sessionManager.getEntriesMetadata?.() ?? [];
						if (existing.length > 0) {
							const proceed = await boundUiContext.confirm(
								"Import session",
								`Replace current session with ${path.basename(inputPath)}?`,
							);
							if (!proceed) return { cancelled: true, replaced: false };
						}
					}
					lastScopedSnapshot = undefined;
					invalidateSessionListCache();
					try {
						return runReplaceOp(await runtime.importFromJsonl(inputPath, cwdOverride));
					} catch (err) {
						const fallbackCwd =
							err && typeof err === "object"
								? (err as { issue?: { fallbackCwd?: unknown } }).issue?.fallbackCwd
								: undefined;
						if (typeof fallbackCwd === "string" && fallbackCwd && !cwdOverride && boundUiContext) {
							const currentCwd = session.sessionManager.getCwd?.() || process.cwd();
							const optFallback = `Use fallback directory (${fallbackCwd})`;
							const optCurrent = `Use current directory (${currentCwd})`;
							const optionsList =
								fallbackCwd === currentCwd
									? [optFallback, "Cancel"]
									: [optFallback, optCurrent, "Cancel"];
							const picked = await boundUiContext.select(
								"Imported session directory not found",
								optionsList,
							);
							if (picked === optFallback) {
								return runReplaceOp(await runtime.importFromJsonl(inputPath, fallbackCwd));
							}
							if (picked === optCurrent) {
								return runReplaceOp(await runtime.importFromJsonl(inputPath, currentCwd));
							}
							return { cancelled: true, replaced: false };
						}
						throw err;
					}
				}
				case "session.fork": {
					if (!runtime.fork) throw new UnsupportedControlOpError(type);
					let entryId = typeof params.entryId === "string" && params.entryId ? params.entryId : undefined;
					if (!entryId) {
						const forkable = session.getUserMessagesForForking?.() ?? [];
						if (forkable.length === 0) throw new Error("No messages to fork from");
						if (!boundUiContext) throw new Error("session.fork requires entryId");
						const labels = forkable.map((m, idx) => `${idx + 1}. ${firstLinePreview(m.text, 80) || m.entryId}`);
						const picked = await boundUiContext.select("Select message to fork from", labels);
						if (!picked) return { cancelled: true, replaced: false };
						const idx = labels.indexOf(picked);
						if (idx < 0) return { cancelled: true, replaced: false };
						entryId = forkable[idx]!.entryId;
					}
					const forked = await runtime.fork(entryId);
					if (!forked.cancelled && forked.selectedText && boundUiContext) {
						boundUiContext.setEditorText(forked.selectedText);
					}
					invalidateSessionListCache();
					return runReplaceOp(forked);
				}
				case "session.clone": {
					if (!runtime.fork) throw new UnsupportedControlOpError(type);
					const leafId = session.sessionManager.getLeafId();
					if (!leafId) throw new Error("Nothing to clone yet");
					invalidateSessionListCache();
					return runReplaceOp(await runtime.fork(leafId, { position: "at" }));
				}
				case "session.navigate_tree": {
					if (typeof params.targetId !== "string" || !session.navigateTree) throw new UnsupportedControlOpError(type);
					if (session.isStreaming) {
						await session.abort();
					}
					const navOpts: Record<string, unknown> = {};
					if (typeof params.summarize === "boolean") navOpts.summarize = params.summarize;
					if (typeof params.customInstructions === "string" && params.customInstructions.trim()) {
						navOpts.customInstructions = params.customInstructions.trim();
					}
					return Object.keys(navOpts).length > 0
						? session.navigateTree(params.targetId, navOpts)
						: session.navigateTree(params.targetId);
				}
				case "trust.get": {
					const activeCwd = session.sessionManager.getCwd?.();
					const cwd = activeCwd || (typeof params.cwd === "string" && params.cwd ? params.cwd : process.cwd());
					const trusted = Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
					return { cwd, trusted };
				}
				case "trust.set": {
					const activeCwd = session.sessionManager.getCwd?.();
					const cwd = activeCwd || (typeof params.cwd === "string" && params.cwd ? params.cwd : process.cwd());
					const trusted = Boolean(params.trusted);
					const remember = params.remember !== false;
					if (options.setProjectTrust) {
						const currentTrusted = await options.setProjectTrust(cwd, trusted, remember);
						return { cwd, trusted: currentTrusted };
					}
					runtime.services.settingsManager.setProjectTrusted?.(trusted);
					if (remember) {
						options.persistProjectTrust?.(cwd, trusted);
					}
					await reloadSession(session);
					invalidateSlashCommandCache();
					const currentTrusted = Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? trusted);
					return { cwd, trusted: currentTrusted };
				}
				case "session.reload":
					if (!session.reload) throw new UnsupportedControlOpError(type);
					lastScopedSnapshot = undefined;
					invalidateSlashCommandCache();
					try {
						await reloadSession(session);
					} finally {
						invalidateSlashCommandCache();
					}
					return { reloaded: true };
				case "session.set_name":
					if (typeof params.name !== "string") throw new UnsupportedControlOpError(type);
					session.sessionManager.appendSessionInfo?.(params.name);
					return { name: params.name };
				case "session.set_label": {
					const entryId = typeof params.entryId === "string" ? params.entryId.trim() : "";
					if (!entryId || !session.sessionManager.appendLabelChange) throw new UnsupportedControlOpError(type);
					const rawLabel = typeof params.label === "string" ? params.label.trim() : "";
					const label = rawLabel.length > 0 ? rawLabel : undefined;
					session.sessionManager.appendLabelChange(entryId, label);
					return { entryId, label: label ?? null };
				}
				case "session.stats": {
					if (!session.getSessionStats) throw new UnsupportedControlOpError(type);
					const rawStats = session.getSessionStats();
					if (!rawStats || typeof rawStats !== "object") return rawStats;
					const base = { ...(rawStats as Record<string, unknown>) };
					const rawSm = session.sessionManager as {
						isHotTailOnly?: () => boolean;
						getEntries?: () => unknown[];
						getEntriesMetadata?: () => unknown[];
					};
					if (Array.isArray(base.byModel) || rawSm.isHotTailOnly?.()) {
						return base;
					}
					const entries = rawSm.getEntriesMetadata?.() ?? rawSm.getEntries?.() ?? [];
					const byModelMap = new Map<
						string,
						{ model: string; input: number; output: number; cacheRead: number; cacheWrite: number; cost: number }
					>();
					for (const rawEntry of entries) {
						const rec = rawEntry as { type?: unknown; message?: Record<string, unknown> };
						if (rec?.type !== "message" || rec.message?.role !== "assistant") continue;
						const usage = rec.message.usage as
							| {
									input?: unknown;
									output?: unknown;
									cacheRead?: unknown;
									cacheWrite?: unknown;
									cost?: { total?: unknown };
							  }
							| undefined;
						if (!usage || typeof usage !== "object") continue;
						const modelName =
							(typeof rec.message.responseModel === "string" && rec.message.responseModel) ||
							(typeof rec.message.model === "string" && rec.message.model) ||
							session.model?.id ||
							"unknown";
						const cur = byModelMap.get(modelName) ?? {
							model: modelName,
							input: 0,
							output: 0,
							cacheRead: 0,
							cacheWrite: 0,
							cost: 0,
						};
						if (typeof usage.input === "number") cur.input += usage.input;
						if (typeof usage.output === "number") cur.output += usage.output;
						if (typeof usage.cacheRead === "number") cur.cacheRead += usage.cacheRead;
						if (typeof usage.cacheWrite === "number") cur.cacheWrite += usage.cacheWrite;
						if (typeof usage.cost?.total === "number") cur.cost += usage.cost.total;
						byModelMap.set(modelName, cur);
					}
					if (byModelMap.size > 0) {
						base.byModel = [...byModelMap.values()];
					}
					return base;
				}
				case "session.context_usage": {
					const usage = session.getContextUsage?.();
					if (usage && typeof usage === "object") return usage;
					return { tokens: 0, contextWindow: 0, percent: 0 };
				}
				case "session.cache_waste":
					return { breakdown: [], supported: false };
				case "session.export_html": {
					if (!session.exportToHtml) throw new UnsupportedControlOpError(type);
					const rawPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
					const outPath = rawPath || undefined;
					const themeName = runtime.services.settingsManager.getTheme?.();
					const written = await session.exportToHtml(outPath, themeName ? { themeName } : undefined);
					return { path: written };
				}
				case "session.export_jsonl": {
					if (!session.exportToJsonl) throw new UnsupportedControlOpError(type);
					const rawPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
					const outPath = rawPath || undefined;
					const written = session.exportToJsonl(outPath);
					return { path: written };
				}
				case "shortcuts.list": {
					const effectiveKeybindings = loadEffectivePiKeybindings();
					let rawShortcuts: unknown;
					try {
						rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
					} catch {}
					const shortcuts: Array<{ key: string; description: string }> = [];
					const add = (key: string, val: unknown) => {
						const k = key.trim().toLowerCase();
						if (!k) return;
						const desc =
							val && typeof val === "object" && typeof (val as { description?: unknown }).description === "string"
								? String((val as { description: string }).description)
								: "Extension shortcut";
						shortcuts.push({ key: k, description: desc });
					};
					if (rawShortcuts instanceof Map) {
						for (const [k, v] of rawShortcuts.entries()) add(String(k), v);
					} else if (rawShortcuts && typeof rawShortcuts === "object") {
						for (const [k, v] of Object.entries(rawShortcuts)) add(k, v);
					}
					return { shortcuts, effectiveKeybindings };
				}
				case "shortcut.invoke": {
					const rawKey = typeof params.key === "string" ? normalizeKeyId(params.key) : "";
					if (!rawKey) return { handled: false };
					const effectiveKeybindings = loadEffectivePiKeybindings();
					let rawShortcuts: unknown;
					try {
						rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
					} catch {}
					let entry: { handler?: (ctx: unknown) => Promise<void> | void } | undefined;
					if (rawShortcuts instanceof Map) {
						for (const [k, v] of rawShortcuts.entries()) {
							if (normalizeKeyId(String(k)) === rawKey) {
								entry = v;
								break;
							}
						}
					} else if (rawShortcuts && typeof rawShortcuts === "object") {
						for (const [k, v] of Object.entries(rawShortcuts)) {
							if (normalizeKeyId(k) === rawKey) {
								entry = v;
								break;
							}
						}
					}
					if (!entry?.handler) return { handled: false };
					const ctx =
						session.extensionRunner?.createContext?.() ?? {
							ui: boundUiContext,
							mode: "native-ui",
							hasUI: Boolean(boundUiContext),
							cwd: session.sessionManager.getCwd?.() ?? process.cwd(),
							sessionManager: session.sessionManager,
							model: session.model,
							scopedModels: session.scopedModels ?? [],
							thinkingLevel: session.getThinkingLevel?.() ?? session.thinkingLevel ?? "off",
							isIdle: () => !session.isStreaming,
							isProjectTrusted: () => Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true),
							hasPendingMessages: () => false,
							abort: () => {
								void session.abort?.();
							},
						};
					await entry.handler(ctx);
					return { handled: true };
				}
				case "settings.get": {
					const settings = readHostSettings(runtime.services.settingsManager);
					const effectiveKeybindings = loadEffectivePiKeybindings();
					let rawShortcuts: unknown;
					try {
						rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
					} catch {}
					const extensionShortcuts: Array<{ key: string; description: string }> = [];
					const collectShortcut = (key: string, val: unknown) => {
						const k = key.trim().toLowerCase();
						if (!k) return;
						const desc =
							val && typeof val === "object" && typeof (val as { description?: unknown }).description === "string"
								? String((val as { description: string }).description)
								: "Extension shortcut";
						extensionShortcuts.push({ key: k, description: desc });
					};
					if (rawShortcuts instanceof Map) {
						for (const [k, v] of rawShortcuts.entries()) collectShortcut(String(k), v);
					} else if (rawShortcuts && typeof rawShortcuts === "object") {
						for (const [k, v] of Object.entries(rawShortcuts)) collectShortcut(k, v);
					}
					const availableThinkingLevels =
						typeof session.getAvailableThinkingLevels === "function"
							? [...session.getAvailableThinkingLevels()]
							: session.model?.reasoning === false
								? ["off"]
								: undefined;
					return {
						...settings,
						effectiveKeybindings,
						...(extensionShortcuts.length > 0 ? { extensionShortcuts } : {}),
						...(availableThinkingLevels && availableThinkingLevels.length > 0 ? { availableThinkingLevels } : {}),
					};
				}
				case "settings.update": {
					const patch =
						params.patch && typeof params.patch === "object"
							? (params.patch as Record<string, unknown>)
							: params;
					await applyHostSettingsPatch(runtime.services.settingsManager, patch);
					if (typeof patch.theme === "string") extRender?.refreshTheme(patch.theme);
					return { updated: true, settings: readHostSettings(runtime.services.settingsManager) };
				}
				case "auth.list_providers":
					return auth.listProviders();
				case "auth.list_credentials":
					return auth.listCredentials();
				case "auth.login_begin": {
					const provider = typeof params.provider === "string" ? params.provider.trim() : "";
					if (!provider) throw new Error("auth.login_begin requires a provider");
					return auth.loginBegin(provider);
				}
				case "auth.login_reply": {
					const loginId = typeof params.loginId === "string" ? params.loginId : "";
					if (!loginId) throw new Error("auth.login_reply requires loginId");
					const value = typeof params.value === "string" ? params.value : undefined;
					return auth.loginReply(loginId, value, Boolean(params.cancelled));
				}
				case "auth.login_cancel": {
					const loginId = typeof params.loginId === "string" ? params.loginId : "";
					return auth.loginCancel(loginId);
				}
				case "auth.logout": {
					const provider = typeof params.provider === "string" ? params.provider.trim() : "";
					if (!provider) throw new Error("auth.logout requires a provider");
					return auth.logout(provider);
				}
				default:
					throw new UnsupportedControlOpError(type);
			}
		},
		async queryCompletions(req: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload> {
			const rawLimit = req.limit ?? (req.trigger === "slash" || req.trigger === "argument" ? 200 : 20);
			const limit = Math.max(1, Math.min(500, rawLimit));
			const line = req.lineText ?? "";
			const cursorUtf16 =
				req.coordUnit === "utf8_byte"
					? utf8ByteOffsetToUtf16(line, req.cursor)
					: Math.max(0, Math.min(line.length, req.cursor));
			const toWirePos = (utf16Pos: number) =>
				req.coordUnit === "utf8_byte" ? utf16ToUtf8ByteOffset(line, utf16Pos) : utf16Pos;
			const empty = (): CompletionResultPayload => ({
				draftRev: req.draftRev,
				coordUnit: req.coordUnit,
				replaceStart: req.cursor,
				replaceEnd: req.cursor,
				items: [],
			});
			if (signal.aborted) return empty();

			const beforeCursor = line.slice(0, cursorUtf16);
			const skillCtx = matchSkillContext(beforeCursor);
			if (skillCtx) {
				const skills = currentSession().resourceLoader?.getSkills?.().skills ?? [];
				const needle = skillCtx.needle.toLowerCase();
				const prefix = skillCtx.trigger === "/" ? "/skill:" : "￥";
				const items: CompletionItem[] = skills
					.filter((s) => needle.length === 0 || s.name.toLowerCase().includes(needle))
					.slice(0, 20)
					.map((s) => ({
						value: `${prefix}${s.name} `,
						label: `skill:${s.name}`,
						...(s.description ? { description: s.description } : {}),
						kind: "skill",
					}));
				return {
					draftRev: req.draftRev,
					coordUnit: req.coordUnit,
					replaceStart: toWirePos(cursorUtf16 - skillCtx.partial.length),
					replaceEnd: toWirePos(cursorUtf16),
					items,
				};
			}

			const trimmedBefore = beforeCursor.trimStart();
			const leadingWs = beforeCursor.length - trimmedBefore.length;
			if (!trimmedBefore.startsWith("/")) {
				const quotedAt = /(?:^|[\s([{"'`])@"([^"]*)$/.exec(beforeCursor);
				const bareAt = quotedAt ? null : /(?:^|[\s([{"'`])@([^\s"'`)\]}]*)$/.exec(beforeCursor);
				const isPathTrigger = req.trigger === "path" || req.trigger === "manual";
				const pathMatch = !quotedAt && !bareAt && isPathTrigger ? /(?:^|[\s([{"'`])([^\s"'`)\]}]*)$/.exec(beforeCursor) : null;
				if (!quotedAt && !bareAt && !pathMatch) return empty();

				const isAt = Boolean(quotedAt || bareAt);
				const isQuoted = Boolean(quotedAt);
				const rawPrefix = (quotedAt?.[1] ?? bareAt?.[1] ?? pathMatch?.[1] ?? "").replace(/\\/g, "/");
				const tokenLen = isQuoted ? rawPrefix.length + 2 : isAt ? rawPrefix.length + 1 : rawPrefix.length;
				const tokenStart = Math.max(0, beforeCursor.length - tokenLen);
				const cwd = currentSession().sessionManager.getCwd?.() ?? process.cwd();

				const items: CompletionItem[] = [];
				const hasDirSep = rawPrefix.includes("/") || rawPrefix.startsWith("~/") || rawPrefix.startsWith(".");
				if (hasDirSep) {
					const expandedPrefix = rawPrefix.startsWith("~/") ? path.join(os.homedir(), rawPrefix.slice(2)) : rawPrefix;
					const slashIdx = expandedPrefix.lastIndexOf("/");
					const dirPart = slashIdx >= 0 ? expandedPrefix.slice(0, slashIdx + 1) : "";
					const origSlashIdx = rawPrefix.lastIndexOf("/");
					const displayDir = origSlashIdx >= 0 ? rawPrefix.slice(0, origSlashIdx + 1) : "";
					const baseNeedle = (slashIdx >= 0 ? expandedPrefix.slice(slashIdx + 1) : expandedPrefix).toLowerCase();
					const scanDir = path.isAbsolute(dirPart) ? dirPart : path.resolve(cwd, dirPart || ".");
					try {
						for (const ent of readdirSync(scanDir, { withFileTypes: true })) {
							if (ent.name.startsWith(".") && !baseNeedle.startsWith(".")) continue;
							if (baseNeedle && !ent.name.toLowerCase().includes(baseNeedle)) continue;
							const isDir = ent.isDirectory();
							const rel = `${displayDir}${ent.name}${isDir ? "/" : ""}`;
							const needsQuote = isQuoted || rel.includes(" ");
							const val = isAt
								? needsQuote
									? `@"${rel}${isDir ? "" : '" '}`
									: `@${rel}${isDir ? "" : " "}`
								: needsQuote
									? `"${rel}${isDir ? "" : '" '}`
									: `${rel}${isDir ? "" : " "}`;
							items.push({
								value: val,
								label: `${ent.name}${isDir ? "/" : ""}`,
								description: rel,
								kind: isDir ? "directory" : "file",
							});
							if (items.length >= limit) break;
						}
					} catch {}
				} else {
					const needle = rawPrefix.toLowerCase();
					const skipDirs = new Set([".git", "node_modules", "target", ".work", "dist", ".next", "__pycache__"]);
					const candidates: Array<{ name: string; rel: string; isDir: boolean; score: number }> = [];
					const queue: Array<{ abs: string; rel: string; depth: number }> = [{ abs: cwd, rel: "", depth: 0 }];
					let visited = 0;
					while (queue.length > 0 && visited < 2500) {
						const cur = queue.shift()!;
						let entries;
						try {
							entries = readdirSync(cur.abs, { withFileTypes: true });
						} catch {
							continue;
						}
						for (const ent of entries) {
							visited += 1;
							if (ent.name.startsWith(".") && !needle.startsWith(".")) continue;
							const isDir = ent.isDirectory();
							if (isDir && skipDirs.has(ent.name)) continue;
							const rel = cur.rel ? `${cur.rel}/${ent.name}${isDir ? "/" : ""}` : `${ent.name}${isDir ? "/" : ""}`;
							const lowerName = ent.name.toLowerCase();
							const lowerRel = rel.toLowerCase();
							let score = -1;
							if (!needle) {
								score = cur.depth === 0 ? 100 : -1;
							} else if (lowerName.startsWith(needle)) {
								score = 300 - cur.depth * 10 - rel.length * 0.01;
							} else if (lowerName.includes(needle)) {
								score = 200 - cur.depth * 10 - rel.length * 0.01;
							} else if (lowerRel.includes(needle)) {
								score = 120 - cur.depth * 10 - rel.length * 0.01;
							}
							if (score >= 0) {
								candidates.push({ name: `${ent.name}${isDir ? "/" : ""}`, rel, isDir, score });
							}
							if (isDir && cur.depth < 4 && (needle.length > 0 || cur.depth < 1)) {
								queue.push({ abs: path.join(cur.abs, ent.name), rel: cur.rel ? `${cur.rel}/${ent.name}` : ent.name, depth: cur.depth + 1 });
							}
						}
					}
					candidates.sort((a, b) => b.score - a.score || a.rel.localeCompare(b.rel));
					for (const c of candidates.slice(0, limit)) {
						const needsQuote = isQuoted || c.rel.includes(" ");
						const val = isAt
							? needsQuote
								? `@"${c.rel}${c.isDir ? "" : '" '}`
								: `@${c.rel}${c.isDir ? "" : " "}`
							: needsQuote
								? `"${c.rel}${c.isDir ? "" : '" '}`
								: `${c.rel}${c.isDir ? "" : " "}`;
						items.push({
							value: val,
							label: c.name,
							description: c.rel,
							kind: c.isDir ? "directory" : "file",
						});
					}
				}
				return {
					draftRev: req.draftRev,
					coordUnit: req.coordUnit,
					replaceStart: toWirePos(tokenStart),
					replaceEnd: toWirePos(cursorUtf16),
					items,
				};
			}

			const session = currentSession();
			const { commands, list } = getSlashCommands(session);

			const wsIdx = trimmedBefore.search(/\s/);
			if (wsIdx === -1) {
				const needle = trimmedBefore.slice(1);
				let matched: SlashCommandEntry[];
				if (needle.length === 0) {
					matched = list;
				} else {
					const bareMatches = fuzzyFilterSlash(list, needle, (c) =>
						c.name.startsWith("skill:") ? c.name.slice("skill:".length) : c.name,
					);
					const bareSet = new Set(bareMatches);
					const fullOnly = fuzzyFilterSlash(
						list.filter((c) => c.name.startsWith("skill:") && !bareSet.has(c)),
						needle,
						(c) => c.name,
					);
					matched = [...bareMatches, ...fullOnly];
				}
				const items: CompletionItem[] = matched.slice(0, limit).map((c) => ({
					value: `/${c.name} `,
					label: `/${c.name}`,
					...(c.description ? { description: c.description } : {}),
					kind: "command",
				}));
				return {
					draftRev: req.draftRev,
					coordUnit: req.coordUnit,
					replaceStart: toWirePos(leadingWs),
					replaceEnd: toWirePos(cursorUtf16),
					items,
				};
			}

			const cmdName = trimmedBefore.slice(1, wsIdx);
			const argStartUtf16 = leadingWs + wsIdx + 1;
			const argPrefix = beforeCursor.slice(argStartUtf16);
			let rawArgs: Array<{ value: string; label?: string; description?: string }> = [];
			const cmd = commands.get(cmdName);
			if (cmd?.getArgumentCompletions) {
				const resolved = await cmd.getArgumentCompletions(argPrefix);
				if (signal.aborted) return empty();
				if (Array.isArray(resolved)) rawArgs = resolved;
			} else if (cmdName === "thinking") {
				const supported = session.getAvailableThinkingLevels?.();
				const levels = supported && supported.length > 0 ? supported : THINKING_LEVEL_LIST;
				rawArgs = fuzzyFilterSlash(levels, argPrefix, (lvl) => lvl).map((lvl) => ({
					value: lvl,
					label: lvl,
				}));
			} else if (cmdName === "login") {
				const { providers } = auth.listProviders();
				rawArgs = fuzzyFilterSlash(providers, argPrefix, (p) => `${p.id} ${p.name}`).map((p) => ({
					value: p.id,
					label: p.id,
					description: p.name,
				}));
			} else if (cmdName === "model") {
				const scoped = session.scopedModels ?? [];
				const models =
					scoped.length > 0
						? scoped.map((entry) => entry.model)
						: await resolveAvailableModels(runtime.services.modelRuntime);
				if (signal.aborted) return empty();
				rawArgs = fuzzyFilterSlash(
					models,
					argPrefix,
					(m) => `${m.id} ${m.provider} ${m.provider}/${m.id}${m.name ? ` ${m.name}` : ""}`,
				).map((m) => ({
					value: `${m.provider}/${m.id}`,
					label: m.id,
					description: m.provider,
				}));
			}

			const items: CompletionItem[] = rawArgs.slice(0, limit).map((item) => ({
				value: item.value,
				label: item.label ?? item.value,
				...(item.description ? { description: item.description } : {}),
				kind: "argument",
			}));
			return {
				draftRev: req.draftRev,
				coordUnit: req.coordUnit,
				replaceStart: toWirePos(argStartUtf16),
				replaceEnd: toWirePos(cursorUtf16),
				items,
			};
		},
		enrichHistoryItem(entry, entryId, findToolArgs) {
			if (!extRender) return entry;
			return extRender.enrichHistoryBody(entry, entryId, findToolArgs).body;
		},
		renderLiveTool(input) {
			if (!extRender) return undefined;
			if (input.args !== undefined) {
				extRender.recordToolArgs(input.toolCallId, input.toolName, input.args);
			}
			const lines = extRender.renderTool({
				toolCallId: input.toolCallId,
				toolName: input.toolName,
				args: input.args,
				result: input.result,
				isError: input.isError,
				isPartial: input.isPartial,
				durationMs: input.durationMs,
			});
			return lines ? { lines, width: extRender.currentWidth } : undefined;
		},
		async dispose() {
			stopRetryTimer();
			compactionInFlight = undefined;
			extRender?.dispose("session_dispose");
			options.uiController?.attachExtensionAdapter(undefined);
			auth.dispose();
			runtime.setRebindSession?.(undefined);
			await runtime.dispose();
		},
	};
}

let extensionsBundlePreloaded = false;

function preloadExtensionsBundleBestEffort(): void {
	if (extensionsBundlePreloaded) return;
	extensionsBundlePreloaded = true;
	try {
		const here = path.dirname(fileURLToPath(import.meta.url));
		const candidates = [
			path.resolve(here, "../../extensions-bundle/dist/metis-extensions.mjs"),
			path.resolve(here, "../extensions-bundle/dist/metis-extensions.mjs"),
		];
		for (const candidate of candidates) {
			if (existsSync(candidate)) {
				void import(pathToFileURL(candidate).href).catch(() => {});
				return;
			}
		}
	} catch {}
}

export function createPiNativeHostBootstrap(
	cliArgs: NativeHostCliArgs,
	options?: { preloadedHeadless?: Promise<PiHeadlessModule> },
) {
	return async (ctx: HostBootstrapContext): Promise<HeadlessSessionAdapter> => {
		registerGlobalSessionStoreBridge();
		const mod = await (options?.preloadedHeadless ?? loadPiHeadlessModule());
		const listLocalSessions: PiSessionLister | undefined = mod.SessionManager
			? (cwd, sessionDir, signal) =>
					mod.SessionManager!.list(cwd, sessionDir, undefined, signal, { includeMessageText: false })
			: undefined;
		const listAllSessions: PiSessionLister | undefined = mod.SessionManager
			? (cwd, sessionDir, signal) =>
					mod.SessionManager!.listAll
						? mod.SessionManager!.listAll(sessionDir, undefined, signal, { includeMessageText: false })
						: mod.SessionManager!.list(cwd, sessionDir, undefined, signal, { includeMessageText: false })
			: undefined;
		let effectivePiArgs = cliArgs.piArgs;
		if (effectivePiArgs.includes("--prewarm-resume")) {
			preloadExtensionsBundleBestEffort();
			const stripped = effectivePiArgs.filter((arg) => arg !== "--prewarm-resume" && arg !== "-r" && arg !== "--resume");
			const pick = await ctx.requestBootDecision({
				kind: "resume",
				cwd: process.cwd(),
				title: "__metis_prewarm_resume__",
				options: [{ id: "__prewarm_resume__", label: "Prewarm Resume" }],
			});
			if (!pick.accepted || pick.cancelled || !pick.choiceId?.startsWith("__session__:")) {
				const cancelledErr = new Error("Resume cancelled") as Error & { code: string };
				cancelledErr.code = "BOOT_CANCELLED";
				throw cancelledErr;
			}
			const selectedPath = pick.choiceId.slice("__session__:".length);
			effectivePiArgs = [...stripped, "--session", selectedPath];
		}
		let bootCancelledMessage: string | undefined;
		let result: Awaited<ReturnType<PiHeadlessModule["bootstrapNativeHostRuntime"]>>;
		try {
			result = await mod.bootstrapNativeHostRuntime(effectivePiArgs, {
				cwd: process.cwd(),
				prompter: createBootPrompter(ctx, listLocalSessions, listAllSessions, (msg) => {
					bootCancelledMessage = msg;
				}),
			});
		} catch (err) {
			if (bootCancelledMessage) {
				const cancelledErr = new Error(bootCancelledMessage) as Error & { code: string };
				cancelledErr.code = "BOOT_CANCELLED";
				throw cancelledErr;
			}
			throw err;
		}
		const diagnostics: DiagnosticItem[] = (result.startupDiagnostics ?? []).map((d) => ({
			level: d.type === "error" ? "error" : d.type === "warning" ? "warning" : "info",
			message: d.message,
		}));
		let initialPrompt: StartupPromptSpec | undefined;
		const parsed = result.parsed;
		if (parsed && ((parsed.messages?.length ?? 0) > 0 || (parsed.fileArgs?.length ?? 0) > 0)) {
			const prepared = mod.prepareInitialMessage
				? await mod.prepareInitialMessage(parsed)
				: { initialMessage: parsed.messages?.shift(), initialImages: undefined };
			initialPrompt = {
				...(prepared.initialMessage !== undefined ? { text: prepared.initialMessage } : {}),
				...(prepared.initialImages ? { images: prepared.initialImages } : {}),
				...(parsed.messages && parsed.messages.length > 0 ? { extraMessages: [...parsed.messages] } : {}),
			};
		}
		const persistProjectTrust = mod.ProjectTrustStore
			? (cwd: string, trusted: boolean) => {
					const store = new mod.ProjectTrustStore!(mod.getAgentDir?.());
					if (store.set) store.set(cwd, trusted);
					else if (trusted && store.trust) store.trust(cwd);
					else if (!trusted && store.deny) store.deny(cwd);
					else if (!trusted && store.revoke) store.revoke(cwd);
				}
			: undefined;
		return adaptRuntimeToAdapter(result.runtime, diagnostics, {
			listSessions: listLocalSessions,
			listAllSessions,
			sessionDir: result.sessionDir,
			initialPrompt,
			sendAuthResult: ctx.sendAuthResult,
			persistProjectTrust,
			setProjectTrust: result.setProjectTrust,
			resolveModelScope: mod.resolveModelScopeWithDiagnostics,
			uiController: ctx.uiController,
			bridges: ctx.bridges,
			agentDir: mod.getAgentDir?.(),
		});
	};
}

export async function runNativeHostCli(argv: readonly string[] = process.argv.slice(2)): Promise<void> {
	const cliArgs = parseNativeHostArgs(argv);
	const preloadedHeadless = loadPiHeadlessModule();
	preloadedHeadless.catch(() => {});
	if (cliArgs.piArgs.includes("--prewarm-resume")) {
		preloadExtensionsBundleBestEffort();
	}
	await startNativeHost(cliArgs, createPiNativeHostBootstrap(cliArgs, { preloadedHeadless }));
}

function isMainModule(entryArg: string | undefined, moduleUrl: string): boolean {
	if (!entryArg) return false;
	const target = fileURLToPath(moduleUrl);
	try {
		return realpathSync(entryArg) === realpathSync(target);
	} catch {
		return path.resolve(entryArg) === path.resolve(target);
	}
}

if (isMainModule(process.argv[1], import.meta.url)) {
	runNativeHostCli().catch((err) => {
		process.stderr.write(`metis-tui-host: ${err instanceof Error ? err.message : String(err)}\n`);
		process.exitCode = 1;
	});
}
