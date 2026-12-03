import { open, stat, type FileHandle } from "node:fs/promises";
import {
	CURRENT_SESSION_VERSION, SessionManager, parseSessionEntries, sessionEntryToContextMessages, type FileEntry,
} from "@earendil-works/pi-coding-agent";
import { readSessionLines } from "./session-file.ts";

const INDEXED_SESSION_VERSION = 3;
const INDEX_THRESHOLD = 1024 * 1024;
const BLOCK_BYTES = 1024 * 1024;
// Pi's default inline image cap is 4.5 MiB of base64; leave room for the JSONL wrapper.
const MAX_RECORD_BYTES = 5 * 1024 * 1024;
const MAX_RECORDS = 100_000;
const MAX_ID_UNITS = 128;
const CONTEXT_TYPES = new Set(["compaction", "branch_summary", "custom_message"]);
const OTHER_TYPES = new Set([
	"model_change", "thinking_level_change", "usage", "custom", "context_edit", "label", "session_info",
]);
const ROLES = new Set(["user", "assistant", "toolResult", "system", "bashExecution"]);

class UnsupportedHistory extends Error {}

interface RecordRef {
	parent: RecordRef | null;
	offset: number;
	length: number;
	kind: "message" | "toolResult" | "context";
}

type HistoryMessage = ReturnType<typeof sessionEntryToContextMessages>[number];
interface QueryHistory {
	messages: HistoryMessage[];
	messageCount: number;
}

function isObject(value: unknown): value is Record<string, unknown> {
	return value !== null && typeof value === "object" && !Array.isArray(value);
}

function readRole(message: unknown): string {
	if (!isObject(message) || typeof message.role !== "string" || !ROLES.has(message.role)) throw new UnsupportedHistory();
	const { content } = message;
	// The SDK inspects even off-branch messages for the tree preview. Let it own
	// interpretation of nonstandard content instead of hiding any of its errors.
	if (Array.isArray(content)) {
		for (const block of content) {
			if (!isObject(block) || typeof block.type !== "string") throw new UnsupportedHistory();
			if (block.type === "text" && typeof block.text !== "string") throw new UnsupportedHistory();
		}
	} else if (typeof content !== "string" && content != null) {
		throw new UnsupportedHistory();
	}
	return message.role;
}

function recordKind(type: string, message: unknown): RecordRef["kind"] | undefined {
	if (type === "message") return readRole(message) === "toolResult" ? "toolResult" : "message";
	if (CONTEXT_TYPES.has(type)) return "context";
	if (OTHER_TYPES.has(type)) return undefined;
	throw new UnsupportedHistory();
}

async function* readRecords(file: FileHandle, size: number, signal?: AbortSignal) {
	let buffer = Buffer.allocUnsafe(BLOCK_BYTES);
	let offset = 0;
	let pending = 0;
	while (offset + pending < size) {
		signal?.throwIfAborted();
		if (pending === buffer.length) {
			// Grow only for a single long record. Reserve one extra byte for its LF.
			const expanded = Buffer.allocUnsafe(Math.min(buffer.length * 2, MAX_RECORD_BYTES + 1));
			buffer.copy(expanded);
			buffer = expanded;
		}
		const position = offset + pending;
		const length = Math.min(BLOCK_BYTES, buffer.length - pending, size - position);
		const { bytesRead } = await file.read(buffer, pending, length, position);
		signal?.throwIfAborted();
		if (!bytesRead) throw new UnsupportedHistory();
		const chunk = buffer.subarray(0, pending + bytesRead);
		let start = 0;
		for (let lf = chunk.indexOf(10, pending); lf !== -1; lf = chunk.indexOf(10, start)) {
			yield { offset: offset + start, bytes: chunk.subarray(start, lf) };
			start = lf + 1;
		}
		pending = chunk.length - start;
		if (pending > MAX_RECORD_BYTES) throw new UnsupportedHistory();
		if (start && pending) chunk.copyWithin(0, start);
		offset += start;
	}
	if (pending) yield { offset, bytes: buffer.subarray(0, pending) };
}

async function indexBranch(file: FileHandle, size: number, signal?: AbortSignal): Promise<RecordRef[]> {
	// Metadata IDs still anchor forks; they point straight to their nearest query-relevant ancestor.
	const index = new Map<string, RecordRef | null>();
	let header = false;
	let leaf: RecordRef | null = null;
	for await (const { offset, bytes } of readRecords(file, size, signal)) {
		const line = bytes.toString("utf8").trim();
		if (!line) continue;
		// Let V8 validate the whole record, including escaped strings. No body or
		// tree preview escapes this iteration; the index retains only references.
		const entry: unknown = JSON.parse(line);
		if (!isObject(entry)) throw new UnsupportedHistory();
		const { type, id, parentId, timestamp } = entry;
		if (typeof type !== "string" || typeof id !== "string" || !id || id.length > MAX_ID_UNITS || typeof timestamp !== "string") {
			throw new UnsupportedHistory();
		}
		if (!header) {
			if (type !== "session" || entry.version !== INDEXED_SESSION_VERSION) throw new UnsupportedHistory();
			header = true;
			continue;
		}
		if (parentId !== null && typeof parentId !== "string") throw new UnsupportedHistory();
		const parent = parentId === null ? null : index.get(parentId);
		if (parent === undefined || index.has(id) || index.size >= MAX_RECORDS) throw new UnsupportedHistory();
		const kind = recordKind(type, entry.message);
		leaf = kind ? { parent, offset, length: bytes.length, kind } : parent;
		index.set(id, leaf);
	}
	if (!header) throw new UnsupportedHistory();

	const branch: RecordRef[] = [];
	for (let ref = leaf; ref; ref = ref.parent) branch.push(ref);
	return branch.reverse();
}

/** Project only selected offsets. Reuse read-ahead for adjacent branch records. */
async function readBranch(file: FileHandle, branch: RecordRef[], size: number, signal?: AbortSignal): Promise<QueryHistory> {
	let buffer = Buffer.allocUnsafe(BLOCK_BYTES);
	let bufferStart = -1;
	let bytesRead = 0;
	let messageCount = 0;
	const messages: HistoryMessage[] = [];
	for (const ref of branch) {
		signal?.throwIfAborted();
		if (ref.kind !== "context") messageCount++;
		if (ref.kind === "toolResult") continue;
		const { offset, length } = ref;
		if (offset < bufferStart || offset + length > bufferStart + bytesRead) {
			if (length > buffer.length) buffer = Buffer.allocUnsafe(length);
			bufferStart = offset;
			bytesRead = 0;
			while (bytesRead < length) {
				const position = offset + bytesRead;
				const count = Math.min(BLOCK_BYTES, buffer.length - bytesRead, size - position);
				const read = await file.read(buffer, bytesRead, count, position);
				signal?.throwIfAborted();
				if (!read.bytesRead) throw new UnsupportedHistory();
				bytesRead += read.bytesRead;
			}
		}
		const start = offset - bufferStart;
		const entry: FileEntry = JSON.parse(buffer.toString("utf8", start, start + length).trim());
		if (entry.type !== "session") messages.push(...sessionEntryToContextMessages(entry));
	}
	return { messages, messageCount };
}

async function tryIndexedHistory(path: string, signal?: AbortSignal): Promise<QueryHistory | undefined> {
	if (process.platform !== "linux" || CURRENT_SESSION_VERSION !== INDEXED_SESSION_VERSION) return undefined;
	const info = await stat(path);
	signal?.throwIfAborted();
	if (!info.isFile() || info.size < INDEX_THRESHOLD) return undefined;
	const file = await open(path, "r");
	try {
		const before = await file.stat({ bigint: true });
		const size = Number(before.size);
		if (!before.isFile() || !Number.isSafeInteger(size) || size < INDEX_THRESHOLD) return undefined;
		const branch = await indexBranch(file, size, signal);
		const history = await readBranch(file, branch, size, signal);
		const after = await stat(path, { bigint: true });
		signal?.throwIfAborted();
		// An append, truncation, or replacement invalidates the offsets as a unit.
		if (before.dev !== after.dev || before.ino !== after.ino || before.size !== after.size ||
			before.mtimeNs !== after.mtimeNs || before.ctimeNs !== after.ctimeNs) return undefined;
		return history;
	} catch (error) {
		signal?.throwIfAborted();
		if (error instanceof UnsupportedHistory || error instanceof SyntaxError) return undefined;
		throw error;
	} finally {
		await file.close();
	}
}

export async function loadQueryHistory(path: string, cwd: string, signal?: AbortSignal): Promise<() => QueryHistory> {
	signal?.throwIfAborted();
	const indexed = await tryIndexedHistory(path, signal);
	if (indexed) return () => indexed;
	const entries: FileEntry[] = [];
	for await (const line of readSessionLines(path, signal)) entries.push(...parseSessionEntries(line));
	signal?.throwIfAborted();
	const manager = SessionManager.inMemory(cwd, undefined, entries);
	// The SDK walks parents without a cycle guard. Reject corrupt cycles instead
	// of letting a read-only compatibility fallback block cancellation forever.
	const visited = new Set<string>();
	for (let id = manager.getLeafId(); id;) {
		if (visited.has(id)) throw new Error("Session history contains a parent cycle.");
		visited.add(id);
		id = manager.getEntryMetadata(id)?.parentId ?? null;
	}
	// Keep legacy projection after the load boundary, as in the original query.
	return () => {
		const branch = manager.getBranch();
		return {
			messages: branch.flatMap(sessionEntryToContextMessages),
			messageCount: branch.filter(entry => entry.type === "message").length,
		};
	};
}
