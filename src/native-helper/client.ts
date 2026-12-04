import { spawn, spawnSync, type ChildProcessByStdio } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, statSync } from "node:fs";
import { createConnection, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { Readable, Writable } from "node:stream";
import { fileURLToPath } from "node:url";

type HelperChildProcess = ChildProcessByStdio<Writable, Readable, null>;

const MAX_STDOUT_LINE_BYTES = 32 * 1024 * 1024;
const SHUTDOWN_KILL_GRACE_MS = 1_000;
const DEFAULT_SHARED_IDLE_TIMEOUT_MS = 60_000;
const DAEMON_READY_TIMEOUT_MS = 5_000;

interface Refable {
	ref?: () => void;
	unref?: () => void;
}

interface PendingRequest {
	resolve: (value: unknown) => void;
	reject: (error: Error) => void;
	cleanup: () => void;
}

interface RpcEnvelope {
	id?: unknown;
	ok?: unknown;
	result?: unknown;
	error?: unknown;
	code?: unknown;
}

export class NativeHelperRpcError extends Error {
	readonly code?: string;
	constructor(message: string, code?: string) {
		super(message);
		this.name = "NativeHelperRpcError";
		if (code !== undefined) this.code = code;
	}
}

export interface NativeHelperClientOptions {
	binaryPath?: string | undefined;
	args?: readonly string[] | undefined;
	idleTimeoutMs?: number | undefined;
	ipcEndpoint?: string | undefined;
	daemonIdleMs?: number | undefined;
	onExit?: (() => void) | undefined;
}

export type SyncJsonResult<T> =
	| { readonly ok: true; readonly value: T }
	| { readonly ok: false; readonly error: unknown };

export interface SyncJsonOptions {
	binaryPath?: string | undefined;
	timeoutMs?: number | undefined;
	maxBuffer?: number | undefined;
}

/** Replaces unpaired UTF-16 surrogates with U+FFFD so Rust JSON decoding matches UTF-8 / tiktoken. */
export function toWellFormedUtf8(text: string): string {
	const native = (String.prototype as unknown as { toWellFormed?: (this: string) => string }).toWellFormed;
	return typeof native === "function" ? native.call(text) : Buffer.from(text, "utf8").toString("utf8");
}

/** Resolves `metis_helper` via `METIS_HELPER_BIN` or the bundled asset location. */
export function resolveHelperBinary(
	target: { platform?: NodeJS.Platform | undefined; arch?: string | undefined } = {},
): string | undefined {
	const envPath = process.env["METIS_HELPER_BIN"];
	if (envPath !== undefined) {
		const trimmed = envPath.trim();
		return trimmed.length > 0 && existsSync(trimmed) ? trimmed : undefined;
	}
	const platform = target.platform ?? process.platform;
	const arch = target.arch ?? process.arch;
	const exe = platform === "win32" ? "metis_helper.exe" : "metis_helper";
	const bundled = fileURLToPath(
		new URL(`../../assets/native-tools/helper/${platform}-${arch}/${exe}`, import.meta.url),
	);
	return existsSync(bundled) ? bundled : undefined;
}

/** Computes a per-user, version-hash-isolated IPC endpoint for the shared `metis_helper` daemon. */
export function resolveSharedHelperEndpoint(binaryPath: string): string {
	let versionTag = binaryPath;
	try {
		const st = statSync(binaryPath);
		versionTag = `${binaryPath}:${st.size}:${Math.trunc(st.mtimeMs)}`;
	} catch {
		// Fall back to path-only identity if stat fails.
	}
	const hash = createHash("sha256").update(versionTag).digest("hex").slice(0, 12);
	if (process.platform === "win32") {
		const user = process.env["USERNAME"] || process.env["USER"] || "user";
		const userHash = createHash("sha256").update(user).digest("hex").slice(0, 8);
		return `\\\\.\\pipe\\metis-pi-helper-${userHash}-${hash}`;
	}
	const runtimeDir = process.env["XDG_RUNTIME_DIR"];
	const baseDir = runtimeDir
		? join(runtimeDir, "metis-pi")
		: join(tmpdir(), `metis-pi-${typeof process.getuid === "function" ? process.getuid() : "user"}`);
	return join(baseDir, `helper-${hash}.sock`);
}

/** Runs a fast one-shot `metis_helper` CLI subcommand and parses its JSON stdout. */
export function execHelperSyncJson<T>(
	args: readonly string[],
	stdinText: string,
	options: SyncJsonOptions = {},
): SyncJsonResult<T> {
	const binary = options.binaryPath ?? resolveHelperBinary();
	if (!binary) {
		return { ok: false, error: new Error("metis_helper binary is not available") };
	}
	const result = spawnSync(binary, [...args], {
		input: stdinText,
		encoding: "utf8",
		windowsHide: true,
		stdio: ["pipe", "pipe", "ignore"],
		timeout: options.timeoutMs ?? 5_000,
		maxBuffer: options.maxBuffer ?? 4 * 1024 * 1024,
		killSignal: "SIGKILL",
	});
	if (result.error || result.status !== 0) {
		return {
			ok: false,
			error: result.error ?? new Error(`metis_helper exited with status ${String(result.status)}`),
		};
	}
	try {
		return { ok: true, value: JSON.parse(result.stdout) as T };
	} catch (error) {
		return { ok: false, error };
	}
}

function refChild(child: HelperChildProcess): void {
	child.ref();
	(child.stdin as unknown as Refable).ref?.();
	(child.stdout as unknown as Refable).ref?.();
}

function unrefChild(child: HelperChildProcess): void {
	child.unref();
	(child.stdin as unknown as Refable).unref?.();
	(child.stdout as unknown as Refable).unref?.();
}

function connectSocketOnce(endpoint: string): Promise<Socket> {
	return new Promise<Socket>((resolve, reject) => {
		const socket = createConnection(endpoint);
		const onConnect = () => {
			socket.off("error", onError);
			resolve(socket);
		};
		const onError = (err: Error) => {
			socket.off("connect", onConnect);
			socket.destroy();
			reject(err);
		};
		socket.once("connect", onConnect);
		socket.once("error", onError);
	});
}

function spawnDetachedIpcDaemon(binary: string, endpoint: string, idleMs: number): Promise<void> {
	return new Promise<void>((resolve, reject) => {
		let settled = false;
		const finish = (err?: Error) => {
			if (settled) return;
			settled = true;
			clearTimeout(timer);
			if (err) reject(err);
			else resolve();
		};
		const daemon = spawn(
			binary,
			["--serve-ipc", endpoint, "--idle-ms", String(idleMs), "--notify-ready"],
			{
				detached: true,
				stdio: ["ignore", "pipe", "ignore"],
				windowsHide: true,
			},
		);
		const timer = setTimeout(() => {
			daemon.stdout?.destroy();
			daemon.unref();
			finish(new Error("Timed out waiting for metis_helper IPC daemon startup"));
		}, DAEMON_READY_TIMEOUT_MS);
		(timer as unknown as Refable).unref?.();

		daemon.once("error", (err) => {
			daemon.stdout?.destroy();
			finish(err);
		});
		let buf = "";
		daemon.stdout.setEncoding("utf8");
		daemon.stdout.on("data", (chunk: string) => {
			buf += chunk;
			if (buf.includes("READY")) {
				daemon.stdout.destroy();
				daemon.unref();
				finish();
			}
		});
		daemon.stdout.once("end", () => {
			daemon.unref();
			finish();
		});
		daemon.once("exit", () => {
			daemon.stdout?.destroy();
			finish();
		});
	});
}

/** Lazy-spawning, id-multiplexed NDJSON stdio or same-user IPC client for `metis_helper`. */
export class NativeHelperClient {
	private readonly configuredBinaryPath: string | undefined;
	private readonly args: readonly string[];
	private readonly idleTimeoutMs: number;
	private readonly ipcEndpoint: string | undefined;
	private readonly daemonIdleMs: number;
	private readonly onExitCallback: (() => void) | undefined;
	private readonly exitListeners = new Set<() => void>();
	private readonly retireListeners = new Set<() => void>();
	private child: HelperChildProcess | undefined;
	private exitPromise: Promise<void> | undefined;
	private socket: Socket | undefined;
	private socketConnectPromise: Promise<Socket> | undefined;
	private ipcDisabled = false;
	private transportGeneration = 0;
	private stdoutBuffer = "";
	private nextId = 0;
	private readonly pending = new Map<number, PendingRequest>();
	private idleTimer: ReturnType<typeof setTimeout> | undefined;

	constructor(options: NativeHelperClientOptions = {}) {
		this.configuredBinaryPath = options.binaryPath;
		this.args = options.args ?? [];
		this.idleTimeoutMs = options.idleTimeoutMs ?? 0;
		this.ipcEndpoint = options.ipcEndpoint;
		this.daemonIdleMs = options.daemonIdleMs ?? Math.max(this.idleTimeoutMs, DEFAULT_SHARED_IDLE_TIMEOUT_MS);
		this.onExitCallback = options.onExit;
	}

	get isRunning(): boolean {
		if (this.socket && !this.socket.destroyed) return true;
		return (
			this.child !== undefined &&
			this.child.exitCode === null &&
			this.child.signalCode === null
		);
	}

	get pid(): number | undefined {
		return this.child && this.child.exitCode === null && this.child.signalCode === null
			? this.child.pid
			: undefined;
	}

	get pendingCount(): number {
		return this.pending.size;
	}

	onExit(listener: () => void): () => void {
		this.exitListeners.add(listener);
		return () => {
			this.exitListeners.delete(listener);
		};
	}

	onRetire(listener: () => void): () => void {
		this.retireListeners.add(listener);
		return () => {
			this.retireListeners.delete(listener);
		};
	}

	ref(): void {
		if (this.socket && !this.socket.destroyed) this.socket.ref();
		if (this.child) refChild(this.child);
	}

	unref(): void {
		if (this.socket && !this.socket.destroyed) this.socket.unref();
		if (this.child) unrefChild(this.child);
	}

	request<T>(op: string, params: Record<string, unknown> = {}, signal?: AbortSignal): Promise<T> {
		if (signal?.aborted) {
			return Promise.reject(
				signal.reason instanceof Error
					? signal.reason
					: new DOMException("The operation was aborted.", "AbortError"),
			);
		}
		this.cancelIdleTimer();
		const id = ++this.nextId;
		let line: string;
		try {
			line = JSON.stringify({ id, op, ...params }) + "\n";
		} catch (error) {
			this.maybeScheduleIdle();
			return Promise.reject(error instanceof Error ? error : new Error(String(error)));
		}

		if (this.ipcEndpoint && !this.ipcDisabled && !this.child) {
			return this.requestOverIpc<T>(id, line, signal);
		}
		return this.requestOverChild<T>(id, line, signal);
	}

	private requestOverIpc<T>(id: number, line: string, signal?: AbortSignal): Promise<T> {
		return new Promise<T>((resolve, reject) => {
			const onAbort = () => {
				const entry = this.pending.get(id);
				if (!entry) return;
				this.pending.delete(id);
				entry.cleanup();
				const reason = signal?.reason;
				reject(
					reason instanceof Error
						? reason
						: new DOMException("The operation was aborted.", "AbortError"),
				);
				this.maybeScheduleIdle();
			};
			const cleanup = () => {
				signal?.removeEventListener("abort", onAbort);
			};
			signal?.addEventListener("abort", onAbort, { once: true });
			this.pending.set(id, {
				resolve: (value) => resolve(value as T),
				reject,
				cleanup,
			});

			const gen = this.transportGeneration;
			void this.ensureSocket()
				.then((socket) => {
					const entry = this.pending.get(id);
					if (!entry || gen !== this.transportGeneration) return;
					if (socket.destroyed || !socket.writable) {
						throw new Error("metis_helper IPC socket is not writable");
					}
					socket.ref();
					socket.write(line, (writeError) => {
						if (!writeError) return;
						const current = this.pending.get(id);
						if (!current) return;
						this.pending.delete(id);
						current.cleanup();
						current.reject(writeError);
						this.maybeScheduleIdle();
					});
				})
				.catch(() => {
					const entry = this.pending.get(id);
					if (!entry) return;
					if (gen !== this.transportGeneration) return;
					// Fall back transparently to local stdio child if IPC cannot connect.
					this.ipcDisabled = true;
					this.pending.delete(id);
					entry.cleanup();
					this.requestOverChild<T>(id, line, signal).then(resolve, reject);
				});
		});
	}

	private requestOverChild<T>(id: number, line: string, signal?: AbortSignal): Promise<T> {
		let child: HelperChildProcess;
		try {
			child = this.ensureChild();
		} catch (error) {
			return Promise.reject(error instanceof Error ? error : new Error(String(error)));
		}

		refChild(child);
		return new Promise<T>((resolve, reject) => {
			const onAbort = () => {
				const entry = this.pending.get(id);
				if (!entry) return;
				this.pending.delete(id);
				entry.cleanup();
				const reason = signal?.reason;
				reject(
					reason instanceof Error
						? reason
						: new DOMException("The operation was aborted.", "AbortError"),
				);
				this.maybeScheduleIdle();
			};
			const cleanup = () => {
				signal?.removeEventListener("abort", onAbort);
			};
			signal?.addEventListener("abort", onAbort, { once: true });
			this.pending.set(id, {
				resolve: (value) => resolve(value as T),
				reject,
				cleanup,
			});
			try {
				if (!child.stdin.writable) {
					throw new Error("metis_helper stdin is not writable");
				}
				child.stdin.write(line, (writeError) => {
					if (!writeError) return;
					const entry = this.pending.get(id);
					if (!entry) return;
					this.pending.delete(id);
					entry.cleanup();
					entry.reject(writeError);
					this.maybeScheduleIdle();
				});
			} catch (error) {
				this.pending.delete(id);
				cleanup();
				this.maybeScheduleIdle();
				reject(error instanceof Error ? error : new Error(String(error)));
			}
		});
	}

	retire(): Promise<void> {
		this.cancelIdleTimer();
		this.transportGeneration++;
		const currentSocket = this.socket;
		this.socket = undefined;
		this.socketConnectPromise = undefined;
		const current = this.child;
		const exit = this.exitPromise;
		this.child = undefined;
		this.exitPromise = undefined;
		this.stdoutBuffer = "";
		this.rejectAllPending(new Error("metis_helper retired"));
		for (const listener of [...this.retireListeners]) listener();

		if (currentSocket) {
			try {
				currentSocket.destroy();
			} catch {
				// Ignore socket destroy errors.
			}
		}

		if (!current || !exit) {
			return Promise.resolve();
		}

		current.ref();
		(current.stdin as unknown as Refable).unref?.();
		(current.stdout as unknown as Refable).unref?.();
		try {
			if (current.stdin.writable) {
				current.stdin.write('{"id":0,"op":"shutdown"}\n');
				current.stdin.end();
			} else {
				current.stdin.destroy();
			}
		} catch {
			// Ignore broken pipe while shutting down.
		}

		if (current.exitCode === null && current.signalCode === null) {
			const killTimer = setTimeout(() => {
				if (current.exitCode === null && current.signalCode === null) {
					try {
						current.kill("SIGKILL");
					} catch {
						// Process already exited.
					}
				}
			}, SHUTDOWN_KILL_GRACE_MS);
			(killTimer as unknown as Refable).unref?.();
			return exit.finally(() => {
				clearTimeout(killTimer);
			});
		}

		return exit;
	}

	dispose(): Promise<void> {
		return this.retire();
	}

	private async ensureSocket(): Promise<Socket> {
		if (this.socket && !this.socket.destroyed) return this.socket;
		if (this.socketConnectPromise) return this.socketConnectPromise;
		const endpoint = this.ipcEndpoint;
		if (!endpoint) throw new Error("IPC endpoint is not configured");
		const binary = this.configuredBinaryPath ?? resolveHelperBinary();
		if (!binary) throw new Error("metis_helper binary is not available");

		const gen = this.transportGeneration;
		const connectPromise = (async () => {
			let socket: Socket;
			try {
				socket = await connectSocketOnce(endpoint);
			} catch {
				await spawnDetachedIpcDaemon(binary, endpoint, this.daemonIdleMs);
				socket = await connectSocketOnce(endpoint);
			}
			if (gen !== this.transportGeneration) {
				socket.destroy();
				throw new Error("metis_helper retired during connect");
			}
			this.attachSocket(socket);
			return socket;
		})();

		this.socketConnectPromise = connectPromise;
		try {
			return await connectPromise;
		} finally {
			if (this.socketConnectPromise === connectPromise) {
				this.socketConnectPromise = undefined;
			}
		}
	}

	private attachSocket(socket: Socket): void {
		this.socket = socket;
		this.stdoutBuffer = "";
		socket.setEncoding("utf8");
		socket.on("data", (chunk: string) => {
			if (this.socket !== socket) return;
			this.handleChunk(chunk, () => {
				this.handleSocketTermination(socket, new Error("metis_helper response exceeded buffer cap"));
				socket.destroy();
			});
		});
		socket.on("error", (error) => {
			this.handleSocketTermination(socket, error);
		});
		socket.on("close", () => {
			this.handleSocketTermination(socket, new Error("metis_helper IPC socket closed"));
		});
	}

	private handleSocketTermination(socket: Socket, error: Error): void {
		if (this.socket !== socket) return;
		this.cancelIdleTimer();
		this.socket = undefined;
		this.stdoutBuffer = "";
		this.rejectAllPending(error);
		this.onExitCallback?.();
		for (const listener of [...this.exitListeners]) listener();
	}

	private ensureChild(): HelperChildProcess {
		if (this.child && this.child.exitCode === null && this.child.signalCode === null) {
			return this.child;
		}
		const binary = this.configuredBinaryPath ?? resolveHelperBinary();
		if (!binary) {
			throw new Error("metis_helper binary is not available");
		}
		const current = spawn(binary, this.args, {
			stdio: ["pipe", "pipe", "ignore"],
			windowsHide: true,
		});
		let settled = false;
		let resolveExit!: () => void;
		const exitPromise = new Promise<void>((resolve) => {
			resolveExit = () => {
				if (settled) return;
				settled = true;
				resolve();
			};
		});

		this.child = current;
		this.exitPromise = exitPromise;
		this.stdoutBuffer = "";

		current.stdin.on("error", () => {
			// Handled via write callback or child exit/error.
		});

		current.stdout.setEncoding("utf8");
		current.stdout.on("data", (chunk: string) => {
			if (this.child !== current) return;
			this.handleChunk(chunk, () => {
				this.handleUnexpectedTermination(current, new Error("metis_helper response exceeded buffer cap"));
				try {
					current.kill("SIGKILL");
				} catch {
					// Ignore.
				}
			});
		});

		current.on("error", (error) => {
			resolveExit();
			this.handleUnexpectedTermination(current, error);
		});

		current.on("exit", (code, signal) => {
			resolveExit();
			this.handleUnexpectedTermination(
				current,
				new Error(`metis_helper exited (code=${String(code)}, signal=${String(signal)})`),
			);
		});

		return current;
	}

	private handleChunk(chunk: string, onOverflow: () => void): void {
		this.stdoutBuffer += chunk;
		if (this.stdoutBuffer.length > MAX_STDOUT_LINE_BYTES) {
			onOverflow();
			return;
		}
		let newline = this.stdoutBuffer.indexOf("\n");
		while (newline !== -1) {
			const line = this.stdoutBuffer.slice(0, newline).trim();
			this.stdoutBuffer = this.stdoutBuffer.slice(newline + 1);
			if (line.length > 0) {
				this.handleResponseLine(line);
			}
			newline = this.stdoutBuffer.indexOf("\n");
		}
	}

	private handleResponseLine(line: string): void {
		let parsed: RpcEnvelope;
		try {
			parsed = JSON.parse(line) as RpcEnvelope;
		} catch {
			return;
		}
		if (typeof parsed.id !== "number") return;
		const entry = this.pending.get(parsed.id);
		if (!entry) return;
		this.pending.delete(parsed.id);
		entry.cleanup();
		if (parsed.ok === true) {
			entry.resolve(parsed.result);
		} else {
			const message = typeof parsed.error === "string" ? parsed.error : "metis_helper request failed";
			const code = typeof parsed.code === "string" ? parsed.code : undefined;
			entry.reject(new NativeHelperRpcError(message, code));
		}
		this.maybeScheduleIdle();
	}

	private handleUnexpectedTermination(current: HelperChildProcess, error: Error): void {
		if (this.child !== current) return;
		this.cancelIdleTimer();
		this.child = undefined;
		this.exitPromise = undefined;
		this.stdoutBuffer = "";
		this.rejectAllPending(error);
		this.onExitCallback?.();
		for (const listener of [...this.exitListeners]) listener();
	}

	private rejectAllPending(error: Error): void {
		if (this.pending.size === 0) return;
		const entries = [...this.pending.values()];
		this.pending.clear();
		for (const entry of entries) {
			entry.cleanup();
			entry.reject(error);
		}
	}

	private cancelIdleTimer(): void {
		if (this.idleTimer !== undefined) {
			clearTimeout(this.idleTimer);
			this.idleTimer = undefined;
		}
	}

	private maybeScheduleIdle(): void {
		if (this.pending.size > 0) return;
		if (this.socket && !this.socket.destroyed) {
			this.socket.unref();
			if (this.idleTimeoutMs <= 0) return;
			this.cancelIdleTimer();
			const targetSocket = this.socket;
			this.idleTimer = setTimeout(() => {
				this.idleTimer = undefined;
				if (this.socket === targetSocket && this.pending.size === 0) {
					void this.retire();
				}
			}, this.idleTimeoutMs);
			(this.idleTimer as unknown as Refable).unref?.();
			return;
		}
		if (!this.child) return;
		unrefChild(this.child);
		if (this.idleTimeoutMs <= 0) return;
		this.cancelIdleTimer();
		const target = this.child;
		this.idleTimer = setTimeout(() => {
			this.idleTimer = undefined;
			if (this.child === target && this.pending.size === 0) {
				void this.retire();
			}
		}, this.idleTimeoutMs);
		(this.idleTimer as unknown as Refable).unref?.();
	}
}

const sharedHelperClients = new Map<string, NativeHelperClient>();

/** Returns one process-wide shared `NativeHelperClient` per binary path, backed by a same-user IPC daemon. */
export function getSharedHelperClient(
	binaryPath?: string,
	idleTimeoutMs = DEFAULT_SHARED_IDLE_TIMEOUT_MS,
): NativeHelperClient | undefined {
	const resolved = binaryPath ?? resolveHelperBinary();
	if (!resolved) return undefined;
	const existing = sharedHelperClients.get(resolved);
	if (existing) return existing;
	const useIpc =
		process.env["METIS_HELPER_NO_DAEMON"] !== "1" &&
		process.env["METIS_HELPER_BIN"] === undefined;
	const client = new NativeHelperClient({
		binaryPath: resolved,
		idleTimeoutMs,
		...(useIpc ? { ipcEndpoint: resolveSharedHelperEndpoint(resolved) } : {}),
	});
	const evict = () => {
		if (sharedHelperClients.get(resolved) === client) {
			sharedHelperClients.delete(resolved);
		}
	};
	client.onRetire(evict);
	client.onExit(evict);
	sharedHelperClients.set(resolved, client);
	return client;
}

/** Retires all process-wide shared `NativeHelperClient` instances (for clean shutdown/tests). */
export async function disposeSharedHelperClients(): Promise<void> {
	const clients = [...sharedHelperClients.values()];
	sharedHelperClients.clear();
	await Promise.allSettled(clients.map((client) => client.retire()));
}
