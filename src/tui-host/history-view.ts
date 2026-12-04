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

export const DEFAULT_MAX_WALK_STEPS = 2048;
export const DEFAULT_MAX_INLINE_ENTRY_BYTES = 64 * 1024;
export const DEFAULT_MAX_PREVIEW_CHARS = 2048;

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
	getEntryMetadata(id: string): HistoryEntryMetadata | undefined;
	getEntriesMetadata(): readonly HistoryEntryMetadata[];
	getBranchMetadata(fromId?: string | null): readonly HistoryEntryMetadata[];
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
 * Authoritative compaction-aware selection matching Pi 1.8.0 SessionManager.selectContextEntries().
 * Returns ordered metadata from root/compaction to leaf.
 */
export function selectCompactionAwareBranch(
	branch: readonly HistoryEntryMetadata[],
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
	const out: HistoryEntryMetadata[] = [compaction];
	let foundFirstKept = false;
	for (let i = 0; i < compactionIdx; i++) {
		const entry = branch[i]!;
		if (entry.id === compaction.firstKeptEntryId) foundFirstKept = true;
		if (foundFirstKept && !(entry.type === "message" && entry.message?.role === "system")) {
			out.push(entry);
		}
	}
	for (let i = compactionIdx + 1; i < branch.length; i++) {
		out.push(branch[i]!);
	}
	return out;
}

/** Authoritative display visibility rule for chat view projection. */
export function isChatVisibleMetadata(
	meta: HistoryEntryMetadata,
	index: number,
	isVisibleCustomType: (customType: string) => boolean,
): boolean {
	switch (meta.type) {
		case "message":
			return meta.message?.role !== "system";
		case "compaction":
			return index === 0;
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

function estimateUtf8Bytes(value: unknown): number {
	return Buffer.byteLength(JSON.stringify(value), "utf8");
}

/** Trims trailing partial UTF-8 bytes when not at EOF so segmented reads never emit U+FFFD. */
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
	} else if (record.type === "compaction" || record.type === "branch_summary") {
		if (typeof record.summary === "string") rawText = record.summary;
	} else if (record.type === "custom_message") {
		if (typeof record.content === "string") rawText = record.content;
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

/**
 * Host-side bounded history projection and pagination engine.
 * Enforces composite SnapshotKey K, tail-first doubly-bounded pages, hidden-walk step budget,
 * and raw-line byte-size pre-check before decoding cold entries.
 */
export class HistoryViewService {
	private source: HistorySessionSource;
	private readonly connectionId: string;
	private readonly maxWalkSteps: number;
	private readonly maxInlineEntryBytes: number;
	private readonly maxPreviewChars: number;
	private readonly isVisibleCustomType: (customType: string) => boolean;
	private readonly getHighWaterSeq: () => number;
	private readonly getActiveRunIds: () => string[];
	private storeGeneration = 1;
	private branchViewEpoch = 1;
	private projectionRev = 1;

	constructor(source: HistorySessionSource, options: HistoryViewOptions) {
		this.source = source;
		this.connectionId = options.connectionId;
		this.maxWalkSteps = options.maxWalkSteps ?? DEFAULT_MAX_WALK_STEPS;
		this.maxInlineEntryBytes = options.maxInlineEntryBytes ?? DEFAULT_MAX_INLINE_ENTRY_BYTES;
		this.maxPreviewChars = options.maxPreviewChars ?? DEFAULT_MAX_PREVIEW_CHARS;
		this.isVisibleCustomType = options.isVisibleCustomType ?? (() => false);
		this.getHighWaterSeq = options.getHighWaterSeq ?? (() => 0);
		this.getActiveRunIds = options.getActiveRunIds ?? (() => []);
	}

	replaceSessionSource(source: HistorySessionSource): SnapshotKey {
		this.source = source;
		this.storeGeneration++;
		this.branchViewEpoch++;
		this.projectionRev++;
		return this.currentSnapshotKey("chat");
	}

	bumpStoreGeneration(): void {
		this.storeGeneration++;
	}

	bumpBranchViewEpoch(): void {
		this.branchViewEpoch++;
	}

	bumpProjectionRev(): void {
		this.projectionRev++;
	}

	private effectiveStoreGeneration(): number {
		return this.source.getStoreGeneration ? this.source.getStoreGeneration() + this.storeGeneration : this.storeGeneration;
	}

	private effectiveBranchViewEpoch(): number {
		return this.source.getBranchViewEpoch ? this.source.getBranchViewEpoch() + this.branchViewEpoch : this.branchViewEpoch;
	}

	currentSnapshotKey(viewKind: HistoryViewKind = "chat", leafOverride?: string | null): SnapshotKey {
		return {
			connectionId: this.connectionId,
			sessionId: this.source.getSessionId(),
			storeGeneration: this.effectiveStoreGeneration(),
			branchViewEpoch: this.effectiveBranchViewEpoch(),
			snapshotLeafId: leafOverride !== undefined ? leafOverride : this.source.getLeafId(),
			viewKind,
			projectionRev: this.projectionRev,
		};
	}

	/** Validates K; pure tail appends keep older frozen snapshotLeafIds valid on the same branch epoch. */
	isSnapshotValid(key: SnapshotKey): boolean {
		if (key.connectionId !== this.connectionId) return false;
		if (key.sessionId !== this.source.getSessionId()) return false;
		if (key.storeGeneration !== this.effectiveStoreGeneration()) return false;
		if (key.branchViewEpoch !== this.effectiveBranchViewEpoch()) return false;
		if (key.projectionRev !== this.projectionRev) return false;
		if (key.snapshotLeafId !== null && !this.source.getEntryMetadata(key.snapshotLeafId)) return false;
		return true;
	}

	private projectedSequence(viewKind: HistoryViewKind, snapshotLeafId: string | null): HistoryEntryMetadata[] {
		if (viewKind === "tree") {
			return [...this.source.getEntriesMetadata()];
		}
		const branch = this.source.getBranchMetadata(snapshotLeafId);
		if (viewKind === "branch") return [...branch];
		return selectCompactionAwareBranch(branch);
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

	private materializeItem(meta: HistoryEntryMetadata): { item: HistoryItem; itemBytes: number } {
		const rawBytes = this.source.getRawLineByteLength?.(meta.id);
		if (rawBytes !== undefined && rawBytes > this.maxInlineEntryBytes) {
			// Pre-check caught oversized cold entry BEFORE full JSON decode!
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
			return { item, itemBytes: estimateUtf8Bytes(item) };
		}

		const fullEntry = this.source.getEntryForScan(meta.id);
		const measuredBytes = rawBytes ?? estimateUtf8Bytes(fullEntry);
		const preview = extractEntryPreview(fullEntry, this.maxPreviewChars);
		const oversized = measuredBytes > this.maxInlineEntryBytes;
		const includeFullBody = !oversized;

		const item: HistoryItem = {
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
			...(includeFullBody ? { body: fullEntry } : {}),
		};
		return { item, itemBytes: estimateUtf8Bytes(item) };
	}

	private emptyStalePage(snapshot: SnapshotKey, viewportGeneration: number): HistoryPagePayload {
		return {
			snapshot,
			items: [],
			hasMoreOlder: false,
			hasMoreNewer: false,
			highWaterSeq: this.getHighWaterSeq(),
			activeRunIds: this.getActiveRunIds(),
			skippedHidden: 0,
			budgetExhausted: false,
			stale: true,
			viewportGeneration,
		};
	}

	private readBackwardSlice(
		snapshot: SnapshotKey,
		sequence: readonly HistoryEntryMetadata[],
		startIdxInclusive: number,
		maxItemsInput: number,
		maxBytesInput: number,
		viewportGeneration: number,
	): HistoryPagePayload {
		const maxItems = Math.min(Math.max(1, maxItemsInput || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
		const maxBytes = Math.min(Math.max(1024, maxBytesInput || DEFAULT_MAX_PAGE_BYTES), DEFAULT_MAX_PAGE_BYTES);

		const collected: HistoryItem[] = [];
		let usedBytes = 0;
		let steps = 0;
		let skippedHidden = 0;
		let budgetExhausted = false;
		let cursorIdx = startIdxInclusive;
		let newestIncludedIdx: number | undefined;

		while (cursorIdx >= 0 && collected.length < maxItems) {
			if (steps >= this.maxWalkSteps) {
				budgetExhausted = true;
				break;
			}
			steps++;
			const meta = sequence[cursorIdx]!;
			if (!this.isVisibleInView(meta, cursorIdx, snapshot.viewKind)) {
				skippedHidden++;
				cursorIdx--;
				continue;
			}
			const { item, itemBytes } = this.materializeItem(meta);
			if (collected.length > 0 && usedBytes + itemBytes > maxBytes) {
				break;
			}
			collected.push(item);
			usedBytes += itemBytes;
			newestIncludedIdx ??= cursorIdx;
			cursorIdx--;
			if (usedBytes >= maxBytes) break;
		}

		collected.reverse();
		const hasMoreOlder = cursorIdx >= 0;
		const hasMoreNewer =
			newestIncludedIdx !== undefined
				? newestIncludedIdx < sequence.length - 1
				: startIdxInclusive < sequence.length - 1;

		const olderCursor = hasMoreOlder
			? encodeCursor({
					s: snapshot.sessionId,
					g: snapshot.storeGeneration,
					e: snapshot.branchViewEpoch,
					p: snapshot.projectionRev,
					v: snapshot.viewKind,
					l: snapshot.snapshotLeafId,
					anchorId: sequence[cursorIdx]!.id,
					idx: cursorIdx,
				})
			: undefined;

		const newerIdx = newestIncludedIdx !== undefined ? newestIncludedIdx + 1 : startIdxInclusive + 1;
		const newerCursor =
			hasMoreNewer && newerIdx < sequence.length
				? encodeCursor({
						s: snapshot.sessionId,
						g: snapshot.storeGeneration,
						e: snapshot.branchViewEpoch,
						p: snapshot.projectionRev,
						v: snapshot.viewKind,
						l: snapshot.snapshotLeafId,
						anchorId: sequence[newerIdx]!.id,
						idx: newerIdx,
					})
				: undefined;

		return {
			snapshot,
			items: collected,
			...(olderCursor ? { olderCursor } : {}),
			...(newerCursor ? { newerCursor } : {}),
			hasMoreOlder,
			hasMoreNewer,
			highWaterSeq: this.getHighWaterSeq(),
			activeRunIds: this.getActiveRunIds(),
			skippedHidden,
			budgetExhausted,
			stale: false,
			viewportGeneration,
		};
	}

	open(req: HistoryOpenPayload): HistoryPagePayload {
		const viewportGeneration = req.viewportGeneration ?? 0;
		const snapshot = this.currentSnapshotKey(req.viewKind);
		const sequence = this.projectedSequence(req.viewKind, snapshot.snapshotLeafId);
		if (sequence.length === 0) {
			return {
				snapshot,
				items: [],
				hasMoreOlder: false,
				hasMoreNewer: false,
				highWaterSeq: this.getHighWaterSeq(),
				activeRunIds: this.getActiveRunIds(),
				skippedHidden: 0,
				budgetExhausted: false,
				stale: false,
				viewportGeneration,
			};
		}

		let startIdx = sequence.length - 1;
		if (req.anchorEntryId) {
			const found = sequence.findIndex((entry) => entry.id === req.anchorEntryId);
			if (found >= 0) startIdx = found;
		}
		return this.readBackwardSlice(snapshot, sequence, startIdx, req.maxItems, req.maxBytes, viewportGeneration);
	}

	before(req: HistoryPageRequestPayload): HistoryPagePayload {
		const viewportGeneration = req.viewportGeneration ?? 0;
		if (!this.isSnapshotValid(req.snapshot)) {
			return this.emptyStalePage(req.snapshot, viewportGeneration);
		}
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
			return this.emptyStalePage(req.snapshot, viewportGeneration);
		}
		const sequence = this.projectedSequence(req.snapshot.viewKind, req.snapshot.snapshotLeafId);
		if (decoded.idx < 0 || decoded.idx >= sequence.length || sequence[decoded.idx]!.id !== decoded.anchorId) {
			return this.emptyStalePage(req.snapshot, viewportGeneration);
		}
		return this.readBackwardSlice(req.snapshot, sequence, decoded.idx, req.maxItems, req.maxBytes, viewportGeneration);
	}

	after(req: HistoryPageRequestPayload): HistoryPagePayload {
		const viewportGeneration = req.viewportGeneration ?? 0;
		if (!this.isSnapshotValid(req.snapshot)) {
			return this.emptyStalePage(req.snapshot, viewportGeneration);
		}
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
			return this.emptyStalePage(req.snapshot, viewportGeneration);
		}
		const sequence = this.projectedSequence(req.snapshot.viewKind, req.snapshot.snapshotLeafId);
		if (decoded.idx < 0 || decoded.idx >= sequence.length || sequence[decoded.idx]!.id !== decoded.anchorId) {
			return this.emptyStalePage(req.snapshot, viewportGeneration);
		}

		const maxItems = Math.min(Math.max(1, req.maxItems || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
		const maxBytes = Math.min(Math.max(1024, req.maxBytes || DEFAULT_MAX_PAGE_BYTES), DEFAULT_MAX_PAGE_BYTES);
		const items: HistoryItem[] = [];
		let usedBytes = 0;
		let steps = 0;
		let skippedHidden = 0;
		let budgetExhausted = false;
		let cursorIdx = decoded.idx;
		let firstIncludedIdx: number | undefined;

		while (cursorIdx < sequence.length && items.length < maxItems) {
			if (steps >= this.maxWalkSteps) {
				budgetExhausted = true;
				break;
			}
			steps++;
			const meta = sequence[cursorIdx]!;
			if (!this.isVisibleInView(meta, cursorIdx, req.snapshot.viewKind)) {
				skippedHidden++;
				cursorIdx++;
				continue;
			}
			const { item, itemBytes } = this.materializeItem(meta);
			if (items.length > 0 && usedBytes + itemBytes > maxBytes) break;
			items.push(item);
			usedBytes += itemBytes;
			firstIncludedIdx ??= cursorIdx;
			cursorIdx++;
			if (usedBytes >= maxBytes) break;
		}

		const hasMoreNewer = cursorIdx < sequence.length;
		const olderIdx = (firstIncludedIdx ?? decoded.idx) - 1;
		const hasMoreOlder = olderIdx >= 0;
		const olderCursor = hasMoreOlder
			? encodeCursor({
					s: req.snapshot.sessionId,
					g: req.snapshot.storeGeneration,
					e: req.snapshot.branchViewEpoch,
					p: req.snapshot.projectionRev,
					v: req.snapshot.viewKind,
					l: req.snapshot.snapshotLeafId,
					anchorId: sequence[olderIdx]!.id,
					idx: olderIdx,
				})
			: undefined;
		const newerCursor = hasMoreNewer
			? encodeCursor({
					s: req.snapshot.sessionId,
					g: req.snapshot.storeGeneration,
					e: req.snapshot.branchViewEpoch,
					p: req.snapshot.projectionRev,
					v: req.snapshot.viewKind,
					l: req.snapshot.snapshotLeafId,
					anchorId: sequence[cursorIdx]!.id,
					idx: cursorIdx,
				})
			: undefined;

		return {
			snapshot: req.snapshot,
			items,
			...(olderCursor ? { olderCursor } : {}),
			...(newerCursor ? { newerCursor } : {}),
			hasMoreOlder,
			hasMoreNewer,
			highWaterSeq: this.getHighWaterSeq(),
			activeRunIds: this.getActiveRunIds(),
			skippedHidden,
			budgetExhausted,
			stale: false,
			viewportGeneration,
		};
	}

	readBodyPart(req: BodyPartRequestPayload): BodyPartResultPayload {
		if (!this.isSnapshotValid(req.snapshot)) {
			throw new Error("SnapshotKey is stale; re-open history view before reading body parts");
		}
		const maxBytes = Math.min(Math.max(4, Math.floor(req.maxBytes || DEFAULT_MAX_PAGE_BYTES)), DEFAULT_MAX_PAGE_BYTES);
		const byteOffset = Math.max(0, Math.floor(req.byteOffset));
		const rawBytes = this.source.getRawLineByteLength?.(req.entryId);

		// Oversized cold entry with raw file slice support: avoid full JSON.parse of multi-MB line.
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

	readTreeChildren(req: TreeChildrenRequestPayload): TreeChildrenResultPayload {
		if (!this.isSnapshotValid(req.snapshot)) {
			throw new Error("SnapshotKey is stale; re-open tree view");
		}
		const all = this.source.getEntriesMetadata();
		const childCounts = new Map<string, number>();
		const matching: HistoryEntryMetadata[] = [];
		const targetParent = req.parentId ?? null;
		for (const entry of all) {
			if (entry.parentId !== null) {
				childCounts.set(entry.parentId, (childCounts.get(entry.parentId) ?? 0) + 1);
			}
			if (entry.parentId === targetParent) matching.push(entry);
		}
		const startOffset = req.cursor ? Math.max(0, Number(req.cursor) || 0) : 0;
		const limit = Math.min(Math.max(1, req.maxItems || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
		const slice = matching.slice(startOffset, startOffset + limit);
		const items: TreeChildItem[] = slice.map((meta) => ({
			entryId: meta.id,
			parentId: meta.parentId,
			entryType: meta.type,
			...(meta.message?.role ? { role: meta.message.role } : {}),
			timestamp: meta.timestamp,
			...(this.source.getLabel?.(meta.id) ? { label: this.source.getLabel(meta.id) } : {}),
			childCount: childCounts.get(meta.id) ?? 0,
		}));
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
