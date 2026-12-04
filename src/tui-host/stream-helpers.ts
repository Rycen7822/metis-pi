export const DEFAULT_MAX_TOOL_PREVIEW_CHARS = 4096;

export interface BoundedPreview {
	previewText: string;
	truncated: boolean;
	totalBytes: number;
}

/** Extracts a bounded UTF-8 text preview from tool payloads without JSON.stringify'ing huge objects. */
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

/** Tracks monotonic UTF-8 byte offsets per `(liveId, partId)` stream block. */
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
