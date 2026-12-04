import { chmodSync, existsSync, mkdirSync, unlinkSync } from "node:fs";
import net, { type Server, type Socket } from "node:net";
import path from "node:path";
import type { Duplex, Readable } from "node:stream";
import {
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

/** Replaces unpaired UTF-16 surrogates with U+FFFD so Rust UTF-8 decoding never fails. */
export function toWellFormedUtf8(text: string): string {
	const native = (String.prototype as unknown as { toWellFormed?: (this: string) => string }).toWellFormed;
	return typeof native === "function" ? native.call(text) : Buffer.from(text, "utf8").toString("utf8");
}

function sanitizeJsonValue(value: unknown): unknown {
	if (typeof value === "string") return toWellFormedUtf8(value);
	if (Array.isArray(value)) return value.map(sanitizeJsonValue);
	if (value && typeof value === "object") {
		const out: Record<string, unknown> = {};
		for (const [key, item] of Object.entries(value)) {
			if (item !== undefined) out[toWellFormedUtf8(key)] = sanitizeJsonValue(item);
		}
		return out;
	}
	return value;
}

export function encodeJsonLine(
	envelope: WireEnvelope,
	maxLineBytes: number = DEFAULT_MAX_JSON_LINE_BYTES,
): Buffer {
	const json = JSON.stringify(sanitizeJsonValue(envelope));
	const body = Buffer.from(json, "utf8");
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

/**
 * Incremental bounded decoder for multiplexed strict-LF JSONL and binary blob frames.
 * Enforces line/binary caps before accumulating unbounded data or calling JSON.parse.
 */
export class WireStreamDecoder {
	private readonly maxLineBytes: number;
	private readonly maxBinaryBytes: number;
	private buf: Buffer = Buffer.alloc(0);

	constructor(
		maxLineBytes: number = DEFAULT_MAX_JSON_LINE_BYTES,
		maxBinaryBytes: number = DEFAULT_MAX_BINARY_FRAME_BYTES,
	) {
		this.maxLineBytes = maxLineBytes;
		this.maxBinaryBytes = maxBinaryBytes;
	}

	get bufferedBytes(): number {
		return this.buf.length;
	}

	push(chunk: Uint8Array): WireFrame[] {
		const input = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
		const frames: WireFrame[] = [];
		let cursor = 0;

		while (cursor < input.length) {
			const remaining = input.subarray(cursor);
			if (this.buf.length === 0) {
				const lead = remaining[0]!;
				if (lead === BINARY_FRAME_SENTINEL) {
					const take = Math.min(remaining.length, MULTIPLEX_BINARY_PREFIX_BYTES);
					this.buf = Buffer.from(remaining.subarray(0, take));
					cursor += take;
				} else if (lead === 0x7b) {
					const nl = remaining.indexOf(0x0a);
					if (nl !== -1) {
						if (nl > this.maxLineBytes) {
							throw new WireFrameError("LINE_TOO_LARGE", `JSONL line exceeds limit (${nl} > ${this.maxLineBytes})`);
						}
						frames.push({ kind: "json", envelope: decodeJsonLine(remaining.subarray(0, nl), this.maxLineBytes) });
						cursor += nl + 1;
						continue;
					}
					if (remaining.length > this.maxLineBytes) {
						throw new WireFrameError(
							"LINE_TOO_LARGE",
							`JSONL line exceeds limit (${remaining.length} > ${this.maxLineBytes})`,
						);
					}
					this.buf = Buffer.from(remaining);
					cursor = input.length;
				} else {
					throw new WireFrameError("UNEXPECTED_LEADING_BYTE", `unexpected leading wire byte 0x${lead.toString(16)}`);
				}
			} else if (this.buf[0] === BINARY_FRAME_SENTINEL) {
				const headerNeed = Math.max(0, MULTIPLEX_BINARY_PREFIX_BYTES - this.buf.length);
				if (headerNeed > 0) {
					const take = Math.min(remaining.length, headerNeed);
					this.buf = Buffer.concat([this.buf, remaining.subarray(0, take)]);
					cursor += take;
				}
				if (this.buf.length >= MULTIPLEX_BINARY_PREFIX_BYTES) {
					const declared = this.buf.readUInt32LE(1);
					if (declared > this.maxBinaryBytes) {
						this.buf = Buffer.alloc(0);
						throw new WireFrameError(
							"BINARY_TOO_LARGE",
							`binary frame exceeds limit (${declared} > ${this.maxBinaryBytes})`,
						);
					}
					const total = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
					const bodyNeed = Math.max(0, total - this.buf.length);
					if (bodyNeed > 0 && cursor < input.length) {
						const rest = input.subarray(cursor);
						const take = Math.min(rest.length, bodyNeed);
						this.buf = Buffer.concat([this.buf, rest.subarray(0, take)]);
						cursor += take;
					}
				}
			} else {
				const nl = remaining.indexOf(0x0a);
				if (nl !== -1) {
					const totalLen = this.buf.length + nl;
					if (totalLen > this.maxLineBytes) {
						this.buf = Buffer.alloc(0);
						throw new WireFrameError(
							"LINE_TOO_LARGE",
							`JSONL line exceeds limit (${totalLen} > ${this.maxLineBytes})`,
						);
					}
					const line = Buffer.concat([this.buf, remaining.subarray(0, nl)]);
					this.buf = Buffer.alloc(0);
					frames.push({ kind: "json", envelope: decodeJsonLine(line, this.maxLineBytes) });
					cursor += nl + 1;
					continue;
				}
				const nextLen = this.buf.length + remaining.length;
				if (nextLen > this.maxLineBytes) {
					this.buf = Buffer.alloc(0);
					throw new WireFrameError(
						"LINE_TOO_LARGE",
						`JSONL line exceeds limit (${nextLen} > ${this.maxLineBytes})`,
					);
				}
				this.buf = Buffer.concat([this.buf, remaining]);
				cursor = input.length;
			}

			if (this.buf.length >= MULTIPLEX_BINARY_PREFIX_BYTES && this.buf[0] === BINARY_FRAME_SENTINEL) {
				const declared = this.buf.readUInt32LE(1);
				if (declared > this.maxBinaryBytes) {
					this.buf = Buffer.alloc(0);
					throw new WireFrameError(
						"BINARY_TOO_LARGE",
						`binary frame exceeds limit (${declared} > ${this.maxBinaryBytes})`,
					);
				}
				const total = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
				if (this.buf.length >= total) {
					const kind = this.buf[5]!;
					const payload = Buffer.from(this.buf.subarray(MULTIPLEX_BINARY_PREFIX_BYTES, total));
					this.buf = this.buf.length > total ? Buffer.from(this.buf.subarray(total)) : Buffer.alloc(0);
					frames.push({ kind: "binary", frame: { kind, payload } });
				}
			}
		}

		return frames;
	}
}

interface QueuedWireItem {
	kind: "json" | "binary";
	envelope?: WireEnvelope;
	binaryFrame?: BinaryFrame;
	encoded: Buffer;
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
	private dataCredit: number;
	private readonly maxDataQueueBytes: number;
	private readonly maxLineBytes: number;
	private readonly maxBinaryBytes: number;
	private readonly controlQueue: QueuedWireItem[] = [];
	private readonly dataQueue: QueuedWireItem[] = [];
	private dataQueuedBytes = 0;
	private dataInReset = false;
	private resetDroppedSeq: number | undefined;
	private pendingReset: ResetRequiredPayload | undefined;

	constructor(options: DualLaneOptions = {}) {
		this.controlCredit = options.controlCreditBytes ?? DEFAULT_CONTROL_CREDIT_BYTES;
		this.dataCredit = options.dataCreditBytes ?? DEFAULT_DATA_CREDIT_BYTES;
		this.maxDataQueueBytes = options.maxDataQueueBytes ?? DEFAULT_DATA_CREDIT_BYTES * 2;
		this.maxLineBytes = options.maxLineBytes ?? DEFAULT_MAX_JSON_LINE_BYTES;
		this.maxBinaryBytes = options.maxBinaryBytes ?? DEFAULT_MAX_BINARY_FRAME_BYTES;
	}

	grantCredit(lane: Lane, bytes: number): void {
		if (!Number.isFinite(bytes) || bytes <= 0) return;
		if (lane === "control") this.controlCredit += Math.floor(bytes);
		else if (lane === "data") this.dataCredit += Math.floor(bytes);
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

	/** Clears latched data reset only once client explicitly acknowledges through droppedThroughSeq. */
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
			this.controlQueue.push({ kind: "json", envelope, encoded });
			return "enqueued";
		}

		// Coalesce contiguous block.delta frames waiting in the data queue only when within maxLineBytes.
		if (!this.dataInReset && envelope.type === "block.delta" && this.dataQueue.length > 0) {
			const last = this.dataQueue[this.dataQueue.length - 1]!;
			if (last.kind === "json" && last.envelope?.type === "block.delta") {
				const prev = last.envelope.payload as BlockDeltaPayload;
				const next = envelope.payload as BlockDeltaPayload;
				const expectedOffset = prev.offset + Buffer.byteLength(prev.delta, "utf8");
				if (
					prev.runId === next.runId &&
					prev.liveId === next.liveId &&
					prev.partId === next.partId &&
					prev.blockKind === next.blockKind &&
					next.offset === expectedOffset
				) {
					const mergedEnvelope: WireEnvelope = {
						...envelope,
						payload: { ...prev, delta: prev.delta + next.delta },
					};
					const mergedBody = Buffer.from(JSON.stringify(sanitizeJsonValue(mergedEnvelope)), "utf8");
					if (mergedBody.length <= this.maxLineBytes) {
						const mergedEncoded = Buffer.allocUnsafe(mergedBody.length + 1);
						mergedBody.copy(mergedEncoded, 0);
						mergedEncoded[mergedBody.length] = 0x0a;
						const nextBytes = this.dataQueuedBytes - last.encoded.length + mergedEncoded.length;
						if (nextBytes <= this.maxDataQueueBytes) {
							this.dataQueuedBytes = nextBytes;
							last.envelope = mergedEnvelope;
							last.encoded = mergedEncoded;
							return "enqueued";
						}
					}
				}
			}
		}

		const encoded = encodeJsonLine(envelope, this.maxLineBytes);
		if (this.dataInReset || this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes) {
			const droppedThroughSeq = envelope.seq ?? this.dataQueue[this.dataQueue.length - 1]?.envelope?.seq;
			return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
		}

		this.dataQueuedBytes += encoded.length;
		this.dataQueue.push({ kind: "json", envelope, encoded });
		return "enqueued";
	}

	enqueueBinary(frame: BinaryFrame, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
		const encoded = encodeWireFrame({ kind: "binary", frame }, this.maxLineBytes, this.maxBinaryBytes);
		if (this.dataInReset || this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes) {
			const droppedThroughSeq = this.dataQueue[this.dataQueue.length - 1]?.envelope?.seq;
			return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
		}
		this.dataQueuedBytes += encoded.length;
		this.dataQueue.push({ kind: "binary", binaryFrame: frame, encoded });
		return "enqueued";
	}

	popNext(): QueuedWireItem | undefined {
		const ctrl = this.controlQueue[0];
		if (ctrl && this.controlCredit >= ctrl.encoded.length) {
			this.controlQueue.shift();
			this.controlCredit -= ctrl.encoded.length;
			return ctrl;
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
		if (data && this.dataCredit >= data.encoded.length) {
			this.dataQueue.shift();
			this.dataCredit -= data.encoded.length;
			this.dataQueuedBytes = Math.max(0, this.dataQueuedBytes - data.encoded.length);
			return data;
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
	maxBinaryBytes?: number;
	stdinLease?: Readable | null;
}

/**
 * Full-duplex IPC transport separating control/data framing from Node fd 0/1/2.
 * Supports Unix Domain Sockets (`0o600`), Windows Named Pipes, or direct Duplex streams.
 */
export class NativeHostTransport {
	private server: Server | undefined;
	private stream: Duplex | undefined;
	private socketPath: string | undefined;
	private readonly decoder: WireStreamDecoder;
	private readonly scheduler: DualLaneScheduler;
	private callbacks: TransportCallbacks | undefined;
	private leaseCleanup: (() => void) | undefined;
	private closed = false;
	private draining = false;

	constructor(options: NativeHostTransportOptions = {}) {
		const maxLine = options.maxLineBytes ?? DEFAULT_MAX_JSON_LINE_BYTES;
		const maxBinary = options.maxBinaryBytes ?? DEFAULT_MAX_BINARY_FRAME_BYTES;
		this.decoder = new WireStreamDecoder(maxLine, maxBinary);
		this.scheduler = new DualLaneScheduler({ ...options, maxLineBytes: maxLine, maxBinaryBytes: maxBinary });
		if (options.stdinLease !== undefined && options.stdinLease !== null) {
			this.attachStdinLease(options.stdinLease);
		}
	}

	/** Watches an explicit stdin EOF lease stream so host shuts down if parent dies. */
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

	/** Binds a private Unix socket (`0o600`) or Windows named pipe (`\\.\pipe\...`). */
	async listen(endpoint: string): Promise<string> {
		const isWinPipe = endpoint.startsWith("\\\\.\\pipe\\") || endpoint.startsWith("//./pipe/");
		if (!isWinPipe) {
			const dir = path.dirname(endpoint);
			mkdirSync(dir, { recursive: true, mode: 0o700 });
			if (process.platform !== "win32") {
				try {
					chmodSync(dir, 0o700);
				} catch {
					// Best-effort permission hardening on existing directories.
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

	/** Attaches an already-open Duplex stream (accepted socket or socketpair) and starts reading immediately. */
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
			// Dispatch each frame asynchronously without blocking the reader loop.
			for (const frame of frames) {
				queueMicrotask(() => {
					void Promise.resolve(this.callbacks?.onFrame(frame)).catch(() => {
						// Handler errors are surfaced through protocol responses.
					});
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
		this.scheduler.clearDataReset();
	}

	ackDataReset(throughSeq: number): boolean {
		return this.scheduler.ackDataReset(throughSeq);
	}

	get isDataInReset(): boolean {
		return this.scheduler.isDataInReset;
	}

	sendEnvelope(envelope: WireEnvelope, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
		const outcome = this.scheduler.enqueue(envelope, latestSnapshot);
		this.flush();
		return outcome;
	}

	sendBinary(frame: BinaryFrame, latestSnapshot?: SnapshotKey): "enqueued" | "reset_triggered" {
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

	async close(reason: string = "closed"): Promise<void> {
		if (this.closed) return;
		this.closed = true;
		this.leaseCleanup?.();
		this.leaseCleanup = undefined;

		const stream = this.stream;
		this.stream = undefined;
		if (stream && !stream.destroyed) {
			stream.destroy();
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
				// Already removed.
			}
		}
		this.socketPath = undefined;
		this.callbacks?.onDisconnect?.(reason);
	}
}
