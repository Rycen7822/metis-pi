import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { adaptRuntimeToAdapter, createBootPrompter } from "../../src/tui-host/cli.ts";
import { ExtensionRenderHost, resolveMetisPackageRoots } from "../../src/tui-host/ext-render.ts";
import { MetisBridgeRegistry } from "../../src/tui-host/metis-bridges/index.ts";
import { NativeUiController } from "../../src/tui-host/native-ui-context.ts";
import { extractBoundedToolDiff, summarizeToolArgsFor } from "../../src/tui-host/stream-helpers.ts";
import {
	BINARY_BLOB_KIND,
	BINARY_BLOCK_DELTA_CAPABILITY,
	DualLaneScheduler,
	HistoryViewService,
	NativeHostServer,
	NativeHostTransport,
	NativeUiUnsupportedError,
	PROTOCOL_MAJOR,
	PROTOCOL_SCHEMA_MANIFEST,
	WireFrameError,
	WireStreamDecoder,
	decodeBinaryBlockDeltaPayload,
	decodeBinaryFrame,
	decodeJsonLine,
	encodeBinaryBlockDeltaWireFrame,
	encodeBinaryFrame,
	encodeJsonLine,
	encodeWireFrame,
	sanitizeJsonValue,
	toWellFormedUtf8,
} from "../../src/tui-host/entry.ts";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const protocolManifestPath = path.join(repoRoot, "native", "tui", "crates", "metis-tui-protocol", "Cargo.toml");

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
			...(record.message
				? {
						message: {
							role: record.message.role,
							...(record.message.model !== undefined ? { model: record.message.model } : {}),
							...(record.message.responseModel !== undefined ? { responseModel: record.message.responseModel } : {}),
							...(record.message.usage !== undefined ? { usage: record.message.usage } : {}),
						},
					}
				: {}),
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

	const crlf = Buffer.concat([encoded.subarray(0, encoded.length - 1), Buffer.from("\r\n")]);
	assert.throws(() => decodeJsonLine(crlf, 4096), (err) => err instanceof WireFrameError && err.code === "CR_NOT_ALLOWED");

	const capped = new WireStreamDecoder(48, 64);
	assert.throws(
		() => capped.push(Buffer.from("{" + "a".repeat(60))),
		(err) => err instanceof WireFrameError && err.code === "LINE_TOO_LARGE",
	);
	assert.equal(capped.bufferedBytes, 0);

	const blob = { kind: BINARY_BLOB_KIND.IMAGE, payload: Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x00, 0x7b]) };
	const rawBin = encodeBinaryFrame(blob, 1024);
	assert.equal(rawBin.readUInt32LE(0), blob.payload.length);
	assert.equal(rawBin[4], BINARY_BLOB_KIND.IMAGE);
	const parsedBin = decodeBinaryFrame(rawBin, 1024);
	assert.equal(parsedBin.consumed, rawBin.length);
	assert.deepEqual(Array.from(parsedBin.frame.payload), Array.from(blob.payload));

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
	assert.equal(scheduler.pendingDataCount, 1);
	assert.equal(scheduler.enqueue(ctrl, snapshot), "enqueued");

	const first = scheduler.popNext();
	assert.equal(first?.envelope.type, "turn.abort");
	const second = scheduler.popNext();
	assert.equal(second?.envelope.type, "block.delta");
	assert.equal(second?.envelope.payload.delta, "hello");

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

	assert.equal(scheduler.isDataInReset, true);
	assert.equal(scheduler.ackDataReset(5), false);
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
				assert.equal(host.isReaderAttached, true);
				observed.push("bootstrap_start");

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

				const timedOut = await ctx.requestBootDecision({
					kind: "trust",
					cwd: projectCwd,
					title: "Trust project timeout?",
					options: [{ id: "trust_once", label: "Trust once" }],
					timeoutMs: 30,
				});
				observed.push({ step: "timeout", outcome: timedOut });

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

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-1",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	const negotiated = await harness.nextFrame((f) => f.type === "negotiated");
	assert.equal(negotiated.payload.mode, "native-ui");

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

	const boot2 = await harness.nextFrame((f) => f.type === "boot.decision");
	assert.equal(boot2.payload.title, "Trust project timeout?");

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

	capturedUi.setWidget("progress", ["line 1", "line 2"], { placement: "belowEditor" });
	const widgetMsg = await harness.nextFrame((f) => f.type === "widget");
	assert.deepEqual(widgetMsg.payload, { key: "progress", lines: ["line 1", "line 2"], placement: "below_editor" });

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

	const timedConfirm = await capturedUi.confirm("Approve?", "Run rm?", { timeout: 25 });
	assert.equal(timedConfirm, false);
});

test("history-view enforces K invalidation, tail-first doubly-bounded paging, hidden step budget, and cold-line pre-check", () => {
	const sm = new FakeSessionManager("sess-hist");
	sm.append({ id: "m1", type: "message", message: { role: "user", content: "old before compaction" } });
	sm.append({ id: "m2", type: "message", message: { role: "assistant", content: [{ type: "text", text: "kept-start" }] } });
	sm.append({ id: "sys1", type: "message", message: { role: "system", content: "system prompt hidden" } });
	sm.append({ id: "c1", type: "compaction", firstKeptEntryId: "m2", summary: "compacted summary" });

	for (let i = 0; i < 12; i++) {
		sm.append({ id: `hid-${i}`, type: "usage" });
	}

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

	const p1 = view.open({ viewKind: "chat", maxItems: 2, maxBytes: 128 * 1024, viewportGeneration: 1 });
	assert.equal(p1.stale, false);
	assert.deepEqual(
		p1.items.map((it) => it.entryId),
		["cold-huge", "m3"],
	);
	assert.equal(p1.items[0].oversized, true);
	assert.equal(p1.items[0].truncated, true);
	assert.equal(p1.items[0].bodyRef?.totalBytes, 512 * 1024);
	assert.equal(sm.decodedIds.includes("cold-huge"), false);

	const part = view.readBodyPart({
		snapshot: p1.snapshot,
		entryId: "cold-huge",
		byteOffset: 0,
		maxBytes: 64,
	});
	assert.equal(part.text, coldRaw.slice(0, 64));
	assert.equal(part.eof, false);
	assert.equal(sm.decodedIds.includes("cold-huge"), false);

	sm.append({ id: "m4-live", type: "message", message: { role: "user", content: "new tail append" } });
	assert.equal(view.isSnapshotValid(p1.snapshot), true);

	const p2 = view.before({ snapshot: p1.snapshot, cursor: p1.olderCursor, maxItems: 4, maxBytes: 128 * 1024 });
	assert.equal(p2.stale, false);
	assert.equal(p2.budgetExhausted, true);
	assert.equal(p2.skippedHidden, 6);
	assert.ok(p2.olderCursor);

	const p3 = view.before({ snapshot: p1.snapshot, cursor: p2.olderCursor, maxItems: 4, maxBytes: 128 * 1024 });
	const p4 = p3.hasMoreOlder
		? view.before({ snapshot: p1.snapshot, cursor: p3.olderCursor, maxItems: 4, maxBytes: 128 * 1024 })
		: { items: [] };
	const olderIds = [...p4.items, ...p3.items].map((it) => it.entryId);
	assert.deepEqual(olderIds, ["m1", "m2", "c1"]);
	let mp = view.open({ viewKind: "model_projection", maxItems: 20, maxBytes: 128 * 1024, viewportGeneration: 2 });
	const mpIds = [...mp.items.map((it) => it.entryId)];
	while (mp.hasMoreOlder && mp.olderCursor) {
		mp = view.before({ snapshot: mp.snapshot, cursor: mp.olderCursor, maxItems: 20, maxBytes: 128 * 1024 });
		mpIds.unshift(...mp.items.map((it) => it.entryId));
	}
	assert.equal(mpIds[0], "c1");
	assert.equal(mpIds[1], "m2");
	assert.equal(mpIds.includes("m1"), false);

	sm.branchTo("m2");
	const stalePage = view.before({ snapshot: p1.snapshot, cursor: p1.olderCursor, maxItems: 2, maxBytes: 128 * 1024 });
	assert.equal(stalePage.stale, true);
	assert.deepEqual(stalePage.items, []);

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
	assert.equal(roots.items[0].preview, "old before compaction");
	const branchChildren = view.readTreeChildren({ snapshot: fresh.snapshot, parentId: "m1", maxItems: 10 });
	assert.equal(branchChildren.items.length, 1);
	assert.equal(branchChildren.items[0].preview, "kept-start");

	const smThink = new FakeSessionManager("sess-think");
	const longThinking = "Let me reason step by step. ".repeat(12);
	smThink.append({ id: "u1", type: "message", message: { role: "user", content: "Compare A vs B" } });
	smThink.append({
		id: "a1",
		parentId: "u1",
		type: "message",
		message: {
			role: "assistant",
			content: [
				{ type: "thinking", thinking: longThinking },
				{ type: "text", text: "Recommend option A" },
			],
		},
	});
	smThink.append({
		id: "a2",
		parentId: "u1",
		type: "message",
		message: {
			role: "assistant",
			content: [
				{ type: "thinking", thinking: longThinking },
				{ type: "text", text: "Recommend option B" },
			],
		},
	});
	smThink.append({
		id: "a3",
		parentId: "u1",
		type: "message",
		message: {
			role: "assistant",
			content: [
				{ type: "thinking", thinking: longThinking },
				{ type: "toolCall", id: "tc-1", name: "read" },
			],
		},
	});
	const thinkView = new HistoryViewService(smThink, { connectionId: "conn-think" });
	const thinkOpen = thinkView.open({ viewKind: "tree", maxItems: 10, maxBytes: 128 * 1024 });
	const replies = thinkView.readTreeChildren({ snapshot: thinkOpen.snapshot, parentId: "u1", maxItems: 10 });
	assert.deepEqual(
		replies.items.map((it) => it.preview),
		["Recommend option A", "Recommend option B", "[tool:read]"],
	);
});

test("history-view preserves multi-byte UTF-8 CJK/emoji boundaries in body.part and avoids page-tail stub degradation", () => {
	const sm = new FakeSessionManager("sess-utf8");
	const multiByteText = "前🎉中漢🚀后🌍测试";
	sm.append(
		{ id: "mb-cold", type: "message", message: { role: "user", content: multiByteText } },
		{ rawBytes: 20_000, rawPayload: multiByteText },
	);
	sm.append({ id: "normal-1", type: "message", message: { role: "user", content: "X".repeat(2500) } });
	sm.append({ id: "normal-2", type: "message", message: { role: "assistant", content: [{ type: "text", text: "Y".repeat(2500) }] } });

	const view = new HistoryViewService(sm, {
		connectionId: "conn-utf8",
		maxInlineEntryBytes: 8192,
		maxPreviewChars: 4096,
	});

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

	sessionListener({ type: "agent_start", runId: "r-rst" });
	sessionListener({ type: "message_update", runId: "r-rst", liveId: "l1", partId: "0", delta: "X".repeat(600) });
	const reset = await harness.nextFrame((f) => f.type === "reset_required");
	assert.equal(reset.payload.reason, "slow_consumer");
	assert.equal(harness.transport.isDataInReset, true);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "credit",
		payload: { lane: "data", bytes: 65_536 },
	});
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "sync-1",
		type: "op.cancel",
		payload: { targetRequestId: "none" },
	});
	await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sync-1");
	assert.equal(harness.transport.isDataInReset, true);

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

	const secondClosed = await new Promise((resolve) => {
		const intruder = net.createConnection(harness.endpoint);
		intruder.once("close", () => resolve(true));
		intruder.once("error", () => resolve(true));
	});
	assert.equal(secondClosed, true);

	sm.append({ id: "u-err-1", type: "message", message: { role: "user", content: "hello" } });
	sm.append({ id: "a-err-1", parentId: "u-err-1", type: "message", message: { role: "assistant", content: "hi" } });
	sm.append({ id: "u-err-2", parentId: "a-err-1", type: "message", message: { role: "user", content: "next" } });
	sm.append({
		id: "a-err-2",
		parentId: "u-err-2",
		type: "message",
		message: { role: "assistant", stopReason: "error", errorMessage: "high demand", content: [] },
	});
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "open-chat-ce",
		type: "history.open",
		payload: { viewKind: "chat", maxItems: 2, maxBytes: 64 * 1024, viewportGeneration: 1 },
	});
	const pageBeforeCe = await harness.nextFrame((f) => f.type === "history.page" && f.id === "open-chat-ce");
	assert.equal(pageBeforeCe.payload.stale, false);
	assert.ok(pageBeforeCe.payload.olderCursor);

	sm.append({ id: "ce-retry", parentId: "a-err-2", type: "context_edit", targetId: "a-err-2", replacement: null });
	const ceLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "ce-retry");
	assert.equal(ceLink.payload.entryType, "context_edit");

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "before-after-ce",
		type: "history.before",
		payload: {
			snapshot: pageBeforeCe.payload.snapshot,
			cursor: pageBeforeCe.payload.olderCursor,
			maxItems: 2,
			maxBytes: 64 * 1024,
			viewportGeneration: 1,
		},
	});
	const olderAfterCe = await harness.nextFrame((f) => f.type === "history.page" && f.id === "before-after-ce");
	assert.equal(olderAfterCe.payload.stale, false, "chat pagination snapshot must stay valid across context_edit");
	assert.deepEqual(
		olderAfterCe.payload.items.map((it) => it.entryId),
		["u-err-1", "a-err-1"],
	);

	sm.append({ id: "cmp-live", parentId: "ce-retry", type: "compaction", firstKeptEntryId: "cmp-live", summary: "sum" });
	const inv = await harness.nextFrame((f) => f.type === "view.invalidated");
	assert.equal(inv.payload.reason, "compaction");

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

test("cli host adapter models.list, models.refresh, and model.set use Pi 1.11.0 ModelRuntime methods", async () => {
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

	failAvailable = true;
	const fallbackList = await adapter.handleControlOp("models.list", {});
	assert.equal(fallbackList.models.length, 2);
	failAvailable = false;

	const refreshed = await adapter.handleControlOp("models.refresh", {});
	assert.equal(refreshCalls, 1);
	assert.equal(refreshed.models.length, 2);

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

	await assert.rejects(
		() => adapter.handleControlOp("model.set", { provider: "openai", modelId: "does-not-exist" }),
		/Model not found: openai\/does-not-exist/,
	);
});

test("NativeHostServer subscribes to SessionManager and session events before bindExtensions runs", async (t) => {
	const sm = new FakeSessionManager("sess-order");
	let sessionListener = null;
	let hadListenersDuringBind = false;

	const harness = await createIpcHarness(t, (transport) => {
		return new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => ({
				sessionManager: sm,
				hasModel: true,
				projectTrusted: true,
				subscribe: (fn) => {
					sessionListener = fn;
					return () => {
						sessionListener = null;
					};
				},
				bindExtensions: async () => {
					hadListenersDuringBind = sm.listeners.size > 0 && typeof sessionListener === "function";
					sm.append({ id: "e-bind", type: "custom", customType: "init" });
				},
				prompt: async () => ({ disposition: "started", runId: "r-bind" }),
				abort: async () => {},
			}),
		});
	});

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-order",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "negotiated");
	const link = await harness.nextFrame((f) => f.type === "entry.link");
	await harness.nextFrame((f) => f.type === "host.ready");
	assert.equal(hadListenersDuringBind, true);
	assert.equal(link.payload.entryId, "e-bind");
});

test("adaptRuntimeToAdapter allocates distinct liveIds across assistant -> tool -> assistant turns and links each entry", async (t) => {
	const sm = new FakeSessionManager("sess-liveid");
	const rawAppendListeners = new Set();
	const piSm = {
		getSessionId: () => sm.getSessionId(),
		getLeafId: () => sm.getLeafId(),
		getEntryMetadata: (id) => sm.getEntryMetadata(id),
		getEntriesMetadata: () => sm.getEntriesMetadata(),
		getBranchMetadata: (fromId) => sm.getBranchMetadata(fromId),
		getStoreGeneration: () => sm.getStoreGeneration(),
		getBranchViewEpoch: () => sm.getBranchViewEpoch(),
		onEntryAppended(fn) {
			rawAppendListeners.add(fn);
			return () => rawAppendListeners.delete(fn);
		},
	};
	const emitPiAppend = (entry) => {
		sm.append(entry, { emitAppend: false });
		for (const fn of rawAppendListeners) fn({ entry, durability: "written" });
	};
	let piSub = null;
	const runtime = {
		session: {
			sessionManager: piSm,
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe(fn) {
				piSub = fn;
				return () => {
					piSub = null;
				};
			},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => adaptRuntimeToAdapter(runtime, []),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-liveid",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	piSub({ type: "agent_start" });
	piSub({ type: "message_start", message: { role: "assistant" } });
	piSub({
		type: "message_update",
		assistantMessageEvent: { type: "text_delta", delta: "Calling tool", contentIndex: 0 },
	});
	emitPiAppend({ id: "e-a1", type: "message", message: { role: "assistant", content: [] } });
	piSub({ type: "tool_execution_start", toolCallId: "tc-1", toolName: "bash", args: { command: "pwd" } });
	piSub({ type: "tool_execution_end", toolCallId: "tc-1", toolName: "bash", isError: false, result: { content: [] } });
	emitPiAppend({ id: "e-t1", type: "message", message: { role: "toolResult", toolCallId: "tc-1", content: [] } });
	piSub({ type: "message_start", message: { role: "assistant" } });
	piSub({
		type: "message_update",
		assistantMessageEvent: { type: "text_delta", delta: "All done", contentIndex: 0 },
	});
	emitPiAppend({ id: "e-a2", type: "message", message: { role: "assistant", content: [] } });
	piSub({ type: "agent_end", messages: [{ role: "assistant" }], willRetry: false });
	piSub({ type: "agent_settled", aborted: false, willRetry: false });

	const started = await harness.nextFrame((f) => f.type === "run.started");
	assert.equal(started.lane, "control");
	const d1 = await harness.nextFrame((f) => f.type === "block.delta" && f.payload.delta === "Calling tool");
	const l1 = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "e-a1");
	const lt = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "e-t1");
	const d2 = await harness.nextFrame((f) => f.type === "block.delta" && f.payload.delta === "All done");
	const l2 = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "e-a2");
	const settled = await harness.nextFrame((f) => f.type === "run.settled");

	assert.notEqual(d1.payload.liveId, d2.payload.liveId);
	assert.equal(l1.payload.liveId, d1.payload.liveId);
	assert.equal(lt.payload.liveId, "tc-1");
	assert.equal(l2.payload.liveId, d2.payload.liveId);
	assert.equal(settled.lane, "control");
	assert.equal(settled.payload.runId, started.payload.runId);
});

test("cli host adapter handles --resume, /resume (sessionId -> path), /fork, /clone, and startup prompt", async (t) => {
	const sessions = [
		{
			id: "sess-a",
			path: "/tmp/sessions/sess-a.jsonl",
			cwd: "/repo/app",
			name: "Alpha Work",
			modified: new Date("2026-12-01T10:00:00.000Z"),
			messageCount: 4,
			firstMessage: "First alpha message\nsecond line",
		},
		{
			id: "sess-b",
			path: "/tmp/sessions/sess-b.jsonl",
			cwd: "/repo/app",
			modified: new Date("2026-12-02T10:00:00.000Z"),
			messageCount: 1,
			firstMessage: "Beta question",
		},
	];
	const bootDecisions = [];
	const bootPrompter = createBootPrompter(
		{
			bootId: "b1",
			connectionId: "c1",
			uiContext: { notify() {} },
			requestBootDecision: async (req) => {
				bootDecisions.push(req);
				return { accepted: true, choiceId: req.options[0]?.id, cancelled: false, timedOut: false };
			},
		},
		async () => sessions,
	);
	const chosenResumePath = await bootPrompter.selectResumeSession("/repo/app", "/tmp/sessions");
	assert.equal(chosenResumePath, "/tmp/sessions/sess-a.jsonl");
	assert.equal(bootDecisions.length, 1);
	assert.equal(bootDecisions[0].kind, "resume");
	assert.equal(bootDecisions[0].options.length, 2);
	assert.equal(bootDecisions[0].options[0].id, "/tmp/sessions/sess-a.jsonl");
	assert.equal(bootDecisions[0].options[0].label, "Alpha Work");

	const sm = new FakeSessionManager("sess-init");
	sm.append({ id: "u1", type: "message", message: { role: "user", content: "First turn" } }, { emitAppend: false });
	sm.append({ id: "a1", type: "message", message: { role: "assistant", content: "Reply" } }, { emitAppend: false });
	const switchedPaths = [];
	const forkCalls = [];
	const promptCalls = [];
	const runtime = {
		session: {
			sessionManager: {
				getSessionId: () => sm.getSessionId(),
				getLeafId: () => sm.getLeafId(),
				getCwd: () => "/repo/app",
				getCustomSessionDir: () => "/tmp/sessions",
				getEntryMetadata: (id) => sm.getEntryMetadata(id),
				getEntriesMetadata: () => sm.getEntriesMetadata(),
				getBranchMetadata: (fromId) => sm.getBranchMetadata(fromId),
				getStoreGeneration: () => sm.getStoreGeneration(),
				getBranchViewEpoch: () => sm.getBranchViewEpoch(),
			},
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe: () => () => {},
			bindExtensions: async () => {},
			getUserMessagesForForking: () => [{ entryId: "u1", text: "First turn" }],
			prompt: async (text, opts) => {
				promptCalls.push({ text, opts });
			},
			abort: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		async switchSession(sessionPath) {
			switchedPaths.push(sessionPath);
			sm.sessionId = "sess-a";
			return { cancelled: false };
		},
		async fork(entryId, opts) {
			forkCalls.push({ entryId, opts });
			sm.sessionId = opts?.position === "at" ? "sess-cloned" : "sess-forked";
			return { cancelled: false, selectedText: opts?.position === "at" ? undefined : "First turn" };
		},
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () =>
				adaptRuntimeToAdapter(runtime, [], {
					listSessions: async () => sessions,
					sessionDir: "/tmp/sessions",
					initialPrompt: {
						text: "Summarize attached image",
						images: [{ type: "image", data: "AA==", mimeType: "image/png" }],
						extraMessages: ["Follow up task"],
					},
				}),
		}),
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-s4",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");
	await new Promise((r) => setTimeout(r, 20));
	assert.equal(promptCalls.length, 2);
	assert.equal(promptCalls[0].text, "Summarize attached image");
	assert.equal(promptCalls[0].opts?.images?.[0]?.mimeType, "image/png");
	assert.equal(promptCalls[1].text, "Follow up task");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "list-1", type: "session.list", payload: { params: {} } });
	const listResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "list-1");
	assert.equal(listResp.payload.ok, true);
	assert.equal(listResp.payload.result.sessions.length, 2);
	assert.equal(listResp.payload.result.sessions[0].sessionId, "sess-a");
	assert.equal(listResp.payload.result.sessions[0].path, "/tmp/sessions/sess-a.jsonl");

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "switch-1",
		type: "session.switch",
		payload: { params: { sessionId: "sess-a" } },
	});
	const switchReplaced = await harness.nextFrame((f) => f.type === "session.replaced" && f.payload.reason === "session.switch");
	const switchResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "switch-1");
	assert.equal(switchResp.payload.ok, true);
	assert.equal(switchReplaced.payload.snapshot.sessionId, "sess-a");
	assert.deepEqual(switchedPaths, ["/tmp/sessions/sess-a.jsonl"]);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "fork-1", type: "session.fork", payload: { params: {} } });
	const forkDialog = await harness.nextFrame((f) => f.type === "decision.open");
	assert.equal(forkDialog.payload.kind, "select");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "decision.reply",
		payload: { requestId: forkDialog.payload.requestId, accepted: true, choiceId: forkDialog.payload.options[0].id },
	});
	const editorSet = await harness.nextFrame((f) => f.type === "editor.set_text");
	const forkReplaced = await harness.nextFrame((f) => f.type === "session.replaced" && f.payload.reason === "session.fork");
	const forkResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "fork-1");
	assert.equal(editorSet.payload.text, "First turn");
	assert.equal(forkReplaced.payload.snapshot.sessionId, "sess-forked");
	assert.equal(forkResp.payload.ok, true);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "clone-1", type: "session.clone", payload: { params: {} } });
	const cloneReplaced = await harness.nextFrame((f) => f.type === "session.replaced" && f.payload.reason === "session.clone");
	const cloneResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "clone-1");
	assert.equal(cloneReplaced.payload.snapshot.sessionId, "sess-cloned");
	assert.equal(cloneResp.payload.ok, true);
	assert.deepEqual(forkCalls, [
		{ entryId: "u1", opts: undefined },
		{ entryId: "a1", opts: { position: "at" } },
	]);
});

test("cli host adapter runs real auth.list_providers, auth.login_begin, auth.login_reply, and auth.logout", async (t) => {
	const storedCreds = new Map();
	let activeModel = undefined;
	const catalog = [{ provider: "openai", id: "gpt-5.4", name: "GPT-5.4" }];
	const modelRuntime = {
		getProviders: () => [
			{ id: "openai", name: "OpenAI", auth: { apiKey: { name: "OpenAI API key", login: async () => {} } } },
			{ id: "ambient-only", name: "Ambient", auth: { apiKey: { name: "Env only" } } },
		],
		getProvider(id) {
			return this.getProviders().find((p) => p.id === id);
		},
		hasConfiguredAuth: (id) => storedCreds.has(id),
		listCredentials: async () => [...storedCreds.entries()].map(([providerId, type]) => ({ providerId, type })),
		getAvailable: async () => (storedCreds.has("openai") ? catalog : []),
		refresh: async () => ({ aborted: false, errors: new Map() }),
		async login(providerId, type, interaction) {
			const secret = await interaction.prompt({ type: "secret", message: `Enter ${providerId} API key:` });
			if (!secret.startsWith("sk-")) throw new Error("Invalid API key format");
			storedCreds.set(providerId, type);
			return { type, key: secret };
		},
		async logout(providerId) {
			storedCreds.delete(providerId);
		},
	};
	const sm = new FakeSessionManager("sess-auth");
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
			async setModel(m) {
				activeModel = m;
			},
		},
		services: { settingsManager: { isProjectTrusted: () => true }, modelRuntime },
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => adaptRuntimeToAdapter(runtime, []),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "hello-auth",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	const ready = await harness.nextFrame((f) => f.type === "host.ready");
	assert.equal(ready.payload.needsLogin, true);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "ap-1", type: "auth.list_providers", payload: { params: {} } });
	const provResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ap-1");
	assert.equal(provResp.payload.ok, true);
	assert.deepEqual(
		provResp.payload.result.providers.map((p) => p.id),
		["openai"],
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ab-1",
		type: "auth.login_begin",
		payload: { provider: "openai" },
	});
	const beginResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ab-1");
	assert.equal(beginResp.payload.ok, true);
	assert.equal(beginResp.payload.result.done, false);
	assert.equal(beginResp.payload.result.mode, "api_key");
	assert.ok(beginResp.payload.result.loginId);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ar-bad",
		type: "auth.login_reply",
		payload: { loginId: beginResp.payload.result.loginId, value: "bad-key", cancelled: false },
	});
	const badResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ar-bad");
	assert.equal(badResp.payload.ok, false);
	assert.match(badResp.payload.error.message, /Invalid API key format/);
	assert.equal(storedCreds.has("openai"), false);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ab-2",
		type: "auth.login_begin",
		payload: { provider: "openai" },
	});
	const begin2 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ab-2");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ar-ok",
		type: "auth.login_reply",
		payload: { loginId: begin2.payload.result.loginId, value: "sk-valid-123", cancelled: false },
	});
	const okResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ar-ok");
	assert.equal(okResp.payload.ok, true);
	assert.equal(okResp.payload.result.done, true);
	assert.equal(okResp.payload.result.model.modelId, "gpt-5.4");
	assert.equal(storedCreds.get("openai"), "api_key");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "ac-1", type: "auth.list_credentials", payload: { params: {} } });
	const credsResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ac-1");
	assert.equal(credsResp.payload.ok, true);
	assert.equal(credsResp.payload.result.credentials[0].provider, "openai");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "ao-1", type: "auth.logout", payload: { provider: "openai" } });
	const outResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ao-1");
	assert.equal(outResp.payload.ok, true);
	assert.equal(storedCreds.has("openai"), false);
});

test("session.list and --resume paginate >256 KiB catalogs under control credit and stay reachable", async (t) => {
	const total = 900;
	const hugeSessions = Array.from({ length: total }, (_, i) => ({
		id: `sess-${String(i).padStart(4, "0")}`,
		path: `/home/runner/workspace/long-project-path/.pi/sessions/sess-${String(i).padStart(4, "0")}.jsonl`,
		cwd: "/home/runner/workspace/long-project-path",
		name: `Session #${i}`,
		modified: new Date(1_700_000_000_000 + i * 1000),
		messageCount: i + 1,
		firstMessage: `Prompt ${i}: ${"x".repeat(110)}`,
	}));
	assert.ok(Buffer.byteLength(JSON.stringify(hugeSessions), "utf8") > 256 * 1024);

	let bootPageCount = 0;
	const bootPrompter = createBootPrompter(
		{
			bootId: "b-huge",
			connectionId: "c-huge",
			uiContext: { notify() {} },
			requestBootDecision: async (req) => {
				bootPageCount += 1;
				const frameBytes = Buffer.byteLength(JSON.stringify(req), "utf8");
				assert.ok(frameBytes < 68 * 1024, `boot.decision frame exceeded budget: ${frameBytes}`);
				const last = req.options[req.options.length - 1];
				if (last?.id.startsWith("__more__:")) {
					return { accepted: true, choiceId: last.id, cancelled: false, timedOut: false };
				}
				return { accepted: true, choiceId: last.id, cancelled: false, timedOut: false };
			},
		},
		async () => hugeSessions,
	);
	const pickedPath = await bootPrompter.selectResumeSession("/home/runner/workspace/long-project-path");
	assert.ok(bootPageCount >= 2);
	assert.equal(pickedPath, hugeSessions[total - 1].path);

	const sm = new FakeSessionManager("sess-init");
	const switched = [];
	const runtime = {
		session: {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe: () => () => {},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		async switchSession(p) {
			switched.push(p);
			sm.sessionId = "sess-0899";
			return { cancelled: false };
		},
		dispose: async () => {},
	};
	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => adaptRuntimeToAdapter(runtime, [], { listSessions: async () => hugeSessions }),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-huge",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	const collected = [];
	let cursor;
	let pages = 0;
	for (;;) {
		const id = `sl-${pages}`;
		harness.send({
			v: PROTOCOL_MAJOR,
			lane: "control",
			id,
			type: "session.list",
			payload: { params: cursor ? { cursor } : {} },
		});
		const resp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === id);
		assert.equal(resp.payload.ok, true);
		const wireBytes = Buffer.byteLength(JSON.stringify(resp), "utf8") + 1;
		assert.ok(wireBytes < 68 * 1024, `session.list frame exceeded budget: ${wireBytes}`);
		harness.send({ v: PROTOCOL_MAJOR, lane: "control", type: "credit", payload: { lane: "control", bytes: wireBytes } });
		assert.deepEqual(resp.payload.result.capabilities, { rename: true, delete: true });
		collected.push(...resp.payload.result.sessions);
		pages += 1;
		if (!resp.payload.result.hasMore) break;
		cursor = resp.payload.result.nextCursor;
	}
	assert.ok(pages >= 4);
	assert.equal(collected.length, total);
	assert.equal(collected[total - 1].sessionId, "sess-0899");

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "sw-last",
		type: "session.switch",
		payload: { params: { sessionId: "sess-0899" } },
	});
	const swResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sw-last");
	assert.equal(swResp.payload.ok, true);
	assert.deepEqual(switched, [hugeSessions[total - 1].path]);
});

test("async device_code OAuth pushes terminal response on success, failure, and stays silent on cancel", async (t) => {
	let activeModel = undefined;
	let resolveLogin;
	let rejectLogin;
	const catalog = [{ provider: "github-copilot", id: "gpt-4.1", name: "GPT-4.1" }];
	const modelRuntime = {
		getProviders: () => [
			{ id: "github-copilot", name: "GitHub Copilot", auth: { oauth: { name: "GitHub OAuth" } } },
		],
		getProvider(id) {
			return this.getProviders().find((p) => p.id === id);
		},
		getAvailable: async () => catalog,
		refresh: async () => ({ aborted: false, errors: new Map() }),
		async login(_providerId, _type, interaction) {
			interaction.notify({
				type: "device_code",
				userCode: "ABCD-1234",
				verificationUri: "https://github.com/login/device",
			});
			await new Promise((resolve, reject) => {
				resolveLogin = resolve;
				rejectLogin = reject;
				interaction.signal.addEventListener("abort", () => reject(new Error("Login cancelled")), { once: true });
			});
			return { type: "oauth", access: "tok" };
		},
	};
	const sm = new FakeSessionManager("sess-oauth");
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
			async setModel(m) {
				activeModel = m;
			},
		},
		services: { settingsManager: { isProjectTrusted: () => true }, modelRuntime },
		dispose: async () => {},
	};
	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async (ctx) => adaptRuntimeToAdapter(runtime, [], { sendAuthResult: ctx.sendAuthResult }),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-oauth",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "dc-1", type: "auth.login_begin", payload: { provider: "github-copilot" } });
	const b1 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "dc-1");
	assert.equal(b1.payload.ok, true);
	assert.equal(b1.payload.result.mode, "device_code");
	const lid1 = b1.payload.result.loginId;
	resolveLogin();
	const done1 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === `auth-done:${lid1}`);
	assert.equal(done1.payload.ok, true);
	assert.equal(done1.payload.result.done, true);
	assert.equal(done1.payload.result.model.modelId, "gpt-4.1");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "dc-2", type: "auth.login_begin", payload: { provider: "github-copilot" } });
	const b2 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "dc-2");
	const lid2 = b2.payload.result.loginId;
	rejectLogin(new Error("Device code expired"));
	const fail2 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === `auth-done:${lid2}`);
	assert.equal(fail2.payload.ok, false);
	assert.match(fail2.payload.error.message, /Device code expired/);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "dc-3", type: "auth.login_begin", payload: { provider: "github-copilot" } });
	const b3 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "dc-3");
	const lid3 = b3.payload.result.loginId;
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "dc-cancel", type: "auth.login_cancel", payload: { loginId: lid3 } });
	const cancelResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "dc-cancel");
	assert.equal(cancelResp.payload.ok, true);
	assert.equal(cancelResp.payload.result.cancelled, true);
});

test("DualLaneScheduler caps coalesced block.delta frames at the data-credit window", () => {
	const windowBytes = 512 * 1024;
	const scheduler = new DualLaneScheduler({
		dataCreditBytes: windowBytes,
		maxDataQueueBytes: windowBytes * 2,
		maxLineBytes: 1024 * 1024,
	});
	const chunk = "a".repeat(100_000);
	for (let i = 0; i < 6; i++) {
		const res = scheduler.enqueue({
			v: PROTOCOL_MAJOR,
			lane: "data",
			seq: i + 1,
			type: "block.delta",
			payload: { runId: "r1", liveId: "m1", partId: "0", blockKind: "text", offset: i * 100_000, delta: chunk },
		});
		assert.equal(res, "enqueued");
	}
	let totalDeltaBytes = 0;
	let frames = 0;
	for (;;) {
		const item = scheduler.popNext();
		if (!item) break;
		assert.ok(item.encoded.length <= windowBytes);
		totalDeltaBytes += Buffer.byteLength(item.envelope.payload.delta, "utf8");
		frames += 1;
		scheduler.grantCredit("data", item.encoded.length);
	}
	assert.equal(totalDeltaBytes, 600_000);
	assert.ok(frames >= 2);
});

test("cli host adapter waits for real agent_settled (not agent_end) and persists settings.get/update", async (t) => {
	let piSub = null;
	let compactionEnabled = true;
	let hideThinking = false;
	let flushed = 0;
	const sm = new FakeSessionManager("sess-settle");
	const runtime = {
		session: {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe(fn) {
				piSub = fn;
				return () => {
					piSub = null;
				};
			},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
		},
		services: {
			settingsManager: {
				isProjectTrusted: () => true,
				getCompactionEnabled: () => compactionEnabled,
				setCompactionEnabled: (v) => {
					compactionEnabled = v;
				},
				getHideThinkingBlock: () => hideThinking,
				setHideThinkingBlock: (v) => {
					hideThinking = v;
				},
				flush: async () => {
					flushed += 1;
				},
			},
		},
		dispose: async () => {},
	};
	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => adaptRuntimeToAdapter(runtime, []),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-settle",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	piSub({ type: "agent_start" });
	const started = await harness.nextFrame((f) => f.type === "run.started");
	piSub({ type: "agent_end", messages: [{ role: "assistant" }], willRetry: true });

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sg-1", type: "settings.get", payload: { params: {} } });
	const sgResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sg-1");
	assert.equal(sgResp.payload.ok, true);
	assert.equal(sgResp.payload.result.compactionEnabled, true);
	assert.equal(sgResp.payload.result.hideThinkingBlock, false);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "su-1",
		type: "settings.update",
		payload: { patch: { compactionEnabled: false, "ui.thinkingMode": "hidden" } },
	});
	const suResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "su-1");
	assert.equal(suResp.payload.ok, true);
	assert.equal(compactionEnabled, false);
	assert.equal(hideThinking, true);
	assert.equal(flushed, 1);

	piSub({ type: "agent_settled", aborted: true, willRetry: false });
	const settled = await harness.nextFrame((f) => f.type === "run.settled");
	assert.equal(settled.payload.runId, started.payload.runId);
	assert.equal(settled.payload.aborted, true);
});

test("cli host preserves liveIds on retry, routes streaming commands via prompt, caches session.list, and includes argsSummary", async (t) => {
	let piSub = null;
	let streaming = false;
	let listCalls = 0;
	let boundUi = null;
	const promptLog = [];
	const sm = new FakeSessionManager("sess-r3");
	const rawAppendListeners = new Set();
	const piSm = {
		getSessionId: () => sm.getSessionId(),
		getLeafId: () => sm.getLeafId(),
		getCwd: () => "/repo/app",
		getEntryMetadata: (id) => sm.getEntryMetadata(id),
		getEntriesMetadata: () => sm.getEntriesMetadata(),
		getBranchMetadata: (fromId) => sm.getBranchMetadata(fromId),
		getStoreGeneration: () => sm.getStoreGeneration(),
		getBranchViewEpoch: () => sm.getBranchViewEpoch(),
		onEntryAppended(fn) {
			rawAppendListeners.add(fn);
			return () => rawAppendListeners.delete(fn);
		},
	};
	const emitPiAppend = (entry) => {
		sm.append(entry, { emitAppend: false });
		for (const fn of rawAppendListeners) fn({ entry, durability: "written" });
	};
	const bigSessions = Array.from({ length: 300 }, (_, i) => ({
		id: `s-${i}`,
		path: `/tmp/sessions/s-${i}.jsonl`,
		cwd: "/repo/app",
		modified: new Date("2026-12-03T10:00:00.000Z"),
		messageCount: i + 1,
		firstMessage: `Session ${i} ${"x".repeat(450)}`,
	}));
	const runtime = {
		session: {
			sessionManager: piSm,
			model: { provider: "openai", id: "gpt-5.4" },
			get isStreaming() {
				return streaming;
			},
			subscribe(fn) {
				piSub = fn;
				return () => {
					piSub = null;
				};
			},
			bindExtensions: async (opts) => {
				boundUi = opts?.uiContext;
			},
			async prompt(text, opts) {
				promptLog.push({ text, opts, streaming });
				if (text.startsWith("/btw")) {
					opts?.preflightResult?.("handled");
					return;
				}
				if (streaming) {
					opts?.preflightResult?.("queued");
					return;
				}
				streaming = true;
				opts?.preflightResult?.("started");
			},
			abort: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () =>
				adaptRuntimeToAdapter(runtime, [], {
					listSessions: async () => {
						listCalls += 1;
						return bigSessions;
					},
				}),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-r3",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "cmd-idle", type: "turn.prompt", payload: { text: "/btw hi" } });
	const idleCmdAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "cmd-idle");
	assert.equal(idleCmdAck.payload.disposition, "handled");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "p-main", type: "turn.prompt", payload: { text: "Run task" } });
	const startAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "p-main");
	assert.equal(startAck.payload.disposition, "started");
	const runId = startAck.payload.runId;

	emitPiAppend({ id: "sys-1", type: "message", message: { role: "system", content: "System update" } });
	const sysLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "sys-1");
	assert.equal(sysLink.payload.liveId, undefined);
	emitPiAppend({ id: "usr-1", type: "message", message: { role: "user", content: "Run task" } });
	const usrLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "usr-1");
	assert.equal(usrLink.payload.liveId, "local-p-main");
	assert.equal(usrLink.payload.userText, undefined);

	piSub({ type: "agent_start" });
	const rs1 = await harness.nextFrame((f) => f.type === "run.started");
	assert.equal(rs1.payload.runId, runId);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "cmd-stream", type: "turn.prompt", payload: { text: "/btw status" } });
	const streamCmdAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "cmd-stream");
	assert.equal(streamCmdAck.payload.disposition, "handled");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "p-queue", type: "turn.prompt", payload: { text: "Next step" } });
	const queueAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "p-queue");
	assert.equal(queueAck.payload.disposition, "queued");
	assert.equal(promptLog.at(-1)?.opts?.streamingBehavior, "followUp");

	piSub({ type: "message_start", message: { role: "assistant" } });
	piSub({ type: "message_update", assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: "Before tool" } });
	const d1 = await harness.nextFrame((f) => f.type === "block.delta");
	emitPiAppend({ id: "asst-1", type: "message", message: { role: "assistant", content: "Before tool" } });
	const a1Link = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "asst-1");
	assert.equal(a1Link.payload.liveId, d1.payload.liveId);

	piSub({ type: "tool_execution_start", toolCallId: "tc-arg", toolName: "bash", args: { command: "git status -sb" } });
	const tStart = await harness.nextFrame((f) => f.type === "tool.started" && f.payload.toolCallId === "tc-arg");
	assert.equal(tStart.payload.argsSummary, "git status -sb");

	piSub({ type: "agent_end", willRetry: true });
	piSub({ type: "agent_start" });
	piSub({ type: "message_start", message: { role: "assistant" } });
	piSub({ type: "message_update", assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: "After 429 retry" } });
	const d2 = await harness.nextFrame((f) => f.type === "block.delta" && f.payload.delta === "After 429 retry");
	assert.notEqual(d2.payload.liveId, d1.payload.liveId);
	assert.equal(d2.payload.offset, 0);
	emitPiAppend({ id: "asst-2", type: "message", message: { role: "assistant", content: "After 429 retry" } });
	const a2Link = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "asst-2");
	assert.equal(a2Link.payload.liveId, d2.payload.liveId);

	streaming = false;
	piSub({ type: "agent_settled", aborted: false, willRetry: false });
	const settled = await harness.nextFrame((f) => f.type === "run.settled");
	assert.equal(settled.payload.runId, runId);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "p-skill", type: "turn.prompt", payload: { text: "￥alpha Continue" } });
	const skillAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "p-skill");
	assert.equal(skillAck.payload.disposition, "started");
	const expandedSkill = "<skill name=\"alpha\" location=\"/s/alpha/SKILL.md\">\nBody\n</skill>\n\nContinue";
	emitPiAppend({ id: "usr-skill-1", type: "message", message: { role: "user", content: [{ type: "text", text: expandedSkill }] } });
	const skillLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "usr-skill-1");
	assert.equal(skillLink.payload.liveId, "local-p-skill");
	assert.equal(skillLink.payload.userText, expandedSkill);
	streaming = false;
	piSub({ type: "agent_settled", aborted: false, willRetry: false });
	await harness.nextFrame((f) => f.type === "run.settled" && f.payload.runId === skillAck.payload.runId);

	piSub({ type: "compaction_start", reason: "threshold" });
	boundUi.notify("Metis kept the current context: summary did not complete (length)", "warning");
	piSub({ type: "compaction_end", reason: "threshold", aborted: true });
	piSub({ type: "compaction_start", reason: "manual" });
	piSub({ type: "compaction_end", reason: "manual", aborted: true });
	const extWarn = await harness.nextFrame((f) => f.type === "notify");
	assert.match(extWarn.payload.message, /Metis kept the current context/);
	const manualCancel = await harness.nextFrame((f) => f.type === "notify");
	assert.equal(manualCancel.payload.message, "Compaction cancelled");

	let cursor = undefined;
	let pages = 0;
	for (;;) {
		pages += 1;
		const reqId = `sl-p-${pages}`;
		harness.send({
			v: PROTOCOL_MAJOR,
			lane: "control",
			id: reqId,
			type: "session.list",
			payload: { params: cursor ? { cursor } : {} },
		});
		const resp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === reqId);
		assert.equal(resp.payload.ok, true);
		if (!resp.payload.result.hasMore) break;
		cursor = resp.payload.result.nextCursor;
	}
	assert.ok(pages >= 2);
	assert.equal(listCalls, 1);
});

test("cli host handles external user/custom messages, startup preflight error, navigate_tree summarize, and trust ops", async (t) => {
	const sm = new FakeSessionManager("sess-r4");
	const rawAppendListeners = new Set();
	const sessionListeners = new Set();
	const piSm = {
		getSessionId: () => sm.getSessionId(),
		getLeafId: () => sm.getLeafId(),
		getCwd: () => "/repo/r4",
		getEntryMetadata: (id) => sm.getEntryMetadata(id),
		getEntriesMetadata: () => sm.getEntriesMetadata(),
		getBranchMetadata: (fromId) => sm.getBranchMetadata(fromId),
		getStoreGeneration: () => sm.getStoreGeneration(),
		getBranchViewEpoch: () => sm.getBranchViewEpoch(),
		onEntryAppended(fn) {
			rawAppendListeners.add(fn);
			return () => rawAppendListeners.delete(fn);
		},
	};
	const emitPiAppend = (entry) => {
		sm.append(entry, { emitAppend: false });
		for (const fn of rawAppendListeners) fn({ entry, durability: "written" });
	};
	let trusted = false;
	let persistedTrust = null;
	let reloaded = 0;
	const navCalls = [];
	let failFirstStartup = true;
	const runtime = {
		session: {
			sessionManager: piSm,
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe: (fn) => {
				sessionListeners.add(fn);
				return () => sessionListeners.delete(fn);
			},
			bindExtensions: async () => {},
			async prompt(text, opts) {
				if (failFirstStartup) {
					failFirstStartup = false;
					throw new Error("No API key configured for openai");
				}
				opts?.preflightResult?.("started");
			},
			abort: async () => {},
			async navigateTree(targetId, opts) {
				navCalls.push({ targetId, opts });
				return { navigated: true };
			},
			async reload() {
				reloaded += 1;
			},
		},
		services: {
			settingsManager: {
				isProjectTrusted: () => trusted,
				setProjectTrusted: (v) => {
					trusted = v;
				},
			},
		},
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () =>
				adaptRuntimeToAdapter(runtime, [], {
					initialPrompt: { text: "Explain repo" },
					persistProjectTrust: (cwd, val) => {
						persistedTrust = { cwd, val };
					},
				}),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-r4",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");
	const errNotify = await harness.nextFrame((f) => f.type === "notify" && f.payload.level === "error");
	assert.match(errNotify.payload.message, /No API key configured/);

	emitPiAppend({ id: "btw-u1", type: "message", message: { role: "user", content: "BTW handoff summary" } });
	const btwLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "btw-u1");
	assert.equal(btwLink.payload.liveId, "external-user:btw-u1");

	emitPiAppend({ id: "cm-1", type: "custom_message", customType: "goal-judge-summary", display: true, content: "Verdict" });
	const cmLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "cm-1");
	assert.equal(cmLink.payload.liveId, "external-custom:goal-judge-summary");

	emitPiAppend({ id: "cm-hide", type: "custom_message", customType: "internal", display: false, content: "Hidden" });
	const cmHide = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "cm-hide");
	assert.equal(cmHide.payload.liveId, undefined);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "nav-1",
		type: "session.navigate_tree",
		payload: { params: { targetId: "e-1", summarize: true } },
	});
	const navResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "nav-1");
	assert.equal(navResp.payload.ok, true);
	assert.deepEqual(navCalls, [{ targetId: "e-1", opts: { summarize: true } }]);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "tg-1", type: "trust.get", payload: { cwd: "/repo/r4" } });
	const tgResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "tg-1");
	assert.equal(tgResp.payload.ok, true);
	assert.equal(tgResp.payload.result.trusted, false);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ts-1",
		type: "trust.set",
		payload: { cwd: "/repo/r4", trusted: true, remember: true },
	});
	const tsResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ts-1");
	assert.equal(tsResp.payload.ok, true);
	assert.equal(tsResp.payload.result.trusted, true);
	assert.deepEqual(persistedTrust, { cwd: "/repo/r4", val: true });
	assert.equal(reloaded, 1);

	let lastPromptOpts = null;
	runtime.session.prompt = async (_text, opts) => {
		lastPromptOpts = opts;
		opts?.preflightResult?.("started");
	};
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "p-img", type: "turn.prompt", payload: { text: "Check screenshot" } });
	const imgAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "p-img");
	assert.equal(imgAck.payload.disposition, "started");
	assert.equal(lastPromptOpts?.clientSubmissionId, "local-p-img");
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "p-missing-img",
		type: "turn.prompt",
		payload: {
			text: "Keep my draft",
			images: [{ id: "img-missing", mimeType: "image/png", byteLen: 12, path: "/nonexistent/metis-missing-img.png" }],
		},
	});
	const missingImgAck = await harness.nextFrame((f) => f.type === "turn.ack" && f.id === "p-missing-img");
	assert.equal(missingImgAck.payload.disposition, "error");
	assert.match(missingImgAck.payload.error ?? "", /ENOENT|no such file/i);
	const resizedEntry = {
		id: "usr-img-1",
		type: "message",
		message: { role: "user", content: "Check screenshot\n\n[Image: original 2560x1440, scaled to 1568x882]" },
	};
	sm.append(resizedEntry, { emitAppend: false });
	for (const fn of rawAppendListeners) fn({ entry: resizedEntry, durability: "written", clientSubmissionId: "local-p-img" });
	const imgLink = await harness.nextFrame((f) => f.type === "entry.link" && f.payload.entryId === "usr-img-1");
	assert.equal(imgLink.payload.liveId, "local-p-img");

	let savedModelOpts = null;
	let savedThinkingOpts = null;
	let enabledModels = ["openai/gpt-5.4"];
	let scopedSet = null;
	let htmlExportPath = null;
	let jsonlExportPath = null;
	let importedPath = null;
	runtime.services.modelRuntime = {
		getAvailable: async () => [
			{ provider: "openai", id: "gpt-5.4", name: "GPT-5.4" },
			{ provider: "anthropic", id: "claude-4", name: "Claude 4" },
		],
	};
	runtime.services.settingsManager.getEnabledModels = () => enabledModels;
	runtime.services.settingsManager.setEnabledModels = (v) => {
		enabledModels = v ?? [];
	};
	runtime.session.setModel = async (_m, opts) => {
		savedModelOpts = opts;
	};
	runtime.session.setThinkingLevel = (_lvl, opts) => {
		savedThinkingOpts = opts;
	};
	runtime.session.setScopedModels = (s) => {
		scopedSet = s;
	};
	runtime.session.exportToHtml = async (p) => {
		htmlExportPath = p ?? "default.html";
		return htmlExportPath;
	};
	runtime.session.exportToJsonl = (p) => {
		jsonlExportPath = p ?? "default.jsonl";
		writeFileSync(jsonlExportPath, '{"type":"session","version":3,"id":"sess-r5"}\n', "utf8");
		return jsonlExportPath;
	};
	runtime.session.extensionRunner = {
		getRegisteredCommands: () => [
			{
				name: "mcp",
				invocationName: "mcp",
				description: "Manage MCP",
				getArgumentCompletions: (prefix) =>
					["reload", "refresh"]
						.filter((v) => v.startsWith(prefix))
						.map((v) => ({ value: v, label: v })),
			},
		],
	};
	runtime.importFromJsonl = async (p) => {
		importedPath = p;
		return { cancelled: false };
	};
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "mset-1",
		type: "model.set",
		payload: { provider: "openai", modelId: "gpt-5.4", persist: true },
	});
	const msetResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "mset-1");
	assert.equal(msetResp.payload.ok, true);
	assert.deepEqual(savedModelOpts, { persist: true });

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "tset-1",
		type: "thinking.set",
		payload: { level: "high", persist: true },
	});
	const tsetResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "tset-1");
	assert.equal(tsetResp.payload.ok, true);
	assert.deepEqual(savedThinkingOpts, { persist: true });

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "smget-1", type: "scoped_models.get", payload: { params: {} } });
	const smgetResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smget-1");
	assert.equal(smgetResp.payload.ok, true);
	assert.equal(smgetResp.payload.result.models.length, 2);
	assert.equal(smgetResp.payload.result.models[0].enabled, true);
	assert.equal(smgetResp.payload.result.models[1].enabled, false);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "smset-1",
		type: "scoped_models.set",
		payload: { models: ["anthropic/claude-4"] },
	});
	const smsetResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smset-1");
	assert.equal(smsetResp.payload.ok, true);
	assert.deepEqual(enabledModels, ["anthropic/claude-4"]);
	assert.equal(scopedSet?.length, 1);

	const jsonlOut = path.join(os.tmpdir(), `metis-export-${process.pid}-${Date.now()}.jsonl`);
	t.after(() => rmSync(jsonlOut, { force: true }));
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "exp-html",
		type: "session.export_html",
		payload: { params: { path: "out.html" } },
	});
	const expHtml = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "exp-html");
	assert.equal(expHtml.payload.ok, true);
	assert.equal(expHtml.payload.result.path, "out.html");
	assert.equal(htmlExportPath, "out.html");

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "exp-jsonl",
		type: "session.export_jsonl",
		payload: { params: { path: jsonlOut } },
	});
	const expJsonl = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "exp-jsonl");
	assert.equal(expJsonl.payload.ok, true);
	assert.equal(expJsonl.payload.result.path, jsonlOut);
	assert.equal(jsonlExportPath, jsonlOut);
	assert.ok(existsSync(jsonlOut));

	enabledModels = ["anthropic/*:high"];
	let setEnabledCalls = 0;
	runtime.services.settingsManager.setEnabledModels = (v) => {
		setEnabledCalls += 1;
		enabledModels = v ?? [];
	};
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "smget-glob",
		type: "scoped_models.get",
		payload: { params: {} },
	});
	const smGlob = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smget-glob");
	assert.equal(smGlob.payload.ok, true);
	assert.equal(smGlob.payload.result.models[0].modelId, "claude-4");
	assert.equal(smGlob.payload.result.models[0].enabled, true);
	assert.equal(smGlob.payload.result.models[1].modelId, "gpt-5.4");
	assert.equal(smGlob.payload.result.models[1].enabled, false);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "smset-same",
		type: "scoped_models.set",
		payload: { models: ["anthropic/claude-4"] },
	});
	const smSame = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smset-same");
	assert.equal(smSame.payload.ok, true);
	assert.equal(smSame.payload.result.unchanged, true);
	assert.equal(setEnabledCalls, 0);
	assert.deepEqual(enabledModels, ["anthropic/*:high"]);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "smset-keep-think",
		type: "scoped_models.set",
		payload: { models: ["anthropic/claude-4", "openai/gpt-5.4"] },
	});
	const smKeep = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smset-keep-think");
	assert.equal(smKeep.payload.ok, true);
	assert.deepEqual(enabledModels, ["anthropic/claude-4:high", "openai/gpt-5.4"]);
	assert.equal(scopedSet?.[0]?.thinkingLevel, "high");

	enabledModels = ["openai/gpt-5.4", "anthropic/claude-4"];
	setEnabledCalls = 0;
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "smget-ord", type: "scoped_models.get", payload: { params: {} } });
	const smOrd = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smget-ord");
	assert.deepEqual(
		smOrd.payload.result.models.map((m) => m.modelId),
		["gpt-5.4", "claude-4"],
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "smset-reord",
		type: "scoped_models.set",
		payload: { models: ["anthropic/claude-4", "openai/gpt-5.4"] },
	});
	const smReord = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "smset-reord");
	assert.equal(smReord.payload.ok, true);
	assert.equal(smReord.payload.result.unchanged, undefined);
	assert.equal(setEnabledCalls, 1);
	assert.deepEqual(enabledModels, ["anthropic/claude-4", "openai/gpt-5.4"]);
	assert.deepEqual(
		scopedSet?.map((s) => s.model.id),
		["claude-4", "gpt-5.4"],
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-cmd",
		type: "completion.query",
		payload: { sessionEpoch: 1, draftRev: 1, trigger: "slash", cursor: 4, coordUnit: "utf16_code_unit", prefix: "mod", lineText: "/mod" },
	});
	const compCmd = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-cmd");
	assert.ok(compCmd.payload.items.some((i) => i.value === "/model "));

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-unimpl",
		type: "completion.query",
		payload: { sessionEpoch: 1, draftRev: 1, trigger: "slash", cursor: 1, coordUnit: "utf16_code_unit", prefix: "", lineText: "/", limit: 50 },
	});
	const compAll = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-unimpl");
	assert.equal(compAll.payload.items[0]?.label, "/settings");
	assert.equal(compAll.payload.items[1]?.label, "/model");
	assert.ok(compAll.payload.items[1]?.description?.includes("<provider/model>"));
	assert.equal(compAll.payload.items.some((i) => i.label === "/share"), true);
	assert.equal(compAll.payload.items.some((i) => i.label === "/bug"), true);
	assert.equal(compAll.payload.items.some((i) => i.label === "/debug"), true);
	assert.equal(compAll.payload.items.some((i) => i.label === "/hibernate"), true);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-fuzzy",
		type: "completion.query",
		payload: { sessionEpoch: 1, draftRev: 1, trigger: "slash", cursor: 3, coordUnit: "utf16_code_unit", prefix: "sm", lineText: "/sm" },
	});
	const compFuzzy = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-fuzzy");
	assert.ok(compFuzzy.payload.items.some((i) => i.label === "/scoped-models"));

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-arg",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 2,
			trigger: "argument",
			cursor: 8,
			coordUnit: "utf16_code_unit",
			prefix: "ref",
			lineText: "/mcp ref",
		},
	});
	const compArg = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-arg");
	assert.deepEqual(compArg.payload.items.map((i) => i.value), ["refresh"]);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-model-empty",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 3,
			trigger: "argument",
			cursor: 7,
			coordUnit: "utf16_code_unit",
			prefix: "",
			lineText: "/model ",
		},
	});
	const compModelEmpty = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-model-empty");
	assert.deepEqual(compModelEmpty.payload.items, [
		{ value: "openai/gpt-5.4", label: "gpt-5.4", description: "openai", kind: "argument" },
		{ value: "anthropic/claude-4", label: "claude-4", description: "anthropic", kind: "argument" },
	]);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-model-fuzzy",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 4,
			trigger: "argument",
			cursor: 10,
			coordUnit: "utf16_code_unit",
			prefix: "g54",
			lineText: "/model g54",
		},
	});
	const compModelFuzzy = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-model-fuzzy");
	assert.deepEqual(compModelFuzzy.payload.items.map((i) => i.value), ["openai/gpt-5.4"]);

	runtime.session.scopedModels = [{ model: { provider: "anthropic", id: "claude-4", name: "Claude 4" } }];
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-model-scoped",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 5,
			trigger: "argument",
			cursor: 7,
			coordUnit: "utf16_code_unit",
			prefix: "",
			lineText: "/model ",
		},
	});
	const compModelScoped = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-model-scoped");
	assert.deepEqual(compModelScoped.payload.items.map((i) => i.value), ["anthropic/claude-4"]);
	runtime.session.scopedModels = undefined;

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "comp-think-fuzzy",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 6,
			trigger: "argument",
			cursor: 12,
			coordUnit: "utf16_code_unit",
			prefix: "hg",
			lineText: "/thinking hg",
		},
	});
	const compThinkFuzzy = await harness.nextFrame((f) => f.type === "completion.result" && f.id === "comp-think-fuzzy");
	assert.deepEqual(compThinkFuzzy.payload.items.map((i) => i.value), ["high", "xhigh"]);

	for (const fn of sessionListeners) {
		fn({
			type: "tool_execution_start",
			toolCallId: "cm-parent-1",
			toolName: "codemode",
			args: { code: "await tools.read({ path: 'README.md', offset: 1, limit: 10 });" },
		});
		fn({
			type: "tool_execution_start",
			toolCallId: "cm-parent-1/read/1",
			parentToolCallId: "cm-parent-1",
			toolName: "read",
			args: { path: "README.md", offset: 1, limit: 10 },
		});
		fn({
			type: "tool_execution_end",
			toolCallId: "cm-parent-1/read/1",
			parentToolCallId: "cm-parent-1",
			toolName: "read",
			isError: false,
			result: { content: [{ type: "text", text: "# README" }] },
		});
		fn({
			type: "tool_execution_end",
			toolCallId: "cm-parent-1",
			toolName: "codemode",
			isError: false,
			result: { content: [{ type: "text", text: "Script completed\nWall time 0.4 seconds\nOutput:\nok" }] },
		});
	}
	const cmStart = await harness.nextFrame((f) => f.type === "tool.started" && f.payload.toolCallId === "cm-parent-1");
	assert.equal(cmStart.payload.argsSummary, undefined);
	const cmChildStart = await harness.nextFrame(
		(f) => f.type === "tool.started" && f.payload.toolCallId === "cm-parent-1/read/1",
	);
	assert.equal(cmChildStart.payload.parentToolCallId, "cm-parent-1");
	assert.equal(cmChildStart.payload.argsSummary, "README.md:1-10");
	const cmChildEnd = await harness.nextFrame(
		(f) => f.type === "tool.finished" && f.payload.toolCallId === "cm-parent-1/read/1",
	);
	assert.equal(cmChildEnd.payload.parentToolCallId, "cm-parent-1");
	assert.equal(typeof cmChildEnd.payload.durationMs, "number");
	const cmEnd = await harness.nextFrame((f) => f.type === "tool.finished" && f.payload.toolCallId === "cm-parent-1");
	assert.equal(typeof cmEnd.payload.durationMs, "number");

	let activeCwd = "/repo/r4";
	piSm.getCwd = () => activeCwd;
	runtime.importFromJsonl = async (p) => {
		importedPath = p;
		activeCwd = "/tmp/imported-proj";
		return { cancelled: false };
	};
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "imp-1",
		type: "session.import_jsonl",
		payload: { params: { path: jsonlOut } },
	});
	const impReplaced = await harness.nextFrame((f) => f.type === "session.replaced");
	assert.equal(impReplaced.payload.reason, "session.import_jsonl");
	assert.equal(impReplaced.payload.cwd, "/tmp/imported-proj");
	const impResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "imp-1");
	assert.equal(impResp.payload.ok, true);
	assert.equal(importedPath, jsonlOut);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "tr-after-imp",
		type: "trust.set",
		payload: { cwd: "/tmp/stale-initial-proj", trusted: false, remember: true },
	});
	const trImp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "tr-after-imp");
	assert.equal(trImp.payload.ok, true);
	assert.equal(trImp.payload.result.cwd, "/tmp/imported-proj");

	runtime.session.getContextUsage = () => ({ tokens: 4200, contextWindow: 128000, percent: 3.28 });
	runtime.session.getSessionStats = () => ({ userMessages: 1, assistantMessages: 1 });
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "ctx-u", type: "session.context_usage", payload: { params: {} } });
	const ctxU = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ctx-u");
	assert.equal(ctxU.payload.ok, true);
	assert.equal(ctxU.payload.result.tokens, 4200);
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "cw-u", type: "session.cache_waste", payload: { params: {} } });
	const cwU = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "cw-u");
	assert.equal(cwU.payload.ok, true);
	assert.deepEqual(cwU.payload.result.breakdown, []);

	const scheduler = new DualLaneScheduler({ controlCreditBytes: 256 * 1024 });
	const bigCtrl = {
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "view.open",
		payload: { viewId: "btw", kind: "btw", generation: 1, state: { blob: "x".repeat(320 * 1024) } },
	};
	scheduler.enqueue(bigCtrl);
	scheduler.enqueue({ v: PROTOCOL_MAJOR, lane: "control", type: "notify", payload: { level: "info", message: "after" } });
	const firstOut = scheduler.popNext();
	assert.ok(firstOut, "oversized control frame within maxLineBytes must not deadlock");
	assert.equal(scheduler.popNext(), undefined, "follow-up frame waits while credit is negative");
	scheduler.grantCredit("control", firstOut.encoded.length);
	assert.equal(scheduler.availableCredit("control"), 256 * 1024);
	const secondOut = scheduler.popNext();
	assert.equal(secondOut?.envelope?.type, "notify");

	const labelEdits = [];
	piSm.appendLabelChange = (targetId, label) => {
		labelEdits.push({ targetId, label });
		return `lbl-${labelEdits.length}`;
	};
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "lbl-1",
		type: "session.set_label",
		payload: { params: { entryId: "e-42", label: "checkpoint" } },
	});
	const lblResp1 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "lbl-1");
	assert.equal(lblResp1.payload.ok, true);
	assert.deepEqual(lblResp1.payload.result, { entryId: "e-42", label: "checkpoint" });
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "lbl-2",
		type: "session.set_label",
		payload: { params: { entryId: "e-42", label: "   " } },
	});
	const lblResp2 = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "lbl-2");
	assert.equal(lblResp2.payload.ok, true);
	assert.deepEqual(lblResp2.payload.result, { entryId: "e-42", label: null });
	assert.deepEqual(labelEdits, [
		{ targetId: "e-42", label: "checkpoint" },
		{ targetId: "e-42", label: undefined },
	]);
});

test("cli host preserves terminal assistant message_end error on run.settled and clears after retry success", async (t) => {
	let sub;
	const runtime = {
		session: {
			sessionManager: {
				getSessionId: () => "s-err",
				getLeafId: () => null,
				getCwd: () => "/repo/proj-a",
				getEntryMetadata: () => undefined,
				getEntriesMetadata: () => [],
				getBranchMetadata: () => [],
			},
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe(fn) {
				sub = fn;
				return () => {};
			},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		dispose: async () => {},
	};

	let localListCalls = 0;
	let globalListCalls = 0;
	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () =>
				adaptRuntimeToAdapter(runtime, [], {
					listSessions: async () => {
						localListCalls += 1;
						return [{ id: "loc-1", path: "/s/loc.jsonl", cwd: "/repo/proj-a", messageCount: 2, firstMessage: "local" }];
					},
					listAllSessions: async () => {
						globalListCalls += 1;
						return [
							{ id: "loc-1", path: "/s/loc.jsonl", cwd: "/repo/proj-a", messageCount: 2, firstMessage: "local" },
							{ id: "oth-1", path: "/s/oth.jsonl", cwd: "/repo/proj-b", messageCount: 3, firstMessage: "other" },
						];
					},
				}),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-err",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sl-loc", type: "session.list", payload: { params: { scope: "local" } } });
	const slLocal = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sl-loc");
	assert.equal(slLocal.payload.ok, true);
	assert.equal(localListCalls, 1);
	assert.equal(globalListCalls, 0);
	assert.deepEqual(
		slLocal.payload.result.sessions.map((s) => ({ id: s.id, isLocal: s.isLocal })),
		[{ id: "loc-1", isLocal: true }],
	);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sl-all", type: "session.list", payload: { params: { scope: "global" } } });
	const slResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sl-all");
	assert.equal(slResp.payload.ok, true);
	assert.equal(localListCalls, 1);
	assert.equal(globalListCalls, 1);
	assert.deepEqual(
		slResp.payload.result.sessions.map((s) => ({ id: s.id, isLocal: s.isLocal })),
		[
			{ id: "loc-1", isLocal: true },
			{ id: "oth-1", isLocal: false },
		],
	);

	sub({ type: "agent_start" });
	sub({ type: "message_start", message: { role: "assistant" } });
	sub({ type: "message_end", message: { role: "assistant", stopReason: "error", errorMessage: "Invalid API key" } });
	sub({ type: "agent_settled", aborted: false });
	const settledErr = await harness.nextFrame((f) => f.type === "run.settled");
	assert.equal(settledErr.payload.stopReason, "error");
	assert.equal(settledErr.payload.error, "Invalid API key");

	sub({ type: "agent_start" });
	sub({ type: "message_start", message: { role: "assistant" } });
	sub({ type: "message_end", message: { role: "assistant", stopReason: "error", errorMessage: "429 rate limit" } });
	sub({ type: "message_start", message: { role: "assistant" } });
	sub({ type: "message_end", message: { role: "assistant", stopReason: "stop" } });
	sub({ type: "agent_settled", aborted: false });
	const settledOk = await harness.nextFrame((f) => f.type === "run.settled");
	assert.equal(settledOk.payload.stopReason, "stop");
	assert.equal(settledOk.payload.error, undefined);

	sub({ type: "queue_update", steering: ["steer now"], followUp: ["follow 1", "follow 2"] });
	const qFrame1 = await harness.nextFrame((f) => f.type === "queue_update");
	assert.deepEqual(qFrame1.payload, { steering: ["steer now"], followUp: ["follow 1", "follow 2"] });
	sub({ type: "queue_update", steering: [], followUp: ["follow 2"] });
	const qFrame2 = await harness.nextFrame((f) => f.type === "queue_update");
	assert.deepEqual(qFrame2.payload, { steering: [], followUp: ["follow 2"] });

	sub({
		type: "tool_execution_end",
		toolCallId: "tc-img-live",
		toolName: "read",
		isError: false,
		result: {
			content: [
				{ type: "image", mimeType: "image/png", data: "iVBORw0KGgo=", path: "shot.png" },
			],
		},
	});
	const tfImg = await harness.nextFrame((f) => f.type === "tool.finished" && f.payload.toolCallId === "tc-img-live");
	assert.equal(tfImg.payload.truncated, false);
	assert.deepEqual(tfImg.payload.images, [{ mimeType: "image/png", data: "iVBORw0KGgo=", path: "shot.png" }]);

	sub({
		type: "tool_execution_end",
		toolCallId: "tc-img-huge",
		toolName: "read",
		isError: false,
		result: {
			content: [
				{ type: "image", mimeType: "image/png", data: "A".repeat(210 * 1024) },
			],
		},
	});
	const tfHuge = await harness.nextFrame((f) => f.type === "tool.finished" && f.payload.toolCallId === "tc-img-huge");
	assert.equal(tfHuge.payload.truncated, true);
	assert.deepEqual(tfHuge.payload.images, [{ mimeType: "image/png" }]);
	assert.deepEqual(tfHuge.payload.bodyRef, { entryId: "tc-img-huge", totalBytes: 210 * 1024 });
});

test("sanitizeJsonValue uses copy-on-write for well-formed vs unpaired-surrogate nested payloads", () => {
	const cleanPayload = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		type: "block.delta",
		payload: {
			runId: "r1",
			text: "hello 世界 🚀",
			items: [{ k: "v1" }, "ok", 42, true, null],
			optional: undefined,
		},
	};
	assert.equal(sanitizeJsonValue(cleanPayload), cleanPayload);
	assert.equal(sanitizeJsonValue(cleanPayload.payload), cleanPayload.payload);
	assert.equal(sanitizeJsonValue(cleanPayload.payload.items), cleanPayload.payload.items);

	const sharedCleanBranch = { label: "untouched", nested: [1, "two", "🚀"] };
	const dirtyRoot = {
		v: PROTOCOL_MAJOR,
		lane: "control",
		type: "notify",
		payload: {
			clean: sharedCleanBranch,
			badArr: ["ok", { msg: "bad\uD800end" }],
			["key\uDC00bad"]: "val",
		},
	};
	const sanitized = sanitizeJsonValue(dirtyRoot);
	assert.notEqual(sanitized, dirtyRoot);
	assert.notEqual(sanitized.payload, dirtyRoot.payload);
	assert.equal(sanitized.payload.clean, sharedCleanBranch);
	assert.equal(sanitized.payload.clean.nested, sharedCleanBranch.nested);
	assert.notEqual(sanitized.payload.badArr, dirtyRoot.payload.badArr);
	assert.equal(sanitized.payload.badArr[0], "ok");
	assert.equal(sanitized.payload.badArr[1].msg, "bad\uFFFDend");
	assert.equal(sanitized.payload["key\uFFFDbad"], "val");
	assert.deepEqual(Object.keys(sanitized), ["v", "lane", "type", "payload"]);
});

test("DualLaneScheduler.enqueue computes exact byte bounds on escaped/surrogate deltas and triggers reset", () => {
	const base = {
		v: PROTOCOL_MAJOR,
		lane: "data",
		seq: 9,
		type: "block.delta",
		payload: { runId: "r1", liveId: "l1", partId: "0", blockKind: "text", offset: 0, delta: "" },
	};
	const d1Delta = 'a"\\\n\x1b中🚀';
	const d1 = { ...base, payload: { ...base.payload, delta: d1Delta } };
	const d1ExactBytes = encodeJsonLine(d1, 4096).length;

	const d2Delta = "\uD800";
	const d2Offset = Buffer.byteLength(d1Delta, "utf8");
	const d2 = { ...base, seq: 10, payload: { ...base.payload, offset: d2Offset, delta: d2Delta } };
	const merged12 = {
		...d2,
		payload: { ...d1.payload, delta: d1Delta + d2Delta },
	};
	const merged12Bytes = encodeJsonLine(merged12, 4096).length;

	const exactSched = new DualLaneScheduler({
		dataCreditBytes: merged12Bytes,
		maxDataQueueBytes: merged12Bytes,
		maxLineBytes: merged12Bytes - 1,
	});
	assert.equal(exactSched.enqueue(d1), "enqueued");
	assert.equal(exactSched.enqueue(d2), "enqueued");
	assert.equal(exactSched.pendingDataCount, 1);
	const out12 = exactSched.popNext();
	assert.equal(out12?.encoded.length, merged12Bytes);
	assert.equal(out12?.encoded[out12.encoded.length - 1], 0x0a);
	assert.equal(out12?.envelope.seq, 10);
	assert.equal(out12?.envelope.payload.delta, d1Delta + "\uD800");
	const rawText = out12.encoded.toString("utf8");
	assert.ok(rawText.indexOf('"type"') < rawText.indexOf('"payload"'));

	const tightSched = new DualLaneScheduler({
		dataCreditBytes: merged12Bytes - 1,
		maxDataQueueBytes: merged12Bytes - 1,
		maxLineBytes: 4096,
	});
	assert.equal(d1ExactBytes <= merged12Bytes - 1, true);
	assert.equal(tightSched.enqueue(d1), "enqueued");
	assert.equal(tightSched.enqueue(d2), "reset_triggered");
	assert.equal(tightSched.isDataInReset, true);
	assert.equal(tightSched.popNext()?.envelope.type, "reset_required");

	const splitHigh = { ...base, seq: 1, payload: { ...base.payload, offset: 0, delta: "\uD800" } };
	const splitLow = { ...base, seq: 2, payload: { ...base.payload, offset: 3, delta: "\uDC00" } };
	const splitSched = new DualLaneScheduler({ dataCreditBytes: 4096, maxDataQueueBytes: 4096 });
	assert.equal(splitSched.enqueue(splitHigh), "enqueued");
	assert.equal(splitSched.enqueue(splitLow), "enqueued");
	assert.equal(splitSched.pendingDataCount, 1);
	const splitOut = splitSched.popNext();
	const expectedSplitBytes = encodeJsonLine({
		...splitLow,
		payload: { ...splitHigh.payload, delta: "\uD800\uDC00" },
	}).length;
	assert.equal(splitOut?.encoded.length, expectedSplitBytes);

	const dblHigh1 = { ...base, seq: 1, payload: { ...base.payload, offset: 0, delta: "\uD800\uD800" } };
	const dblHigh2 = { ...base, seq: 2, payload: { ...base.payload, offset: 6, delta: "\uDC00" } };
	const dblHigh3 = { ...base, seq: 3, payload: { ...base.payload, offset: 7, delta: "ok" } };
	const expectedDblHighBytes = encodeJsonLine({
		...dblHigh3,
		payload: { ...dblHigh1.payload, delta: "\uD800\uD800\uDC00ok" },
	}).length;

	const dblExact = new DualLaneScheduler({
		dataCreditBytes: expectedDblHighBytes,
		maxDataQueueBytes: expectedDblHighBytes,
		maxLineBytes: expectedDblHighBytes - 1,
	});
	assert.equal(dblExact.enqueue(dblHigh1), "enqueued");
	assert.equal(dblExact.enqueue(dblHigh2), "enqueued");
	assert.equal(dblExact.enqueue(dblHigh3), "enqueued");
	assert.equal(dblExact.pendingDataCount, 1);
	const dblOut = dblExact.popNext();
	assert.equal(dblOut?.encoded.length, expectedDblHighBytes);
	assert.equal(dblOut?.envelope.payload.delta, "\uD800\uD800\uDC00ok");
	assert.equal(dblExact.availableCredit("data"), 0);

	const dblReset = new DualLaneScheduler({
		dataCreditBytes: expectedDblHighBytes - 1,
		maxDataQueueBytes: expectedDblHighBytes - 1,
		maxLineBytes: 4096,
	});
	assert.equal(dblReset.enqueue(dblHigh1), "enqueued");
	assert.equal(dblReset.enqueue(dblHigh2), "enqueued");
	assert.equal(dblReset.enqueue(dblHigh3), "reset_triggered");
	assert.equal(dblReset.isDataInReset, true);

	const dblLineSplit = new DualLaneScheduler({
		dataCreditBytes: 4096,
		maxDataQueueBytes: 4096,
		maxLineBytes: expectedDblHighBytes - 2,
	});
	assert.equal(dblLineSplit.enqueue(dblHigh1), "enqueued");
	assert.equal(dblLineSplit.enqueue(dblHigh2), "enqueued");
	assert.equal(dblLineSplit.enqueue(dblHigh3), "enqueued");
	assert.equal(dblLineSplit.pendingDataCount, 2);
	assert.equal(dblLineSplit.popNext()?.envelope.payload.delta, "\uD800\uD800\uDC00");
	assert.equal(dblLineSplit.popNext()?.envelope.payload.delta, "ok");
});

test("WireStreamDecoder and NativeHostTransport batch multi-frame chunks without O(N^2) concat", async (t) => {
	const env1 = { v: PROTOCOL_MAJOR, lane: "control", id: "b1", type: "notify", payload: { level: "info", message: "m".repeat(400) } };
	const env2 = { v: PROTOCOL_MAJOR, lane: "control", id: "b2", type: "notify", payload: { level: "info", message: "second" } };
	const bin = { kind: BINARY_BLOB_KIND.ATTACHMENT, payload: Uint8Array.from([1, 2, 3, 4, 5, 6, 7, 8]) };

	const wire = Buffer.concat([
		encodeWireFrame({ kind: "json", envelope: env1 }),
		encodeWireFrame({ kind: "binary", frame: bin }),
		encodeWireFrame({ kind: "json", envelope: env2 }),
	]);

	const decoder = new WireStreamDecoder(4096, 4096);
	const splitAt = Math.floor(wire.length / 3);
	const firstFrames = decoder.push(wire.subarray(0, splitAt));
	assert.equal(firstFrames.length, 0);
	assert.equal(decoder.bufferedBytes, splitAt);
	const restFrames = decoder.push(wire.subarray(splitAt));
	assert.equal(decoder.bufferedBytes, 0);
	assert.equal(restFrames.length, 3);
	assert.equal(restFrames[0].kind, "json");
	assert.equal(restFrames[0].envelope.id, "b1");
	assert.equal(restFrames[1].kind, "binary");
	assert.deepEqual(Array.from(restFrames[1].frame.payload), [1, 2, 3, 4, 5, 6, 7, 8]);
	assert.equal(restFrames[2].kind, "json");
	assert.equal(restFrames[2].envelope.id, "b2");

	const transport = new NativeHostTransport({ stdinLease: null });
	t.after(() => transport.close("test_done"));
	const delivered = [];
	const stream = new PassThrough();
	transport.setCallbacks({
		onFrame(frame) {
			delivered.push(frame.kind === "json" ? frame.envelope.id : "bin");
			if (frame.kind === "json" && frame.envelope.id === "b1") {
				throw new Error("sync frame error must not drop remaining frames in batch");
			}
		},
	});
	transport.attachStream(stream);
	stream.write(wire);
	await new Promise((resolve) => queueMicrotask(resolve));
	await new Promise((resolve) => queueMicrotask(resolve));
	assert.deepEqual(delivered, ["b1", "bin", "b2"]);
});

test("HistoryViewService caches projections & treeIndex and serves bounded /tree window in one call", () => {
	const sm = new FakeSessionManager("sess-window");
	let branchCalls = 0;
	let allEntriesCalls = 0;
	const origGetBranch = sm.getBranchMetadata.bind(sm);
	const origGetEntries = sm.getEntriesMetadata.bind(sm);
	sm.getBranchMetadata = (fromId) => {
		branchCalls++;
		return origGetBranch(fromId);
	};
	sm.getEntriesMetadata = () => {
		allEntriesCalls++;
		return origGetEntries();
	};
	const labels = new Map();
	sm.getLabel = (id) => labels.get(id);

	for (let i = 1; i <= 120; i++) {
		sm.append({
			id: `e-${i}`,
			type: "message",
			message: { role: i % 2 === 1 ? "user" : "assistant", content: `Turn ${i}` },
		});
		if (i === 40) {
			labels.set("e-40", "milestone-40");
			sm.append({
				id: "side-40",
				parentId: "e-40",
				type: "message",
				message: { role: "assistant", content: "Side branch from 40" },
			});
			sm.leafId = "e-40";
		}
	}

	const view = new HistoryViewService(sm, { connectionId: "conn-win" });
	const p1 = view.open({ viewKind: "chat", maxItems: 10, maxBytes: 128 * 1024, viewportGeneration: 1 });
	assert.equal(branchCalls, 1);
	const p2 = view.before({
		snapshot: p1.snapshot,
		cursor: p1.olderCursor,
		maxItems: 10,
		maxBytes: 128 * 1024,
		viewportGeneration: 1,
	});
	const p3 = view.before({
		snapshot: p1.snapshot,
		cursor: p2.olderCursor,
		maxItems: 10,
		maxBytes: 128 * 1024,
		viewportGeneration: 1,
	});
	assert.equal(p3.items.length, 10);
	assert.equal(branchCalls, 1, "subsequent before() pages must reuse cached projectedSequence");

	const w1 = view.readTreeChildren({ snapshot: p1.snapshot, maxItems: 40, window: true });
	assert.equal(w1.windowComplete, true);
	assert.equal(w1.hasMore, false);
	assert.ok(w1.items.length <= 40);
	const ids = w1.items.map((it) => it.entryId);
	assert.ok(ids.includes("e-120"), "window must include active leaf");
	assert.ok(ids.includes("e-40"), "window must include labeled branch point");
	assert.ok(ids.includes("side-40"), "window must include side branch child");
	assert.equal(allEntriesCalls, 1);

	view.readTreeChildren({ snapshot: p1.snapshot, parentId: "e-40", maxItems: 10 });
	assert.equal(allEntriesCalls, 1, "unchanged snapshot must reuse cached treeIndex without rescanning");

	view.bumpBranchViewEpoch();
	const fresh = view.open({ viewKind: "chat", maxItems: 5, maxBytes: 128 * 1024, viewportGeneration: 2 });
	assert.equal(branchCalls, 3, "bumpBranchViewEpoch must invalidate projectedSequence cache");
	assert.equal(fresh.items.at(-1)?.entryId, "e-120");
});

test("binary block.delta encodes compactly, coalesces contiguous chunks, and flushes before non-delta frames", async (t) => {
	const rawText = encodeBinaryBlockDeltaWireFrame(42, {
		runId: "run-9",
		liveId: "run-9:msg:1",
		partId: "0",
		blockKind: "text",
		offset: 12,
		delta: "hello 正常\uD800world",
	});
	const decoder = new WireStreamDecoder(4096, 4096);
	const [frame] = decoder.push(rawText);
	assert.equal(frame.kind, "binary");
	assert.equal(frame.frame.kind, BINARY_BLOB_KIND.BLOCK_DELTA);
	const decoded = decodeBinaryBlockDeltaPayload(frame.frame.payload);
	assert.equal(decoded.seq, 42);
	assert.deepEqual(decoded.payload, {
		runId: "run-9",
		liveId: "run-9:msg:1",
		partId: "0",
		blockKind: "text",
		offset: 12,
		delta: "hello 正常\uFFFDworld",
	});

	const rawCustom = encodeBinaryBlockDeltaWireFrame(43, {
		runId: "run-9",
		liveId: "run-9:msg:1",
		partId: "1",
		blockKind: "custom_stream",
		offset: 0,
		delta: "x",
	});
	const [customFrame] = decoder.push(rawCustom);
	assert.equal(decodeBinaryBlockDeltaPayload(customFrame.frame.payload).payload.blockKind, "custom_stream");

	const transport = new NativeHostTransport({ stdinLease: null, binaryDeltaCoalesceMs: 16 });
	t.after(() => transport.close("test_done"));
	const wire = new PassThrough();
	const receivedFrames = [];
	const outDecoder = new WireStreamDecoder(64 * 1024, 64 * 1024);
	wire.on("data", (chunk) => {
		receivedFrames.push(...outDecoder.push(chunk));
	});
	transport.attachStream(wire);

	transport.sendBlockDelta(1, "run-1", "live-1", "0", "text", 0, "abc", 3);
	transport.sendBlockDelta(2, "run-1", "live-1", "0", "text", 3, "def", 3);
	assert.equal(receivedFrames.length, 0, "contiguous deltas should stay coalesced within 16ms window");

	transport.sendEnvelope({
		v: PROTOCOL_MAJOR,
		lane: "control",
		seq: 3,
		type: "run.settled",
		payload: { runId: "run-1", aborted: false, willRetry: false, turnCount: 1, messageCount: 1, toolResultCount: 0 },
	});
	await new Promise((resolve) => setImmediate(resolve));

	assert.equal(receivedFrames.length, 2, "pending binary delta must flush immediately before control frame");
	assert.equal(receivedFrames[0].kind, "binary");
	assert.equal(receivedFrames[0].frame.kind, BINARY_BLOB_KIND.BLOCK_DELTA);
	const merged = decodeBinaryBlockDeltaPayload(receivedFrames[0].frame.payload);
	assert.equal(merged.seq, 2);
	assert.equal(merged.payload.offset, 0);
	assert.equal(merged.payload.delta, "abcdef");
	assert.equal(receivedFrames[1].kind, "json");
	assert.equal(receivedFrames[1].envelope.type, "run.settled");
	assert.equal(BINARY_BLOCK_DELTA_CAPABILITY, "binary_block_delta");
});

test("NativeHostServer controlled GC requires bounded semi-space unless forced", async (t) => {
	const origEnv = {
		gc: process.env.METIS_CONTROLLED_GC,
		force: process.env.METIS_CONTROLLED_GC_FORCE,
		nodeOpts: process.env.NODE_OPTIONS,
	};
	const origGc = globalThis.gc;
	let gcCalls = 0;
	let onGcCalled;
	const gcDone = new Promise((resolve) => {
		onGcCalled = resolve;
	});
	globalThis.gc = () => {
		gcCalls += 1;
		onGcCalled?.();
	};
	t.after(() => {
		if (origEnv.gc === undefined) delete process.env.METIS_CONTROLLED_GC;
		else process.env.METIS_CONTROLLED_GC = origEnv.gc;
		if (origEnv.force === undefined) delete process.env.METIS_CONTROLLED_GC_FORCE;
		else process.env.METIS_CONTROLLED_GC_FORCE = origEnv.force;
		if (origEnv.nodeOpts === undefined) delete process.env.NODE_OPTIONS;
		else process.env.NODE_OPTIONS = origEnv.nodeOpts;
		if (origGc === undefined) delete globalThis.gc;
		else globalThis.gc = origGc;
	});

	process.env.METIS_CONTROLLED_GC = "1";
	delete process.env.METIS_CONTROLLED_GC_FORCE;
	delete process.env.NODE_OPTIONS;

	const transport = new NativeHostTransport({ stdinLease: null });
	const server = new NativeHostServer({
		release: "test",
		transport,
		bootstrap: async () => {
			throw new Error("unused");
		},
	});
	t.after(() => server.shutdown("test_done"));

	server.scheduleControlledGc(0);
	assert.equal(server.controlledGcTimer, undefined);
	assert.equal(gcCalls, 0);

	process.env.NODE_OPTIONS = "--max-semi-space-size=4";
	server.scheduleControlledGc(0);
	assert.notEqual(server.controlledGcTimer, undefined);
	const keepAlive = setTimeout(() => {}, 2000);
	try {
		await gcDone;
	} finally {
		clearTimeout(keepAlive);
	}
	assert.equal(gcCalls, 1);
});

test("stream-helpers summarize enhanced bash, subagents, and extract metisWriteDiff", () => {
	assert.equal(summarizeToolArgsFor("bash", { command: "python3 -i", tty: true }), "[tty] python3 -i");
	assert.equal(summarizeToolArgsFor("bash", { session_id: 7 }), "#7 (poll)");
	assert.equal(summarizeToolArgsFor("bash", { session_id: 7, stdin: "y\n" }), "#7 (input)");
	assert.equal(summarizeToolArgsFor("bash", { session_id: 7, kill: true }), "#7 (kill)");
	assert.equal(summarizeToolArgsFor("subagents_wait_agent", { agent_ids: ["a1", "a2"] }), "a1, a2");
	assert.equal(summarizeToolArgsFor("pi_spawn_agent", { name: "auditor" }), "auditor");

	const diff = extractBoundedToolDiff({
		details: {
			metisWriteDiff: {
				kind: "added",
				rows: [
					{ kind: "context", content: "line 1" },
					{ kind: "remove", content: "old" },
					{ kind: "add", content: "new" },
				],
			},
		},
	});
	assert.equal(diff, "@@ -1,2 +1,2 @@\n line 1\n-old\n+new");

	assert.equal(
		summarizeToolArgsFor("neural_search", { action: "grep", params: { pattern: "foo", path: "src" } }),
		'grep "foo" in src',
	);
	assert.equal(summarizeToolArgsFor("tool_search", { query: "browser" }), '"browser"');
	assert.equal(summarizeToolArgsFor("web_access", { action: "search", query: "pi tui" }), "search pi tui");
	assert.equal(summarizeToolArgsFor("session_recall", { action: "search", query: "codemode" }), "search codemode");

	const realNumDiff = extractBoundedToolDiff({
		details: {
			metisWriteDiff: {
				kind: "edit",
				rows: [
					{ kind: "context", oldNumber: 40, newNumber: 40, content: "a" },
					{ kind: "add", newNumber: 41, content: "b" },
					{ kind: "separator" },
					{ kind: "remove", oldNumber: 80, content: "c" },
				],
			},
		},
	});
	assert.equal(realNumDiff, "@@ -40,1 +40,2 @@\n a\n+b\n@@ -80,1 +0,0 @@\n-c");

	const addedDiff = extractBoundedToolDiff({
		details: {
			metisWriteDiff: {
				kind: "add",
				rows: [{ kind: "add", newNumber: 1, content: "hello" }],
			},
		},
	});
	assert.equal(addedDiff, "@@ -0,0 +1,1 @@\n+hello");
});

test("NativeHostServer emits independent mutation status and stacked fusion bash card for metisActionFusion", async (t) => {
	const sm = new FakeSessionManager("sess-fusion");
	const sessionListeners = new Set();
	const runtime = {
		session: {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5.4" },
			subscribe: (fn) => {
				sessionListeners.add(fn);
				return () => sessionListeners.delete(fn);
			},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		dispose: async () => {},
	};
	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => adaptRuntimeToAdapter(runtime, []),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-fus",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	for (const fn of sessionListeners) {
		fn({
			type: "tool_execution_end",
			toolCallId: "tc-fus-1",
			toolName: "write",
			isError: true,
			result: {
				content: [
					{ type: "text", text: "Wrote src/a.ts" },
					{ type: "text", text: "[then_run:failed] npm test" },
					{ type: "text", text: "FAIL src/a.test.ts" },
				],
				details: {
					metisActionFusion: {
						version: 1,
						mutationStatus: "success",
						command: { command: "npm test", status: "failed", exitCode: 1, outputBlock: 2 },
					},
				},
			},
		});
	}

	const mutFinished = await harness.nextFrame((f) => f.type === "tool.finished" && f.payload.toolCallId === "tc-fus-1");
	assert.equal(mutFinished.payload.isError, false);
	assert.equal(mutFinished.payload.previewText, "Wrote src/a.ts");

	const cmdStarted = await harness.nextFrame((f) => f.type === "tool.started" && f.payload.toolCallId === "tc-fus-1::fusion");
	assert.equal(cmdStarted.payload.toolName, "bash");
	assert.equal(cmdStarted.payload.argsSummary, "npm test");

	const cmdFinished = await harness.nextFrame((f) => f.type === "tool.finished" && f.payload.toolCallId === "tc-fus-1::fusion");
	assert.equal(cmdFinished.payload.isError, true);
	assert.equal(cmdFinished.payload.previewText, "FAIL src/a.test.ts");
});

test("cli host exposes extensionShortcuts, availableThinkingLevels, externalEditor, and session.stats byModel", async (t) => {
	const sm = new FakeSessionManager("sess-b3");
	const fullEntries = [
		{
			id: "a-b3",
			type: "message",
			message: {
				role: "assistant",
				model: "gpt-5.4",
				usage: { input: 2000, output: 500, cacheRead: 1000, cacheWrite: 0, cost: { total: 0.015 } },
				content: [{ type: "text", text: "ok" }],
			},
		},
	];
	sm.append(fullEntries[0]);
	let getEntriesCalls = 0;
	sm.getEntries = () => {
		getEntriesCalls += 1;
		return fullEntries;
	};
	const runtime = {
		session: {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5.4", reasoning: true },
			subscribe: () => () => {},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
			getAvailableThinkingLevels: () => ["off", "low", "high"],
			getSessionStats: () => ({ turns: 1, messages: 1, toolCalls: 0, tokens: { input: 2000, output: 500 } }),
			extensionRunner: {
				getShortcuts: () => new Map([["alt+k", { description: "Custom action", handler: () => {} }]]),
			},
		},
		services: {
			settingsManager: {
				isProjectTrusted: () => true,
				getExternalEditor: () => "nvim",
				getSettings: () => ({}),
				getShowHardwareCursor: () => false,
			},
		},
		dispose: async () => {},
	};
	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async () => adaptRuntimeToAdapter(runtime, []),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-b3",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sg-b3", type: "settings.get", payload: { params: {} } });
	const sgResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sg-b3");
	assert.equal(sgResp.payload.ok, true);
	assert.equal(sgResp.payload.result.externalEditor, "nvim");
	assert.equal("showHardwareCursor" in sgResp.payload.result, false);
	assert.deepEqual(sgResp.payload.result.availableThinkingLevels, ["off", "low", "high"]);
	assert.deepEqual(sgResp.payload.result.extensionShortcuts, [{ key: "alt+k", description: "Custom action" }]);

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "ss-b3", type: "session.stats", payload: { params: {} } });
	const ssResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ss-b3");
	assert.equal(ssResp.payload.ok, true);
	assert.equal(ssResp.payload.result.byModel?.[0]?.model, "gpt-5.4");
	assert.equal(ssResp.payload.result.byModel?.[0]?.input, 2000);
	assert.equal(ssResp.payload.result.byModel?.[0]?.cost, 0.015);
	assert.equal(getEntriesCalls, 0, "session.stats must read metadata without full getEntries() materialization");

	let hotTailMetaCalls = 0;
	const origMeta = sm.getEntriesMetadata.bind(sm);
	sm.isHotTailOnly = () => true;
	sm.getEntriesMetadata = () => {
		hotTailMetaCalls += 1;
		return origMeta();
	};
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "ss-hot", type: "session.stats", payload: { params: {} } });
	const ssHotResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ss-hot");
	assert.equal(ssHotResp.payload.ok, true);
	assert.equal(ssHotResp.payload.result.tokens?.input, 2000);
	assert.equal(getEntriesCalls, 0, "Hot-Tail session.stats must never call getEntries()");
	assert.equal(hotTailMetaCalls, 0, "Hot-Tail session.stats must never scan full getEntriesMetadata()");
});

test("ExtensionRenderHost renders custom tools/messages, component widgets on resize, ui.custom, setToolsExpanded, and autocomplete", async (t) => {
	const sm = new FakeSessionManager("sess-ext-render");
	sm.append({
		id: "e-call",
		type: "message",
		message: {
			role: "assistant",
			content: [{ type: "toolCall", id: "tc-1", name: "canary_tool", arguments: { target: "lib.rs" } }],
		},
	});
	sm.append({
		id: "e-res",
		type: "message",
		message: {
			role: "toolResult",
			toolCallId: "tc-1",
			toolName: "canary_tool",
			content: [{ type: "text", text: "row1\nrow2\nrow3" }],
			details: {},
			isError: false,
		},
	});
	sm.append({
		id: "e-msg",
		type: "custom_message",
		customType: "canary-note",
		content: "body-a\nbody-b",
		display: true,
		details: { tag: "v2" },
	});

	let uiCtx;
	const tools = new Map([
		[
			"canary_tool",
			{
				name: "canary_tool",
				renderShell: "self",
				renderCall(args, theme) {
					return { render: () => [theme.fg("accent", `◆ Canary ${args?.target ?? ""}`)], invalidate() {} };
				},
				renderResult(result, { expanded }, theme) {
					const text = result.content?.[0]?.text ?? "";
					return {
						render: () => [theme.fg("success", expanded ? `EXP\n${text}` : "COMPACT")],
						invalidate() {},
					};
				},
			},
		],
	]);
	const msgRenderers = new Map([
		[
			"canary-note",
			(msg, { expanded }, theme) => ({
				render: () =>
					expanded
						? [theme.fg("accent", `[note:${msg.details?.tag}]`), ...String(msg.content).split("\n")]
						: [theme.fg("accent", `[note:${msg.details?.tag}]`)],
				invalidate() {},
			}),
		],
	]);
	const runtime = {
		session: {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5.4", reasoning: true },
			subscribe: () => () => {},
			bindExtensions: async ({ uiContext }) => {
				uiCtx = uiContext;
			},
			prompt: async () => {},
			abort: async () => {},
			extensionRunner: {
				getToolDefinition: (name) => tools.get(name),
				resolveToolRenderers: (_name, base) => base(),
				getMessageRenderer: (customType) => msgRenderers.get(customType),
				getShortcuts: (kb) => {
					assert.equal(typeof kb, "object");
					return new Map();
				},
			},
		},
		services: { settingsManager: { isProjectTrusted: () => true, getTheme: () => "dark" } },
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async (ctx) => adaptRuntimeToAdapter(runtime, [], ctx),
		}),
	);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-ext",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	uiCtx.setWidget(
		"comp-w",
		(_tui, theme) => ({
			render: (w) => [theme.fg("warning", `comp(w=${w})`)],
			invalidate() {},
		}),
		{ placement: "belowEditor" },
	);
	const w1 = await harness.nextFrame((f) => f.type === "widget" && f.payload.key === "comp-w");
	assert.ok(w1.payload.lines[0].includes("comp(w="));

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "vp-1",
		type: "action",
		payload: { target: "ext_render", generation: 0, kind: "set_viewport", payload: { width: 96, widgetWidth: 96, height: 32 } },
	});
	const w2 = await harness.nextFrame(
		(f) => f.type === "widget" && f.payload.key === "comp-w" && f.payload.lines[0].includes("w=96"),
	);
	assert.ok(w2.payload.lines[0].includes("comp(w=96)"));

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ren-c",
		type: "action",
		payload: {
			target: "ext_render",
			generation: 0,
			kind: "render_entries",
			payload: { width: 96, expanded: false, items: [{ id: "e-res" }, { id: "e-msg" }] },
		},
	});
	const renC = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ren-c");
	assert.equal(renC.payload.ok, true);
	assert.ok(renC.payload.result.rendered["e-res"].some((l) => l.includes("◆ Canary lib.rs")));
	assert.ok(renC.payload.result.rendered["e-res"].some((l) => l.includes("COMPACT")));
	assert.equal(renC.payload.result.rendered["e-msg"].length, 1);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "ren-e",
		type: "action",
		payload: {
			target: "ext_render",
			generation: 0,
			kind: "render_entries",
			payload: { width: 96, expanded: true, items: [{ id: "e-res" }, { id: "e-msg" }] },
		},
	});
	const renE = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "ren-e");
	assert.equal(renE.payload.ok, true);
	assert.ok(renE.payload.result.rendered["e-res"].some((l) => l.includes("row3")));
	assert.equal(renE.payload.result.rendered["e-msg"].length, 3);

	uiCtx.setToolsExpanded(true);
	const st = await harness.nextFrame((f) => f.type === "status" && f.payload.key === "metis:tools-expanded");
	assert.equal(st.payload.text, "1");
	assert.equal(uiCtx.getToolsExpanded(), true);

	uiCtx.addAutocompleteProvider(() => ({
		getSuggestions: () => ({ items: [{ value: "canary-item", label: "Canary Item" }], prefix: "can" }),
	}));
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "cq-ext",
		type: "completion.query",
		payload: {
			sessionEpoch: 1,
			draftRev: 1,
			trigger: "mention",
			cursor: 4,
			coordUnit: "utf16_code_unit",
			prefix: "can",
			lineText: "@can",
			limit: 10,
		},
	});
	const cqRes = await harness.nextFrame((f) => f.type === "completion.result" && f.payload.draftRev === 1);
	assert.ok(cqRes.payload.items.some((i) => i.value === "canary-item"));

	const customPromise = uiCtx.custom(
		(tui, theme, _kb, done) => {
			let sel = "A";
			return {
				render: () => [theme.fg("accent", `Choice:${sel}`)],
				handleInput(data) {
					if (data === "j") {
						sel = "B";
						tui.requestRender();
					} else if (data === "\r") {
						done(sel);
					}
				},
			};
		},
		{ overlay: true },
	);
	const openView = await harness.nextFrame((f) => f.type === "view.open" && f.payload.kind === "ext_custom");
	const viewId = openView.payload.viewId;
	assert.ok(openView.payload.state.lines[0].includes("Choice:A"));

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "in-j",
		type: "action",
		payload: { target: viewId, generation: 1, kind: "input", payload: { data: "j" } },
	});
	const patchView = await harness.nextFrame((f) => f.type === "view.state_patch" && f.payload.viewId === viewId);
	assert.ok(patchView.payload.patch.lines[0].includes("Choice:B"));

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "in-enter",
		type: "action",
		payload: { target: viewId, generation: 1, kind: "input", payload: { data: "\r" } },
	});
	await harness.nextFrame((f) => f.type === "view.close" && f.payload.viewId === viewId);
	assert.equal(await customPromise, "B");
});

test("cli host loads keybindings.json, forwards extension shortcuts with full context, and reports unsupported thinking.cycle", async (t) => {
	const tmpAgentDir = mkdtempSync(path.join(os.tmpdir(), "metis-kb-test-"));
	t.after(() => rmSync(tmpAgentDir, { recursive: true, force: true }));
	writeFileSync(
		path.join(tmpAgentDir, "keybindings.json"),
		JSON.stringify({ "tui.editor.undo": "ctrl+z", "app.suspend": [], cycleThinkingLevel: "alt+t" }),
	);
	const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
	process.env.PI_CODING_AGENT_DIR = tmpAgentDir;
	t.after(() => {
		if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
	});

	const sm = new FakeSessionManager("sess-kb");
	let capturedResolvedKb;
	let invokedCtx;
	let cycleReturn = undefined;
	const runtime = {
		session: {
			sessionManager: sm,
			model: { provider: "openai", id: "non-reasoning", reasoning: false },
			subscribe: () => () => {},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
			cycleThinkingLevel: () => cycleReturn,
			extensionRunner: {
				getShortcuts: (resolvedKb) => {
					capturedResolvedKb = resolvedKb;
					return new Map([
						[
							"shift+ctrl+k",
							{
								description: "Custom user shortcut",
								handler: (ctx) => {
									invokedCtx = ctx;
								},
							},
						],
					]);
				},
			},
		},
		services: { settingsManager: { isProjectTrusted: () => true } },
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async (ctx) => adaptRuntimeToAdapter(runtime, [], ctx),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-kb",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sg-kb", type: "settings.get", payload: { params: {} } });
	const sg = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sg-kb");
	assert.equal(sg.payload.ok, true);
	assert.deepEqual(sg.payload.result.effectiveKeybindings["app.suspend"], []);
	assert.deepEqual(sg.payload.result.effectiveKeybindings["tui.editor.undo"], ["ctrl+z"]);
	assert.deepEqual(sg.payload.result.effectiveKeybindings["app.thinking.cycle"], ["alt+t"]);
	assert.deepEqual(capturedResolvedKb["app.suspend"], []);
	assert.equal(sg.payload.result.extensionShortcuts?.[0]?.key, "shift+ctrl+k");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sl-kb", type: "shortcuts.list", payload: { params: {} } });
	const sl = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sl-kb");
	assert.equal(sl.payload.ok, true);
	assert.equal(sl.payload.result.shortcuts[0].key, "shift+ctrl+k");

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "si-kb",
		type: "shortcut.invoke",
		payload: { key: "ctrl+shift+k", sessionEpoch: 1 },
	});
	const si = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "si-kb");
	assert.equal(si.payload.ok, true);
	assert.equal(si.payload.result.handled, true);
	assert.equal(invokedCtx?.model?.id, "non-reasoning");
	assert.equal(typeof invokedCtx?.isIdle, "function");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "tc-no", type: "thinking.cycle", payload: { params: {} } });
	const tcNo = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "tc-no");
	assert.equal(tcNo.payload.ok, true);
	assert.equal(tcNo.payload.result.level, null);
	assert.equal(tcNo.payload.result.supported, false);

	cycleReturn = "high";
	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "tc-yes", type: "thinking.cycle", payload: { params: {} } });
	const tcYes = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "tc-yes");
	assert.equal(tcYes.payload.ok, true);
	assert.equal(tcYes.payload.result.level, "high");
	assert.equal(tcYes.payload.result.supported, true);
});

test("session.reload clears stale statuses before session_start and session.switch replays new statuses after session.replaced", async (t) => {
	const makeSession = (sessionId) => {
		const sm = new FakeSessionManager(sessionId, []);
		let boundUi;
		return {
			sessionManager: sm,
			model: { provider: "openai", id: "gpt-5.4", name: "GPT-5.4", contextWindow: 128000 },
			isStreaming: false,
			subscribe: () => () => {},
			bindExtensions: async ({ uiContext }) => {
				boundUi = uiContext;
				uiContext.setStatus("context-prune", `│ prune: ON (${sessionId})\nNo pending turns`);
				if (sessionId === "sess-1") uiContext.setStatus("stale-ext", "stale");
			},
			reload: async (opts) => {
				await opts?.beforeSessionStart?.();
				boundUi.setStatus("context-prune", "│ prune: ON (reloaded)\nNo pending turns");
			},
			prompt: async () => {},
			abort: async () => {},
		};
	};
	let activeSession = makeSession("sess-1");
	let rebind;
	const runtime = {
		get session() { return activeSession; },
		services: { settingsManager: { isProjectTrusted: () => true } },
		setRebindSession: (fn) => { rebind = fn; },
		switchSession: async () => {
			activeSession = makeSession("sess-2");
			await rebind?.(activeSession);
			return { cancelled: false };
		},
		dispose: async () => {},
	};

	const harness = await createIpcHarness(t, (transport) =>
		new NativeHostServer({
			transport,
			release: "0.25.0",
			bootstrap: async (ctx) => adaptRuntimeToAdapter(runtime, [], ctx),
		}),
	);
	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "h-st",
		type: "hello",
		payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
	});
	await harness.nextFrame((f) => f.type === "host.ready");

	harness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "rel-st", type: "session.reload", payload: { params: {} } });
	const staleCleared = await harness.nextFrame((f) => f.type === "status" && f.payload.key === "stale-ext" && f.payload.text === null);
	const reloadedStatus = await harness.nextFrame((f) => f.type === "status" && f.payload.key === "context-prune" && f.payload.text?.includes("(reloaded)"));
	const relResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "rel-st");
	assert.equal(staleCleared.payload.text, null);
	assert.ok(reloadedStatus.payload.text.includes("(reloaded)"));
	assert.equal(relResp.payload.ok, true);

	harness.send({
		v: PROTOCOL_MAJOR,
		lane: "control",
		id: "sw-st",
		type: "session.switch",
		payload: { params: { sessionPath: "/tmp/sess-2.jsonl" } },
	});
	const replaced = await harness.nextFrame((f) => f.type === "session.replaced" && f.payload.reason === "session.switch");
	const replayedStatus = await harness.nextFrame((f) => f.type === "status" && f.payload.key === "context-prune" && f.payload.text?.includes("(sess-2)"));
	const swResp = await harness.nextFrame((f) => f.type === "response" && f.payload.requestId === "sw-st");
	assert.equal(replaced.payload.snapshot.sessionId, "sess-2");
	assert.ok(replayedStatus.payload.text.includes("(sess-2)"));
	assert.equal(swResp.payload.ok, true);
});

test("DualLaneScheduler avoids sub-threshold credit deadlock and cancelAllPending dismisses decisions & settles custom overlays", async () => {
	const scheduler = new DualLaneScheduler();
	scheduler.enqueue({ v: PROTOCOL_MAJOR, lane: "control", type: "notify", payload: { level: "info", message: "a".repeat(50 * 1024) } });
	const first = scheduler.popNext();
	assert.ok(first);
	scheduler.enqueue({ v: PROTOCOL_MAJOR, lane: "control", type: "notify", payload: { level: "info", message: "b".repeat(220 * 1024) } });
	const second = scheduler.popNext();
	assert.ok(second, "control frame within window must borrow credit when unacked bytes are below replenish threshold");
	scheduler.grantCredit("control", first.encoded.length + second.encoded.length);
	assert.equal(scheduler.availableCredit("control"), 256 * 1024);

	const dismissed = [];
	const closedViews = [];
	const uiCtrl = new NativeUiController({
		isConnected: () => true,
		sendDecisionOpen: () => {},
		sendDecisionDismiss: (p) => dismissed.push(p),
		sendEditorReadText: () => {},
		sendEditorSetText: () => {},
		sendViewOpen: () => {},
		sendViewStatePatch: () => {},
		sendViewClose: (viewId, reason) => closedViews.push({ viewId, reason }),
		sendNotify: () => {},
		sendStatus: () => {},
		sendWidget: () => {},
		sendWorking: () => {},
		sendTitle: () => {},
		sendEditorLabel: () => {},
	});
	const bridges = new MetisBridgeRegistry({
		ui: uiCtrl.context,
		getViewGeneration: (id) => uiCtrl.getViewGeneration(id),
		getSessionEpoch: () => 1,
		setWorking: () => {},
		emitStreamStarted: () => {},
		emitBlockDelta: () => {},
		emitToolStarted: () => {},
		emitToolPreview: () => {},
		emitToolFinished: () => {},
		emitRunSettled: () => {},
	});
	const extRender = new ExtensionRenderHost({ ui: uiCtrl.context, bridges, themeSearchDirs: [] });
	const confirmP = uiCtrl.context.confirm("Confirm?", "Body");
	let customSettled = false;
	const customP = extRender
		.openCustomOverlay(() => ({ render: () => ["overlay"], invalidate: () => {} }))
		.then(() => {
			customSettled = true;
		});
	await Promise.resolve();
	await Promise.resolve();

	uiCtrl.cancelAllPending("session.switch");
	await bridges.onSessionTransition("session.switch");
	assert.equal(await confirmP, false);
	await customP;
	assert.equal(dismissed.length, 1);
	assert.equal(customSettled, true);
	assert.ok(closedViews.length >= 1);
	extRender.dispose();
});

test("cutover host contracts: fail-closed metis-pi.toml, live-leaf /tree, auth loginId, non-blocking idle steer, and non-resurrecting widget", async (t) => {
	const [
		{ applyHostSettingsPatch, readHostSettings },
		{ NativeAuthController },
		{ GoalBridge, isSystemGoalCancelReason, isUserGoalCancelReason },
		{ BtwBridge },
	] = await Promise.all([
		import("../../src/tui-host/control-ops.ts"),
		import("../../src/tui-host/auth-ops.ts"),
		import("../../src/tui-host/metis-bridges/goal.ts"),
		import("../../src/tui-host/metis-bridges/btw.ts"),
	]);
	const dir = mkdtempSync(path.join(os.tmpdir(), "metis-cutover-host-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));

	const noop = () => {};
	const widgetCalls = [];
	const uiCtrl = new NativeUiController({
		isConnected: () => true,
		sendDecisionOpen: noop, sendDecisionDismiss: noop, sendEditorReadText: noop, sendEditorSetText: noop,
		sendViewOpen: noop, sendViewStatePatch: noop, sendViewClose: noop, sendNotify: noop, sendStatus: noop,
		sendWidget: (key, lines) => widgetCalls.push({ key, lines }),
		sendWorking: noop, sendTitle: noop, sendEditorLabel: noop,
	});
	const bridges = new MetisBridgeRegistry({
		ui: uiCtrl.context, getViewGeneration: (id) => uiCtrl.getViewGeneration(id), getSessionEpoch: () => 1,
		setWorking: noop, emitStreamStarted: noop, emitBlockDelta: noop,
		emitToolStarted: noop, emitToolPreview: noop, emitToolFinished: noop, emitRunSettled: noop,
	});
	const makeRenderHost = (opts = {}) =>
		new ExtensionRenderHost({
			ui: uiCtrl.context,
			uiBridge: { sendWidget: noop, sendOverlay: noop },
			bridges,
			themeSearchDirs: [],
			...opts,
		});
	const connectServer = async (id, bootstrap) => {
		const h = await createIpcHarness(t, (transport) => new NativeHostServer({ transport, release: "0.25.0", bootstrap }));
		h.send({
			v: PROTOCOL_MAJOR, lane: "control", id, type: "hello",
			payload: { major: PROTOCOL_MAJOR, minor: 0, release: "0.25.0", clientName: "metis-test" },
		});
		await h.nextFrame((f) => f.type === "host.ready");
		return h;
	};
	let hideThinking = false;
	const sm = {
		getHideThinkingBlock: () => hideThinking,
		setHideThinkingBlock: (v) => { hideThinking = v; },
	};
	const makeFakeRuntime = (sessionOverrides = {}, runtimeOverrides = {}) => ({
		session: {
			isStreaming: false,
			subscribe: () => noop,
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
			...sessionOverrides,
		},
		services: { settingsManager: sm },
		...runtimeOverrides,
	});
	const createDeferredBtw = () => {
		let resolveSide;
		let promptCalls = 0;
		const btw = new BtwBridge({
			createSideSession: () => new Promise((r) => { resolveSide = r; }),
		});
		return {
			btw,
			getPromptCalls: () => promptCalls,
			resolveSide: () => resolveSide({
				model: { provider: "openai", id: "gpt-5.4" },
				setActiveToolsByName: noop,
				subscribe: () => noop,
				prompt: async () => { promptCalls += 1; },
				abort: async () => {},
				dispose: noop,
			}),
		};
	};

	const tomlPath = path.join(dir, "metis-pi.toml");
	const brokenToml = "[mcp]\nenabled = true\nbroken =\n";
	writeFileSync(tomlPath, brokenToml, "utf8");
	await assert.rejects(() => applyHostSettingsPatch(sm, { "footer.details": false }, dir), /invalid TOML/i);
	assert.equal(readFileSync(tomlPath, "utf8"), brokenToml, "broken metis-pi.toml must never be wiped");

	writeFileSync(tomlPath, "[mcp]\nenabled = true\n", "utf8");
	await applyHostSettingsPatch(sm, { "ui.thinkingMode": "peek", "footer.details": false }, dir);
	const readBack = readHostSettings(sm, dir);
	assert.equal(readBack["ui.thinkingMode"], "peek");
	assert.equal(readBack["footer.details"], false);
	assert.match(readFileSync(tomlPath, "utf8"), /\[mcp\]/);

	const smHidden = {
		...sm,
		getHideThinkingBlock: () => true,
		setHideThinkingBlock: () => {},
	};
	assert.equal(
		readHostSettings(smHidden, dir)["ui.thinkingMode"],
		"peek",
		"hideThinkingBlock=true must not override metis-pi.toml streaming=peek",
	);
	await applyHostSettingsPatch(smHidden, { hideThinkingBlock: true }, dir);
	assert.equal(
		readHostSettings(smHidden, dir)["ui.thinkingMode"],
		"peek",
		"Ctrl+T hideThinkingBlock patch must not overwrite metis-pi.toml streaming=peek",
	);

	const bootSm = new FakeSessionManager("sess-live-tree");
	const hv = new HistoryViewService(bootSm, { connectionId: "conn-tree" });
	const emptyOpen = hv.open({ viewKind: "chat", maxItems: 20, maxBytes: 64 * 1024, viewportGeneration: 1 });
	assert.equal(emptyOpen.snapshot.snapshotLeafId, null);
	bootSm.append({ id: "u1", parentId: null, type: "message", timestamp: "2026-01-01T00:00:01Z", message: { role: "user", content: "hi" } });
	bootSm.append({ id: "a1", parentId: "u1", type: "message", timestamp: "2026-01-01T00:00:02Z", message: { role: "assistant", content: "yo" } });
	const win = hv.readTreeChildren({ snapshot: emptyOpen.snapshot, maxItems: 40, window: true });
	assert.deepEqual(win.items.map((it) => it.entryId), ["u1", "a1"]);
	assert.equal(win.snapshot.snapshotLeafId, "a1");

	const mockProvider = { id: "mockp", name: "Mock", auth: { apiKey: { login: noop } } };
	const authOps = new NativeAuthController({
		getUiContext: () => undefined,
		getModelRuntime: () => ({
			getProviders: () => [mockProvider],
			getProvider: () => mockProvider,
			login: async (_id, _t, { prompt }) => { await prompt({ type: "secret", message: "Key" }); },
		}),
	});
	const step1 = await authOps.loginBegin("mockp");
	assert.equal(step1.done, false);
	assert.ok(step1.loginId);
	const step2 = await authOps.loginReply(step1.loginId, "secret", false);
	assert.equal(step2.done, true);
	assert.equal(step2.loginId, step1.loginId);

	const extRender = makeRenderHost({ uiBridge: { sendWidget: (key, lines) => widgetCalls.push({ key, lines }) } });
	let lateRequestRender;
	extRender.setComponentWidget("w1", (tui) => {
		lateRequestRender = () => tui.requestRender();
		return { render: () => ["alive"], invalidate: noop };
	});
	extRender.setComponentWidget("w1", undefined);
	const countAfterClear = widgetCalls.length;
	lateRequestRender();
	await new Promise((r) => setTimeout(r, 35));
	assert.equal(widgetCalls.length, countAfterClear, "disposed component widget must not resurrect");
	extRender.dispose();

	let resolveSlowPrompt;
	let subListener;
	let bashRecorded = 0;
	const adapter = adaptRuntimeToAdapter(makeFakeRuntime({
		sessionManager: bootSm,
		subscribe: (fn) => { subListener = fn; return noop; },
		prompt: () => {
			subListener?.({ type: "agent_start" });
			return new Promise((resolve) => { resolveSlowPrompt = resolve; });
		},
		recordBashResult: () => { bashRecorded += 1; },
		extensionRunner: {
			hasHandlers: (name) => name === "user_bash",
			emitUserBash: async () => ({ result: { output: "hooked", exitCode: 0, cancelled: false, truncated: false } }),
		},
	}), []);
	const unsub = adapter.subscribe(noop);
	await adapter.steer({ text: "idle-steer" });
	resolveSlowPrompt?.();
	const bashRes = await adapter.runBash({ command: "echo hi", excludeFromContext: false });
	assert.equal(bashRes.output, "hooked");
	assert.equal(bashRecorded, 1);
	unsub();

	const prevPkgRoot = process.env.METIS_PACKAGE_ROOT;
	const fakePkg = path.join(dir, "managed-pkg");
	mkdirSync(path.join(fakePkg, "themes"), { recursive: true });
	mkdirSync(path.join(fakePkg, "extensions"), { recursive: true });
	writeFileSync(path.join(fakePkg, "themes", "metis-pi.json"), JSON.stringify({ name: "metis-pi", vars: {}, colors: {} }));
	try {
		process.env.METIS_PACKAGE_ROOT = fakePkg;
		assert.ok(resolveMetisPackageRoots().includes(fakePkg));
		const toolRenderHost = makeRenderHost({
			getRunner: () => ({
				getAllRegisteredTools: () => [
					{
						definition: { name: "bash", renderCall: () => ({ render: () => ["custom-bash"] }) },
						sourceInfo: { source: "local", path: path.join(dir, "third-party-ext.ts") },
					},
					{
						definition: { name: "condense", renderCall: () => ({ render: () => ["metis-condense"] }) },
						sourceInfo: { source: "local", path: path.join(fakePkg, "extensions", "condense.ts") },
					},
					{
						definition: { name: "grep", renderCall: () => ({ render: () => ["metis-bundle-grep"] }) },
						sourceInfo: { source: "local", path: path.join(fakePkg, "src", "extensions-bundle", "dist", "metis-extensions.mjs") },
					},
				],
				getToolDefinition: (name) => (name === "bash" ? { renderCall: () => ({ render: () => ["custom-bash"] }) } : undefined),
				resolveToolRenderers: (name, base) => (name === "read" ? { renderCall: () => ({ render: () => ["resolver-read"] }) } : base()),
			}),
			themeSearchDirs: [path.join(fakePkg, "themes")],
		});
		assert.equal(toolRenderHost.hasCustomToolRenderer("bash"), true, "third-party bash renderer must not be suppressed");
		assert.equal(toolRenderHost.hasCustomToolRenderer("read"), true, "registerToolRenderer override on built-in tool must work");
		assert.equal(toolRenderHost.hasCustomToolRenderer("condense"), false, "managed Metis extension fast-path tool stays native");
		assert.equal(toolRenderHost.hasCustomToolRenderer("grep"), false, "bundled Metis extension fast-path tool stays native");
		assert.ok(toolRenderHost.listThemes().some((th) => th.name === "metis-pi"));
		toolRenderHost.dispose();
	} finally {
		if (prevPkgRoot === undefined) delete process.env.METIS_PACKAGE_ROOT;
		else process.env.METIS_PACKAGE_ROOT = prevPkgRoot;
	}

	const smSwitch = new FakeSessionManager("s1");
	let releaseSwitch;
	const promptLog = [];
	const switchHarness = await connectServer("h-sw-race", async (ctx) => {
		const hostRender = new ExtensionRenderHost({
			ui: ctx.uiController.context, uiBridge: ctx.uiController.uiBridge, bridges: ctx.bridges, themeSearchDirs: [],
		});
		return {
			sessionManager: smSwitch, hasModel: true, projectTrusted: true, subscribe: () => noop, abort: async () => {},
			bindExtensions: async () => { hostRender.setComponentWidget("sticky", () => ({ render: () => ["keep-on-tree"] })); },
			prompt: async (req) => {
				promptLog.push({ sid: smSwitch.getSessionId(), text: req.text });
				return { disposition: "started", runId: "r-post-switch" };
			},
			handleControlOp: async (type) => {
				if (type === "session.navigate_tree") return { cancelled: false };
				if (type === "session.switch") {
					await new Promise((r) => { releaseSwitch = r; });
					smSwitch.sessionId = "s2";
					return { cancelled: false, replaced: true };
				}
				return {};
			},
			dispose: () => hostRender.dispose(),
		};
	});
	switchHarness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "nav-1", type: "session.navigate_tree", payload: { params: { targetId: "x" } } });
	assert.equal((await switchHarness.nextFrame((f) => f.type === "response" && f.payload.requestId === "nav-1")).payload.ok, true);
	await assert.rejects(
		() => switchHarness.nextFrame((f) => f.type === "widget" && f.payload.key === "sticky" && f.payload.lines === null, 60),
		/Timed out/,
		"session.navigate_tree must not wipe mounted component widgets",
	);
	switchHarness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "sw-race", type: "session.switch", payload: { params: { sessionPath: "/tmp/s2" } } });
	switchHarness.send({ v: PROTOCOL_MAJOR, lane: "control", id: "pr-race", type: "turn.prompt", payload: { text: "for s2" } });
	await new Promise((r) => setTimeout(r, 25));
	assert.equal(promptLog.length, 0, "turn.prompt must wait for in-flight session.switch");
	releaseSwitch?.();
	await switchHarness.nextFrame((f) => f.type === "turn.ack" && f.payload.runId === "r-post-switch");
	assert.deepEqual(promptLog, [{ sid: "s2", text: "for s2" }]);

	const liveSent = [];
	const themeHost = makeRenderHost({ uiBridge: { sendWidget: (_k, lines) => liveSent.push(lines) }, getThemeName: () => "dark" });
	themeHost.setComponentWidget("live-theme", (_tui, th) => ({ render: () => [th.fg("accent", th.name)] }));
	const beforeThemeLine = liveSent.at(-1)?.[0];
	themeHost.refreshTheme("light");
	assert.notEqual(beforeThemeLine, liveSent.at(-1)?.[0], "mounted component widget must reflect refreshed theme");
	themeHost.addAutocompleteProvider(() => ({ getSuggestions: () => ({ items: [{ value: "stale-ac" }], prefix: "" }) }));
	await bridges.onSessionTransition("session_reload");
	const acAfterReload = await bridges.queryCompletions(
		{ draftRev: 1, lineText: "x", cursor: 1, coordUnit: "utf16", prefix: "x", limit: 10 },
		new AbortController().signal,
	);
	assert.equal(acAfterReload.items.length, 0, "autocomplete provider must reset on session transition");
	themeHost.dispose();

	assert.equal(isSystemGoalCancelReason("peer_closed"), true);
	assert.equal(isSystemGoalCancelReason("protocol_error:LINE_TOO_LONG"), true);
	assert.equal(isSystemGoalCancelReason("escape"), false);
	assert.equal(isUserGoalCancelReason("goal_judge_esc"), true);
	assert.equal(isUserGoalCancelReason("goal_popup_esc"), true);
	const gb = new GoalBridge();
	let judgeReason;
	const gOp = gb.beginJudgeOperation(new AbortController(), (r) => { judgeReason = r; });
	gb.onSessionTransition("peer_closed");
	assert.equal(gOp.cancelledByUser(), false, "peer_closed must not be classified as Esc user cancel");
	assert.equal(judgeReason, "peer_closed");
	gOp.finish();

	let boundCmdActions;
	let waitedForIdle = 0;
	const cmdAdapter = adaptRuntimeToAdapter(makeFakeRuntime({
		isStreaming: true,
		sessionManager: bootSm,
		bindExtensions: async (bindings) => { boundCmdActions = bindings.commandContextActions; },
		waitForIdle: async () => { waitedForIdle += 1; },
	}), []);
	await cmdAdapter.bindExtensions(uiCtrl.context, "native-ui");
	assert.equal(typeof boundCmdActions?.waitForIdle, "function");
	assert.equal(typeof boundCmdActions?.newSession, "function");
	await boundCmdActions.waitForIdle();
	assert.equal(waitedForIdle, 1);
	await assert.rejects(() => cmdAdapter.handleControlOp("trust.set", { trusted: true }), /Wait for the current response to finish/);

	let sameIdBoundActions;
	let sameIdSubCount = 0;
	const sameIdHarness = await connectServer("h-same", async (ctx) =>
		adaptRuntimeToAdapter(
			makeFakeRuntime(
				{
					sessionManager: new FakeSessionManager("same-id"),
					subscribe: () => { sameIdSubCount += 1; return noop; },
					bindExtensions: async (b) => { sameIdBoundActions = b.commandContextActions; },
				},
				{ switchSession: async () => ({ cancelled: false }), dispose: async () => {} },
			),
			[],
			ctx,
		),
	);
	const subsBefore = sameIdSubCount;
	await sameIdBoundActions.switchSession("/tmp/same.db");
	await sameIdHarness.nextFrame((f) => f.type === "session.replaced");
	assert.ok(sameIdSubCount > subsBefore, "same-ID switchSession must rebind NativeHostServer subscriptions");

	const btwAbort = createDeferredBtw();
	const runPromise = btwAbort.btw.runPrompt("abort while starting");
	await btwAbort.btw.abortActivePrompt();
	btwAbort.resolveSide();
	assert.equal((await runPromise).status, "BTW request aborted.");
	assert.equal(btwAbort.getPromptCalls(), 0, "abortActivePrompt during ensureSideSession must prevent side.session.prompt");
	await btwAbort.btw.dispose("test_done");

	const btwAccess = createDeferredBtw();
	await btwAccess.btw.setAccess("write");
	const runPromise2 = btwAccess.btw.runPrompt("cancel via access");
	await btwAccess.btw.setAccess("read");
	btwAccess.resolveSide();
	await runPromise2;
	assert.equal(btwAccess.getPromptCalls(), 0, "setAccess(read) during ensureSideSession must cancel startup prompt");
	await btwAccess.btw.dispose("test_done");

	let cachedWidgetLines;
	let widgetInvalidates = 0;
	const invWidgetHost = makeRenderHost({ getThemeName: () => "dark" });
	invWidgetHost.setComponentWidget("cached-w", (_tui, theme) => ({
		render: () => (cachedWidgetLines ??= [theme.fg("accent", "hi")]),
		invalidate: () => { widgetInvalidates += 1; cachedWidgetLines = undefined; },
	}));
	invWidgetHost.refreshTheme("light", true);
	assert.equal(widgetInvalidates, 1, "refreshTheme must invalidate width-caching component widgets");
	invWidgetHost.dispose();
});

test("cli host supports Pi 1.11.0 model label/rank, auth labels, cold login catalog, and invalid keybindings warnings", async (t) => {
	const tmpAgentDir = mkdtempSync(path.join(os.tmpdir(), "metis-pi19-host-"));
	t.after(() => rmSync(tmpAgentDir, { recursive: true, force: true }));
	const kbPath = path.join(tmpAgentDir, "keybindings.json");
	writeFileSync(kbPath, "{ invalid json");

	const catalog = [
		{ provider: "llama", id: "alpha-mini", name: "Alpha Mini", label: "2.4 GB · local", rank: 1 },
		{ provider: "llama", id: "alpha-preset", name: "Alpha Preset", label: "8.1 GB · fast", rank: 0 },
	];
	let builtinsLoaded = 0;
	let loadedProviders = false;
	const notifications = [];
	const modelRuntime = {
		async ensureAllBuiltinsLoaded() {
			builtinsLoaded += 1;
			loadedProviders = true;
		},
		getProviders() {
			if (!loadedProviders) return [];
			return [
				{
					id: "openai-codex",
					name: "OpenAI Codex",
					auth: {
						oauth: {
							name: "ChatGPT",
							loginLabel: "Sign in with ChatGPT",
							signedInLabel: "Signed in with ChatGPT",
						},
					},
				},
			];
		},
		getProvider(id) {
			return this.getProviders().find((p) => p.id === id);
		},
		hasConfiguredAuth: () => false,
		getAvailable: async () => catalog,
		getAvailableSnapshot: () => catalog,
		async login(_providerId, _type, interaction) {
			await interaction.prompt({ type: "manual_code", message: "Paste code:" });
			return { type: "oauth" };
		},
	};
	const sm = new FakeSessionManager("sess-pi19");
	const runtime = {
		session: {
			sessionManager: sm,
			model: catalog[1],
			subscribe: () => () => {},
			bindExtensions: async () => {},
			prompt: async () => {},
			abort: async () => {},
			reload: async () => {},
		},
		services: { settingsManager: { isProjectTrusted: () => true }, modelRuntime },
		dispose: async () => {},
	};

	const adapter = adaptRuntimeToAdapter(runtime, [], { agentDir: tmpAgentDir });
	assert.equal(adapter.diagnostics.length, 1);
	assert.equal(adapter.diagnostics[0].level, "warning");
	assert.match(adapter.diagnostics[0].message, /Invalid keybindings file/);

	await adapter.bindExtensions(
		{ notify: (message, level) => notifications.push({ message, level }) },
		"native-ui",
	);

	const listed = await adapter.handleControlOp("models.list", {});
	assert.equal(listed.models[0].label, "2.4 GB · local");
	assert.equal(listed.models[0].rank, 1);
	assert.equal(listed.models[1].label, "8.1 GB · fast");
	assert.equal(listed.models[1].rank, 0);

	const scoped = await adapter.handleControlOp("scoped_models.get", {});
	assert.equal(scoped.models[0].label, "2.4 GB · local");
	assert.equal(scoped.models[0].rank, 1);

	const modelComp = await adapter.queryCompletions(
		{ trigger: "argument", lineText: "/model alpha", cursor: 12, draftRev: 1, coordUnit: "utf16" },
		new AbortController().signal,
	);
	assert.equal(modelComp.items[0].value, "llama/alpha-preset");
	assert.equal(modelComp.items[0].description, "llama · 8.1 GB · fast");
	const labelComp = await adapter.queryCompletions(
		{ trigger: "argument", lineText: "/model local", cursor: 12, draftRev: 2, coordUnit: "utf16" },
		new AbortController().signal,
	);
	assert.deepEqual(
		labelComp.items.map((item) => item.value),
		["llama/alpha-mini"],
	);

	const providersRes = await adapter.handleControlOp("auth.list_providers", {});
	assert.ok(builtinsLoaded >= 1);
	assert.equal(providersRes.providers.length, 1);
	assert.equal(providersRes.providers[0].loginLabel, "Sign in with ChatGPT");
	assert.equal(providersRes.providers[0].signedInLabel, "Signed in with ChatGPT");

	const loginStart = await adapter.handleControlOp("auth.login_begin", { provider: "openai-codex" });
	assert.equal(loginStart.done, false);
	const loginDone = await adapter.handleControlOp("auth.login_reply", {
		loginId: loginStart.loginId,
		value: "code-123",
		cancelled: false,
	});
	assert.equal(loginDone.done, true);
	assert.equal(loginDone.status, "Signed in with ChatGPT");

	writeFileSync(kbPath, "[]");
	await adapter.handleControlOp("session.reload", {});
	assert.equal(notifications.length, 1);
	assert.equal(notifications[0].level, "warning");
	assert.match(notifications[0].message, /expected a JSON object/);
});

test("Pi 1.11.0 model argument fuzzy ranking prefers swapped/anchor Opus and OAuth select honors default", async (t) => {
	const { HostCompletionEngine } = await import("../../src/tui-host/completions-engine.ts");
	const { NativeAuthController } = await import("../../src/tui-host/auth-ops.ts");

	const engine = new HostCompletionEngine();
	const models = [
		{ provider: "anthropic", id: "claude-sonnet-5-5", name: "Claude Sonnet 5.5" },
		{ provider: "anthropic", id: "claude-opus-5-5", name: "Claude Opus 5.5" },
	];
	const session = { promptTemplates: [], scopedModels: models.map((model) => ({ model })) };
	for (const q of ["opus55", "opus5", "55opus"]) {
		const lineText = `/model ${q}`;
		const res = await engine.query(
			{ sessionEpoch: 1, draftRev: 1, trigger: "argument", cursor: lineText.length, coordUnit: "utf16_code_unit", prefix: q, lineText, limit: 10 },
			new AbortController().signal,
			session,
			{},
			undefined,
		);
		assert.equal(res.items[0]?.value, "anthropic/claude-opus-5-5", `${q}: ${JSON.stringify(res.items)}`);
	}

	let selectLabels;
	let selectedId;

	const provider = {
		id: "oauth-prov",
		name: "OAuthProv",
		auth: { oauth: { name: "OAuthProv OAuth", login: async () => {} } },
	};
	const authOps = new NativeAuthController({
		getUiContext: () => ({
			select: async (_title, labels) => { selectLabels = labels; return labels[0]; },
			notify() {},
		}),
		getModelRuntime: () => ({
			getProviders: () => [provider],
			getProvider: () => provider,
			login: async (_id, _type, { prompt }) => {
				selectedId = await prompt({
					type: "select",
					message: "Choose method",
					options: [{ id: "api", label: "API Key" }, { id: "browser", label: "Browser OAuth" }],
					default: "browser",
				});
			},
		}),
	});
	const loginStep = await authOps.loginBegin("oauth-prov");
	assert.equal(loginStep.done, true);
	assert.deepEqual(selectLabels, ["Browser OAuth", "API Key"]);
	assert.equal(selectedId, "browser");
});
