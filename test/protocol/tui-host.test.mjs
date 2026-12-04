import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, statSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { adaptRuntimeToAdapter } from "../../src/tui-host/cli.ts";
import {
	BINARY_BLOB_KIND,
	DualLaneScheduler,
	HistoryViewService,
	NativeHostServer,
	NativeHostTransport,
	NativeUiUnsupportedError,
	PROTOCOL_MAJOR,
	PROTOCOL_SCHEMA_MANIFEST,
	WireFrameError,
	WireStreamDecoder,
	decodeBinaryFrame,
	decodeJsonLine,
	encodeBinaryFrame,
	encodeJsonLine,
	encodeWireFrame,
	toWellFormedUtf8,
} from "../../src/tui-host/entry.ts";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const protocolManifestPath = path.join(repoRoot, "native", "tui", "crates", "metis-tui-protocol", "Cargo.toml");

/** Creates an isolated UDS/pipe client-server pair using NativeHostTransport.listen(). */
async function createIpcHarness(t, serverFactory, transportOptions = {}) {
	const dir = mkdtempSync(path.join(os.tmpdir(), "metis-tui-host-test-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	const endpoint =
		process.platform === "win32"
			? `\\\\.\\pipe\\metis-tui-test-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`
			: path.join(dir, "host.sock");

	const transport = new NativeHostTransport(transportOptions);
	const server = serverFactory(transport);
	await transport.listen(endpoint);

	const socket = await new Promise((resolve, reject) => {
		const sock = net.createConnection(endpoint);
		sock.once("connect", () => resolve(sock));
		sock.once("error", reject);
	});
	t.after(async () => {
		socket.destroy();
		await server.shutdown("test_cleanup");
	});

	const decoder = new WireStreamDecoder();
	const queue = [];
	const waiters = [];
	socket.on("data", (chunk) => {
		for (const frame of decoder.push(chunk)) {
			if (frame.kind !== "json") continue;
			const env = frame.envelope;
			const idx = waiters.findIndex((w) => w.predicate(env));
			if (idx >= 0) {
				const waiter = waiters.splice(idx, 1)[0];
				clearTimeout(waiter.timer);
				waiter.resolve(env);
			} else {
				queue.push(env);
			}
		}
	});

	const send = (env) => {
		socket.write(encodeJsonLine(env));
	};

	const nextFrame = (predicate = () => true, timeoutMs = 4000) => {
		const existingIdx = queue.findIndex(predicate);
		if (existingIdx >= 0) return Promise.resolve(queue.splice(existingIdx, 1)[0]);
		return new Promise((resolve, reject) => {
			const waiter = {
				predicate,
				resolve,
				timer: setTimeout(() => {
					const pos = waiters.indexOf(waiter);
					if (pos >= 0) waiters.splice(pos, 1);
					reject(new Error(`Timed out waiting for protocol frame (${timeoutMs}ms)`));
				}, timeoutMs),
			};
			waiters.push(waiter);
		});
	};

	return { endpoint, dir, transport, server, socket, send, nextFrame };
}

/** In-memory HistorySessionSource supporting cold-size pre-check, raw slices, and append hooks. */
class FakeSessionManager {
	constructor(sessionId = "sess-1") {
		this.sessionId = sessionId;
		this.entries = [];
		this.byId = new Map();
		this.leafId = null;
		this.labels = new Map();
		this.rawSizeOverrides = new Map();
		this.rawPayloads = new Map();
		this.decodedIds = [];
		this.storeGeneration = 0;
		this.branchViewEpoch = 0;
		this.listeners = new Set();
	}

	getSessionId() {
		return this.sessionId;
	}
	getLeafId() {
		return this.leafId;
	}
	getStoreGeneration() {
		return this.storeGeneration;
	}
	getBranchViewEpoch() {
		return this.branchViewEpoch;
	}
	getLabel(id) {
		return this.labels.get(id);
	}
	onEntryAppended(fn) {
		this.listeners.add(fn);
		return () => this.listeners.delete(fn);
	}

	append(entry, options = {}) {
		const record = {
			...entry,
			parentId: entry.parentId !== undefined ? entry.parentId : this.leafId,
			timestamp: entry.timestamp ?? "2026-01-01T00:00:00.000Z",
		};
		const meta = {
			id: record.id,
			parentId: record.parentId,
			type: record.type,
			timestamp: record.timestamp,
			...(record.message ? { message: { role: record.message.role } } : {}),
			...(record.customType ? { customType: record.customType } : {}),
			...(record.display !== undefined ? { display: record.display } : {}),
			...(record.firstKeptEntryId ? { firstKeptEntryId: record.firstKeptEntryId } : {}),
			...(record.targetId ? { targetId: record.targetId } : {}),
		};
		const stored = { meta, entry: record };
		this.entries.push(stored);
		this.byId.set(record.id, stored);
		this.leafId = record.id;
		if (options.rawBytes !== undefined) this.rawSizeOverrides.set(record.id, options.rawBytes);
		if (options.rawPayload !== undefined) this.rawPayloads.set(record.id, Buffer.from(options.rawPayload, "utf8"));
		if (record.type === "compaction" || record.type === "context_edit") {
			this.branchViewEpoch++;
		}
		if (options.emitAppend !== false) {
			for (const listener of this.listeners) {
				listener({
					entryId: record.id,
					parentId: record.parentId,
					entryType: record.type,
					durability: options.durability ?? "written",
					liveId: options.liveId,
				});
			}
		}
		return record.id;
	}

	branchTo(targetId) {
		this.leafId = targetId;
		this.branchViewEpoch++;
	}

	rewriteStore() {
		this.storeGeneration++;
	}

	getEntryMetadata(id) {
		return this.byId.get(id)?.meta;
	}
	getEntriesMetadata() {
		return this.entries.map((e) => e.meta);
	}
	getBranchMetadata(fromId) {
		const target = fromId === undefined ? this.leafId : fromId;
		if (target === null) return [];
		const out = [];
		let cur = this.byId.get(target);
		while (cur) {
			out.push(cur.meta);
			cur = cur.meta.parentId ? this.byId.get(cur.meta.parentId) : undefined;
		}
		out.reverse();
		return out;
	}
	getRawLineByteLength(id) {
		return this.rawSizeOverrides.get(id);
	}
	readRawLineSlice(id, byteOffset, maxBytes) {
		const buf = this.rawPayloads.get(id);
		if (!buf) return undefined;
		const start = Math.min(byteOffset, buf.length);
		const end = Math.min(buf.length, start + maxBytes);
		return { bytes: buf.subarray(start, end), totalBytes: buf.length, eof: end >= buf.length };
	}
	getEntryForScan(id) {
		this.decodedIds.push(id);
		return this.byId.get(id)?.entry;
	}
	getEntry(id) {
		return this.getEntryForScan(id);
	}
}

test("Rust metis-tui-protocol schema manifest matches TypeScript protocol-types.ts 1:1 with zero drift", () => {
	const raw = execFileSync(
		"cargo",
		["run", "--quiet", "--manifest-path", protocolManifestPath, "--example", "dump_schema"],
		{ encoding: "utf8", cwd: repoRoot },
	);
	const rustManifest = JSON.parse(raw.trim());
	assert.deepEqual(rustManifest, PROTOCOL_SCHEMA_MANIFEST);
});

test("wire framing enforces pre-parse byte cap, strict LF, UTF-8 surrogate cleanup, and binary blob frames", () => {
	const env = {
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h1",
		type: "notify",
		payload: { level: "info", message: "hello\uD800world" },
	};
	const encoded = encodeJsonLine(env, 4096);
	assert.equal(encoded[encoded.length - 1], 0x0a);
	const decoded = decodeJsonLine(encoded, 4096);
	assert.equal(decoded.payload.message, toWellFormedUtf8("hello\uD800world"));
	assert.equal(decoded.payload.message, "hello\uFFFDworld");

	// Strict LF rejects CRLF.
	const crlf = Buffer.concat([encoded.subarray(0, encoded.length - 1), Buffer.from("\r\n")]);
	assert.throws(() => decodeJsonLine(crlf, 4096), (err) => err instanceof WireFrameError && err.code === "CR_NOT_ALLOWED");

	// Pre-parse size cap rejects oversized line without accumulating or calling JSON.parse.
	const capped = new WireStreamDecoder(48, 64);
	assert.throws(
		() => capped.push(Buffer.from("{" + "a".repeat(60))),
		(err) => err instanceof WireFrameError && err.code === "LINE_TOO_LARGE",
	);
	assert.equal(capped.bufferedBytes, 0);

	// Binary blob frame [u32 LE len][u8 kind][payload] standalone + multiplexed chunk reassembly.
	const blob = { kind: BINARY_BLOB_KIND.IMAGE, payload: Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x00, 0x7b]) };
	const rawBin = encodeBinaryFrame(blob, 1024);
	assert.equal(rawBin.readUInt32LE(0), blob.payload.length);
	assert.equal(rawBin[4], BINARY_BLOB_KIND.IMAGE);
	const parsedBin = decodeBinaryFrame(rawBin, 1024);
	assert.equal(parsedBin.consumed, rawBin.length);
	assert.deepEqual(Array.from(parsedBin.frame.payload), Array.from(blob.payload));

	// Multiplexed stream split into 2-byte chunks.
	const stream = Buffer.concat([
		encodeWireFrame({ kind: "json", envelope: env }, 4096, 4096),
		encodeWireFrame({ kind: "binary", frame: blob }, 4096, 4096),
	]);
	const mux = new WireStreamDecoder(4096, 4096);
	const out = [];
	for (let i = 0; i < stream.length; i += 2) {
		out.push(...mux.push(stream.subarray(i, i + 2)));
	}
	assert.equal(out.length, 2);
	assert.equal(out[0].kind, "json");
	assert.equal(out[1].kind, "binary");
	assert.equal(out[1].frame.kind, BINARY_BLOB_KIND.IMAGE);
	assert.deepEqual(Array.from(out[1].frame.payload), Array.from(blob.payload));

	// Oversized binary header rejected immediately before payload arrives.
	const badBin = Buffer.alloc(6);
	badBin[0] = 0x00;
	badBin.writeUInt32LE(999, 1);
	badBin[5] = BINARY_BLOB_KIND.BODY_CHUNK;
	assert.throws(
		() => capped.push(badBin),
		(err) => err instanceof WireFrameError && err.code === "BINARY_TOO_LARGE",
	);
});

test("dual-lane scheduler prioritizes control over data, coalesces block.delta, and emits reset_required on overflow", () => {
	const scheduler = new DualLaneScheduler({
		controlCreditBytes: 4096,
		dataCreditBytes: 512,
		maxDataQueueBytes: 450,
	});
	const snapshot = {
		connectionId: "c1",
		sessionId: "s1",
		storeGeneration: 1,
		branchViewEpoch: 1,
		snapshotLeafId: "e1",
		viewKind: "chat",
		projectionRev: 1,
	};

	const d1 = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 1,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 0, delta: "hel" },
	};
	const d2 = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 2,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 3, delta: "lo" },
	};
	const ctrl = {
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "abort-1",
		type: "turn.abort",
		payload: { targetRunId: "r1" },
	};

	assert.equal(scheduler.enqueue(d1, snapshot), "enqueued");
	assert.equal(scheduler.enqueue(d2, snapshot), "enqueued");
	assert.equal(scheduler.pendingDataCount, 1); // Coalesced contiguous deltas into one frame!
	assert.equal(scheduler.enqueue(ctrl, snapshot), "enqueued");

	// Control frame preempts earlier data frames.
	const first = scheduler.popNext();
	assert.equal(first?.envelope.type, "turn.abort");
	const second = scheduler.popNext();
	assert.equal(second?.envelope.type, "block.delta");
	assert.equal(second?.envelope.payload.delta, "hello");

	// Overflowing data queue emits explicit reset_required on control lane.
	const hugeData = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 9,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 5, delta: "x".repeat(500) },
	};
	assert.equal(scheduler.enqueue(hugeData, snapshot), "reset_triggered");
	const reset = scheduler.popNext();
	assert.equal(reset?.envelope.lane, "control");
	assert.equal(reset?.envelope.type, "reset_required");
	assert.equal(reset?.envelope.payload.reason, "slow_consumer");
	assert.equal(reset?.envelope.payload.droppedThroughSeq, 9);
	assert.deepEqual(reset?.envelope.payload.latestSnapshot, snapshot);

	// Data lane stays latched in reset until explicitly cleared (no torn gapped deltas!).
	assert.equal(scheduler.isDataInReset, true);
	assert.equal(scheduler.ackDataReset(5), false); // Stale ack below droppedThroughSeq=9 must not unlatch.
	const smallAfterReset = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 10,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 505, delta: "gap" },
	};
	assert.equal(scheduler.enqueue(smallAfterReset, snapshot), "reset_triggered");
	assert.equal(scheduler.popNext(), undefined);
	assert.equal(scheduler.ackDataReset(9), true);
	scheduler.grantCredit("data", 4096);
	assert.equal(scheduler.enqueue(smallAfterReset, snapshot), "enqueued");
	assert.equal(scheduler.popNext()?.envelope.seq, 10);

	// Coalescing two valid block.delta frames whose sum exceeds maxLineBytes must NOT throw; keep separate.
	const tight = new DualLaneScheduler({
		controlCreditBytes: 4096,
		dataCreditBytes: 4096,
		maxDataQueueBytes: 4096,
		maxLineBytes: 220,
	});
	const chunkA = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 1,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 0, delta: "A".repeat(70) },
	};
	const chunkB = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 2,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 70, delta: "B".repeat(70) },
	};
	assert.equal(tight.enqueue(chunkA, snapshot), "enqueued");
	assert.equal(tight.enqueue(chunkB, snapshot), "enqueued");
	assert.equal(tight.pendingDataCount, 2);
	assert.equal(tight.popNext()?.envelope.payload.delta, "A".repeat(70));
	assert.equal(tight.popNext()?.envelope.payload.delta, "B".repeat(70));

	// Binary frames queue on data lane so control always preempts them and credit applies.
	const binSched = new DualLaneScheduler({ controlCreditBytes: 4096, dataCreditBytes: 1024, maxDataQueueBytes: 4096 });
	assert.equal(
		binSched.enqueueBinary({ kind: BINARY_BLOB_KIND.IMAGE, payload: Uint8Array.from([1, 2, 3, 4]) }, snapshot),
		"enqueued",
	);
	assert.equal(binSched.enqueue(ctrl, snapshot), "enqueued");
	const popped1 = binSched.popNext();
	assert.equal(popped1?.kind, "json");
	assert.equal(popped1?.envelope?.type, "turn.abort");
	const popped2 = binSched.popNext();
	assert.equal(popped2?.kind, "binary");
	assert.deepEqual(Array.from(popped2?.binaryFrame?.payload ?? []), [1, 2, 3, 4]);
});

test("pre-trust fail-closed sequencing, canonical cwd binding, anti-deadlock session_start dialog, and UDS 0o600", async (t) => {
	const sm = new FakeSessionManager("sess-trust");
	const observed = [];
	let sessionStartConfirmResult;
	const projectCwd = path.resolve("/tmp/metis-untrusted-project");

	const harness = await createIpcHarness(t, (transport) => {
		const host = new NativeHostServer({
			release: "0.25.0",
			transport,
			bootstrap: async (ctx) => {
				// Reader MUST already be attached before pre-trust decision runs!
				assert.equal(host.isReaderAttached, true);
				observed.push("bootstrap_start");

				// 1. Mismatched canonical cwd fails closed.
				const mismatch = await ctx.requestBootDecision({
					kind: "trust",
					cwd: projectCwd,
					title: "Trust project?",
					options: [
						{ id: "trust_once", label: "Trust once" },
						{ id: "deny", label: "Do not trust" },
					],
				});
				observed.push({ step: "mismatch", outcome: mismatch });

				// 2. Timeout fails closed.
				const timedOut = await ctx.requestBootDecision({
					kind: "trust",
					cwd: projectCwd,
					title: "Trust project timeout?",
					options: [{ id: "trust_once", label: "Trust once" }],
					timeoutMs: 30,
				});
				observed.push({ step: "timeout", outcome: timedOut });

				// 2b. Unknown choiceId fails closed with reason "invalid_choice".
				const invalidChoice = await ctx.requestBootDecision({
					kind: "trust",
					cwd: projectCwd,
					title: "Trust project invalid choice?",
					options: [
						{ id: "trust_once", label: "Trust once" },
						{ id: "deny", label: "Deny" },
					],
				});
				observed.push({ step: "invalid_choice", outcome: invalidChoice });

				// 3. Valid canonical cwd + matching bootId + one-shot requestId succeeds.
				const approved = await ctx.requestBootDecision({
					kind: "trust",
					cwd: projectCwd,
					title: "Trust project valid?",
					options: [
						{ id: "trust_once", label: "Trust once" },
						{ id: "deny", label: "Deny" },
					],
				});
				observed.push({ step: "approved", outcome: approved });

				return {
					sessionManager: sm,
					hasModel: true,
					projectTrusted: approved.accepted && approved.choiceId === "trust_once",
					subscribe: () => () => {},
					bindExtensions: async (uiContext, mode) => {
						assert.equal(mode, "native-ui");
						// Regression test for rpc-mode.ts:397 deadlock: session_start opens a dialog during bindExtensions!
						sessionStartConfirmResult = await uiContext.confirm("Session start check", "Allow hook?");
					},
					prompt: async () => ({ disposition: "started", runId: "run-1" }),
					abort: async () => {},
				};
			},
		});
		return host;
	});

	if (process.platform !== "win32") {
		const mode = statSync(harness.endpoint).mode & 0o777;
		assert.equal(mode, 0o600, "Unix domain socket must be private 0o600");
	}

	// Send handshake.
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-1",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	const negotiated = await harness.nextFrame((f) => f.type === "negotiated");
	assert.equal(negotiated.payload.mode, "native-ui");

	// Decision 1: send reply with wrong cwd -> host must reject (fail closed).
	const boot1 = await harness.nextFrame((f) => f.type === "boot.decision");
	assert.equal(boot1.payload.canonicalCwd, projectCwd);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "boot.reply",
		payload: {
			requestId: boot1.payload.requestId,
			bootId: boot1.payload.bootId,
			canonicalCwd: "/tmp/some-other-cwd",
			choiceId: "trust_once",
		},
	});

	// Decision 2: let it time out without replying -> must fail closed.
	const boot2 = await harness.nextFrame((f) => f.type === "boot.decision");
	assert.equal(boot2.payload.title, "Trust project timeout?");

	// Decision 2b: unknown choiceId not in offered options -> must fail closed.
	const boot2b = await harness.nextFrame((f) => f.type === "boot.decision");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "boot.reply",
		payload: {
			requestId: boot2b.payload.requestId,
			bootId: boot2b.payload.bootId,
			canonicalCwd: boot2b.payload.canonicalCwd,
			choiceId: "forged_admin_approve",
		},
	});

	// Decision 3: reply with exact canonicalCwd + bootId + requestId.
	const boot3 = await harness.nextFrame((f) => f.type === "boot.decision");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "boot.reply",
		payload: {
			requestId: boot3.payload.requestId,
			bootId: boot3.payload.bootId,
			canonicalCwd: boot3.payload.canonicalCwd,
			choiceId: "trust_once",
		},
	});
	// Replay same requestId with "deny" -> must be ignored because one-shot!
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "boot.reply",
		payload: {
			requestId: boot3.payload.requestId,
			bootId: boot3.payload.bootId,
			canonicalCwd: boot3.payload.canonicalCwd,
			choiceId: "deny",
		},
	});

	// session_start confirm dialog arrives BEFORE host.ready without deadlocking!
	const dec = await harness.nextFrame((f) => f.type === "decision.open");
	assert.equal(dec.payload.kind, "confirm");
	assert.equal(dec.payload.blockedKind, "permission");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "decision.reply",
		payload: { requestId: dec.payload.requestId, confirmed: true },
	});

	const ready = await harness.nextFrame((f) => f.type === "host.ready");
	assert.equal(ready.payload.projectTrusted, true);
	assert.equal(sessionStartConfirmResult, true);

	assert.equal(observed[1].outcome.accepted, false);
	assert.equal(observed[1].outcome.reason, "binding_mismatch");
	assert.equal(observed[2].outcome.accepted, false);
	assert.equal(observed[2].outcome.timedOut, true);
	assert.equal(observed[3].outcome.accepted, false);
	assert.equal(observed[3].outcome.reason, "invalid_choice");
	assert.equal(observed[4].outcome.accepted, true);
	assert.equal(observed[4].outcome.choiceId, "trust_once");
});

test("stdin EOF lease shuts down host and fails closed on pending pre-trust decision", async (t) => {
	const lease = new PassThrough();
	let trustOutcome;
	let outcomeResolved;
	const outcomePromise = new Promise((resolve) => {
		outcomeResolved = resolve;
	});

	const harness = await createIpcHarness(
		t,
		(transport) =>
			new NativeHostServer({
				release: "0.25.0",
				transport,
				bootstrap: async (ctx) => {
					trustOutcome = await ctx.requestBootDecision({
						kind: "trust",
						cwd: "/tmp/lease-test",
						title: "Trust while parent dies?",
						options: [{ id: "trust_once", label: "Trust" }],
					});
					outcomeResolved(trustOutcome);
					throw new Error("cancelled by lease loss");
				},
			}),
		{ stdinLease: lease },
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-lease",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "boot.decision");

	// Parent dies -> stdin EOF lease closes.
	lease.end();
	const result = await outcomePromise;
	assert.equal(result.accepted, false);
	assert.equal(result.cancelled, true);
	assert.equal(result.reason, "stdin_eof_lease");
});

test("native-ui ExtensionUIContext supports standard dialogs/widgets/async editor read and fails closed on JS-TUI APIs", async (t) => {
	const sm = new FakeSessionManager("sess-ui");
	let capturedUi;

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			release: "0.25.0",
			transport,
			bootstrap: async (ctx) => {
				capturedUi = ctx.uiContext;
				return {
					sessionManager: sm,
					hasModel: true,
					projectTrusted: true,
					subscribe: () => () => {},
					bindExtensions: async () => {},
					prompt: async () => ({ disposition: "started" }),
					abort: async () => {},
				};
			},
		}),
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-ui",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	// Unsupported JS-TUI methods fail closed explicitly (NEVER return fake success).
	await assert.rejects(
		() => capturedUi.custom(() => ({ render: () => [] })),
		(err) => err instanceof NativeUiUnsupportedError && err.code === "NATIVE_UI_UNSUPPORTED" && err.method === "custom",
	);
	assert.throws(
		() => capturedUi.setEditorComponent(() => ({})),
		(err) => err instanceof NativeUiUnsupportedError && err.method === "setEditorComponent",
	);
	assert.throws(
		() => capturedUi.setFooter(() => ({})),
		(err) => err instanceof NativeUiUnsupportedError && err.method === "setFooter",
	);
	assert.throws(
		() => capturedUi.setHeader(() => ({})),
		(err) => err instanceof NativeUiUnsupportedError && err.method === "setHeader",
	);
	assert.throws(
		() => capturedUi.onTerminalInput(() => undefined),
		(err) => err instanceof NativeUiUnsupportedError && err.method === "onTerminalInput",
	);
	assert.throws(
		() => capturedUi.setWidget("bad", () => ({ render: () => [] })),
		(err) => err instanceof NativeUiUnsupportedError && err.method === "setWidget(component)",
	);

	// String[] widget succeeds.
	capturedUi.setWidget("progress", ["line 1", "line 2"], { placement: "belowEditor" });
	const widgetMsg = await harness.nextFrame((f) => f.type === "widget");
	assert.deepEqual(widgetMsg.payload, { key: "progress", lines: ["line 1", "line 2"], placement: "below_editor" });

	// Explicit async editor.read_text (no per-keystroke mirroring).
	assert.equal(capturedUi.getEditorText(), "");
	const readPromise = capturedUi.readEditorText();
	const readReq = await harness.nextFrame((f) => f.type === "editor.read_text");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "editor.read_text.reply",
		payload: { requestId: readReq.payload.requestId, draftRev: 7, text: "current draft" },
	});
	const readReply = await readPromise;
	assert.equal(readReply.text, "current draft");
	assert.equal(readReply.draftRev, 7);

	// Confirm timeout returns false (never true).
	const timedConfirm = await capturedUi.confirm("Approve?", "Run rm?", { timeout: 25 });
	assert.equal(timedConfirm, false);
});

test("history-view enforces K invalidation, tail-first doubly-bounded paging, hidden step budget, and cold-line pre-check", () => {
	const sm = new FakeSessionManager("sess-hist");
	sm.append({ id: "m1", type: "message", message: { role: "user", content: "old before compaction" } });
	sm.append({ id: "m2", type: "message", message: { role: "assistant", content: [{ type: "text", text: "kept-start" }] } });
	sm.append({ id: "sys1", type: "message", message: { role: "system", content: "system prompt hidden" } });
	sm.append({ id: "c1", type: "compaction", firstKeptEntryId: "m2", summary: "compacted summary" });

	// Insert 12 consecutive hidden entries to exercise step budget advancement.
	for (let i = 0; i < 12; i++) {
		sm.append({ id: `hid-${i}`, type: "usage" });
	}

	// Oversized cold entry (raw size 500 KiB > 8 KiB inline cap) must NOT call getEntryForScan during paging!
	const coldRaw = JSON.stringify({
		id: "cold-huge",
		type: "message",
		message: { role: "toolResult", toolCallId: "tc-9", content: [{ type: "text", text: "Z".repeat(5000) }] },
	});
	sm.append(
		{
			id: "cold-huge",
			type: "message",
			message: { role: "toolResult", toolCallId: "tc-9", parentToolCallId: "parent-1", content: [] },
		},
		{ rawBytes: 512 * 1024, rawPayload: coldRaw },
	);
	sm.append({
		id: "m3",
		type: "message",
		message: { role: "assistant", content: [{ type: "text", text: "latest reply" }] },
	});

	const view = new HistoryViewService(sm, {
		connectionId: "conn-hist",
		maxWalkSteps: 6,
		maxInlineEntryBytes: 8192,
	});

	// Tail-first open (maxItems=2) returns cold-huge (metadata-only!) + m3.
	const p1 = view.open({ viewKind: "chat", maxItems: 2, maxBytes: 128 * 1024, viewportGeneration: 1 });
	assert.equal(p1.stale, false);
	assert.deepEqual(
		p1.items.map((it) => it.entryId),
		["cold-huge", "m3"],
	);
	assert.equal(p1.items[0].oversized, true);
	assert.equal(p1.items[0].truncated, true);
	assert.equal(p1.items[0].bodyRef?.totalBytes, 512 * 1024);
	// Critical check: oversized cold entry was NEVER decoded via getEntryForScan!
	assert.equal(sm.decodedIds.includes("cold-huge"), false);

	// Segmented body.part reads directly from raw slice without decoding full JSON!
	const part = view.readBodyPart({
		snapshot: p1.snapshot,
		entryId: "cold-huge",
		byteOffset: 0,
		maxBytes: 64,
	});
	assert.equal(part.text, coldRaw.slice(0, 64));
	assert.equal(part.eof, false);
	assert.equal(sm.decodedIds.includes("cold-huge"), false);

	// Pure tail append MUST NOT invalidate older frozen snapshot K!
	sm.append({ id: "m4-live", type: "message", message: { role: "user", content: "new tail append" } });
	assert.equal(view.isSnapshotValid(p1.snapshot), true);

	// Step-budgeted backward walk over 12 hidden entries advances cursor cleanly without stalling.
	const p2 = view.before({ snapshot: p1.snapshot, cursor: p1.olderCursor, maxItems: 4, maxBytes: 128 * 1024 });
	assert.equal(p2.stale, false);
	assert.equal(p2.budgetExhausted, true);
	assert.equal(p2.skippedHidden, 6);
	assert.ok(p2.olderCursor);

	// Continue walking backward past remaining hidden entries -> reaches compaction c1 + kept m2 (omitting m1 & sys1!).
	const p3 = view.before({ snapshot: p1.snapshot, cursor: p2.olderCursor, maxItems: 4, maxBytes: 128 * 1024 });
	const p4 = p3.hasMoreOlder
		? view.before({ snapshot: p1.snapshot, cursor: p3.olderCursor, maxItems: 4, maxBytes: 128 * 1024 })
		: { items: [] };
	const olderIds = [...p4.items, ...p3.items].map((it) => it.entryId);
	assert.deepEqual(olderIds, ["c1", "m2"]);

	// Branch switch invalidates old K!
	sm.branchTo("m2");
	const stalePage = view.before({ snapshot: p1.snapshot, cursor: p1.olderCursor, maxItems: 2, maxBytes: 128 * 1024 });
	assert.equal(stalePage.stale, true);
	assert.deepEqual(stalePage.items, []);

	// Forward paging (after) and tree.children pagination on fresh snapshot.
	const fresh = view.open({ viewKind: "tree", maxItems: 2, maxBytes: 128 * 1024 });
	assert.equal(fresh.hasMoreOlder, true);
	const prevTree = view.before({ snapshot: fresh.snapshot, cursor: fresh.olderCursor, maxItems: 2, maxBytes: 128 * 1024 });
	assert.equal(prevTree.hasMoreNewer, true);
	const nextTree = view.after({ snapshot: fresh.snapshot, cursor: prevTree.newerCursor, maxItems: 2, maxBytes: 128 * 1024 });
	assert.deepEqual(
		nextTree.items.map((it) => it.entryId),
		fresh.items.map((it) => it.entryId),
	);
	const roots = view.readTreeChildren({ snapshot: fresh.snapshot, maxItems: 10 });
	assert.equal(roots.items.length, 1);
	assert.equal(roots.items[0].entryId, "m1");
	assert.equal(roots.items[0].childCount, 1);
});

test("history-view preserves multi-byte UTF-8 CJK/emoji boundaries in body.part and avoids page-tail stub degradation", () => {
	const sm = new FakeSessionManager("sess-utf8");
	const multiByteText = "前🎉中漢🚀后🌍测试";
	sm.append(
		{ id: "mb-cold", type: "message", message: { role: "user", content: multiByteText } },
		{ rawBytes: 20_000, rawPayload: multiByteText },
	);
	// Two ordinary 2.5 KiB messages (well below maxInlineEntryBytes=8192) on a tight 4 KiB page budget.
	sm.append({ id: "normal-1", type: "message", message: { role: "user", content: "X".repeat(2500) } });
	sm.append({ id: "normal-2", type: "message", message: { role: "assistant", content: [{ type: "text", text: "Y".repeat(2500) }] } });

	const view = new HistoryViewService(sm, {
		connectionId: "conn-utf8",
		maxInlineEntryBytes: 8192,
		maxPreviewChars: 4096,
	});

	// Tight 4 KiB page budget must deliver normal-2 intact and defer normal-1 intact to next page (NO truncation stub!).
	const page1 = view.open({ viewKind: "chat", maxItems: 10, maxBytes: 4096 });
	assert.deepEqual(
		page1.items.map((it) => it.entryId),
		["normal-2"],
	);
	assert.equal(page1.items[0].truncated, false);
	assert.ok(page1.items[0].body);

	const page2 = view.before({ snapshot: page1.snapshot, cursor: page1.olderCursor, maxItems: 10, maxBytes: 4096 });
	assert.deepEqual(
		page2.items.map((it) => it.entryId),
		["normal-1"],
	);
	assert.equal(page2.items[0].truncated, false);
	assert.ok(page2.items[0].body);

	// Reconstruct multi-byte UTF-8 cold entry with tiny maxBytes=5 straddling 3-byte CJK & 4-byte emoji boundaries.
	let reconstructed = "";
	let offset = 0;
	for (let guard = 0; guard < 32; guard++) {
		const part = view.readBodyPart({
			snapshot: page1.snapshot,
			entryId: "mb-cold",
			byteOffset: offset,
			maxBytes: 5,
		});
		assert.equal(part.text.includes("\uFFFD"), false, `chunk at offset ${offset} must not contain replacement char`);
		reconstructed += part.text;
		const consumed = Buffer.byteLength(part.text, "utf8");
		assert.ok(consumed > 0, "segmented read must advance byteOffset");
		offset += consumed;
		if (part.eof) break;
	}
	assert.equal(reconstructed, multiByteText);

	// Also verify in-memory block body.part UTF-8 boundary snapping.
	sm.append({ id: "mb-mem", type: "message", message: { role: "assistant", content: [{ type: "text", text: multiByteText }] } });
	const memSnap = view.currentSnapshotKey("chat");
	let memReconstructed = "";
	let memOffset = 0;
	for (let guard = 0; guard < 32; guard++) {
		const part = view.readBodyPart({
			snapshot: memSnap,
			entryId: "mb-mem",
			blockId: "0",
			byteOffset: memOffset,
			maxBytes: 5,
		});
		assert.equal(part.text.includes("\uFFFD"), false);
		memReconstructed += part.text;
		memOffset += Buffer.byteLength(part.text, "utf8");
		if (part.eof) break;
	}
	assert.equal(memReconstructed, multiByteText);
});

test("host keeps data lane latched in reset across routine credit until explicit history.open resync", async (t) => {
	const sm = new FakeSessionManager("sess-reset");
	let sessionListener;

	const harness = await createIpcHarness(
		t,
		(transport) =>
			new NativeHostServer({
				release: "0.25.0",
				transport,
				bootstrap: async () => ({
					sessionManager: sm,
					hasModel: true,
					projectTrusted: true,
					subscribe: (fn) => {
						sessionListener = fn;
						return () => {
							sessionListener = undefined;
						};
					},
					bindExtensions: async () => {},
					prompt: async () => ({ disposition: "started" }),
					abort: async () => {},
				}),
			}),
		{ dataCreditBytes: 0, maxDataQueueBytes: 512 },
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-rst",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	// Overflow data lane queue (dataCreditBytes=0, maxDataQueueBytes=512) -> emits reset_required.
	sessionListener({ type: "agent_start", runId: "r-rst" });
	sessionListener({ type: "message_update", runId: "r-rst", liveId: "l1", partId: "0", delta: "X".repeat(600) });
	const reset = await harness.nextFrame((f) => f.type === "reset_required");
	assert.equal(reset.payload.reason, "slow_consumer");
	assert.equal(harness.transport.isDataInReset, true);

	// In-flight routine credit must NOT prematurely unlatch dataInReset!
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "credit",
		payload: { lane: "data", bytes: 65_536 },
	});
	// Synchronize with an op.cancel ping on control lane so we know credit was processed.
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "sync-1",
		type: "op.cancel",
		payload: { targetRequestId: "none" },
	});
	await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sync-1");
	assert.equal(harness.transport.isDataInReset, true);

	// Explicit history.open resync clears dataInReset and delivers fresh history.page.
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "reopen-1",
		type: "history.open",
		payload: { viewKind: "chat", maxItems: 10, maxBytes: 65_536 },
	});
	const page = await harness.nextFrame((f) => f.type === "history.page" && f.id === "reopen-1");
	assert.equal(page.payload.stale, false);
	assert.equal(harness.transport.isDataInReset, false);
});

test("single-owner UDS rejects second client and abrupt disconnect fails closed on pending confirm", async (t) => {
	const sm = new FakeSessionManager("sess-disc");
	let capturedUi;

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			release: "0.25.0",
			transport,
			bootstrap: async (ctx) => {
				capturedUi = ctx.uiContext;
				return {
					sessionManager: sm,
					hasModel: true,
					projectTrusted: true,
					subscribe: () => () => {},
					bindExtensions: async () => {},
					prompt: async () => ({ disposition: "started" }),
					abort: async () => {},
				};
			},
		}),
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-disc",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	// A second client connecting to the same private socket must be rejected immediately.
	const secondClosed = await new Promise((resolve) => {
		const intruder = net.createConnection(harness.endpoint);
		intruder.once("close", () => resolve(true));
		intruder.once("error", () => resolve(true));
	});
	assert.equal(secondClosed, true);

	// Compaction append emits live view.invalidated event on control lane.
	sm.append({ id: "cmp-live", type: "compaction", firstKeptEntryId: "cmp-live", summary: "sum" });
	const inv = await harness.nextFrame((f) => f.type === "view.invalidated");
	assert.equal(inv.payload.reason, "compaction");

	// Pending permission confirm must return false (fail closed) on abrupt socket disconnect.
	const pendingConfirm = capturedUi.confirm("Danger", "Delete production?");
	await harness.nextFrame((f) => f.type === "decision.open");
	harness.socket.destroy();
	assert.equal(await pendingConfirm, false);
});

test("host strips messages/toolResults from agent_end/turn_end, emits post-append entry.link, and handles concurrent op.cancel", async (t) => {
	const sm = new FakeSessionManager("sess-stream");
	let sessionListener;
	let promptAborted = false;
	let releasePrompt;

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			release: "0.25.0",
			transport,
			bootstrap: async () => ({
				sessionManager: sm,
				hasModel: true,
				projectTrusted: true,
				subscribe: (fn) => {
					sessionListener = fn;
					return () => {
						sessionListener = undefined;
					};
				},
				bindExtensions: async () => {},
				prompt: async (_req, signal) => {
					signal.addEventListener("abort", () => {
						promptAborted = true;
						releasePrompt?.();
					});
					await new Promise((resolve) => {
						releasePrompt = resolve;
					});
					return { disposition: "started", runId: "run-9" };
				},
				abort: async () => {
					promptAborted = true;
					releasePrompt?.();
				},
				queryCompletions: async (q) => ({
					draftRev: q.draftRev,
					coordUnit: q.coordUnit,
					replaceStart: q.cursor - q.prefix.length,
					replaceEnd: q.cursor,
					items: [{ value: "src/tui-host/entry.ts", label: "entry.ts" }],
				}),
			}),
		}),
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-stream",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	// Start a slow prompt, then cancel it concurrently via op.cancel!
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "prompt-1",
		type: "turn.prompt",
		payload: { text: "long task" },
	});
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "cancel-1",
		type: "op.cancel",
		payload: { targetRequestId: "prompt-1", reason: "user_esc" },
	});
	const cancelResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "cancel-1");
	assert.equal(cancelResp.payload.ok, true);
	await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "prompt-1");
	assert.equal(promptAborted, true);

	// Emit streaming events + post-append entry.link + stripped turn_end/agent_end.
	sessionListener({ type: "agent_start", runId: "run-42" });
	sessionListener({
		type: "tool_execution_update",
		runId: "run-42",
		toolCallId: "tc-1/1",
		parentToolCallId: "tc-1",
		partialResult: { content: [{ type: "text", text: "A".repeat(9000) }] },
	});
	sm.append(
		{ id: "e-live-1", type: "message", message: { role: "assistant", content: [{ type: "text", text: "done" }] } },
		{ liveId: "live-42", durability: "written" },
	);
	sessionListener({
		type: "turn_end",
		messages: [{ role: "user", content: "giant payload" }, { role: "assistant", content: "giant reply" }],
		toolResults: [{ toolCallId: "tc-1/1", content: "huge tool result" }],
	});
	sessionListener({ type: "agent_end", messages: [{ role: "user" }, { role: "assistant" }], willRetry: false });
	sessionListener({ type: "agent_settled", runId: "run-42", aborted: false, willRetry: false, stopReason: "stop" });

	const toolPreview = await harness.nextFrame((f) => f.type === "tool.preview");
	assert.equal(toolPreview.payload.replace, true);
	assert.equal(toolPreview.payload.parentToolCallId, "tc-1");
	assert.equal(toolPreview.payload.truncated, true);
	assert.ok(toolPreview.payload.previewText.length <= 4096);
	assert.equal(toolPreview.payload.bodyRef?.totalBytes, 9000);

	const link = await harness.nextFrame((f) => f.type === "entry.link");
	assert.equal(link.payload.liveId, "live-42");
	assert.equal(link.payload.entryId, "e-live-1");
	assert.equal(link.payload.durability, "written");

	const settled = await harness.nextFrame((f) => f.type === "run.settled");
	assert.equal(settled.payload.turnCount, 1);
	assert.equal(settled.payload.messageCount, 2);
	assert.equal(settled.payload.toolResultCount, 1);
	assert.equal("messages" in settled.payload, false);
	assert.equal("toolResults" in settled.payload, false);

	// Completion query echoes draftRev and explicit coordUnit.
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-1",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 4,
			trigger: "mention",
			cursor: 9,
			coordUnit: "utf16_code_unit",
			prefix: "entry",
			lineText: "open @entry",
			limit: 10,
		},
	});
	const comp = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-1");
	assert.equal(comp.payload.draftRev, 4);
	assert.equal(comp.payload.coordUnit, "utf16_code_unit");
	assert.equal(comp.payload.items[0].value, "src/tui-host/entry.ts");
});

test("loading src/tui-host/entry.ts in a fresh Node process loads ZERO @earendil-works/pi-tui modules", () => {
	const entryUrl = new URL("../../src/tui-host/entry.ts", import.meta.url).href;
	const script = `
		import { registerHooks } from "node:module";
		const loaded = [];
		registerHooks({
			resolve(specifier, context, nextResolve) {
				loaded.push(specifier);
				return nextResolve(specifier, context);
			},
		});
		const mod = await import(${JSON.stringify(entryUrl)});
		const transport = new mod.NativeHostTransport({ stdinLease: null });
		const server = new mod.NativeHostServer({
			release: "0.25.0",
			transport,
			bootstrap: async () => { throw new Error("not started"); },
		});
		await server.shutdown("probe_done");
		const bad = loaded.filter((s) => s.includes("pi-tui") || s.includes("modes/interactive"));
		console.log(JSON.stringify({ totalResolved: loaded.length, bad }));
		if (bad.length > 0) process.exit(1);
	`;
	const output = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
		encoding: "utf8",
		cwd: repoRoot,
	});
	const parsed = JSON.parse(output.trim());
	assert.ok(parsed.totalResolved > 0);
	assert.deepEqual(parsed.bad, []);
});

test("cli host adapter models.list, models.refresh, and model.set use Pi 1.8.0 ModelRuntime methods", async () => {
	const catalog = [
		{
			provider: "openai",
			id: "gpt-5.4",
			name: "GPT-5.4",
			contextWindow: 200_000,
			reasoning: true,
			cost: { input: 2.5, output: 15, cacheRead: 0.25, cacheWrite: 0 },
		},
		{
			provider: "anthropic",
			id: "claude-sonnet-4-6",
			name: "Claude Sonnet 4.6",
			contextWindow: 1_000_000,
			reasoning: true,
			cost: { input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75 },
		},
	];
	let refreshCalls = 0;
	let getAvailableCalls = 0;
	let failAvailable = false;
	let activeModel = catalog[0];
	const setCalls = [];

	// Real Pi 1.8.0 ModelRuntime shape (getAvailable / getAvailableSnapshot / getAllModels / getModel / refresh; NO getAvailableModels).
	const modelRuntime = {
		async getAvailable() {
			getAvailableCalls++;
			if (failAvailable) throw new Error("transient refresh error");
			return catalog;
		},
		getAvailableSnapshot() {
			return catalog;
		},
		getAllModels() {
			return catalog;
		},
		getModel(provider, id) {
			return catalog.find((m) => m.provider === provider && m.id === id);
		},
		async refresh() {
			refreshCalls++;
			return { aborted: false, errors: new Map() };
		},
	};
	assert.equal("getAvailableModels" in modelRuntime, false);

	const sm = new FakeSessionManager("sess-models");
	const runtime = {
		session: {
			sessionManager: sm,
			get model() {
				return activeModel;
			},
			subscribe: () => () => {},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
			async setModel(model) {
				setCalls.push(model);
				activeModel = model;
			},
		},
		services: {
			settingsManager: { isProjectTrusted: () => true },
			modelRuntime,
		},
		dispose: async () => {},
	};

	const adapter = adaptRuntimeToAdapter(runtime, []);

	// 1. models.list uses getAvailable() and returns rich ModelChoice metadata.
	const listed = await adapter.handleControlOp("models.list", {});
	assert.equal(getAvailableCalls, 1);
	assert.equal(listed.models.length, 2);
	assert.equal(listed.models[0].provider, "openai");
	assert.equal(listed.models[0].modelId, "gpt-5.4");
	assert.equal(listed.models[0].displayName, "GPT-5.4");
	assert.equal(listed.models[0].contextWindow, 200_000);
	assert.equal(listed.models[0].reasoning, true);
	assert.deepEqual(listed.models[0].cost, catalog[0].cost);
	assert.equal(listed.models[0].inputCostPerM, 2.5);
	assert.equal(listed.models[0].outputCostPerM, 15);
	assert.equal(listed.models[0].isCurrent, true);
	assert.equal(listed.models[1].isCurrent, false);

	// 2. Transient getAvailable() error falls back to getAvailableSnapshot().
	failAvailable = true;
	const fallbackList = await adapter.handleControlOp("models.list", {});
	assert.equal(fallbackList.models.length, 2);
	failAvailable = false;

	// 3. models.refresh invokes modelRuntime.refresh() and returns fresh list.
	const refreshed = await adapter.handleControlOp("models.refresh", {});
	assert.equal(refreshCalls, 1);
	assert.equal(refreshed.models.length, 2);

	// 4. model.set resolves the real model object and passes it to session.setModel().
	const selected = await adapter.handleControlOp("model.set", {
		provider: "anthropic",
		modelId: "claude-sonnet-4-6",
	});
	assert.equal(setCalls.length, 1);
	assert.equal(setCalls[0], catalog[1]);
	assert.equal(selected.provider, "anthropic");
	assert.equal(selected.modelId, "claude-sonnet-4-6");
	assert.equal(selected.contextWindow, 1_000_000);
	assert.equal(selected.isCurrent, true);

	// 5. Unknown model fails with explicit error.
	await assert.rejects(
		() => adapter.handleControlOp("model.set", { provider: "openai", modelId: "does-not-exist" }),
		/Model not found: openai\/does-not-exist/,
	);
});
