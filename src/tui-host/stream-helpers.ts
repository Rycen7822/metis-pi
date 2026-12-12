export const DEFAULT_MAX_TOOL_PREVIEW_CHARS = 4096;
export const DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS = 160;

const TOOL_ARG_SUMMARY_KEYS = [
	"command",
	"path",
	"file_path",
	"filePath",
	"pattern",
	"query",
	"url",
	"target",
	"action",
	"task",
	"name",
	"prompt",
] as const;

function boundSingleLine(raw: string, maxChars: number): string | undefined {
	const collapsed = raw.replace(/\s+/g, " ").trim();
	if (!collapsed) return undefined;
	return collapsed.length > maxChars ? `${collapsed.slice(0, Math.max(1, maxChars - 1))}…` : collapsed;
}

export function extractToolSummary(
	args: unknown,
	maxChars: number = DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS,
): string | undefined {
	if (!args || typeof args !== "object" || Array.isArray(args)) return undefined;
	const raw = (args as Record<string, unknown>).toolSummary;
	return typeof raw === "string" ? boundSingleLine(raw, maxChars) : undefined;
}

export interface ExtractedCodemodeGroups {
	groups: Array<{
		id: string;
		summary: string;
		parentGroupId?: string;
		status: "running" | "ok" | "error" | "cancelled";
		sequence: number;
		error?: string;
	}>;
	callGroups?: Record<string, string>;
}

export function extractCodemodeGroups(result: unknown): ExtractedCodemodeGroups | undefined {
	if (!result || typeof result !== "object") return undefined;
	const details = (result as { details?: unknown }).details;
	if (!details || typeof details !== "object") return undefined;
	const rawGroups = (details as { groups?: unknown }).groups;
	if (!Array.isArray(rawGroups) || rawGroups.length === 0) return undefined;
	const groups: ExtractedCodemodeGroups["groups"] = [];
	for (const item of rawGroups.slice(0, 128)) {
		if (!item || typeof item !== "object") continue;
		const rec = item as Record<string, unknown>;
		const id = typeof rec.id === "string" ? rec.id.trim() : "";
		const summary = typeof rec.summary === "string" ? boundSingleLine(rec.summary, DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS) : undefined;
		if (!id || !summary) continue;
		const statusRaw = rec.status;
		const status =
			statusRaw === "running" || statusRaw === "ok" || statusRaw === "error" || statusRaw === "cancelled"
				? statusRaw
				: "ok";
		const sequence = typeof rec.sequence === "number" && Number.isFinite(rec.sequence) ? Math.max(0, Math.floor(rec.sequence)) : groups.length;
		const parentGroupId = typeof rec.parentGroupId === "string" && rec.parentGroupId.trim() ? rec.parentGroupId.trim() : undefined;
		const error = typeof rec.error === "string" ? boundSingleLine(rec.error, DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS) : undefined;
		groups.push({ id, summary, ...(parentGroupId ? { parentGroupId } : {}), status, sequence, ...(error ? { error } : {}) });
	}
	if (groups.length === 0) return undefined;
	const rawCalls = (details as { calls?: unknown }).calls;
	let callGroups: Record<string, string> | undefined;
	if (Array.isArray(rawCalls)) {
		for (const call of rawCalls) {
			if (!call || typeof call !== "object") continue;
			const rec = call as Record<string, unknown>;
			if (typeof rec.id === "string" && rec.id && typeof rec.groupId === "string" && rec.groupId) {
				callGroups ??= {};
				callGroups[rec.id] = rec.groupId;
			}
		}
	}
	return { groups, ...(callGroups ? { callGroups } : {}) };
}

export function summarizeToolArgs(
	args: unknown,
	maxChars: number = DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS,
): string | undefined {
	if (typeof args === "string") return boundSingleLine(args, maxChars);
	if (!args || typeof args !== "object" || Array.isArray(args)) return undefined;
	const rec = args as Record<string, unknown>;
	for (const key of TOOL_ARG_SUMMARY_KEYS) {
		const val = rec[key];
		if (typeof val === "string") {
			const summary = boundSingleLine(val, maxChars);
			if (summary) return summary;
		}
	}
	try {
		const filtered: Record<string, unknown> = {};
		for (const [k, v] of Object.entries(rec)) {
			if (k !== "toolSummary") filtered[k] = v;
		}
		const serialized = JSON.stringify(filtered);
		if (!serialized || serialized === "{}") return undefined;
		return boundSingleLine(serialized, maxChars);
	} catch {
		return undefined;
	}
}

function formatReadRangeSuffix(offset: unknown, limit: unknown): string {
	const start = typeof offset === "number" && Number.isFinite(offset) && offset > 0 ? Math.floor(offset) : undefined;
	const count = typeof limit === "number" && Number.isFinite(limit) && limit > 0 ? Math.floor(limit) : undefined;
	if (start !== undefined && count !== undefined) return `:${start}-${start + count - 1}`;
	if (start !== undefined) return `:${start}`;
	if (count !== undefined) return `:1-${count}`;
	return "";
}

export function summarizeToolArgsFor(
	toolName: string,
	args: unknown,
	maxChars: number = DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS,
): string | undefined {
	if (!args || typeof args !== "object" || Array.isArray(args)) {
		return summarizeToolArgs(args, maxChars);
	}
	const rec = args as Record<string, unknown>;
	const lower = toolName.trim().toLowerCase();
	if (lower === "codemode") {
		return undefined;
	}
	if (lower === "read") {
		const p = typeof rec.path === "string" ? rec.path : typeof rec.file_path === "string" ? rec.file_path : "";
		if (p) {
			const suffix = formatReadRangeSuffix(rec.offset, rec.limit);
			return boundSingleLine(`${p}${suffix}`, maxChars);
		}
	}
	if (lower === "bash" || lower === "powershell" || lower === "exec_command" || lower === "exec-command") {
		const rawCmd = typeof rec.command === "string" ? rec.command : typeof rec.cmd === "string" ? rec.cmd : "";
		const cmd = rawCmd.replace(/\r\n?/g, "\n").trim();
		if (cmd) {
			const cap = Math.max(maxChars, 600);
			const text = cmd.length > cap ? `${cmd.slice(0, cap - 1)}…` : cmd;
			return rec.tty === true ? `[tty] ${text}` : text;
		}
		const sid = rec.session_id ?? rec.sessionId;
		if (typeof sid === "number" || typeof sid === "string") {
			if (rec.kill === true) return `#${sid} (kill)`;
			const stdin = typeof rec.stdin === "string" ? rec.stdin : "";
			return stdin.length > 0 ? `#${sid} (input)` : `#${sid} (poll)`;
		}
		return undefined;
	}
	if (lower === "write_stdin") {
		const sid = rec.session_id ?? rec.sessionId;
		const chars = typeof rec.chars === "string" ? rec.chars : "";
		if (sid !== undefined) {
			return chars.length > 0 ? `#${sid} (input)` : `#${sid}`;
		}
	}
	if (lower.startsWith("subagents_") || lower.startsWith("pi_")) {
		const canonical = lower.replace(/^pi_/, "subagents_");
		const direct =
			typeof rec.name === "string"
				? rec.name
				: typeof rec.agent_id === "string"
					? rec.agent_id
					: typeof rec.run_id === "string"
						? rec.run_id
						: canonical === "subagents_list_agents" && typeof rec.query === "string"
							? rec.query
							: Array.isArray(rec.agent_ids)
								? rec.agent_ids.map(String).join(", ")
								: Array.isArray(rec.run_ids)
									? `${rec.run_ids.length} run(s)`
									: "";
		if (direct) return boundSingleLine(direct, maxChars);
		return undefined;
	}
	if (lower === "grep" || lower === "ffgrep") {
		const pat = typeof rec.pattern === "string" ? rec.pattern : "";
		const p = typeof rec.path === "string" ? rec.path : "";
		if (pat && p) return boundSingleLine(`${JSON.stringify(pat)} in ${p}`, maxChars);
		if (pat) return boundSingleLine(JSON.stringify(pat), maxChars);
	}
	if (lower === "neural_search" || lower === "neural-search") {
		const action = typeof rec.action === "string" ? rec.action.trim() : "";
		const params = rec.params && typeof rec.params === "object" ? (rec.params as Record<string, unknown>) : rec;
		const pat =
			typeof params.pattern === "string"
				? params.pattern
				: typeof params.query === "string"
					? params.query
					: Array.isArray(params.patterns)
						? params.patterns.filter((x): x is string => typeof x === "string").join(", ")
						: "";
		const p = typeof params.path === "string" ? params.path : "";
		const parts = [action, pat ? JSON.stringify(pat) : "", p ? `in ${p}` : ""].filter(Boolean);
		if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
	}
	if (lower === "tool_search" || lower === "tool-search") {
		const action = typeof rec.action === "string" ? rec.action.trim() : "";
		const target = typeof rec.query === "string" ? JSON.stringify(rec.query) : typeof rec.name === "string" ? rec.name : "";
		const ns = typeof rec.namespace === "string" ? `namespace=${rec.namespace}` : "";
		const parts = [action, target, ns].filter(Boolean);
		if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
	}
	if (
		lower === "web_access" ||
		lower === "web-access" ||
		lower === "web_search" ||
		lower === "fetch_content" ||
		lower === "get_search_content" ||
		lower === "source_check"
	) {
		const action = typeof rec.action === "string" ? rec.action.trim() : "";
		const params = rec.params && typeof rec.params === "object" ? (rec.params as Record<string, unknown>) : rec;
		const detail =
			Array.isArray(params.queries) && params.queries.length > 0
				? params.queries.filter((x): x is string => typeof x === "string").join(", ")
				: typeof params.query === "string"
					? params.query
					: Array.isArray(params.urls) && params.urls.length > 0
						? params.urls.filter((x): x is string => typeof x === "string").join(", ")
						: typeof params.url === "string"
							? params.url
							: typeof params.claim === "string"
								? params.claim
								: typeof params.responseId === "string"
									? params.responseId
									: "";
		const parts = [action, detail].filter(Boolean);
		if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
	}
	if (lower === "session_recall" || lower === "session-recall" || lower === "session_search" || lower === "session_query") {
		const action = typeof rec.action === "string" ? rec.action.trim() : "";
		const params = rec.params && typeof rec.params === "object" ? (rec.params as Record<string, unknown>) : rec;
		const detail =
			typeof params.query === "string"
				? params.query
				: typeof params.question === "string"
					? params.question
					: typeof params.sessionPath === "string"
						? params.sessionPath
						: "";
		const parts = [action, detail].filter(Boolean);
		if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
	}
	return summarizeToolArgs(args, maxChars);
}

function formatMetisWriteDiff(raw: unknown): string | undefined {
	if (!raw || typeof raw !== "object") return undefined;
	const rows = (raw as { rows?: unknown }).rows;
	if (!Array.isArray(rows) || rows.length === 0) return undefined;
	const isAddedFile = (raw as { kind?: unknown }).kind === "add" || (raw as { kind?: unknown }).kind === "added";
	const hunks: string[] = [];
	let hunkLines: string[] = [];
	let hunkOldStart = 0;
	let hunkNewStart = 0;
	let hunkOldCount = 0;
	let hunkNewCount = 0;
	let prevOld = 0;
	let prevNew = 0;
	const flushHunk = () => {
		if (hunkLines.length === 0) return;
		const os = isAddedFile && hunkOldCount === 0 ? 0 : Math.max(1, hunkOldStart || 1);
		const ns = hunkNewCount === 0 ? 0 : Math.max(1, hunkNewStart || 1);
		hunks.push(`@@ -${os},${hunkOldCount} +${ns},${hunkNewCount} @@\n${hunkLines.join("\n")}`);
		hunkLines = [];
		hunkOldStart = 0;
		hunkNewStart = 0;
		hunkOldCount = 0;
		hunkNewCount = 0;
	};
	for (const entry of rows) {
		if (!entry || typeof entry !== "object") continue;
		const rec = entry as { kind?: unknown; content?: unknown; oldNumber?: unknown; newNumber?: unknown; lineNumber?: unknown };
		if (rec.kind === "separator") {
			flushHunk();
			continue;
		}
		if (rec.kind !== "add" && rec.kind !== "remove" && rec.kind !== "context") continue;
		const content = typeof rec.content === "string" ? rec.content : "";
		const oldNum =
			typeof rec.oldNumber === "number"
				? rec.oldNumber
				: rec.kind !== "add" && typeof rec.lineNumber === "number"
					? rec.lineNumber
					: undefined;
		const newNum =
			typeof rec.newNumber === "number"
				? rec.newNumber
				: rec.kind !== "remove" && typeof rec.lineNumber === "number"
					? rec.lineNumber
					: undefined;
		if (
			hunkLines.length > 0 &&
			((oldNum !== undefined && prevOld > 0 && oldNum > prevOld + 1) ||
				(newNum !== undefined && prevNew > 0 && newNum > prevNew + 1))
		) {
			flushHunk();
		}
		if (hunkLines.length === 0) {
			hunkOldStart = oldNum ?? (isAddedFile ? 0 : 1);
			hunkNewStart = newNum ?? 1;
		}
		if (rec.kind === "add") {
			hunkNewCount += 1;
			if (newNum !== undefined) prevNew = newNum;
			hunkLines.push(`+${content}`);
		} else if (rec.kind === "remove") {
			hunkOldCount += 1;
			if (oldNum !== undefined) prevOld = oldNum;
			hunkLines.push(`-${content}`);
		} else {
			hunkOldCount += 1;
			hunkNewCount += 1;
			if (oldNum !== undefined) prevOld = oldNum;
			if (newNum !== undefined) prevNew = newNum;
			hunkLines.push(` ${content}`);
		}
	}
	flushHunk();
	return hunks.length > 0 ? hunks.join("\n") : undefined;
}

export function extractBoundedToolDiff(value: unknown, maxChars = 65536): string | undefined {
	if (!value || typeof value !== "object") return undefined;
	const details = (value as { details?: unknown }).details;
	if (!details || typeof details !== "object") return undefined;
	const d = details as { diff?: unknown; metisWriteDiff?: unknown };
	const diff = typeof d.diff === "string" && d.diff.trim() ? d.diff : formatMetisWriteDiff(d.metisWriteDiff);
	if (!diff) return undefined;
	return diff.length > maxChars ? diff.slice(0, maxChars) : diff;
}

export function extractToolLivePreview(toolName: string, args: unknown, maxChars = 16384): string | undefined {
	if (!args || typeof args !== "object" || Array.isArray(args)) return undefined;
	const rec = args as Record<string, unknown>;
	const lower = toolName.trim().toLowerCase();
	if (lower === "write" && typeof rec.content === "string" && rec.content.length > 0) {
		return rec.content.length > maxChars ? rec.content.slice(rec.content.length - maxChars) : rec.content;
	}
	if (lower === "codemode" && typeof rec.code === "string" && rec.code.length > 0) {
		return rec.code.length > maxChars ? rec.code.slice(0, maxChars) : rec.code;
	}
	return undefined;
}

export interface BoundedPreview {
	previewText: string;
	truncated: boolean;
	totalBytes: number;
}

export function summarizeBoundedPreview(
	value: unknown,
	explicitPreview?: string,
	explicitBytes?: number,
	maxChars: number = DEFAULT_MAX_TOOL_PREVIEW_CHARS,
): BoundedPreview {
	if (explicitPreview !== undefined) {
		const truncated = explicitPreview.length > maxChars;
		const previewText = truncated ? explicitPreview.slice(0, maxChars) : explicitPreview;
		return {
			previewText,
			truncated,
			totalBytes: explicitBytes ?? Buffer.byteLength(explicitPreview, "utf8"),
		};
	}
	if (typeof value === "string") {
		const totalBytes = explicitBytes ?? Buffer.byteLength(value, "utf8");
		const truncated = value.length > maxChars;
		return {
			previewText: truncated ? value.slice(0, maxChars) : value,
			truncated,
			totalBytes,
		};
	}
	if (value && typeof value === "object" && "content" in value && Array.isArray((value as { content: unknown }).content)) {
		const blocks = (value as { content: unknown[] }).content;
		let out = "";
		let totalBytes = 0;
		let truncated = false;
		for (const block of blocks) {
			if (!block || typeof block !== "object") continue;
			const text = (block as { text?: unknown }).text;
			if (typeof text !== "string") continue;
			totalBytes += Buffer.byteLength(text, "utf8");
			if (out.length < maxChars) {
				const room = maxChars - out.length;
				if (text.length > room) {
					out += text.slice(0, room);
					truncated = true;
				} else {
					out += text;
				}
			} else {
				truncated = true;
			}
		}
		return { previewText: out, truncated, totalBytes: explicitBytes ?? totalBytes };
	}
	return { previewText: "", truncated: false, totalBytes: explicitBytes ?? 0 };
}

export const DEFAULT_MAX_TOOL_INLINE_IMAGE_BYTES = 192 * 1024;

export interface ExtractedToolImage {
	mimeType: string;
	data?: string;
	path?: string;
}

export function extractBoundedToolImages(
	value: unknown,
	maxTotalBase64Bytes: number = DEFAULT_MAX_TOOL_INLINE_IMAGE_BYTES,
): { images: ExtractedToolImage[]; truncated: boolean; totalBase64Bytes: number } {
	if (!value || typeof value !== "object" || !("content" in value) || !Array.isArray((value as { content: unknown }).content)) {
		return { images: [], truncated: false, totalBase64Bytes: 0 };
	}
	const images: ExtractedToolImage[] = [];
	let usedBytes = 0;
	let totalBase64Bytes = 0;
	let truncated = false;
	for (const block of (value as { content: unknown[] }).content) {
		if (!block || typeof block !== "object") continue;
		const rec = block as Record<string, unknown>;
		if (rec.type !== "image") continue;
		const mimeType =
			typeof rec.mimeType === "string" && rec.mimeType
				? rec.mimeType
				: typeof rec.mime_type === "string" && rec.mime_type
					? rec.mime_type
					: "image/png";
		const pathStr = typeof rec.path === "string" && rec.path ? rec.path : undefined;
		const dataStr = typeof rec.data === "string" && rec.data ? rec.data : undefined;
		if (dataStr) totalBase64Bytes += dataStr.length;
		if (dataStr && usedBytes + dataStr.length <= maxTotalBase64Bytes) {
			usedBytes += dataStr.length;
			images.push({ mimeType, data: dataStr, ...(pathStr ? { path: pathStr } : {}) });
		} else {
			if (dataStr) truncated = true;
			images.push({ mimeType, ...(pathStr ? { path: pathStr } : {}) });
		}
	}
	return { images, truncated, totalBase64Bytes };
}

export function findToolCallArgsInEntry(entry: unknown, toolCallId: string): unknown {
	const raw = entry as { message?: { content?: unknown } } | undefined;
	const content = raw?.message?.content;
	if (!Array.isArray(content)) return undefined;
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
	return undefined;
}

export class DeltaOffsetTracker {
	private readonly offsets = new Map<string, number>();

	advance(liveId: string, partId: string, delta: string): { offset: number; utf8Bytes: number } {
		const key = `${liveId}:${partId}`;
		const offset = this.offsets.get(key) ?? 0;
		const utf8Bytes = Buffer.byteLength(delta, "utf8");
		this.offsets.set(key, offset + utf8Bytes);
		return { offset, utf8Bytes };
	}

	nextOffset(liveId: string, partId: string, delta: string): number {
		return this.advance(liveId, partId, delta).offset;
	}

	clear(): void {
		this.offsets.clear();
	}
}
