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
		const serialized = JSON.stringify(rec);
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
			return cmd.length > cap ? `${cmd.slice(0, cap - 1)}…` : cmd;
		}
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
	if (lower === "grep" || lower === "ffgrep" || lower === "neural_search" || lower === "neural-search") {
		const params =
			(lower === "neural_search" || lower === "neural-search") && rec.params && typeof rec.params === "object"
				? (rec.params as Record<string, unknown>)
				: rec;
		const pat = typeof params.pattern === "string" ? params.pattern : "";
		const p = typeof params.path === "string" ? params.path : "";
		if (pat && p) return boundSingleLine(`${JSON.stringify(pat)} in ${p}`, maxChars);
		if (pat) return boundSingleLine(JSON.stringify(pat), maxChars);
	}
	return summarizeToolArgs(args, maxChars);
}

function formatMetisWriteDiff(raw: unknown): string | undefined {
	if (!raw || typeof raw !== "object") return undefined;
	const rows = (raw as { rows?: unknown }).rows;
	if (!Array.isArray(rows) || rows.length === 0) return undefined;
	let oldCount = 0;
	let newCount = 0;
	const body: string[] = [];
	for (const entry of rows) {
		if (!entry || typeof entry !== "object") continue;
		const rec = entry as { kind?: unknown; content?: unknown };
		const content = typeof rec.content === "string" ? rec.content : "";
		if (rec.kind === "add") {
			newCount += 1;
			body.push(`+${content}`);
		} else if (rec.kind === "remove") {
			oldCount += 1;
			body.push(`-${content}`);
		} else if (rec.kind === "context") {
			oldCount += 1;
			newCount += 1;
			body.push(` ${content}`);
		}
	}
	if (body.length === 0) return undefined;
	return `@@ -${oldCount > 0 ? 1 : 0},${oldCount} +${newCount > 0 ? 1 : 0},${newCount} @@\n${body.join("\n")}`;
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
