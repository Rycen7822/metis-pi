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

export class DeltaOffsetTracker {
	private readonly offsets = new Map<string, number>();

	nextOffset(liveId: string, partId: string, delta: string): number {
		const key = `${liveId}:${partId}`;
		const offset = this.offsets.get(key) ?? 0;
		this.offsets.set(key, offset + Buffer.byteLength(delta, "utf8"));
		return offset;
	}

	clear(): void {
		this.offsets.clear();
	}
}
