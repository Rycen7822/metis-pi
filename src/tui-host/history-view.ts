import {
	type BodyPartRequestPayload,
	type BodyPartResultPayload,
	DEFAULT_MAX_PAGE_BYTES,
	DEFAULT_MAX_PAGE_ITEMS,
	type HistoryItem,
	type HistoryOpenPayload,
	type HistoryPagePayload,
	type HistoryPageRequestPayload,
	type HistoryViewKind,
	type SnapshotKey,
	type TreeChildItem,
	type TreeChildrenRequestPayload,
	type TreeChildrenResultPayload,
} from "./protocol-types.ts";
import { findToolCallArgsInEntry } from "./stream-helpers.ts";

export const DEFAULT_MAX_WALK_STEPS = 2048;
export const DEFAULT_MAX_INLINE_ENTRY_BYTES = 64 * 1024;
export const DEFAULT_MAX_PREVIEW_CHARS = 2048;
export const DEFAULT_MAX_TREE_PREVIEW_CHARS = 160;

export interface HistoryEntryMetadata {
	id: string;
	parentId: string | null;
	type: string;
	timestamp: string;
	message?: { role: string };
	customType?: string;
	display?: boolean;
	firstKeptEntryId?: string;
	targetId?: string;
}

export interface HistorySessionSource {
	getSessionId(): string;
	getLeafId(): string | null;
	getCwd?(): string | undefined;
	getEntryMetadata(id: string): HistoryEntryMetadata | undefined;
	getEntriesMetadata(): readonly HistoryEntryMetadata[];
	getBranchMetadata(fromId?: string | null): readonly HistoryEntryMetadata[];
	getActiveWindowBranch?(fromId?: string | null): { path: readonly HistoryEntryMetadata[]; stoppedAtHotTail: boolean };
	getEntryForScan(id: string): unknown;
	getEntry(id: string): unknown;
	getLabel?(id: string): string | undefined;
	getRawLineByteLength?(id: string): number | undefined;
	readRawLineSlice?(id: string, byteOffset: number, maxBytes: number): { bytes: Buffer; totalBytes: number; eof: boolean } | undefined;
	getStoreGeneration?(): number;
	getBranchViewEpoch?(): number;
}

export interface HistoryViewOptions {
	connectionId: string;
	maxWalkSteps?: number;
	maxInlineEntryBytes?: number;
	maxPreviewChars?: number;
	isVisibleCustomType?: (customType: string) => boolean;
	getHighWaterSeq?: () => number;
	getActiveRunIds?: () => string[];
	enrichHistoryItem?: (entry: unknown, entryId: string, findToolArgs: (toolCallId: string) => unknown) => unknown;
}

interface EncodedCursor {
	s: string;
	g: number;
	e: number;
	p: number;
	v: HistoryViewKind;
	l: string | null;
	anchorId: string;
	idx: number;
}

function encodeCursor(cursor: EncodedCursor): string {
	return Buffer.from(JSON.stringify(cursor), "utf8").toString("base64url");
}

function decodeCursor(token: string): EncodedCursor | undefined {
	try {
		const raw = JSON.parse(Buffer.from(token, "base64url").toString("utf8")) as Partial<EncodedCursor>;
		if (
			typeof raw.s !== "string" ||
			typeof raw.g !== "number" ||
			typeof raw.e !== "number" ||
			typeof raw.p !== "number" ||
			typeof raw.v !== "string" ||
			(raw.l !== null && typeof raw.l !== "string") ||
			typeof raw.anchorId !== "string" ||
			typeof raw.idx !== "number"
		) {
			return undefined;
		}
		return raw as EncodedCursor;
	} catch {
		return undefined;
	}
}

/**
 * Authoritative compaction-aware selection matching Pi 1.8.0 `session-manager.ts` `selectContextEntries()`.
 * Returns ordered metadata from root/compaction to leaf.
 */
export function selectCompactionAwareBranch(
	branch: readonly HistoryEntryMetadata[],
	options?: { chronological?: boolean },
): HistoryEntryMetadata[] {
	let compactionIdx = -1;
	for (let i = branch.length - 1; i >= 0; i--) {
		if (branch[i]!.type === "compaction") {
			compactionIdx = i;
			break;
		}
	}
	if (compactionIdx < 0) return [...branch];
	const compaction = branch[compactionIdx]!;
	const chronological = options?.chronological === true;
	const out: HistoryEntryMetadata[] = chronological ? [] : [compaction];
	let firstKeptIdx = -1;
	for (let i = compactionIdx - 1; i >= 0; i--) {
		if (branch[i]!.id === compaction.firstKeptEntryId) {
			firstKeptIdx = i;
			break;
		}
	}
	if (firstKeptIdx >= 0) {
		for (let i = firstKeptIdx; i < compactionIdx; i++) {
			const entry = branch[i]!;
			if (!(entry.type === "message" && entry.message?.role === "system")) {
				out.push(entry);
			}
		}
	}
	if (chronological) {
		out.push(compaction);
	}
	for (let i = compactionIdx + 1; i < branch.length; i++) {
		out.push(branch[i]!);
	}
	return out;
}

export function isChatVisibleMetadata(
	meta: HistoryEntryMetadata,
	_index: number,
	isVisibleCustomType: (customType: string) => boolean,
): boolean {
	switch (meta.type) {
		case "message":
			return meta.message?.role !== "system";
		case "compaction":
		case "branch_summary":
			return true;
		case "custom_message":
			return meta.display !== false;
		case "custom":
			return meta.customType !== undefined && isVisibleCustomType(meta.customType);
		default:
			return false;
	}
}

function jsonStringUtf8Bytes(text: string): number {
	const len = text.length;
	let i = 0;
	while (i < len) {
		const c = text.charCodeAt(i);
		if (c < 0x20 || c > 0x7f || c === 0x22 || c === 0x5c) break;
		i++;
	}
	if (i === len) return len + 2;
	let bytes = i + 2;
	for (; i < len; i++) {
		const c = text.charCodeAt(i);
		if (c >= 0x20 && c <= 0x7f && c !== 0x22 && c !== 0x5c) {
			bytes += 1;
		} else if (c < 0x20) {
			bytes += c === 0x08 || c === 0x09 || c === 0x0a || c === 0x0c || c === 0x0d ? 2 : 6;
		} else if (c === 0x22 || c === 0x5c) {
			bytes += 2;
		} else if (c <= 0x7ff) {
			bytes += 2;
		} else if (c >= 0xd800 && c <= 0xdbff) {
			if (i + 1 < len) {
				const next = text.charCodeAt(i + 1);
				if (next >= 0xdc00 && next <= 0xdfff) {
					bytes += 4;
					i++;
					continue;
				}
			}
			bytes += 3;
		} else {
			bytes += 3;
		}
	}
	return bytes;
}

function estimateJsonUtf8Bytes(value: unknown, depth = 0): number {
	if (value === null || value === undefined) return 4;
	const t = typeof value;
	if (t === "string") return jsonStringUtf8Bytes(value as string);
	if (t === "boolean") return value ? 4 : 5;
	if (t === "number") return Number.isFinite(value as number) ? String(value).length : 4;
	if (t !== "object") return 4;
	if (depth > 48 || typeof (value as { toJSON?: unknown }).toJSON === "function") {
		return Buffer.byteLength(JSON.stringify(value) ?? "null", "utf8");
	}
	if (Array.isArray(value)) {
		let total = 2;
		for (let i = 0; i < value.length; i++) {
			if (i > 0) total += 1;
			const item = value[i];
			if (item === undefined || typeof item === "function" || typeof item === "symbol") {
				total += 4;
			} else {
				total += estimateJsonUtf8Bytes(item, depth + 1);
			}
		}
		return total;
	}
	const rec = value as Record<string, unknown>;
	let total = 2;
	let count = 0;
	for (const key of Object.keys(rec)) {
		const item = rec[key];
		if (item === undefined || typeof item === "function" || typeof item === "symbol") continue;
		if (count > 0) total += 1;
		total += jsonStringUtf8Bytes(key) + 1 + estimateJsonUtf8Bytes(item, depth + 1);
		count++;
	}
	return total;
}

function estimateUtf8Bytes(value: unknown): number {
	return Buffer.byteLength(JSON.stringify(value), "utf8");
}

export function trimIncompleteUtf8Tail(buf: Buffer, rawEof: boolean): Buffer {
	if (rawEof || buf.length === 0) return buf;
	let i = buf.length - 1;
	let cont = 0;
	while (i >= 0 && (buf[i]! & 0xc0) === 0x80 && cont < 3) {
		i--;
		cont++;
	}
	if (i < 0) return buf;
	const lead = buf[i]!;
	let expectedLen = 1;
	if ((lead & 0x80) === 0x00) expectedLen = 1;
	else if ((lead & 0xe0) === 0xc0) expectedLen = 2;
	else if ((lead & 0xf0) === 0xe0) expectedLen = 3;
	else if ((lead & 0xf8) === 0xf0) expectedLen = 4;
	else return i > 0 ? buf.subarray(0, i) : buf;
	if (buf.length - i < expectedLen) {
		return i > 0 ? buf.subarray(0, i) : buf;
	}
	return buf;
}

function extractEntryPreview(entry: unknown, maxChars: number): {
	previewText?: string;
	toolCallId?: string;
	parentToolCallId?: string;
	groupKey?: string;
	truncated: boolean;
} {
	if (!entry || typeof entry !== "object") return { truncated: false };
	const record = entry as Record<string, unknown>;
	let rawText = "";
	let toolCallId: string | undefined;
	let parentToolCallId: string | undefined;
	let groupKey: string | undefined;

	if (record.type === "message" && record.message && typeof record.message === "object") {
		const msg = record.message as Record<string, unknown>;
		if (typeof msg.toolCallId === "string") toolCallId = msg.toolCallId;
		if (typeof msg.parentToolCallId === "string") parentToolCallId = msg.parentToolCallId;
		if (toolCallId) groupKey = parentToolCallId ?? toolCallId;
		if (msg.role === "bashExecution") {
			const cmd = typeof msg.command === "string" ? msg.command : "";
			const out = typeof msg.output === "string" ? msg.output : "";
			rawText = cmd ? (out ? `$ ${cmd}\n${out}` : `$ ${cmd}`) : out;
		} else {
			const content = msg.content;
			if (typeof content === "string") {
				rawText = content;
			} else if (Array.isArray(content)) {
				const parts: string[] = [];
				for (const block of content) {
					if (!block || typeof block !== "object") continue;
					const b = block as Record<string, unknown>;
					if (b.type === "text" && typeof b.text === "string") parts.push(b.text);
					else if (b.type === "thinking" && typeof b.thinking === "string") parts.push(b.thinking);
					else if (b.type === "toolCall") {
						if (!toolCallId && typeof b.id === "string") {
							toolCallId = b.id;
							groupKey ??= b.id;
						}
						parts.push(`[tool:${String(b.name ?? "unknown")}]`);
					}
				}
				rawText = parts.join("\n");
			}
		}
	} else if (record.type === "compaction" || record.type === "branch_summary") {
		if (typeof record.summary === "string") rawText = record.summary;
	} else if (record.type === "custom_message") {
		if (typeof record.content === "string") {
			rawText = record.content;
		} else if (Array.isArray(record.content)) {
			const parts: string[] = [];
			for (const block of record.content) {
				if (block && typeof block === "object" && typeof (block as Record<string, unknown>).text === "string") {
					parts.push((block as Record<string, unknown>).text as string);
				}
			}
			rawText = parts.join("\n");
		}
	}

	if (rawText.length > maxChars) {
		return {
			previewText: rawText.slice(0, maxChars),
			...(toolCallId ? { toolCallId } : {}),
			...(parentToolCallId ? { parentToolCallId } : {}),
			...(groupKey ? { groupKey } : {}),
			truncated: true,
		};
	}
	return {
		...(rawText.length > 0 ? { previewText: rawText } : {}),
		...(toolCallId ? { toolCallId } : {}),
		...(parentToolCallId ? { parentToolCallId } : {}),
		...(groupKey ? { groupKey } : {}),
		truncated: false,
	};
}

function extractTreePreview(entry: unknown, maxChars: number): string | undefined {
	if (!entry || typeof entry !== "object") return undefined;
	const record = entry as Record<string, unknown>;
	let rawText = "";
	if (record.type === "message" && record.message && typeof record.message === "object") {
		const msg = record.message as Record<string, unknown>;
		if (Array.isArray(msg.content)) {
			const texts: string[] = [];
			const tools: string[] = [];
			const thinking: string[] = [];
			for (const block of msg.content) {
				if (!block || typeof block !== "object") continue;
				const b = block as Record<string, unknown>;
				if (b.type === "text" && typeof b.text === "string" && b.text.trim()) texts.push(b.text);
				else if (b.type === "toolCall") tools.push(`[tool:${String(b.name ?? "unknown")}]`);
				else if (b.type === "thinking" && typeof b.thinking === "string" && b.thinking.trim()) {
					thinking.push(b.thinking);
				}
			}
			const errMsg = typeof msg.errorMessage === "string" && msg.errorMessage.trim() ? msg.errorMessage : "";
			rawText =
				texts.length > 0
					? texts.join(" ")
					: tools.length > 0
						? tools.join(" ")
						: errMsg || thinking.join(" ");
		} else {
			rawText = extractEntryPreview(entry, maxChars + 1).previewText ?? "";
		}
	} else {
		rawText = extractEntryPreview(entry, maxChars + 1).previewText ?? "";
	}
	const compact = rawText.replace(/\s+/g, " ").trim();
	if (!compact) return undefined;
	return compact.length > maxChars ? `${compact.slice(0, maxChars)}…` : compact;
}

function extractBodyText(entry: unknown, blockId?: string): string {
	if (!entry || typeof entry !== "object") return "";
	const record = entry as Record<string, unknown>;
	if (blockId && record.type === "message" && record.message && typeof record.message === "object") {
		const content = (record.message as Record<string, unknown>).content;
		if (Array.isArray(content)) {
			const idx = Number(blockId);
			if (Number.isInteger(idx) && idx >= 0 && idx < content.length) {
				const block = content[idx] as Record<string, unknown> | undefined;
				if (block && typeof block.text === "string") return block.text;
				if (block && typeof block.thinking === "string") return block.thinking;
				return JSON.stringify(block);
			}
			for (const block of content) {
				if (block && typeof block === "object" && (block as Record<string, unknown>).id === blockId) {
					return JSON.stringify(block);
				}
			}
		}
	}
	return JSON.stringify(entry);
}

export class HistoryViewService {
	private source: HistorySessionSource;
	private readonly connectionId: string;
	private readonly maxWalkSteps: number;
	private readonly maxInlineEntryBytes: number;
	private readonly maxPreviewChars: number;
	private readonly isVisibleCustomType: (customType: string) => boolean;
	private readonly getHighWaterSeq: () => number;
	private readonly getActiveRunIds: () => string[];
	private enrichHistoryItem:
		| ((entry: unknown, entryId: string, findToolArgs: (toolCallId: string) => unknown) => unknown)
		| undefined;
	private storeGeneration = 1;
	private branchViewEpoch = 1;
	private projectionRev = 1;
	private lastSourceBranchEpoch = 0;
	private chatIgnoredSourceBranchEpoch = 0;
	private cachedChatSnapshotKey: SnapshotKey | undefined;
	private projectedCache = new Map<string, HistoryEntryMetadata[]>();
	private treeIndex:
		| {
				sessionId: string;
				storeGeneration: number;
				branchViewEpoch: number;
				leafId: string | null;
				indexedCount: number;
				firstId: string | undefined;
				lastId: string | undefined;
				childrenByParent: Map<string | null, HistoryEntryMetadata[]>;
		  }
		| undefined;

	constructor(source: HistorySessionSource, options: HistoryViewOptions) {
		this.source = source;
		this.connectionId = options.connectionId;
		this.maxWalkSteps = options.maxWalkSteps ?? DEFAULT_MAX_WALK_STEPS;
		this.maxInlineEntryBytes = options.maxInlineEntryBytes ?? DEFAULT_MAX_INLINE_ENTRY_BYTES;
		this.maxPreviewChars = options.maxPreviewChars ?? DEFAULT_MAX_PREVIEW_CHARS;
		this.isVisibleCustomType =
			options.isVisibleCustomType ??
			((ct) => ct === "metis-pi:interaction-summary:v1" || ct === "metis-turn-summary");
		this.getHighWaterSeq = options.getHighWaterSeq ?? (() => 0);
		this.getActiveRunIds = options.getActiveRunIds ?? (() => []);
		this.enrichHistoryItem = options.enrichHistoryItem;
		this.lastSourceBranchEpoch = this.sourceBranchEpoch();
	}

	setEnrichHistoryItem(
		fn: ((entry: unknown, entryId: string, findToolArgs: (toolCallId: string) => unknown) => unknown) | undefined,
	): void {
		this.enrichHistoryItem = fn;
	}

	replaceSessionSource(source: HistorySessionSource): SnapshotKey {
		this.source = source;
		this.storeGeneration++;
		this.branchViewEpoch++;
		this.projectionRev++;
		this.chatIgnoredSourceBranchEpoch = 0;
		this.lastSourceBranchEpoch = this.sourceBranchEpoch();
		this.projectedCache.clear();
		this.treeIndex = undefined;
		return this.currentSnapshotKey("chat");
	}

	bumpStoreGeneration(): void {
		this.storeGeneration++;
		this.projectedCache.clear();
		this.treeIndex = undefined;
	}

	bumpBranchViewEpoch(): void {
		this.branchViewEpoch++;
		this.projectedCache.clear();
	}

	bumpProjectionRev(): void {
		this.projectionRev++;
	}

	absorbChatContextEditEpoch(): void {
		const sourceEpoch = this.sourceBranchEpoch();
		if (sourceEpoch > this.lastSourceBranchEpoch) {
			this.chatIgnoredSourceBranchEpoch += 1;
			this.lastSourceBranchEpoch = sourceEpoch;
		}
	}

	private sourceBranchEpoch(): number {
		return this.source.getBranchViewEpoch?.() ?? 0;
	}

	private effectiveStoreGeneration(): number {
		return this.source.getStoreGeneration ? this.source.getStoreGeneration() + this.storeGeneration : this.storeGeneration;
	}

	private effectiveBranchViewEpoch(viewKind: HistoryViewKind = "chat"): number {
		const sourceEpoch = this.sourceBranchEpoch();
		if (sourceEpoch > this.lastSourceBranchEpoch) {
			this.lastSourceBranchEpoch = sourceEpoch;
		}
		const ignored = viewKind === "chat" ? this.chatIgnoredSourceBranchEpoch : 0;
		return sourceEpoch + this.branchViewEpoch - ignored;
	}

	currentSnapshotKey(viewKind: HistoryViewKind = "chat", leafOverride?: string | null): SnapshotKey {
		const sessionId = this.source.getSessionId();
		const storeGeneration = this.effectiveStoreGeneration();
		const branchViewEpoch = this.effectiveBranchViewEpoch(viewKind);
		const snapshotLeafId = leafOverride !== undefined ? leafOverride : this.source.getLeafId();
		const cacheable = viewKind === "chat" && leafOverride === undefined;
		const prev = cacheable ? this.cachedChatSnapshotKey : undefined;
		if (
			prev !== undefined &&
			prev.sessionId === sessionId &&
			prev.storeGeneration === storeGeneration &&
			prev.branchViewEpoch === branchViewEpoch &&
			prev.snapshotLeafId === snapshotLeafId &&
			prev.projectionRev === this.projectionRev
		) {
			return prev;
		}
		const key: SnapshotKey = {
			connectionId: this.connectionId,
			sessionId,
			storeGeneration,
			branchViewEpoch,
			snapshotLeafId,
			viewKind,
			projectionRev: this.projectionRev,
		};
		if (cacheable) this.cachedChatSnapshotKey = key;
		return key;
	}

	/** Validates K; pure tail appends keep older frozen snapshotLeafIds valid on the same branch epoch. */
	isSnapshotValid(key: SnapshotKey): boolean {
		if (key.connectionId !== this.connectionId) return false;
		if (key.sessionId !== this.source.getSessionId()) return false;
		if (key.storeGeneration !== this.effectiveStoreGeneration()) return false;
		if (key.branchViewEpoch !== this.effectiveBranchViewEpoch(key.viewKind)) return false;
		if (key.projectionRev !== this.projectionRev) return false;
		if (key.snapshotLeafId !== null && !this.source.getEntryMetadata(key.snapshotLeafId)) return false;
		return true;
	}

	private projectedSequence(viewKind: HistoryViewKind, snapshotLeafId: string | null): HistoryEntryMetadata[] {
		const cacheKey = [
			this.source.getSessionId(),
			this.effectiveStoreGeneration(),
			this.effectiveBranchViewEpoch(viewKind),
			viewKind,
			snapshotLeafId ?? "",
		].join("\0");
		const cached = this.projectedCache.get(cacheKey);
		if (cached) return cached;

		let result: HistoryEntryMetadata[];
		if (viewKind === "tree") {
			result = [...this.source.getEntriesMetadata()];
		} else if (viewKind === "branch" || viewKind === "chat") {
			result = [...this.source.getBranchMetadata(snapshotLeafId)];
		} else {
			const win = this.source.getActiveWindowBranch?.(snapshotLeafId ?? undefined);
			const branch = win ? win.path : this.source.getBranchMetadata(snapshotLeafId);
			result = selectCompactionAwareBranch(branch, { chronological: false });
		}
		if (this.projectedCache.size >= 4) {
			const oldest = this.projectedCache.keys().next().value;
			if (oldest !== undefined) this.projectedCache.delete(oldest);
		}
		this.projectedCache.set(cacheKey, result);
		return result;
	}

	private isVisibleInView(meta: HistoryEntryMetadata, index: number, viewKind: HistoryViewKind): boolean {
		if (viewKind === "branch" || viewKind === "tree") return true;
		if (viewKind === "model_projection") {
			return (
				meta.type === "message" ||
				meta.type === "custom_message" ||
				meta.type === "branch_summary" ||
				(meta.type === "compaction" && index === 0)
			);
		}
		return isChatVisibleMetadata(meta, index, this.isVisibleCustomType);
	}

	private findToolArgsInSequence(
		sequence: readonly HistoryEntryMetadata[],
		fromIdx: number,
		toolCallId: string,
	): unknown {
		const lower = Math.max(0, fromIdx - 24);
		for (let i = fromIdx - 1; i >= lower; i--) {
			const candidate = sequence[i];
			if (!candidate || candidate.type !== "message" || candidate.message?.role !== "assistant") continue;
			const found = findToolCallArgsInEntry(this.source.getEntryForScan(candidate.id), toolCallId);
			if (found !== undefined) return found;
		}
		return undefined;
	}

	private materializeItem(
		meta: HistoryEntryMetadata,
		sequence?: readonly HistoryEntryMetadata[],
		seqIdx?: number,
	): { item: HistoryItem; itemBytes: number } {
		const rawBytes = this.source.getRawLineByteLength?.(meta.id);
		if (rawBytes !== undefined && rawBytes > this.maxInlineEntryBytes) {
			const item: HistoryItem = {
				entryId: meta.id,
				parentId: meta.parentId,
				entryType: meta.type,
				...(meta.message?.role ? { role: meta.message.role } : {}),
				timestamp: meta.timestamp,
				...(meta.customType ? { customType: meta.customType } : {}),
				truncated: true,
				oversized: true,
				rawBytes,
				bodyRef: { entryId: meta.id, totalBytes: rawBytes },
			};
			return { item, itemBytes: estimateJsonUtf8Bytes(item) };
		}

		const fullEntry = this.source.getEntryForScan(meta.id);
		let measuredBytes: number;
		let fullEntryJsonBytes: number | undefined;
		if (rawBytes !== undefined) {
			measuredBytes = rawBytes;
		} else {
			const est = estimateJsonUtf8Bytes(fullEntry);
			if (Math.abs(est - this.maxInlineEntryBytes) <= 1024) {
				fullEntryJsonBytes = estimateUtf8Bytes(fullEntry);
				measuredBytes = fullEntryJsonBytes;
			} else {
				fullEntryJsonBytes = est;
				measuredBytes = est;
			}
		}
		const preview = extractEntryPreview(fullEntry, this.maxPreviewChars);
		const oversized = measuredBytes > this.maxInlineEntryBytes;
		const includeFullBody = !oversized;

		const itemBase: HistoryItem = {
			entryId: meta.id,
			parentId: meta.parentId,
			entryType: meta.type,
			...(meta.message?.role ? { role: meta.message.role } : {}),
			timestamp: meta.timestamp,
			...(meta.customType ? { customType: meta.customType } : {}),
			...(preview.toolCallId ? { toolCallId: preview.toolCallId } : {}),
			...(preview.parentToolCallId ? { parentToolCallId: preview.parentToolCallId } : {}),
			...(preview.groupKey ? { groupKey: preview.groupKey } : {}),
			...(preview.previewText !== undefined ? { previewText: preview.previewText } : {}),
			truncated: preview.truncated || !includeFullBody,
			oversized,
			rawBytes: measuredBytes,
			...(!includeFullBody || preview.truncated
				? { bodyRef: { entryId: meta.id, totalBytes: measuredBytes } }
				: {}),
		};
		const baseBytes = estimateJsonUtf8Bytes(itemBase);
		if (!includeFullBody || fullEntry === undefined) {
			return { item: itemBase, itemBytes: baseBytes };
		}
		const enrichedBody =
			this.enrichHistoryItem && meta.type !== "compaction"
				? this.enrichHistoryItem(fullEntry, meta.id, (tcId) =>
						sequence && seqIdx !== undefined ? this.findToolArgsInSequence(sequence, seqIdx, tcId) : undefined,
					)
				: fullEntry;
		const bodyBytes =
			enrichedBody === fullEntry ? (fullEntryJsonBytes ?? estimateJsonUtf8Bytes(fullEntry)) : estimateJsonUtf8Bytes(enrichedBody);
		const item: HistoryItem = { ...itemBase, body: enrichedBody };
		return { item, itemBytes: baseBytes + 8 + bodyBytes };
	}

	private buildPage(
		snapshot: SnapshotKey,
		viewportGeneration: number,
		fields: {
			items?: HistoryItem[];
			olderCursor?: string;
			newerCursor?: string;
			hasMoreOlder?: boolean;
			hasMoreNewer?: boolean;
			skippedHidden?: number;
			budgetExhausted?: boolean;
			stale?: boolean;
		} = {},
	): HistoryPagePayload {
		return {
			snapshot,
			items: fields.items ?? [],
			...(fields.olderCursor ? { olderCursor: fields.olderCursor } : {}),
			...(fields.newerCursor ? { newerCursor: fields.newerCursor } : {}),
			hasMoreOlder: fields.hasMoreOlder ?? false,
			hasMoreNewer: fields.hasMoreNewer ?? false,
			highWaterSeq: this.getHighWaterSeq(),
			activeRunIds: this.getActiveRunIds(),
			skippedHidden: fields.skippedHidden ?? 0,
			budgetExhausted: fields.budgetExhausted ?? false,
			stale: fields.stale ?? false,
			viewportGeneration,
		};
	}

	private encodePageCursor(
		snapshot: SnapshotKey,
		sequence: readonly HistoryEntryMetadata[],
		idx: number,
	): string | undefined {
		if (idx < 0 || idx >= sequence.length) return undefined;
		return encodeCursor({
			s: snapshot.sessionId,
			g: snapshot.storeGeneration,
			e: snapshot.branchViewEpoch,
			p: snapshot.projectionRev,
			v: snapshot.viewKind,
			l: snapshot.snapshotLeafId,
			anchorId: sequence[idx]!.id,
			idx,
		});
	}

	private resolveValidatedCursor(
		req: HistoryPageRequestPayload,
	): { sequence: HistoryEntryMetadata[]; idx: number } | undefined {
		if (!this.isSnapshotValid(req.snapshot)) return undefined;
		const decoded = decodeCursor(req.cursor);
		if (
			!decoded ||
			decoded.s !== req.snapshot.sessionId ||
			decoded.g !== req.snapshot.storeGeneration ||
			decoded.e !== req.snapshot.branchViewEpoch ||
			decoded.p !== req.snapshot.projectionRev ||
			decoded.v !== req.snapshot.viewKind ||
			decoded.l !== req.snapshot.snapshotLeafId
		) {
			return undefined;
		}
		const sequence = this.projectedSequence(req.snapshot.viewKind, req.snapshot.snapshotLeafId);
		if (decoded.idx < 0 || decoded.idx >= sequence.length || sequence[decoded.idx]!.id !== decoded.anchorId) {
			return undefined;
		}
		return { sequence, idx: decoded.idx };
	}

	private readSlice(
		snapshot: SnapshotKey,
		sequence: readonly HistoryEntryMetadata[],
		startIdxInclusive: number,
		direction: -1 | 1,
		maxItemsInput: number,
		maxBytesInput: number,
		viewportGeneration: number,
	): HistoryPagePayload {
		const maxItems = Math.min(Math.max(1, maxItemsInput || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
		const maxBytes = Math.min(Math.max(1024, maxBytesInput || DEFAULT_MAX_PAGE_BYTES), DEFAULT_MAX_PAGE_BYTES);

		const items: HistoryItem[] = [];
		let usedBytes = 0;
		let steps = 0;
		let skippedHidden = 0;
		let budgetExhausted = false;
		let cursorIdx = startIdxInclusive;
		let firstIncludedIdx: number | undefined;

		while (cursorIdx >= 0 && cursorIdx < sequence.length && items.length < maxItems) {
			if (steps >= this.maxWalkSteps) {
				budgetExhausted = true;
				break;
			}
			steps++;
			const meta = sequence[cursorIdx]!;
			if (!this.isVisibleInView(meta, cursorIdx, snapshot.viewKind)) {
				skippedHidden++;
				cursorIdx += direction;
				continue;
			}
			const { item, itemBytes } = this.materializeItem(meta, sequence, cursorIdx);
			if (items.length > 0 && usedBytes + itemBytes > maxBytes) break;
			items.push(item);
			usedBytes += itemBytes;
			firstIncludedIdx ??= cursorIdx;
			cursorIdx += direction;
			if (usedBytes >= maxBytes) break;
		}

		if (direction === -1) items.reverse();
		const edgeIdx = firstIncludedIdx ?? startIdxInclusive;
		const olderIdx = direction === -1 ? cursorIdx : edgeIdx - 1;
		const newerIdx = direction === -1 ? edgeIdx + 1 : cursorIdx;
		const hasMoreOlder = olderIdx >= 0;
		const hasMoreNewer = newerIdx < sequence.length;

		return this.buildPage(snapshot, viewportGeneration, {
			items,
			olderCursor: hasMoreOlder ? this.encodePageCursor(snapshot, sequence, olderIdx) : undefined,
			newerCursor: hasMoreNewer ? this.encodePageCursor(snapshot, sequence, newerIdx) : undefined,
			hasMoreOlder,
			hasMoreNewer,
			skippedHidden,
			budgetExhausted,
		});
	}

	open(req: HistoryOpenPayload): HistoryPagePayload {
		const viewportGeneration = req.viewportGeneration ?? 0;
		const snapshot = this.currentSnapshotKey(req.viewKind);
		const sequence = this.projectedSequence(req.viewKind, snapshot.snapshotLeafId);
		if (sequence.length === 0) return this.buildPage(snapshot, viewportGeneration);

		let startIdx = sequence.length - 1;
		if (req.anchorEntryId) {
			const found = sequence.findIndex((entry) => entry.id === req.anchorEntryId);
			if (found >= 0) startIdx = found;
		}
		return this.readSlice(snapshot, sequence, startIdx, -1, req.maxItems, req.maxBytes, viewportGeneration);
	}

	before(req: HistoryPageRequestPayload): HistoryPagePayload {
		const viewportGeneration = req.viewportGeneration ?? 0;
		const resolved = this.resolveValidatedCursor(req);
		if (!resolved) return this.buildPage(req.snapshot, viewportGeneration, { stale: true });
		return this.readSlice(req.snapshot, resolved.sequence, resolved.idx, -1, req.maxItems, req.maxBytes, viewportGeneration);
	}

	after(req: HistoryPageRequestPayload): HistoryPagePayload {
		const viewportGeneration = req.viewportGeneration ?? 0;
		const resolved = this.resolveValidatedCursor(req);
		if (!resolved) return this.buildPage(req.snapshot, viewportGeneration, { stale: true });
		return this.readSlice(req.snapshot, resolved.sequence, resolved.idx, 1, req.maxItems, req.maxBytes, viewportGeneration);
	}

	readBodyPart(req: BodyPartRequestPayload): BodyPartResultPayload {
		if (!this.isSnapshotValid(req.snapshot)) {
			throw new Error("SnapshotKey is stale; re-open history view before reading body parts");
		}
		const maxBytes = Math.min(Math.max(4, Math.floor(req.maxBytes || DEFAULT_MAX_PAGE_BYTES)), DEFAULT_MAX_PAGE_BYTES);
		const byteOffset = Math.max(0, Math.floor(req.byteOffset));
		const rawBytes = this.source.getRawLineByteLength?.(req.entryId);

		if (!req.blockId && rawBytes !== undefined && rawBytes > this.maxInlineEntryBytes && this.source.readRawLineSlice) {
			const slice = this.source.readRawLineSlice(req.entryId, byteOffset, maxBytes);
			if (slice) {
				const trimmed = trimIncompleteUtf8Tail(slice.bytes, slice.eof);
				const eof = byteOffset + trimmed.length >= slice.totalBytes;
				return {
					entryId: req.entryId,
					byteOffset,
					totalBytes: slice.totalBytes,
					text: trimmed.toString("utf8"),
					eof,
					truncated: !eof,
				};
			}
		}

		const entry = this.source.getEntryForScan(req.entryId);
		if (!entry) throw new Error(`Entry not found: ${req.entryId}`);
		const fullBuf = Buffer.from(extractBodyText(entry, req.blockId), "utf8");
		const totalBytes = fullBuf.length;
		const clampedOffset = Math.min(byteOffset, totalBytes);
		const rawEnd = Math.min(totalBytes, clampedOffset + maxBytes);
		const trimmed = trimIncompleteUtf8Tail(fullBuf.subarray(clampedOffset, rawEnd), rawEnd >= totalBytes);
		const text = trimmed.toString("utf8");
		const eof = clampedOffset + trimmed.length >= totalBytes;
		return {
			entryId: req.entryId,
			...(req.blockId !== undefined ? { blockId: req.blockId } : {}),
			byteOffset: clampedOffset,
			totalBytes,
			text,
			eof,
			truncated: !eof,
		};
	}

	private getTreeChildrenIndex(): Map<string | null, HistoryEntryMetadata[]> {
		const sessionId = this.source.getSessionId();
		const storeGeneration = this.effectiveStoreGeneration();
		const branchViewEpoch = this.effectiveBranchViewEpoch("tree");
		const leafId = this.source.getLeafId();
		const idx = this.treeIndex;
		if (
			idx !== undefined &&
			idx.sessionId === sessionId &&
			idx.storeGeneration === storeGeneration &&
			idx.branchViewEpoch === branchViewEpoch &&
			idx.leafId === leafId
		) {
			return idx.childrenByParent;
		}
		const all = this.source.getEntriesMetadata();
		if (
			idx !== undefined &&
			idx.sessionId === sessionId &&
			idx.storeGeneration === storeGeneration &&
			idx.indexedCount <= all.length &&
			(idx.indexedCount === 0 ||
				(all[0]?.id === idx.firstId && all[idx.indexedCount - 1]?.id === idx.lastId))
		) {
			if (idx.indexedCount < all.length) {
				appendTreeChildren(idx.childrenByParent, all, idx.indexedCount);
				idx.indexedCount = all.length;
				idx.firstId = all[0]?.id;
				idx.lastId = all[all.length - 1]?.id;
			}
			idx.branchViewEpoch = branchViewEpoch;
			idx.leafId = leafId;
			return idx.childrenByParent;
		}

		const childrenByParent = new Map<string | null, HistoryEntryMetadata[]>();
		appendTreeChildren(childrenByParent, all, 0);
		this.treeIndex = {
			sessionId,
			storeGeneration,
			branchViewEpoch,
			leafId,
			indexedCount: all.length,
			firstId: all[0]?.id,
			lastId: all[all.length - 1]?.id,
			childrenByParent,
		};
		return childrenByParent;
	}

	private toTreeChildItem(
		meta: HistoryEntryMetadata,
		childrenByParent: Map<string | null, HistoryEntryMetadata[]>,
	): TreeChildItem {
		let preview: string | undefined;
		const rawBytes = this.source.getRawLineByteLength?.(meta.id);
		if (rawBytes === undefined || rawBytes <= this.maxInlineEntryBytes) {
			preview = extractTreePreview(this.source.getEntryForScan(meta.id), DEFAULT_MAX_TREE_PREVIEW_CHARS);
		}
		const label = this.source.getLabel?.(meta.id);
		return {
			entryId: meta.id,
			parentId: meta.parentId,
			entryType: meta.type,
			...(meta.message?.role ? { role: meta.message.role } : {}),
			timestamp: meta.timestamp,
			...(label ? { label } : {}),
			...(preview ? { preview } : {}),
			childCount: childrenByParent.get(meta.id)?.length ?? 0,
		};
	}

	private readTreeWindow(
		req: TreeChildrenRequestPayload,
		childrenByParent: Map<string | null, HistoryEntryMetadata[]>,
	): TreeChildrenResultPayload {
		const limit = Math.min(Math.max(1, req.maxItems || DEFAULT_MAX_PAGE_ITEMS), 512);
		const liveLeafId = this.source.getLeafId();
		const effectiveLeafId = liveLeafId ?? req.snapshot.snapshotLeafId;
		const treeSnapshot =
			effectiveLeafId === req.snapshot.snapshotLeafId
				? req.snapshot
				: { ...req.snapshot, snapshotLeafId: effectiveLeafId };
		const branch = this.projectedSequence("branch", effectiveLeafId);
		if (branch.length === 0) {
			const roots = (childrenByParent.get(null) ?? []).slice(0, limit);
			return {
				snapshot: treeSnapshot,
				items: roots.map((m) => this.toTreeChildItem(m, childrenByParent)),
				hasMore: false,
				windowComplete: true,
			};
		}

		const branchIds = new Set(branch.map((m) => m.id));
		const picked = new Set<string>();
		const tailBudget = Math.min(branch.length, Math.min(limit, Math.max(1, Math.floor(limit * 0.7))));
		const tailStart = branch.length - tailBudget;
		for (let i = tailStart; i < branch.length; i++) {
			picked.add(branch[i]!.id);
		}

		for (let i = branch.length - 1; i >= 0 && picked.size < limit; i--) {
			const meta = branch[i]!;
			const children = childrenByParent.get(meta.id);
			const isBranchPoint = children !== undefined && children.length > 1;
			if (i < tailStart) {
				if (!isBranchPoint && this.source.getLabel?.(meta.id) === undefined) continue;
				picked.add(meta.id);
			}
			if (isBranchPoint) {
				for (const child of children) {
					if (picked.size >= limit) break;
					if (!branchIds.has(child.id)) picked.add(child.id);
				}
			}
		}
		if (picked.size < limit) picked.add(branch[0]!.id);

		const ordered: HistoryEntryMetadata[] = [];
		for (const meta of branch) {
			if (!picked.has(meta.id)) continue;
			ordered.push(meta);
			const children = childrenByParent.get(meta.id);
			if (!children || children.length <= 1) continue;
			for (const child of children) {
				if (!branchIds.has(child.id) && picked.has(child.id)) ordered.push(child);
			}
		}

		return {
			snapshot: treeSnapshot,
			items: ordered.map((m) => this.toTreeChildItem(m, childrenByParent)),
			hasMore: false,
			windowComplete: true,
		};
	}

	readTreeChildren(req: TreeChildrenRequestPayload): TreeChildrenResultPayload {
		if (!this.isSnapshotValid(req.snapshot)) {
			throw new Error("SnapshotKey is stale; re-open tree view");
		}
		const childrenByParent = this.getTreeChildrenIndex();
		if (req.window) {
			return this.readTreeWindow(req, childrenByParent);
		}
		const targetParent = req.parentId ?? null;
		const matching = childrenByParent.get(targetParent) ?? [];
		const startOffset = req.cursor ? Math.max(0, Number(req.cursor) || 0) : 0;
		const limit = Math.min(Math.max(1, req.maxItems || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
		const slice = matching.slice(startOffset, startOffset + limit);
		const items: TreeChildItem[] = slice.map((meta) => this.toTreeChildItem(meta, childrenByParent));
		const nextOffset = startOffset + slice.length;
		const hasMore = nextOffset < matching.length;
		return {
			snapshot: req.snapshot,
			items,
			...(hasMore ? { nextCursor: String(nextOffset) } : {}),
			hasMore,
		};
	}
}

function appendTreeChildren(
	childrenByParent: Map<string | null, HistoryEntryMetadata[]>,
	entries: readonly HistoryEntryMetadata[],
	fromIndex: number,
): void {
	for (let i = fromIndex; i < entries.length; i++) {
		const entry = entries[i]!;
		let list = childrenByParent.get(entry.parentId);
		if (!list) {
			list = [];
			childrenByParent.set(entry.parentId, list);
		}
		list.push(entry);
	}
}
