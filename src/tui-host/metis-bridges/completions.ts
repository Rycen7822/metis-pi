import { matchSkillContext, type SkillSummary } from "../../skills/input.ts";
import type {
	CompletionItem,
	CompletionQueryPayload,
	CompletionResultPayload,
	CoordUnit,
} from "../protocol-types.ts";
import type { CompletionSourceProvider, MetisBridge, MetisBridgeHost } from "./types.ts";

export const COMPLETION_BRIDGE_ID = "completions";
const DEFAULT_COMPLETION_LIMIT = 20;

/** Converts a UTF-8 byte offset into a safe UTF-16 code unit offset (never splitting surrogate pairs). */
export function utf8ByteOffsetToUtf16(text: string, byteOffset: number): number {
	if (Number.isNaN(byteOffset) || byteOffset <= 0 || text.length === 0) return 0;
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
	if (Number.isNaN(utf16Offset) || utf16Offset <= 0) return 0;
	const clamped = Math.max(0, Math.min(text.length, utf16Offset));
	return Buffer.byteLength(text.slice(0, clamped), "utf8");
}

function toUtf16Cursor(lineText: string, cursor: number, coordUnit: CoordUnit): number {
	if (Number.isNaN(cursor) || cursor <= 0) return 0;
	if (coordUnit === "utf8_byte") return utf8ByteOffsetToUtf16(lineText, cursor);
	return Math.max(0, Math.min(lineText.length, cursor));
}

function buildCompletionResult(
	req: CompletionQueryPayload,
	lineText: string,
	startUtf16: number,
	endUtf16: number,
	items: CompletionItem[],
): CompletionResultPayload {
	const replaceStart = req.coordUnit === "utf8_byte" ? utf16ToUtf8ByteOffset(lineText, startUtf16) : startUtf16;
	const replaceEnd = req.coordUnit === "utf8_byte" ? utf16ToUtf8ByteOffset(lineText, endUtf16) : endUtf16;
	return { draftRev: req.draftRev, coordUnit: req.coordUnit, replaceStart, replaceEnd, items };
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
 * Pure-data `completion.query` adapter unifying Pi commands, `skill-mux` tokens, and `neural-search` `@` mentions.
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
					return buildCompletionResult(req, line, cursorUtf16 - token.length, cursorUtf16, items);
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
					return buildCompletionResult(req, line, cursorUtf16 - partial.length, cursorUtf16, items);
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
					return buildCompletionResult(req, line, 0, cursorUtf16, items);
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
					return buildCompletionResult(req, line, spaceIdx + 1, cursorUtf16, items);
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
