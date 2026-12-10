import { chmodSync, existsSync, mkdirSync, unlinkSync } from "node:fs";
import net, { type Server, type Socket } from "node:net";
import path from "node:path";
import type { Duplex, Readable } from "node:stream";
import {
	BINARY_BLOB_KIND,
	BINARY_FRAME_SENTINEL,
	BINARY_HEADER_BYTES,
	type BinaryFrame,
	type BlockDeltaPayload,
	DEFAULT_CONTROL_CREDIT_BYTES,
	DEFAULT_DATA_CREDIT_BYTES,
	DEFAULT_MAX_BINARY_FRAME_BYTES,
	DEFAULT_MAX_JSON_LINE_BYTES,
	type Lane,
	PROTOCOL_MAJOR,
	type ResetRequiredPayload,
	type SnapshotKey,
	type WireEnvelope,
	type WireFrame,
	isWireEnvelope,
} from "./protocol-types.ts";

const MULTIPLEX_BINARY_PREFIX_BYTES = 1 + BINARY_HEADER_BYTES;
const BINARY_BLOCK_DELTA_HEADER_BYTES = 23;
const BINARY_BLOCK_KIND_TEXT = 0;
const BINARY_BLOCK_KIND_THINKING = 1;
const BINARY_BLOCK_KIND_CUSTOM = 255;
const DEFAULT_BINARY_DELTA_COALESCE_MS = 16;
const DEFAULT_BINARY_DELTA_MAX_BYTES = 32 * 1024;
const UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });

export type WireFrameErrorCode =
	| "LINE_TOO_LARGE"
	| "BINARY_TOO_LARGE"
	| "CR_NOT_ALLOWED"
	| "EMPTY_LINE"
	| "INVALID_UTF8"
	| "INVALID_JSON"
	| "UNEXPECTED_LEADING_BYTE"
	| "TRUNCATED_BINARY";

export class WireFrameError extends Error {
	readonly code: WireFrameErrorCode;
	constructor(code: WireFrameErrorCode, message: string) {
		super(message);
		this.name = "WireFrameError";
		this.code = code;
	}
}

const STR_IS_WELL_FORMED = (String.prototype as unknown as { isWellFormed?: (this: string) => boolean }).isWellFormed;
const STR_TO_WELL_FORMED = (String.prototype as unknown as { toWellFormed?: (this: string) => string }).toWellFormed;
const SURROGATE_RE = /[\uD800-\uDFFF]/;

/** Replaces unpaired UTF-16 surrogates with U+FFFD so Rust UTF-8 decoding never fails. */
export function toWellFormedUtf8(text: string): string {
	if (typeof STR_IS_WELL_FORMED === "function") {
		if (STR_IS_WELL_FORMED.call(text)) return text;
		return typeof STR_TO_WELL_FORMED === "function"
			? STR_TO_WELL_FORMED.call(text)
			: Buffer.from(text, "utf8").toString("utf8");
	}
	if (!SURROGATE_RE.test(text)) return text;
	return typeof STR_TO_WELL_FORMED === "function"
		? STR_TO_WELL_FORMED.call(text)
		: Buffer.from(text, "utf8").toString("utf8");
}

export function sanitizeJsonValue(value: unknown): unknown {
	if (typeof value === "string") return toWellFormedUtf8(value);
	if (Array.isArray(value)) {
		let cloned: unknown[] | undefined;
		for (let i = 0; i < value.length; i++) {
			const item = value[i];
			const safe = sanitizeJsonValue(item);
			if (cloned !== undefined) {
				cloned.push(safe);
			} else if (!Object.is(safe, item)) {
				cloned = value.slice(0, i);
				cloned.push(safe);
			}
		}
		return cloned ?? value;
	}
	if (value && typeof value === "object") {
		const rec = value as Record<string, unknown>;
		let cloned: Record<string, unknown> | undefined;
		for (const key in rec) {
			if (!Object.hasOwn(rec, key)) continue;
			const item = rec[key];
			const safeKey = toWellFormedUtf8(key);
			const safeItem = item === undefined ? undefined : sanitizeJsonValue(item);
			if (cloned !== undefined) {
				if (safeItem !== undefined) cloned[safeKey] = safeItem;
			} else if (safeKey !== key || !Object.is(safeItem, item)) {
				cloned = {};
				for (const prevKey in rec) {
					if (prevKey === key) break;
					if (!Object.hasOwn(rec, prevKey)) continue;
					const prevVal = rec[prevKey];
					if (prevVal !== undefined) cloned[prevKey] = prevVal;
				}
				if (safeItem !== undefined) cloned[safeKey] = safeItem;
			}
		}
		return cloned ?? value;
	}
	return value;
}

export function encodeJsonLine(
	envelope: WireEnvelope,
	maxLineBytes: number = DEFAULT_MAX_JSON_LINE_BYTES,
): Buffer {
	const body = Buffer.from(JSON.stringify(sanitizeJsonValue(envelope)), "utf8");
	if (body.length > maxLineBytes) {
		throw new WireFrameError("LINE_TOO_LARGE", `JSONL frame exceeds limit (${body.length} > ${maxLineBytes})`);
	}
	const out = Buffer.allocUnsafe(body.length + 1);
	body.copy(out, 0);
	out[body.length] = 0x0a;
	return out;
}

export function decodeJsonLine(
	raw: Uint8Array,
	maxLineBytes: number = DEFAULT_MAX_JSON_LINE_BYTES,
): WireEnvelope {
	const end = raw.length > 0 && raw[raw.length - 1] === 0x0a ? raw.length - 1 : raw.length;
	if (end > maxLineBytes) {
		throw new WireFrameError("LINE_TOO_LARGE", `JSONL frame exceeds limit (${end} > ${maxLineBytes})`);
	}
	if (end === 0) throw new WireFrameError("EMPTY_LINE", "empty JSONL frame");
	if (raw[end - 1] === 0x0d) {
		throw new WireFrameError("CR_NOT_ALLOWED", "strict-LF JSONL rejects CR (\\r)");
	}
	let text: string;
	try {
		text = UTF8_DECODER.decode(raw.subarray(0, end));
	} catch (error) {
		throw new WireFrameError("INVALID_UTF8", error instanceof Error ? error.message : String(error));
	}
	let parsed: unknown;
	try {
		parsed = JSON.parse(text);
	} catch (error) {
		throw new WireFrameError("INVALID_JSON", error instanceof Error ? error.message : String(error));
	}
	if (!isWireEnvelope(parsed)) {
		throw new WireFrameError("INVALID_JSON", "JSON frame does not match WireEnvelope shape");
	}
	return parsed;
}

export function encodeBinaryFrame(
	frame: BinaryFrame,
	maxBinaryBytes: number = DEFAULT_MAX_BINARY_FRAME_BYTES,
): Buffer {
	const len = frame.payload.byteLength;
	if (len > maxBinaryBytes || len > 0xffffffff) {
		throw new WireFrameError("BINARY_TOO_LARGE", `binary frame exceeds limit (${len} > ${maxBinaryBytes})`);
	}
	const out = Buffer.allocUnsafe(BINARY_HEADER_BYTES + len);
	out.writeUInt32LE(len, 0);
	out[4] = frame.kind & 0xff;
	Buffer.from(frame.payload.buffer, frame.payload.byteOffset, len).copy(out, BINARY_HEADER_BYTES);
	return out;
}

export function decodeBinaryFrame(
	raw: Uint8Array,
	maxBinaryBytes: number = DEFAULT_MAX_BINARY_FRAME_BYTES,
): { frame: BinaryFrame; consumed: number } {
	if (raw.byteLength < BINARY_HEADER_BYTES) {
		throw new WireFrameError("TRUNCATED_BINARY", "truncated binary frame header");
	}
	const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
	const declared = view.getUint32(0, true);
	if (declared > maxBinaryBytes) {
		throw new WireFrameError("BINARY_TOO_LARGE", `binary frame exceeds limit (${declared} > ${maxBinaryBytes})`);
	}
	const total = BINARY_HEADER_BYTES + declared;
	if (raw.byteLength < total) {
		throw new WireFrameError("TRUNCATED_BINARY", "truncated binary frame payload");
	}
	const kind = raw[4]!;
	const payload = Buffer.from(raw.subarray(BINARY_HEADER_BYTES, total));
	return { frame: { kind, payload }, consumed: total };
}

export function encodeWireFrame(
	frame: WireFrame,
	maxLineBytes: number = DEFAULT_MAX_JSON_LINE_BYTES,
	maxBinaryBytes: number = DEFAULT_MAX_BINARY_FRAME_BYTES,
): Buffer {
	if (frame.kind === "json") return encodeJsonLine(frame.envelope, maxLineBytes);
	const encoded = encodeBinaryFrame(frame.frame, maxBinaryBytes);
	const out = Buffer.allocUnsafe(1 + encoded.length);
	out[0] = BINARY_FRAME_SENTINEL;
	encoded.copy(out, 1);
	return out;
}

export function encodeBinaryBlockDeltaWireFrame(
	seq: number,
	payload: BlockDeltaPayload,
	maxBinaryBytes: number = DEFAULT_MAX_BINARY_FRAME_BYTES,
): Buffer {
	const safeRunId = toWellFormedUtf8(payload.runId);
	const safeLiveId = toWellFormedUtf8(payload.liveId);
	const safePartId = toWellFormedUtf8(payload.partId);
	const safeDelta = toWellFormedUtf8(payload.delta);
	const blockKindCode =
		payload.blockKind === "text"
			? BINARY_BLOCK_KIND_TEXT
			: payload.blockKind === "thinking"
				? BINARY_BLOCK_KIND_THINKING
				: BINARY_BLOCK_KIND_CUSTOM;
	const safeCustomKind = blockKindCode === BINARY_BLOCK_KIND_CUSTOM ? toWellFormedUtf8(payload.blockKind) : "";

	const runIdBytes = Buffer.byteLength(safeRunId, "utf8");
	const liveIdBytes = Buffer.byteLength(safeLiveId, "utf8");
	const partIdBytes = Buffer.byteLength(safePartId, "utf8");
	const customKindBytes = blockKindCode === BINARY_BLOCK_KIND_CUSTOM ? Buffer.byteLength(safeCustomKind, "utf8") : 0;
	const deltaBytes = Buffer.byteLength(safeDelta, "utf8");

	if (runIdBytes > 0xffff || liveIdBytes > 0xffff || partIdBytes > 0xffff || customKindBytes > 0xffff) {
		throw new WireFrameError("BINARY_TOO_LARGE", "binary block.delta metadata exceeds u16 field limit");
	}

	const payloadLen =
		BINARY_BLOCK_DELTA_HEADER_BYTES +
		runIdBytes +
		liveIdBytes +
		partIdBytes +
		(blockKindCode === BINARY_BLOCK_KIND_CUSTOM ? 2 + customKindBytes : 0) +
		deltaBytes;
	if (payloadLen > maxBinaryBytes || payloadLen > 0xffffffff) {
		throw new WireFrameError("BINARY_TOO_LARGE", `binary frame exceeds limit (${payloadLen} > ${maxBinaryBytes})`);
	}

	const out = Buffer.allocUnsafe(MULTIPLEX_BINARY_PREFIX_BYTES + payloadLen);
	out[0] = BINARY_FRAME_SENTINEL;
	out.writeUInt32LE(payloadLen, 1);
	out[5] = BINARY_BLOB_KIND.BLOCK_DELTA;
	out.writeBigUInt64LE(BigInt(Math.max(0, Math.floor(seq))), 6);
	out.writeBigUInt64LE(BigInt(Math.max(0, Math.floor(payload.offset))), 14);
	out[22] = blockKindCode;
	out.writeUInt16LE(runIdBytes, 23);
	out.writeUInt16LE(liveIdBytes, 25);
	out.writeUInt16LE(partIdBytes, 27);

	let pos = 29;
	if (runIdBytes > 0) pos += out.write(safeRunId, pos, runIdBytes, "utf8");
	if (liveIdBytes > 0) pos += out.write(safeLiveId, pos, liveIdBytes, "utf8");
	if (partIdBytes > 0) pos += out.write(safePartId, pos, partIdBytes, "utf8");
	if (blockKindCode === BINARY_BLOCK_KIND_CUSTOM) {
		out.writeUInt16LE(customKindBytes, pos);
		pos += 2;
		if (customKindBytes > 0) pos += out.write(safeCustomKind, pos, customKindBytes, "utf8");
	}
	if (deltaBytes > 0) out.write(safeDelta, pos, deltaBytes, "utf8");
	return out;
}

export function decodeBinaryBlockDeltaPayload(raw: Uint8Array): { seq: number; payload: BlockDeltaPayload } {
	if (raw.byteLength < BINARY_BLOCK_DELTA_HEADER_BYTES) {
		throw new WireFrameError("TRUNCATED_BINARY", "truncated binary block.delta header");
	}
	const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
	const seq = Number(view.getBigUint64(0, true));
	const offset = Number(view.getBigUint64(8, true));
	const blockKindCode = raw[16]!;
	const runIdLen = view.getUint16(17, true);
	const liveIdLen = view.getUint16(19, true);
	const partIdLen = view.getUint16(21, true);
	let pos = BINARY_BLOCK_DELTA_HEADER_BYTES;
	if (pos + runIdLen + liveIdLen + partIdLen > raw.byteLength) {
		throw new WireFrameError("TRUNCATED_BINARY", "truncated binary block.delta metadata");
	}
	let runId: string;
	let liveId: string;
	let partId: string;
	let blockKind: string;
	let delta: string;
	try {
		runId = UTF8_DECODER.decode(raw.subarray(pos, pos + runIdLen));
		pos += runIdLen;
		liveId = UTF8_DECODER.decode(raw.subarray(pos, pos + liveIdLen));
		pos += liveIdLen;
		partId = UTF8_DECODER.decode(raw.subarray(pos, pos + partIdLen));
		pos += partIdLen;
		if (blockKindCode === BINARY_BLOCK_KIND_TEXT) {
			blockKind = "text";
		} else if (blockKindCode === BINARY_BLOCK_KIND_THINKING) {
			blockKind = "thinking";
		} else if (blockKindCode === BINARY_BLOCK_KIND_CUSTOM) {
			if (pos + 2 > raw.byteLength) {
				throw new WireFrameError("TRUNCATED_BINARY", "truncated custom blockKind length");
			}
			const kindLen = view.getUint16(pos, true);
			pos += 2;
			if (pos + kindLen > raw.byteLength) {
				throw new WireFrameError("TRUNCATED_BINARY", "truncated custom blockKind");
			}
			blockKind = UTF8_DECODER.decode(raw.subarray(pos, pos + kindLen));
			pos += kindLen;
		} else {
			throw new WireFrameError("INVALID_JSON", `unknown binary blockKind code ${blockKindCode}`);
		}
		delta = UTF8_DECODER.decode(raw.subarray(pos));
	} catch (error) {
		if (error instanceof WireFrameError) throw error;
		throw new WireFrameError("INVALID_UTF8", error instanceof Error ? error.message : String(error));
	}
	return { seq, payload: { runId, liveId, partId, blockKind, offset, delta } };
}

export class WireStreamDecoder {
	private readonly maxLineBytes: number;
	private readonly maxBinaryBytes: number;
	private chunks: Buffer[] = [];
	private totalBytes = 0;
	private binaryTotal = 0;

	constructor(
		maxLineBytes: number = DEFAULT_MAX_JSON_LINE_BYTES,
		maxBinaryBytes: number = DEFAULT_MAX_BINARY_FRAME_BYTES,
	) {
		this.maxLineBytes = maxLineBytes;
		this.maxBinaryBytes = maxBinaryBytes;
	}

	get bufferedBytes(): number {
		return this.totalBytes;
	}

	private resetBuffer(): void {
		this.chunks.length = 0;
		this.totalBytes = 0;
		this.binaryTotal = 0;
	}

	private consumeJsonChunk(remaining: Buffer, frames: WireFrame[]): number {
		const nl = remaining.indexOf(0x0a);
		if (nl !== -1) {
			const totalLen = this.totalBytes + nl;
			if (totalLen > this.maxLineBytes) {
				this.resetBuffer();
				throw new WireFrameError("LINE_TOO_LARGE", `JSONL line exceeds limit (${totalLen} > ${this.maxLineBytes})`);
			}
			let line: Buffer;
			if (this.totalBytes === 0) {
				line = remaining.subarray(0, nl);
			} else {
				if (nl > 0) this.chunks.push(remaining.subarray(0, nl));
				line = Buffer.concat(this.chunks, totalLen);
				this.resetBuffer();
			}
			frames.push({ kind: "json", envelope: decodeJsonLine(line, this.maxLineBytes) });
			return nl + 1;
		}
		const nextLen = this.totalBytes + remaining.length;
		if (nextLen > this.maxLineBytes) {
			this.resetBuffer();
			throw new WireFrameError("LINE_TOO_LARGE", `JSONL line exceeds limit (${nextLen} > ${this.maxLineBytes})`);
		}
		if (remaining.length > 0) {
			this.chunks.push(Buffer.from(remaining));
			this.totalBytes = nextLen;
		}
		return remaining.length;
	}

	push(chunk: Uint8Array): WireFrame[] {
		const input = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
		const frames: WireFrame[] = [];
		let cursor = 0;

		while (cursor < input.length) {
			const remaining = input.subarray(cursor);
			if (this.totalBytes === 0) {
				const lead = remaining[0]!;
				if (lead === BINARY_FRAME_SENTINEL) {
					if (remaining.length >= MULTIPLEX_BINARY_PREFIX_BYTES) {
						const declared = remaining.readUInt32LE(1);
						if (declared > this.maxBinaryBytes) {
							throw new WireFrameError(
								"BINARY_TOO_LARGE",
								`binary frame exceeds limit (${declared} > ${this.maxBinaryBytes})`,
							);
						}
						const total = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
						if (remaining.length >= total) {
							const kind = remaining[5]!;
							const payload = Buffer.from(remaining.subarray(MULTIPLEX_BINARY_PREFIX_BYTES, total));
							frames.push({ kind: "binary", frame: { kind, payload } });
							cursor += total;
							continue;
						}
					}
					const take = Math.min(remaining.length, MULTIPLEX_BINARY_PREFIX_BYTES);
					this.chunks.push(Buffer.from(remaining.subarray(0, take)));
					this.totalBytes = take;
					cursor += take;
				} else if (lead === 0x7b) {
					cursor += this.consumeJsonChunk(remaining, frames);
					continue;
				} else {
					throw new WireFrameError("UNEXPECTED_LEADING_BYTE", `unexpected leading wire byte 0x${lead.toString(16)}`);
				}
			} else if (this.chunks[0]![0] === BINARY_FRAME_SENTINEL) {
				if (this.totalBytes < MULTIPLEX_BINARY_PREFIX_BYTES) {
					const headerNeed = MULTIPLEX_BINARY_PREFIX_BYTES - this.totalBytes;
					const take = Math.min(remaining.length, headerNeed);
					this.chunks.push(Buffer.from(remaining.subarray(0, take)));
					this.totalBytes += take;
					cursor += take;
				}
				if (this.totalBytes >= MULTIPLEX_BINARY_PREFIX_BYTES && this.binaryTotal === 0) {
					const hdr = this.chunks.length === 1 ? this.chunks[0]! : Buffer.concat(this.chunks, this.totalBytes);
					if (this.chunks.length > 1) this.chunks = [hdr];
					const declared = hdr.readUInt32LE(1);
					if (declared > this.maxBinaryBytes) {
						this.resetBuffer();
						throw new WireFrameError(
							"BINARY_TOO_LARGE",
							`binary frame exceeds limit (${declared} > ${this.maxBinaryBytes})`,
						);
					}
					this.binaryTotal = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
				}
				if (this.binaryTotal > 0 && this.totalBytes < this.binaryTotal && cursor < input.length) {
					const rest = input.subarray(cursor);
					const bodyNeed = this.binaryTotal - this.totalBytes;
					const take = Math.min(rest.length, bodyNeed);
					this.chunks.push(Buffer.from(rest.subarray(0, take)));
					this.totalBytes += take;
					cursor += take;
				}
			} else {
				cursor += this.consumeJsonChunk(remaining, frames);
				continue;
			}

			if (this.binaryTotal > 0 && this.totalBytes >= this.binaryTotal) {
				const full = this.chunks.length === 1 ? this.chunks[0]! : Buffer.concat(this.chunks, this.totalBytes);
				const kind = full[5]!;
				const payload = Buffer.from(full.subarray(MULTIPLEX_BINARY_PREFIX_BYTES, this.binaryTotal));
				this.resetBuffer();
				frames.push({ kind: "binary", frame: { kind, payload } });
			}
		}

		return frames;
	}
}

interface DeltaByteStats {
	jsonBytes: number;
	utf8Bytes: number;
	endsWithHighSurrogate: boolean;
}

function measureDeltaBytes(text: string): DeltaByteStats {
	const len = text.length;
	let i = 0;
	while (i < len) {
		const c = text.charCodeAt(i);
		if (c < 0x20 || c > 0x7f || c === 0x22 || c === 0x5c) break;
		i++;
	}
	if (i === len) {
		return { jsonBytes: len, utf8Bytes: len, endsWithHighSurrogate: false };
	}
	let jsonBytes = i;
	let utf8Bytes = i;
	for (; i < len; i++) {
		const c = text.charCodeAt(i);
		if (c >= 0x20 && c <= 0x7f && c !== 0x22 && c !== 0x5c) {
			jsonBytes += 1;
			utf8Bytes += 1;
		} else if (c < 0x20) {
			utf8Bytes += 1;
			jsonBytes += c === 0x08 || c === 0x09 || c === 0x0a || c === 0x0c || c === 0x0d ? 2 : 6;
		} else if (c === 0x22 || c === 0x5c) {
			utf8Bytes += 1;
			jsonBytes += 2;
		} else if (c <= 0x7ff) {
			utf8Bytes += 2;
			jsonBytes += 2;
		} else if (c >= 0xd800 && c <= 0xdbff) {
			if (i + 1 < len) {
				const next = text.charCodeAt(i + 1);
				if (next >= 0xdc00 && next <= 0xdfff) {
					utf8Bytes += 4;
					jsonBytes += 4;
					i++;
					continue;
				}
			}
			utf8Bytes += 3;
			jsonBytes += 3;
		} else {
			utf8Bytes += 3;
			jsonBytes += 3;
		}
	}
	const lastCode = len > 0 ? text.charCodeAt(len - 1) : 0;
	const endsWithHighSurrogate = lastCode >= 0xd800 && lastCode <= 0xdbff;
	return { jsonBytes, utf8Bytes, endsWithHighSurrogate };
}

function jsonIntBytes(n: number): number {
	if (Number.isInteger(n) && n >= 0) {
		if (n < 10) return 1;
		if (n < 100) return 2;
		if (n < 1000) return 3;
		if (n < 10000) return 4;
		if (n < 100000) return 5;
		if (n < 1000000) return 6;
	}
	return String(n).length;
}

function hasOnlyStandardEnvelopeKeys(env: WireEnvelope): boolean {
	for (const k in env) {
		if (k !== "v" && k !== "lane" && k !== "seq" && k !== "id" && k !== "type" && k !== "payload") {
			return false;
		}
	}
	return true;
}

function computeBlockDeltaShellBytes(envelope: WireEnvelope, payload: BlockDeltaPayload): number {
	const shell: WireEnvelope = {
		...envelope,
		payload: { ...payload, delta: "" },
	};
	return Buffer.byteLength(JSON.stringify(sanitizeJsonValue(shell)), "utf8");
}

interface QueuedWireItem {
	kind: "json" | "binary";
	envelope?: WireEnvelope;
	binaryFrame?: BinaryFrame;
	encoded: Buffer;
}

interface PendingWireItem {
	kind: "json" | "binary";
	envelope?: WireEnvelope;
	binaryFrame?: BinaryFrame;
	encoded?: Buffer;
	byteLength: number;
	seq?: number;
	deltaParts?: string[];
	deltaUtf8Bytes?: number;
	deltaJsonBytes?: number;
	shellBytes?: number;
	endsWithHighSurrogate?: boolean;
	standardTopKeys?: boolean;
}

export interface DualLaneOptions {
	controlCreditBytes?: number;
	dataCreditBytes?: number;
	maxDataQueueBytes?: number;
	maxLineBytes?: number;
	maxBinaryBytes?: number;
}

/**
 * Dual-lane outbound scheduler.
 * - Control lane always preempts data lane and keeps its own credit budget.
 * - Adjacent contiguous `block.delta` frames coalesce when merged line stays within `maxLineBytes`.
 * - Binary frames queue on the data lane so they respect backpressure and never preempt control.
 * - Overflowing data lane latches `dataInReset` and emits `reset_required` on control lane.
 */
export class DualLaneScheduler {
	private controlCredit: number;
	private maxControlCreditWindow: number;
	private dataCredit: number;
	private maxDataCreditWindow: number;
	private readonly maxDataQueueBytes: number;
	private readonly maxLineBytes: number;
	private readonly maxBinaryBytes: number;
	private readonly controlQueue: PendingWireItem[] = [];
	private readonly dataQueue: PendingWireItem[] = [];
	private dataQueuedBytes = 0;
	private dataInReset = false;
	private resetDroppedSeq: number | undefined;
	private pendingReset: ResetRequiredPayload | undefined;

	constructor(options: DualLaneOptions = {}) {
		this.controlCredit = options.controlCreditBytes ?? DEFAULT_CONTROL_CREDIT_BYTES;
		this.maxControlCreditWindow = this.controlCredit;
		this.dataCredit = options.dataCreditBytes ?? DEFAULT_DATA_CREDIT_BYTES;
		this.maxDataCreditWindow = this.dataCredit;
		this.maxDataQueueBytes = options.maxDataQueueBytes ?? DEFAULT_DATA_CREDIT_BYTES * 2;
		this.maxLineBytes = options.maxLineBytes ?? DEFAULT_MAX_JSON_LINE_BYTES;
		this.maxBinaryBytes = options.maxBinaryBytes ?? DEFAULT_MAX_BINARY_FRAME_BYTES;
	}

	grantCredit(lane: Lane, bytes: number): void {
		if (!Number.isFinite(bytes) || bytes <= 0) return;
		const inc = Math.floor(bytes);
		const addCapped = (cur: number, max: number): [number, number] =>
			max > 0 ? [Math.min(max, cur + inc), max] : [cur + inc, cur + inc];
		if (lane === "control") {
			[this.controlCredit, this.maxControlCreditWindow] = addCapped(this.controlCredit, this.maxControlCreditWindow);
		} else if (lane === "data") {
			[this.dataCredit, this.maxDataCreditWindow] = addCapped(this.dataCredit, this.maxDataCreditWindow);
		}
	}

	availableCredit(lane: Lane): number {
		if (lane === "control") return this.controlCredit;
		if (lane === "data") return this.dataCredit;
		return 0;
	}

	clearDataReset(): void {
		this.dataInReset = false;
		this.resetDroppedSeq = undefined;
		this.pendingReset = undefined;
	}

	clearQueuedData(): void {
		this.dataQueue.length = 0;
		this.dataQueuedBytes = 0;
	}

	ackDataReset(throughSeq: number): boolean {
		if (!this.dataInReset) return false;
		if (this.resetDroppedSeq !== undefined && throughSeq < this.resetDroppedSeq) return false;
		this.clearDataReset();
		return true;
	}

	get isDataInReset(): boolean {
		return this.dataInReset;
	}

	get lastResetDroppedSeq(): number | undefined {
		return this.resetDroppedSeq;
	}

	private triggerDataReset(droppedThroughSeq: number | undefined, latestSnapshot?: SnapshotKey): "reset_triggered" {
		this.dataQueue.length = 0;
		this.dataQueuedBytes = 0;
		if (!this.dataInReset) {
			this.dataInReset = true;
			this.resetDroppedSeq = droppedThroughSeq;
			this.pendingReset = {
				lane: "data",
				reason: "slow_consumer",
				...(latestSnapshot ? { latestSnapshot } : {}),
				...(droppedThroughSeq !== undefined ? { droppedThroughSeq } : {}),
			};
		}
		return "reset_triggered";
	}

	enqueue(envelope: WireEnvelope, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
		if (envelope.lane === "control") {
			const encoded = encodeJsonLine(envelope, this.maxLineBytes);
			this.controlQueue.push({ kind: "json", envelope, encoded, byteLength: encoded.length });
			return "enqueued";
		}

		if (envelope.type === "block.delta") {
			const next = envelope.payload as BlockDeltaPayload;
			const nextStats = measureDeltaBytes(next.delta);

			if (!this.dataInReset && this.dataQueue.length > 0) {
				const last = this.dataQueue[this.dataQueue.length - 1]!;
				if (last.kind === "json" && last.envelope?.type === "block.delta" && last.deltaParts !== undefined) {
					const prev = last.envelope.payload as BlockDeltaPayload;
					const expectedOffset = prev.offset + last.deltaUtf8Bytes!;
					if (
						prev.runId === next.runId &&
						prev.liveId === next.liveId &&
						prev.partId === next.partId &&
						prev.blockKind === next.blockKind &&
						next.offset === expectedOffset
					) {
						const lastEnv = last.envelope;
						const nextTopStandard = hasOnlyStandardEnvelopeKeys(envelope);
						const sameShape =
							last.standardTopKeys === true &&
							nextTopStandard &&
							envelope.v === lastEnv.v &&
							envelope.lane === lastEnv.lane &&
							envelope.type === lastEnv.type &&
							envelope.id === lastEnv.id &&
							typeof envelope.seq === "number" &&
							typeof lastEnv.seq === "number";
						const newShellBytes = sameShape
							? last.shellBytes! + jsonIntBytes(envelope.seq!) - jsonIntBytes(lastEnv.seq!)
							: computeBlockDeltaShellBytes(envelope, prev);
						const pairFix =
							last.endsWithHighSurrogate === true &&
							next.delta.length > 0 &&
							next.delta.charCodeAt(0) >= 0xdc00 &&
							next.delta.charCodeAt(0) <= 0xdfff
								? -2
								: 0;
						const mergedDeltaJsonBytes = last.deltaJsonBytes! + nextStats.jsonBytes + pairFix;
						const mergedBodyBytes = newShellBytes + mergedDeltaJsonBytes;
						const mergedLineBytes = mergedBodyBytes + 1;
						const maxCoalescedBytes =
							this.maxDataCreditWindow > 0 ? Math.min(this.maxLineBytes, this.maxDataCreditWindow) : this.maxLineBytes;
						if (
							mergedBodyBytes <= maxCoalescedBytes &&
							(this.maxDataCreditWindow === 0 || mergedLineBytes <= this.maxDataCreditWindow)
						) {
							const nextBytes = this.dataQueuedBytes - last.byteLength + mergedLineBytes;
							if (nextBytes <= this.maxDataQueueBytes) {
								this.dataQueuedBytes = nextBytes;
								last.byteLength = mergedLineBytes;
								last.shellBytes = newShellBytes;
								last.deltaJsonBytes = mergedDeltaJsonBytes;
								last.deltaUtf8Bytes = last.deltaUtf8Bytes! + nextStats.utf8Bytes + pairFix;
								last.deltaParts.push(next.delta);
								if (next.delta.length > 0) {
									last.endsWithHighSurrogate = nextStats.endsWithHighSurrogate;
								}
								last.standardTopKeys = nextTopStandard;
								last.envelope = { ...envelope, payload: prev };
								return "enqueued";
							}
						}
					}
				}
			}

			const shellBytes = computeBlockDeltaShellBytes(envelope, next);
			const bodyBytes = shellBytes + nextStats.jsonBytes;
			if (bodyBytes > this.maxLineBytes) {
				throw new WireFrameError("LINE_TOO_LARGE", `JSONL frame exceeds limit (${bodyBytes} > ${this.maxLineBytes})`);
			}
			const lineBytes = bodyBytes + 1;
			if (
				this.dataInReset ||
				(this.maxDataCreditWindow > 0 && lineBytes > this.maxDataCreditWindow) ||
				this.dataQueuedBytes + lineBytes > this.maxDataQueueBytes
			) {
				const droppedThroughSeq = envelope.seq ?? this.dataQueue[this.dataQueue.length - 1]?.envelope?.seq;
				return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
			}

			this.dataQueuedBytes += lineBytes;
			this.dataQueue.push({
				kind: "json",
				envelope,
				byteLength: lineBytes,
				deltaParts: [next.delta],
				deltaUtf8Bytes: nextStats.utf8Bytes,
				deltaJsonBytes: nextStats.jsonBytes,
				shellBytes,
				endsWithHighSurrogate: nextStats.endsWithHighSurrogate,
				standardTopKeys: hasOnlyStandardEnvelopeKeys(envelope),
			});
			return "enqueued";
		}

		const encoded = encodeJsonLine(envelope, this.maxLineBytes);
		if (
			this.dataInReset ||
			(this.maxDataCreditWindow > 0 && encoded.length > this.maxDataCreditWindow) ||
			this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes
		) {
			const droppedThroughSeq = envelope.seq ?? this.dataQueue[this.dataQueue.length - 1]?.envelope?.seq;
			return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
		}

		this.dataQueuedBytes += encoded.length;
		this.dataQueue.push({ kind: "json", envelope, encoded, byteLength: encoded.length });
		return "enqueued";
	}

	enqueueBinary(frame: BinaryFrame, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
		const encoded = encodeWireFrame({ kind: "binary", frame }, this.maxLineBytes, this.maxBinaryBytes);
		if (
			this.dataInReset ||
			(this.maxDataCreditWindow > 0 && encoded.length > this.maxDataCreditWindow) ||
			this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes
		) {
			const lastItem = this.dataQueue[this.dataQueue.length - 1];
			const droppedThroughSeq = lastItem?.seq ?? lastItem?.envelope?.seq;
			return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
		}
		this.dataQueuedBytes += encoded.length;
		this.dataQueue.push({ kind: "binary", binaryFrame: frame, encoded, byteLength: encoded.length });
		return "enqueued";
	}

	enqueuePreEncodedBinary(
		encoded: Buffer,
		seq?: number,
		latestSnapshot?: SnapshotKey,
	): "enqueued" | "reset_triggered" {
		if (
			this.dataInReset ||
			(this.maxDataCreditWindow > 0 && encoded.length > this.maxDataCreditWindow) ||
			this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes
		) {
			const lastItem = this.dataQueue[this.dataQueue.length - 1];
			const droppedThroughSeq = seq ?? lastItem?.seq ?? lastItem?.envelope?.seq;
			return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
		}
		this.dataQueuedBytes += encoded.length;
		this.dataQueue.push({ kind: "binary", encoded, byteLength: encoded.length, seq });
		return "enqueued";
	}

	private canSendWithCredit(byteLength: number, credit: number, maxWindow: number, allowOversized: boolean): boolean {
		if (credit >= byteLength) return true;
		if (credit <= 0) return false;
		if (allowOversized && byteLength > maxWindow) return true;
		return byteLength <= maxWindow && credit + 64 * 1024 > maxWindow;
	}

	popNext(): QueuedWireItem | undefined {
		const ctrl = this.controlQueue[0];
		if (ctrl && this.canSendWithCredit(ctrl.byteLength, this.controlCredit, this.maxControlCreditWindow, true)) {
			this.controlQueue.shift();
			this.controlCredit -= ctrl.byteLength;
			return { kind: ctrl.kind, envelope: ctrl.envelope, binaryFrame: ctrl.binaryFrame, encoded: ctrl.encoded! };
		}
		if (this.pendingReset) {
			const resetEnv: WireEnvelope = {
				v: PROTOCOL_MAJOR,
				lane: "control",
				type: "reset_required",
				payload: this.pendingReset,
			};
			const encoded = encodeJsonLine(resetEnv, this.maxLineBytes);
			this.pendingReset = undefined;
			return { kind: "json", envelope: resetEnv, encoded };
		}
		const data = this.dataQueue[0];
		if (data && this.canSendWithCredit(data.byteLength, this.dataCredit, this.maxDataCreditWindow, false)) {
			this.dataQueue.shift();
			this.dataCredit -= data.byteLength;
			this.dataQueuedBytes = Math.max(0, this.dataQueuedBytes - data.byteLength);
			if (!data.encoded) {
				const prev = data.envelope!.payload as BlockDeltaPayload;
				const fullDelta = data.deltaParts!.length === 1 ? data.deltaParts![0]! : data.deltaParts!.join("");
				const envelope: WireEnvelope = {
					...data.envelope!,
					payload: { ...prev, delta: fullDelta },
				};
				const encoded = encodeJsonLine(envelope, this.maxLineBytes);
				return { kind: "json", envelope, encoded };
			}
			return { kind: data.kind, envelope: data.envelope, binaryFrame: data.binaryFrame, encoded: data.encoded };
		}
		return undefined;
	}

	get pendingControlCount(): number {
		return this.controlQueue.length;
	}

	get pendingDataCount(): number {
		return this.dataQueue.length;
	}
}

export interface TransportCallbacks {
	onFrame: (frame: WireFrame) => void | Promise<void>;
	onProtocolError?: (error: WireFrameError) => void;
	onDisconnect?: (reason: string) => void;
}

export interface NativeHostTransportOptions extends DualLaneOptions {
	stdinLease?: Readable | null;
	binaryDeltaCoalesceMs?: number;
	binaryDeltaMaxBytes?: number;
}

interface PendingBinaryDelta {
	seq: number;
	runId: string;
	liveId: string;
	partId: string;
	blockKind: string;
	offset: number;
	parts: string[];
	utf8Bytes: number;
	latestSnapshot?: SnapshotKey;
}

export class NativeHostTransport {
	private server: Server | undefined;
	private stream: Duplex | undefined;
	private socketPath: string | undefined;
	private readonly decoder: WireStreamDecoder;
	private readonly scheduler: DualLaneScheduler;
	private readonly maxBinaryBytes: number;
	private readonly binaryDeltaCoalesceMs: number;
	private readonly binaryDeltaMaxBytes: number;
	private pendingBinaryDelta: PendingBinaryDelta | undefined;
	private binaryDeltaTimer: ReturnType<typeof setTimeout> | undefined;
	private callbacks: TransportCallbacks | undefined;
	private leaseCleanup: (() => void) | undefined;
	private closed = false;
	private draining = false;

	constructor(options: NativeHostTransportOptions = {}) {
		const maxLine = options.maxLineBytes ?? DEFAULT_MAX_JSON_LINE_BYTES;
		const maxBinary = options.maxBinaryBytes ?? DEFAULT_MAX_BINARY_FRAME_BYTES;
		const dataCredit = options.dataCreditBytes ?? DEFAULT_DATA_CREDIT_BYTES;
		this.maxBinaryBytes = maxBinary;
		this.binaryDeltaCoalesceMs = options.binaryDeltaCoalesceMs ?? DEFAULT_BINARY_DELTA_COALESCE_MS;
		const capByWindow = Math.max(1024, Math.min(maxBinary, dataCredit) - 256);
		this.binaryDeltaMaxBytes = Math.min(options.binaryDeltaMaxBytes ?? DEFAULT_BINARY_DELTA_MAX_BYTES, capByWindow);
		this.decoder = new WireStreamDecoder(maxLine, maxBinary);
		this.scheduler = new DualLaneScheduler({ ...options, maxLineBytes: maxLine, maxBinaryBytes: maxBinary });
		if (options.stdinLease !== undefined && options.stdinLease !== null) {
			this.attachStdinLease(options.stdinLease);
		}
	}

	attachStdinLease(stdinStream: Readable): void {
		this.leaseCleanup?.();
		const onLeaseLost = () => {
			void this.close("stdin_eof_lease");
		};
		stdinStream.once("end", onLeaseLost);
		stdinStream.once("close", onLeaseLost);
		stdinStream.resume();
		this.leaseCleanup = () => {
			stdinStream.off("end", onLeaseLost);
			stdinStream.off("close", onLeaseLost);
		};
	}

	setCallbacks(callbacks: TransportCallbacks): void {
		this.callbacks = callbacks;
	}

	async listen(endpoint: string): Promise<string> {
		const isWinPipe = endpoint.startsWith("\\\\.\\pipe\\") || endpoint.startsWith("//./pipe/");
		if (!isWinPipe) {
			const dir = path.dirname(endpoint);
			mkdirSync(dir, { recursive: true, mode: 0o700 });
			if (process.platform !== "win32") {
				try {
					chmodSync(dir, 0o700);
				} catch {
				}
			}
			if (existsSync(endpoint)) unlinkSync(endpoint);
			this.socketPath = endpoint;
		}

		const server = net.createServer((socket: Socket) => {
			if (this.stream || this.closed) {
				socket.destroy();
				return;
			}
			this.attachStream(socket);
		});
		this.server = server;

		await new Promise<void>((resolve, reject) => {
			server.once("error", reject);
			server.listen(endpoint, () => {
				server.off("error", reject);
				resolve();
			});
		});

		if (!isWinPipe && process.platform !== "win32") {
			chmodSync(endpoint, 0o600);
		}
		return endpoint;
	}

	attachStream(stream: Duplex): void {
		if (this.closed) {
			stream.destroy();
			return;
		}
		this.stream = stream;
		stream.on("data", (chunk: Buffer | string) => {
			const bytes = typeof chunk === "string" ? Buffer.from(chunk, "utf8") : chunk;
			let frames: WireFrame[];
			try {
				frames = this.decoder.push(bytes);
			} catch (error) {
				const frameErr =
					error instanceof WireFrameError
						? error
						: new WireFrameError("INVALID_JSON", error instanceof Error ? error.message : String(error));
				this.callbacks?.onProtocolError?.(frameErr);
				void this.close(`protocol_error:${frameErr.code}`);
				return;
			}
			if (frames.length === 1) {
				const frame = frames[0]!;
				queueMicrotask(() => {
					void Promise.resolve(this.callbacks?.onFrame(frame)).catch(() => {
					});
				});
			} else if (frames.length > 1) {
				queueMicrotask(() => {
					for (const frame of frames) {
						try {
							void Promise.resolve(this.callbacks?.onFrame(frame)).catch(() => {
							});
						} catch {
						}
					}
				});
			}
		});
		stream.on("drain", () => {
			this.draining = false;
			this.flush();
		});
		stream.once("close", () => {
			if (!this.closed) void this.close("peer_closed");
		});
		stream.once("error", () => {
			if (!this.closed) void this.close("peer_error");
		});
		this.flush();
	}

	grantCredit(lane: Lane, bytes: number): void {
		this.scheduler.grantCredit(lane, bytes);
		this.flush();
	}

	availableCredit(lane: Lane): number {
		return this.scheduler.availableCredit(lane);
	}

	clearDataReset(): void {
		this.clearPendingBinaryDelta();
		this.scheduler.clearDataReset();
	}

	clearQueuedData(): void {
		this.clearPendingBinaryDelta();
		this.scheduler.clearQueuedData();
	}

	ackDataReset(throughSeq: number): boolean {
		return this.scheduler.ackDataReset(throughSeq);
	}

	get isDataInReset(): boolean {
		return this.scheduler.isDataInReset;
	}

	private clearPendingBinaryDelta(): void {
		if (this.binaryDeltaTimer !== undefined) {
			clearTimeout(this.binaryDeltaTimer);
			this.binaryDeltaTimer = undefined;
		}
		this.pendingBinaryDelta = undefined;
	}

	flushPendingBinaryDelta(): "enqueued" | "reset_triggered" {
		if (this.binaryDeltaTimer !== undefined) {
			clearTimeout(this.binaryDeltaTimer);
			this.binaryDeltaTimer = undefined;
		}
		const pending = this.pendingBinaryDelta;
		if (!pending) return "enqueued";
		this.pendingBinaryDelta = undefined;
		const delta = pending.parts.length === 1 ? pending.parts[0]! : pending.parts.join("");
		const encoded = encodeBinaryBlockDeltaWireFrame(
			pending.seq,
			{
				runId: pending.runId,
				liveId: pending.liveId,
				partId: pending.partId,
				blockKind: pending.blockKind,
				offset: pending.offset,
				delta,
			},
			this.maxBinaryBytes,
		);
		const outcome = this.scheduler.enqueuePreEncodedBinary(encoded, pending.seq, pending.latestSnapshot);
		this.flush();
		return outcome;
	}

	sendBlockDelta(
		seq: number,
		runId: string,
		liveId: string,
		partId: string,
		blockKind: string,
		offset: number,
		delta: string,
		utf8Bytes: number,
		latestSnapshot?: SnapshotKey,
	): "enqueued" | "reset_triggered" {
		if (this.closed) return "enqueued";
		if (this.scheduler.isDataInReset) {
			this.clearPendingBinaryDelta();
			return "reset_triggered";
		}
		const pending = this.pendingBinaryDelta;
		if (pending) {
			if (
				pending.runId === runId &&
				pending.liveId === liveId &&
				pending.partId === partId &&
				pending.blockKind === blockKind &&
				offset === pending.offset + pending.utf8Bytes &&
				pending.utf8Bytes + utf8Bytes <= this.binaryDeltaMaxBytes
			) {
				pending.parts.push(delta);
				pending.utf8Bytes += utf8Bytes;
				pending.seq = seq;
				if (latestSnapshot !== undefined) pending.latestSnapshot = latestSnapshot;
				if (pending.utf8Bytes >= this.binaryDeltaMaxBytes) {
					return this.flushPendingBinaryDelta();
				}
				return "enqueued";
			}
			const flushed = this.flushPendingBinaryDelta();
			if (flushed === "reset_triggered") return flushed;
		}
		this.pendingBinaryDelta = {
			seq,
			runId,
			liveId,
			partId,
			blockKind,
			offset,
			parts: [delta],
			utf8Bytes,
			latestSnapshot,
		};
		if (this.binaryDeltaCoalesceMs <= 0 || utf8Bytes >= this.binaryDeltaMaxBytes) {
			return this.flushPendingBinaryDelta();
		}
		this.binaryDeltaTimer = setTimeout(() => {
			this.binaryDeltaTimer = undefined;
			this.flushPendingBinaryDelta();
		}, this.binaryDeltaCoalesceMs);
		(this.binaryDeltaTimer as unknown as { unref?: () => void }).unref?.();
		return "enqueued";
	}

	sendEnvelope(envelope: WireEnvelope, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
		if (this.pendingBinaryDelta !== undefined) {
			this.flushPendingBinaryDelta();
		}
		const outcome = this.scheduler.enqueue(envelope, latestSnapshot);
		this.flush();
		return outcome;
	}

	sendBinary(frame: BinaryFrame, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
		if (this.pendingBinaryDelta !== undefined) {
			this.flushPendingBinaryDelta();
		}
		const outcome = this.scheduler.enqueueBinary(frame, latestSnapshot);
		this.flush();
		return outcome;
	}

	flush(): void {
		if (this.closed || !this.stream || this.draining) return;
		while (!this.draining && !this.closed && this.stream) {
			const next = this.scheduler.popNext();
			if (!next) break;
			const ok = this.stream.write(next.encoded);
			if (!ok) {
				this.draining = true;
				break;
			}
		}
	}

	get isConnected(): boolean {
		return !this.closed && this.stream !== undefined;
	}

	async close(reason: string = "closed", finalEnvelope?: WireEnvelope): Promise<void> {
		if (this.closed) return;
		this.closed = true;
		this.clearPendingBinaryDelta();
		this.leaseCleanup?.();
		this.leaseCleanup = undefined;

		const stream = this.stream;
		this.stream = undefined;
		if (stream && !stream.destroyed) {
			const graceful =
				!reason.startsWith("peer_") &&
				!reason.startsWith("protocol_error:") &&
				reason !== "test_done" &&
				stream.writable &&
				!stream.writableEnded;
			if (graceful && finalEnvelope) {
				await new Promise<void>((resolve) => {
					let settled = false;
					const done = () => {
						if (settled) return;
						settled = true;
						clearTimeout(timer);
						stream.off("finish", done);
						stream.off("close", done);
						stream.off("error", done);
						resolve();
					};
					const timer = setTimeout(done, 100);
					(timer as unknown as { unref?: () => void }).unref?.();
					stream.once("finish", done);
					stream.once("close", done);
					stream.once("error", done);
					try {
						stream.end(encodeJsonLine(finalEnvelope));
					} catch {
						done();
					}
				});
			}
			if (!stream.destroyed) {
				stream.destroy();
			}
		}

		const server = this.server;
		this.server = undefined;
		if (server) {
			await new Promise<void>((resolve) => {
				server.close(() => resolve());
			});
		}

		if (this.socketPath && existsSync(this.socketPath)) {
			try {
				unlinkSync(this.socketPath);
			} catch {
			}
		}
		this.socketPath = undefined;
		this.callbacks?.onDisconnect?.(reason);
	}
}
