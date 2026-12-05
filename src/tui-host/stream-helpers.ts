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
