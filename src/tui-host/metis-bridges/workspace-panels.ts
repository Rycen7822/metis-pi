import {
	SCALAR_ROWS,
	displayValue,
	parseScalar,
	rowDescription,
	writeScalar,
} from "../../condense/setting-fields.ts";
import { scalarConfigKind } from "../../condense/scalar-config.ts";
import type { ContextPruneConfig } from "../../condense/types.ts";
import { renderTerminalOutput } from "../../execution/exec/output.ts";
import { matchSkillContext, type SkillSummary } from "../../skills/input.ts";
import type { NativeExtensionUIContext } from "../native-ui-context.ts";
import type {
	ActionPayload,
	CompletionItem,
	CompletionQueryPayload,
	CompletionResultPayload,
	CoordUnit,
	DecisionField,
	DecisionOpenPayload,
	DecisionReplyPayload,
} from "../protocol-types.ts";
import type { BridgeActionContext, CompletionSourceProvider, MetisBridge, MetisBridgeHost } from "./types.ts";

// ---------------------------------------------------------------------------
// 1. Background Shell Panel Bridge (`bg_shell`)
// ---------------------------------------------------------------------------

export const BG_SHELL_BRIDGE_ID = "bg_shell";
export const BG_SHELL_VIEW_ID = "bg_shell";

const BG_SHELL_TAIL_CHARS = 4_000;
const BG_SHELL_MAX_TAIL_LINES = 6;
const BG_SHELL_MAX_LINE_CHARS = 160;
const BG_SHELL_OUTPUT_THROTTLE_MS = 250;

export interface BgShellSessionSnapshot {
	id: number;
	command: string;
	running: boolean;
	terminating?: boolean;
	exitCode?: number | null;
	startedAt: number;
	updatedAt: number;
	outputTail: string;
}

export interface BgShellSessionSource {
	listSessions(tailChars?: number): BgShellSessionSnapshot[];
	terminateSession(id: number): unknown;
	onSessionChange?(listener: (reason: string) => void): () => void;
}

export interface BgShellSessionState {
	id: number;
	command: string;
	status: "running" | "terminating" | "exited" | "failed";
	statusText: string;
	exitCode?: number;
	startedAt: number;
	updatedAt: number;
	tailLines: string[];
}

export interface BgShellPanelState {
	open: boolean;
	folded: boolean;
	activeSessionId: number | null;
	sessions: BgShellSessionState[];
}

function truncateLine(text: string, maxLen: number): string {
	return text.length > maxLen ? `${text.slice(0, maxLen - 1)}…` : text;
}

function toBgShellStatus(session: BgShellSessionSnapshot): Pick<BgShellSessionState, "status" | "statusText"> {
	if (session.terminating) return { status: "terminating", statusText: "terminating" };
	if (session.running) return { status: "running", statusText: "running" };
	if (session.exitCode === 0) return { status: "exited", statusText: "exited 0" };
	return { status: "failed", statusText: `failed ${session.exitCode ?? "?"}` };
}

function toBgShellSessionState(session: BgShellSessionSnapshot): BgShellSessionState {
	const cleaned = renderTerminalOutput(session.outputTail ?? "").trimEnd();
	const tailLines = cleaned
		? cleaned
				.split("\n")
				.slice(-BG_SHELL_MAX_TAIL_LINES)
				.map((line) => truncateLine(line, BG_SHELL_MAX_LINE_CHARS))
		: [];
	const { status, statusText } = toBgShellStatus(session);
	return {
		id: session.id,
		command: truncateLine(session.command, 120),
		status,
		statusText,
		...(typeof session.exitCode === "number" ? { exitCode: session.exitCode } : {}),
		startedAt: session.startedAt,
		updatedAt: session.updatedAt,
		tailLines,
	};
}

class WorkspacePanelError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "WorkspacePanelError";
		this.code = code;
	}
}

/**
 * Pure-data Background Shell panel bridge (`view.open("bg_shell")`, `view.state_patch`, `view.close`).
 * Supports `toggle`, `prev`, `next`, `select`, and `close` actions without `pi-tui` widgets.
 */
export class BgShellBridge implements MetisBridge {
	readonly id = BG_SHELL_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private source: BgShellSessionSource | undefined;
	private isEnabled: () => boolean;
	private unregisterAction: (() => void) | undefined;
	private offSessionChange: (() => void) | undefined;
	private throttleTimer: ReturnType<typeof setTimeout> | undefined;

	private viewOpen = false;
	private folded = true;
	private activeSessionId: number | null = null;

	constructor(source?: BgShellSessionSource, isEnabled: () => boolean = () => true) {
		this.source = source;
		this.isEnabled = isEnabled;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
		this.unregisterAction?.();
		this.unregisterAction = host.registerActionHandler(BG_SHELL_VIEW_ID, (action, ctx) =>
			this.handleAction(action, ctx),
		);
		this.bindSource(this.source);
	}

	setSource(source: BgShellSessionSource | undefined, isEnabled?: () => boolean): void {
		if (isEnabled) this.isEnabled = isEnabled;
		this.bindSource(source);
		this.sync();
	}

	getState(): BgShellPanelState {
		const raw = this.isEnabled() && this.source ? this.source.listSessions(BG_SHELL_TAIL_CHARS) : [];
		const sessions = raw.map(toBgShellSessionState);
		if (sessions.length === 0) {
			this.activeSessionId = null;
			this.folded = true;
			return { open: false, folded: true, activeSessionId: null, sessions: [] };
		}
		if (this.activeSessionId === null || !sessions.some((s) => s.id === this.activeSessionId)) {
			this.activeSessionId = sessions[0]!.id;
		}
		return {
			open: this.viewOpen,
			folded: this.folded,
			activeSessionId: this.activeSessionId,
			sessions,
		};
	}

	sync(): BgShellPanelState {
		const state = this.getState();
		if (state.sessions.length === 0) {
			if (this.viewOpen) {
				this.viewOpen = false;
				this.host?.closeView(BG_SHELL_VIEW_ID, "empty");
			}
			return state;
		}
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("bg_shell", "Background Shell", { ...state, open: true }, BG_SHELL_VIEW_ID);
		} else {
			this.host?.patchView(BG_SHELL_VIEW_ID, { ...state, open: true });
		}
		return this.getState();
	}

	dispatchLocalAction(kind: "toggle" | "prev" | "next" | "close" | "select", sessionId?: number): BgShellPanelState {
		const snapshots = this.isEnabled() && this.source ? this.source.listSessions(BG_SHELL_TAIL_CHARS) : [];
		switch (kind) {
			case "toggle":
				this.folded = !this.folded;
				return this.sync();
			case "prev": {
				if (snapshots.length > 0) {
					const idx = Math.max(
						0,
						snapshots.findIndex((s) => s.id === this.activeSessionId),
					);
					this.activeSessionId = snapshots[(idx + snapshots.length - 1) % snapshots.length]!.id;
				}
				return this.sync();
			}
			case "next": {
				if (snapshots.length > 0) {
					const idx = Math.max(
						0,
						snapshots.findIndex((s) => s.id === this.activeSessionId),
					);
					this.activeSessionId = snapshots[(idx + 1) % snapshots.length]!.id;
				}
				return this.sync();
			}
			case "select": {
				if (sessionId !== undefined && snapshots.some((s) => s.id === sessionId)) {
					this.activeSessionId = sessionId;
				}
				return this.sync();
			}
			case "close": {
				const target =
					(sessionId !== undefined ? snapshots.find((s) => s.id === sessionId) : undefined) ??
					snapshots.find((s) => s.id === this.activeSessionId) ??
					snapshots[0];
				if (target) {
					this.source?.terminateSession(target.id);
				}
				return this.sync();
			}
		}
	}

	onSessionTransition(reason: string): void {
		this.clearThrottle();
		if (this.viewOpen) {
			this.viewOpen = false;
			this.host?.closeView(BG_SHELL_VIEW_ID, reason);
		}
	}

	dispose(reason: string): void {
		this.clearThrottle();
		this.offSessionChange?.();
		this.offSessionChange = undefined;
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		if (this.viewOpen) {
			this.viewOpen = false;
			this.host?.closeView(BG_SHELL_VIEW_ID, reason);
		}
		this.host = undefined;
	}

	private bindSource(source: BgShellSessionSource | undefined): void {
		this.offSessionChange?.();
		this.offSessionChange = undefined;
		this.clearThrottle();
		this.source = source;
		if (!source?.onSessionChange) return;
		this.offSessionChange = source.onSessionChange((reason) => {
			if (reason !== "output") {
				this.clearThrottle();
				this.sync();
			} else if (!this.throttleTimer) {
				this.throttleTimer = setTimeout(() => {
					this.throttleTimer = undefined;
					this.sync();
				}, BG_SHELL_OUTPUT_THROTTLE_MS);
				this.throttleTimer.unref?.();
			}
		});
	}

	private clearThrottle(): void {
		if (this.throttleTimer) clearTimeout(this.throttleTimer);
		this.throttleTimer = undefined;
	}

	private handleAction(action: ActionPayload, _ctx: BridgeActionContext): BgShellPanelState {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		const sessionId = typeof payload.sessionId === "number" ? payload.sessionId : undefined;
		switch (action.kind) {
			case "toggle":
			case "prev":
			case "next":
			case "select":
			case "close":
				return this.dispatchLocalAction(action.kind, sessionId);
			default:
				throw new WorkspacePanelError("UNKNOWN_BG_SHELL_ACTION", `Unsupported bg_shell action "${action.kind}"`);
		}
	}
}

// ---------------------------------------------------------------------------
// 2. Condense `/pruner` Declarative Form Bridge
// ---------------------------------------------------------------------------

export const CONDENSE_FORM_BRIDGE_ID = "condense-form";

export interface CondenseModelOption {
	id: string;
	provider: string;
	name?: string;
}

export interface CondenseFormApplyResult {
	applied: boolean;
	config: ContextPruneConfig;
	changedFields: string[];
	invalidFields: string[];
}

function parseListInput(raw: string): string[] {
	const trimmed = raw.trim();
	if (!trimmed || trimmed.toLowerCase() === "none" || trimmed === "(none)") return [];
	return trimmed
		.split(",")
		.map((part) => part.trim())
		.filter((part) => part.length > 0);
}

/** Builds a declarative `decision.open { kind: "form" }` payload from canonical Condense `SCALAR_ROWS`. */
export function buildCondenseSettingsFormPayload(
	config: ContextPruneConfig,
	availableModels: readonly CondenseModelOption[] = [],
): Omit<DecisionOpenPayload, "requestId"> {
	const toField = (row: (typeof SCALAR_ROWS)[number]): DecisionField => {
		const kind = scalarConfigKind(row.path);
		return {
			id: row.id,
			label: row.label,
			kind: kind === "boolean" ? "boolean" : "select",
			required: false,
			defaultValue: displayValue(row, config),
			placeholder: rowDescription(row, config),
			options: row.options.map((opt) => ({ id: opt.value, label: opt.label })),
		};
	};

	const modelIndex = SCALAR_ROWS.findIndex((r) => r.id === "pruneOn") + 1;
	const modelOptions = [
		{ id: "default", label: "default (active model)", description: "Use the currently active model" },
		...availableModels.map((m) => {
			const displayId = `${m.provider}/${m.id}`;
			return { id: displayId, label: displayId, description: m.name || displayId };
		}),
	];
	if (config.summarizerModel && !modelOptions.some((opt) => opt.id === config.summarizerModel)) {
		modelOptions.push({
			id: config.summarizerModel,
			label: config.summarizerModel,
			description: "Configured summarizer model",
		});
	}

	const fields: DecisionField[] = [
		...SCALAR_ROWS.slice(0, modelIndex).map(toField),
		{
			id: "summarizerModel",
			label: "Summarizer model",
			kind: "select",
			required: false,
			defaultValue: config.summarizerModel,
			placeholder: "Model used for summarizing tool outputs",
			options: modelOptions,
		},
		...SCALAR_ROWS.slice(modelIndex).map(toField),
		{
			id: "protectedTools",
			label: "Protected tools",
			kind: "text",
			required: false,
			defaultValue: config.protectedTools.join(", "),
			placeholder: "Comma-separated tool names (or 'none')",
		},
		{
			id: "protectedPaths",
			label: "Protected paths",
			kind: "text",
			required: false,
			defaultValue: config.protectedPaths.join(", "),
			placeholder: "Comma-separated globs (or 'none')",
		},
	];

	return {
		kind: "form",
		title: "Pruner Settings",
		message: "Configure Metis context pruning settings",
		fields,
		blockedKind: "input",
		cancellable: true,
	};
}

/** Validates and applies submitted form values to `ContextPruneConfig`. Fail-closed on cancel/timeout. */
export function applyCondenseFormReply(
	current: ContextPruneConfig,
	reply: DecisionReplyPayload | undefined,
): CondenseFormApplyResult {
	if (!reply || reply.cancelled || reply.timedOut || !reply.values || typeof reply.values !== "object") {
		return { applied: false, config: current, changedFields: [], invalidFields: [] };
	}

	let next = current;
	const changedFields: string[] = [];
	const invalidFields: string[] = [];

	for (const row of SCALAR_ROWS) {
		if (!Object.hasOwn(reply.values, row.id)) continue;
		const rawValue = reply.values[row.id];
		const rawStr = typeof rawValue === "boolean" || typeof rawValue === "number" ? String(rawValue) : rawValue;
		if (typeof rawStr !== "string") {
			invalidFields.push(row.id);
			continue;
		}
		const parsed = parseScalar(row, rawStr);
		if (parsed === undefined) {
			invalidFields.push(row.id);
			continue;
		}
		const before = displayValue(row, next);
		next = writeScalar(next, row, parsed);
		if (displayValue(row, next) !== before) changedFields.push(row.id);
	}

	if (Object.hasOwn(reply.values, "summarizerModel")) {
		const rawModel = reply.values.summarizerModel;
		if (typeof rawModel === "string" && rawModel.trim().length > 0) {
			const trimmed = rawModel.trim();
			if (trimmed !== next.summarizerModel) {
				next = { ...next, summarizerModel: trimmed };
				changedFields.push("summarizerModel");
			}
		} else {
			invalidFields.push("summarizerModel");
		}
	}

	if (Object.hasOwn(reply.values, "protectedTools")) {
		const rawTools = reply.values.protectedTools;
		const parsed =
			typeof rawTools === "string"
				? parseListInput(rawTools)
				: Array.isArray(rawTools) && rawTools.every((x) => typeof x === "string")
					? rawTools.map((x) => x.trim()).filter(Boolean)
					: undefined;
		if (!parsed) {
			invalidFields.push("protectedTools");
		} else if (JSON.stringify(parsed) !== JSON.stringify(next.protectedTools)) {
			next = { ...next, protectedTools: parsed };
			changedFields.push("protectedTools");
		}
	}

	if (Object.hasOwn(reply.values, "protectedPaths")) {
		const rawPaths = reply.values.protectedPaths;
		const parsed =
			typeof rawPaths === "string"
				? parseListInput(rawPaths)
				: Array.isArray(rawPaths) && rawPaths.every((x) => typeof x === "string")
					? rawPaths.map((x) => x.trim()).filter(Boolean)
					: undefined;
		if (!parsed) {
			invalidFields.push("protectedPaths");
		} else if (JSON.stringify(parsed) !== JSON.stringify(next.protectedPaths)) {
			next = { ...next, protectedPaths: parsed };
			changedFields.push("protectedPaths");
		}
	}

	return { applied: true, config: next, changedFields, invalidFields };
}

export async function openCondenseSettingsForm(
	ui: Pick<NativeExtensionUIContext, "openDecision" | "notify">,
	options: {
		config: ContextPruneConfig;
		availableModels?: readonly CondenseModelOption[];
		applyConfig: (config: ContextPruneConfig) => void;
		save: (config: ContextPruneConfig) => Promise<void>;
		refreshStatus?: (config: ContextPruneConfig) => void;
		signal?: AbortSignal;
	},
): Promise<CondenseFormApplyResult> {
	const payload = buildCondenseSettingsFormPayload(options.config, options.availableModels ?? []);
	const reply = await ui.openDecision(payload, { signal: options.signal, blockedKind: "input" });
	const applied = applyCondenseFormReply(options.config, reply);
	if (!applied.applied) return applied;
	if (applied.invalidFields.length > 0) {
		ui.notify(`Ignored invalid pruner fields: ${applied.invalidFields.join(", ")}`, "warning");
	}
	if (applied.changedFields.length > 0) {
		options.applyConfig(applied.config);
		await options.save(applied.config);
		options.refreshStatus?.(applied.config);
	}
	return applied;
}

// ---------------------------------------------------------------------------
// 3. Unified Autocomplete Bridge (Pi commands + skill-mux + neural-search @)
// ---------------------------------------------------------------------------

export const COMPLETION_BRIDGE_ID = "completions";
const DEFAULT_COMPLETION_LIMIT = 20;

/** Converts a UTF-8 byte offset into a safe UTF-16 code unit offset (never splitting surrogate pairs). */
export function utf8ByteOffsetToUtf16(text: string, byteOffset: number): number {
	if (byteOffset <= 0 || text.length === 0) return 0;
	let bytes = 0;
	let utf16 = 0;
	while (utf16 < text.length) {
		const cp = text.codePointAt(utf16)!;
		const charBytes = cp <= 0x7f ? 1 : cp <= 0x7ff ? 2 : cp <= 0xffff ? 3 : 4;
		const charUnits = cp > 0xffff ? 2 : 1;
		if (bytes + charBytes > byteOffset) break;
		bytes += charBytes;
		utf16 += charUnits;
		if (bytes === byteOffset) break;
	}
	return utf16;
}

/** Converts a UTF-16 code unit offset into its exact UTF-8 byte offset. */
export function utf16ToUtf8ByteOffset(text: string, utf16Offset: number): number {
	const clamped = Math.max(0, Math.min(text.length, utf16Offset));
	return Buffer.byteLength(text.slice(0, clamped), "utf8");
}

function toUtf16Cursor(lineText: string, cursor: number, coordUnit: CoordUnit): number {
	if (coordUnit === "utf8_byte") return utf8ByteOffsetToUtf16(lineText, cursor);
	return Math.max(0, Math.min(lineText.length, cursor));
}

function fromUtf16Range(
	lineText: string,
	startUtf16: number,
	endUtf16: number,
	coordUnit: CoordUnit,
): { replaceStart: number; replaceEnd: number } {
	if (coordUnit === "utf8_byte") {
		return {
			replaceStart: utf16ToUtf8ByteOffset(lineText, startUtf16),
			replaceEnd: utf16ToUtf8ByteOffset(lineText, endUtf16),
		};
	}
	return { replaceStart: startUtf16, replaceEnd: endUtf16 };
}

export interface CommandCompletionEntry {
	name: string;
	description?: string;
	getArgumentCompletions?: (
		prefix: string,
	) => Array<{ value: string; label?: string; description?: string }> | null | undefined;
}

export interface MentionSearchHit {
	relativePath: string;
	label: string;
	kind: "file" | "directory";
}

export type MentionSearchFn = (
	query: string,
	signal: AbortSignal,
	limit: number,
) => Promise<MentionSearchHit[]> | MentionSearchHit[];

export interface CompletionBridgeOptions {
	listCommands?: () => readonly CommandCompletionEntry[];
	listSkills?: () => readonly SkillSummary[];
	searchMentions?: MentionSearchFn;
}

/**
 * Pure-data `completion.query` adapter unifying:
 * - Pi slash commands & per-command argument completions (`/cmd ...`)
 * - `skill-mux` multi-skill tokens (`/skill:...` and `￥...`)
 * - `neural-search` `@` file/directory mentions (excluding path navigation)
 * Handles UTF-8 byte / UTF-16 code-unit range conversion and `AbortSignal` cancellation.
 */
export class CompletionBridge implements MetisBridge, CompletionSourceProvider {
	readonly id = COMPLETION_BRIDGE_ID;
	readonly priority = 100;

	private unregisterProvider: (() => void) | undefined;
	private listCommandsFn: (() => readonly CommandCompletionEntry[]) | undefined;
	private listSkillsFn: (() => readonly SkillSummary[]) | undefined;
	private searchMentionsFn: MentionSearchFn | undefined;

	constructor(options: CompletionBridgeOptions = {}) {
		this.listCommandsFn = options.listCommands;
		this.listSkillsFn = options.listSkills;
		this.searchMentionsFn = options.searchMentions;
	}

	attach(host: MetisBridgeHost): void {
		this.unregisterProvider?.();
		this.unregisterProvider = host.registerCompletionProvider(this);
	}

	setCommandSource(fn: (() => readonly CommandCompletionEntry[]) | undefined): void {
		this.listCommandsFn = fn;
	}

	setSkillSource(fn: (() => readonly SkillSummary[]) | undefined): void {
		this.listSkillsFn = fn;
	}

	setMentionSource(fn: MentionSearchFn | undefined): void {
		this.searchMentionsFn = fn;
	}

	async query(req: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload | null> {
		if (signal.aborted) return null;
		const limit = Math.max(1, Math.min(100, req.limit ?? DEFAULT_COMPLETION_LIMIT));
		const line = req.lineText ?? "";
		const cursorUtf16 = toUtf16Cursor(line, req.cursor, req.coordUnit);
		const beforeCursor = line.slice(0, cursorUtf16);

		// 1. `@` file/directory mentions via neural-search (skipping explicit path navigation).
		const mentionMatch = beforeCursor.match(/(?:^|[ \t])(@(?:"[^"]*|[^\s]*))$/);
		if (mentionMatch && this.searchMentionsFn) {
			const token = mentionMatch[1]!;
			const quoted = token.startsWith('@"');
			const queryText = token.slice(quoted ? 2 : 1);
			const isPathNav =
				/[\\/]/.test(queryText) || /^(?:\.{1,2}|~)$/.test(queryText) || /^[A-Za-z]:/.test(queryText);
			if (!isPathNav) {
				const hits = await this.searchMentionsFn(queryText, signal, limit);
				if (signal.aborted) return null;
				if (hits.length > 0) {
					const items: CompletionItem[] = hits.slice(0, limit).map((hit) => ({
						value: quoted || /\s/.test(hit.relativePath) ? `@"${hit.relativePath}"` : `@${hit.relativePath}`,
						label: hit.label,
						description: hit.relativePath,
						kind: hit.kind,
					}));
					const startUtf16 = cursorUtf16 - token.length;
					const { replaceStart, replaceEnd } = fromUtf16Range(line, startUtf16, cursorUtf16, req.coordUnit);
					return { draftRev: req.draftRev, coordUnit: req.coordUnit, replaceStart, replaceEnd, items };
				}
			}
		}

		// 2. Multi-skill / `￥` tokens via skill-mux (`matchSkillContext`), plus first-token `/skill:`.
		if (this.listSkillsFn) {
			const skillCtx = matchSkillContext(beforeCursor);
			const firstSkillMatch = skillCtx ? null : /^\/skill:([^\s]*)$/.exec(beforeCursor);
			if (skillCtx || firstSkillMatch) {
				const partial = skillCtx ? skillCtx.partial : beforeCursor;
				const trigger = skillCtx ? skillCtx.trigger : "/";
				const needle = (skillCtx ? skillCtx.needle : (firstSkillMatch?.[1] ?? "")).toLowerCase();
				const prefix = trigger === "/" ? "/skill:" : "￥";
				const items: CompletionItem[] = this.listSkillsFn()
					.filter((skill) => needle.length === 0 || skill.name.toLowerCase().includes(needle))
					.slice(0, limit)
					.map((skill) => ({
						value: `${prefix}${skill.name} `,
						label: `skill:${skill.name}`,
						...(skill.description ? { description: skill.description } : {}),
						kind: "skill",
					}));
				if (items.length > 0) {
					const startUtf16 = cursorUtf16 - partial.length;
					const { replaceStart, replaceEnd } = fromUtf16Range(line, startUtf16, cursorUtf16, req.coordUnit);
					return { draftRev: req.draftRev, coordUnit: req.coordUnit, replaceStart, replaceEnd, items };
				}
			}
		}

		// 3. Leading slash commands and per-command argument completions (`/cmd`, `/cmd arg`).
		if (beforeCursor.startsWith("/") && this.listCommandsFn) {
			const commands = this.listCommandsFn();
			const spaceIdx = beforeCursor.indexOf(" ");
			if (spaceIdx === -1) {
				const needle = beforeCursor.slice(1).toLowerCase();
				const items: CompletionItem[] = commands
					.filter((cmd) => needle.length === 0 || cmd.name.toLowerCase().includes(needle))
					.slice(0, limit)
					.map((cmd) => ({
						value: `/${cmd.name} `,
						label: `/${cmd.name}`,
						...(cmd.description ? { description: cmd.description } : {}),
						kind: "command",
					}));
				if (items.length > 0) {
					const { replaceStart, replaceEnd } = fromUtf16Range(line, 0, cursorUtf16, req.coordUnit);
					return { draftRev: req.draftRev, coordUnit: req.coordUnit, replaceStart, replaceEnd, items };
				}
			} else {
				const cmdName = beforeCursor.slice(1, spaceIdx);
				const argPrefix = beforeCursor.slice(spaceIdx + 1);
				const cmd = commands.find((c) => c.name === cmdName);
				const rawArgs = cmd?.getArgumentCompletions?.(argPrefix) ?? [];
				if (rawArgs && rawArgs.length > 0) {
					const items: CompletionItem[] = rawArgs.slice(0, limit).map((item) => ({
						value: item.value,
						label: item.label ?? item.value,
						...(item.description ? { description: item.description } : {}),
						kind: "argument",
					}));
					const startUtf16 = spaceIdx + 1;
					const { replaceStart, replaceEnd } = fromUtf16Range(line, startUtf16, cursorUtf16, req.coordUnit);
					return { draftRev: req.draftRev, coordUnit: req.coordUnit, replaceStart, replaceEnd, items };
				}
			}
		}

		return null;
	}

	dispose(): void {
		this.unregisterProvider?.();
		this.unregisterProvider = undefined;
	}
}

// ---------------------------------------------------------------------------
// 4. Pi Built-in & Metis `/mcp` Structured Panel Bridge (`mcp`)
// ---------------------------------------------------------------------------

export const MCP_BRIDGE_ID = "mcp";
export const MCP_VIEW_ID = "mcp";

export type McpServerConnectionStatus =
	| "connected"
	| "connecting"
	| "disconnected"
	| "auth_required"
	| "error"
	| "disabled";

export interface McpServerPanelItem {
	name: string;
	transport: "stdio" | "http" | "unknown";
	status: McpServerConnectionStatus;
	enabled: boolean;
	toolsCount: number;
	cached?: boolean;
	error?: string;
	source?: string;
	supportsAuth?: boolean;
}

export interface McpPanelState {
	open: boolean;
	servers: McpServerPanelItem[];
	errors: string[];
	busyServer: string | null;
}

export interface McpPanelController {
	listServers(): Promise<McpServerPanelItem[]> | McpServerPanelItem[];
	getErrors?(): string[];
	reconnect?(serverName?: string, signal?: AbortSignal): Promise<void>;
	authenticate?(serverName: string, mode: "login" | "logout", signal?: AbortSignal): Promise<void>;
	toggle?(serverName: string, enabled: boolean): Promise<void>;
	reload?(signal?: AbortSignal): Promise<void>;
}

/**
 * Pure-data `/mcp` structured panel bridge (`view.open("mcp")` / `view.state_patch` / `view.close`).
 * Powers native Rust `/mcp` server management (status, tools count, reconnect, auth, toggle, reload)
 * without ever loading `extensions/mcp/ui.ts` or `@earendil-works/pi-tui`.
 */
export class McpPanelBridge implements MetisBridge {
	readonly id = MCP_BRIDGE_ID;

	private host: MetisBridgeHost | undefined;
	private controller: McpPanelController | undefined;
	private unregisterAction: (() => void) | undefined;

	private viewOpen = false;
	private servers: McpServerPanelItem[] = [];
	private errors: string[] = [];
	private busyServer: string | null = null;

	constructor(controller?: McpPanelController) {
		this.controller = controller;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
		this.unregisterAction?.();
		this.unregisterAction = host.registerActionHandler(MCP_VIEW_ID, (action, ctx) =>
			this.handleAction(action, ctx),
		);
	}

	setController(controller: McpPanelController | undefined): void {
		this.controller = controller;
	}

	getState(): McpPanelState {
		return {
			open: this.viewOpen,
			servers: this.servers.map((s) => ({ ...s })),
			errors: [...this.errors],
			busyServer: this.busyServer,
		};
	}

	async refresh(): Promise<McpPanelState> {
		if (this.controller) {
			this.servers = [...(await this.controller.listServers())];
			this.errors = [...(this.controller.getErrors?.() ?? [])];
		}
		this.syncView();
		return this.getState();
	}

	async open(): Promise<McpPanelState> {
		await this.refresh();
		if (!this.viewOpen) {
			this.viewOpen = true;
			this.host?.openView("mcp", "MCP Servers", this.getState(), MCP_VIEW_ID);
		} else {
			this.syncView();
		}
		return this.getState();
	}

	close(reason = "user_closed"): void {
		if (!this.viewOpen) return;
		this.viewOpen = false;
		this.host?.closeView(MCP_VIEW_ID, reason);
	}

	onSessionTransition(reason: string): void {
		this.close(reason);
		this.servers = [];
		this.errors = [];
		this.busyServer = null;
	}

	dispose(reason: string): void {
		this.onSessionTransition(reason);
		this.unregisterAction?.();
		this.unregisterAction = undefined;
		this.host = undefined;
	}

	private requireServer(name: string): McpServerPanelItem {
		const found = this.servers.find((s) => s.name === name);
		if (!found) {
			throw new WorkspacePanelError("UNKNOWN_MCP_SERVER", `Unknown MCP server "${name}"`);
		}
		return found;
	}

	private async handleAction(action: ActionPayload, ctx: BridgeActionContext): Promise<unknown> {
		const payload =
			action.payload && typeof action.payload === "object"
				? (action.payload as Record<string, unknown>)
				: {};
		switch (action.kind) {
			case "open":
				return this.open();
			case "refresh":
				return this.refresh();
			case "reconnect": {
				const server = typeof payload.server === "string" ? payload.server : undefined;
				if (server) this.requireServer(server);
				this.busyServer = server ?? "*";
				this.syncView();
				try {
					await this.controller?.reconnect?.(server, ctx.signal);
				} finally {
					this.busyServer = null;
					await this.refresh();
				}
				return this.getState();
			}
			case "auth": {
				const server = typeof payload.server === "string" ? payload.server : "";
				const item = this.requireServer(server);
				const mode = payload.mode === "logout" ? "logout" : "login";
				if (item.supportsAuth === false) {
					throw new WorkspacePanelError("MCP_AUTH_UNSUPPORTED", `MCP server "${server}" does not support OAuth auth`);
				}
				if (!this.controller?.authenticate) {
					throw new WorkspacePanelError("MCP_AUTH_UNAVAILABLE", "MCP authentication handler is unavailable");
				}
				this.busyServer = server;
				this.syncView();
				try {
					await this.controller.authenticate(server, mode, ctx.signal);
				} finally {
					this.busyServer = null;
					await this.refresh();
				}
				return this.getState();
			}
			case "toggle": {
				const server = typeof payload.server === "string" ? payload.server : "";
				const item = this.requireServer(server);
				const enabled = typeof payload.enabled === "boolean" ? payload.enabled : !item.enabled;
				if (!this.controller?.toggle) {
					throw new WorkspacePanelError("MCP_TOGGLE_UNAVAILABLE", "MCP toggle handler is unavailable");
				}
				this.busyServer = server;
				this.syncView();
				try {
					await this.controller.toggle(server, enabled);
				} finally {
					this.busyServer = null;
					await this.refresh();
				}
				return this.getState();
			}
			case "reload": {
				this.busyServer = "*";
				this.syncView();
				try {
					await this.controller?.reload?.(ctx.signal);
				} finally {
					this.busyServer = null;
					await this.refresh();
				}
				return this.getState();
			}
			case "close":
				this.close(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new WorkspacePanelError("UNKNOWN_MCP_ACTION", `Unsupported MCP action "${action.kind}"`);
		}
	}

	private syncView(): void {
		if (!this.viewOpen || !this.host) return;
		this.host.patchView(MCP_VIEW_ID, this.getState());
	}
}
