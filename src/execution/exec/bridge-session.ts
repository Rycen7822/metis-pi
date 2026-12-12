import { StringDecoder } from "node:string_decoder";
import { getCodexShellArgs } from "../runtime-shell.ts";
import type { NativeOutputView } from "./native-output.ts";
import {
	chunkToBytes,
	createExecBridgeClient,
	type BridgeArchiveResponse,
	type BridgeReadResponse,
} from "./bridge-client.ts";

const EXIT_OUTPUT_GRACE_MS = 100;

export interface BridgeExecInput {
	executionCommand: string;
	executionEnv: NodeJS.ProcessEnv;
	tty?: boolean | undefined;
	login?: boolean | undefined;
	sanitizePipe?: boolean | undefined;
	archivePath?: string | undefined;
	archiveThresholdBytes?: number | undefined;
	delivery?: { directory: string; max_chars: number } | undefined;
}

export interface BridgeOutputMeta {
	sanitized: boolean;
	nativeArchive: boolean;
}

/** A process handle; delivery, waits, retention and public IDs belong to its manager. */
export interface BridgeExecProcess {
	readonly started: boolean;
	readonly exitCode: number | undefined;
	readonly terminating: boolean;
	readonly outputError: string | undefined;
	readonly usesNativeArchive: boolean;
	readonly cachedArchive: BridgeArchiveResponse | undefined;
	poll(waitMs?: number): Promise<void>;
	waitForStartup(signal?: AbortSignal): Promise<void>;
	write(chars: string): Promise<void>;
	terminate(signal?: AbortSignal): Promise<void>;
	preserveArchive(incompleteReason?: string): Promise<BridgeArchiveResponse | undefined>;
	finalizeArchive(action: "preserve" | "close", incompleteReason?: string): Promise<BridgeArchiveResponse | undefined>;
}

export interface BridgeSessionHooks {
	isOwned(): boolean;
	onOutput(text: string, meta?: BridgeOutputMeta): void;
	onDelivery?(view: NativeOutputView): void;
	onExit(): void;
}

export interface BridgeSessionRuntime {
	create(args: {
		processId: string;
		input: BridgeExecInput;
		workdir: string;
		shell: string;
		signal?: AbortSignal | undefined;
		hooks: BridgeSessionHooks;
	}): BridgeExecProcess;
	shutdown(): Promise<void>;
}

export function createBridgeSessionRuntime(binaryPath?: () => string | undefined): BridgeSessionRuntime {
	const bridge = createExecBridgeClient(binaryPath);
	let backgroundQueue = Promise.resolve();

	function create(args: Parameters<BridgeSessionRuntime["create"]>[0]): BridgeExecProcess {
		const { processId, input, workdir, shell, signal, hooks } = args;
		let startup: Promise<void>;
		let started = false;
		let exitCode: number | undefined;
		let terminating = false;
		let lastSeq = 0;
		let deliveryEnd = 0;
		let postExitIdleSince: number | undefined;
		let observedExitCode: number | null | undefined;
		let outputDecodersFlushed = false;
		let outputFailure: string | undefined;
		let usesNativeArchive = false;
		let usesNativeUtf8 = false;
		let finalizeArchivePromise: Promise<BridgeArchiveResponse | undefined> | undefined;
		let cachedArchive: BridgeArchiveResponse | undefined;
		const outputDecoders = {
			stdout: new StringDecoder("utf8"),
			stderr: new StringDecoder("utf8"),
			pty: new StringDecoder("utf8"),
		};
		let pollQueue = Promise.resolve();

		function setExitCode(code: number | null | undefined, signal?: string | null): void {
			if (exitCode !== undefined) return;
			if (terminating) {
				exitCode = code != null && code > 0 ? code : signal ? 128 + signalNumber(signal) : 137;
				return;
			}
			exitCode = code ?? (signal ? 128 + signalNumber(signal) : 1);
		}

		async function readAndCommit(waitMs: number): Promise<void> {
			if (!hooks.isOwned() || exitCode !== undefined) return;
			const response = await bridge.request<BridgeReadResponse>({
				op: "read",
				process_id: processId,
				after_seq: lastSeq,
				wait_ms: waitMs,
			});
			if (!hooks.isOwned()) return;
			const sanitized = response.sanitized === true;
			const nativeArchive = response.nativeArchive === true;
			if (nativeArchive) usesNativeArchive = true;
			if (sanitized || nativeArchive) usesNativeUtf8 = true;
			if (response.archive && (response.archive.path || response.archive.error || !cachedArchive?.path)) {
				cachedArchive = response.archive;
			}
			const meta: BridgeOutputMeta = { sanitized, nativeArchive };
			// Older bridges reported a segmented display failure here too. It cannot lose raw bytes.
			if (response.failure && !response.delivery) {
				outputFailure ??= response.failure;
				hooks.onOutput("", meta);
			}
			let receivedOutput = false;
			if (response.delivery) {
				receivedOutput = response.delivery.endOffset > deliveryEnd;
				if (receivedOutput) hooks.onDelivery?.(response.delivery);
				deliveryEnd = response.delivery.endOffset;
			}
			for (const chunk of response.chunks ?? []) {
				if (chunk.seq <= lastSeq) continue;
				const bytes = chunkToBytes(chunk.chunk);
				const text = usesNativeUtf8 ? bytes.toString("utf8") : outputDecoders[chunk.stream].write(bytes);
				lastSeq = chunk.seq;
				hooks.onOutput(text, meta);
				receivedOutput = true;
			}
			lastSeq = Math.max(lastSeq, response.nextSeq - 1);
			if (response.exited) {
				observedExitCode = response.exitCode;
				if (postExitIdleSince === undefined || receivedOutput) postExitIdleSince = Date.now();
			}
			const postExitIdle = postExitIdleSince !== undefined
				&& Date.now() - postExitIdleSince >= EXIT_OUTPUT_GRACE_MS;
			if (response.closed && !outputDecodersFlushed) {
				outputDecodersFlushed = true;
				if (!usesNativeUtf8) {
					for (const decoder of Object.values(outputDecoders)) hooks.onOutput(decoder.end(), meta);
				}
			}
			if (response.closed || postExitIdle) {
				// Descendants can keep pipes open after the main process exits. The host's
				// idle cutoff stops waiting without treating their unfinished bytes as EOF.
				setExitCode(response.exitCode ?? observedExitCode);
				hooks.onExit();
			}
		}

		function poll(waitMs = 0): Promise<void> {
			// Capture the cursor inside this process's queue, after the preceding commit.
			const pending = pollQueue.then(() => readAndCommit(waitMs));
			pollQueue = pending.catch(() => {});
			return pending;
		}

		function fail(error: unknown): void {
			exitCode = 1;
			if (!hooks.isOwned()) return;
			hooks.onOutput(`${error instanceof Error ? error.message : String(error)}\n`);
			hooks.onExit();
		}

		async function pollLoop(): Promise<void> {
			while (hooks.isOwned() && exitCode === undefined) {
				try {
					// The helper reads requests serially: leave room for foreground operations
					// instead of filling its input with one long background wait per process.
					const pending = backgroundQueue.then(() => poll(250));
					backgroundQueue = pending.catch(() => {});
					await pending;
				} catch (error) {
					fail(error);
					return;
				}
			}
		}

		// Return the handle before startup can notify the manager that publishes it.
		startup = Promise.resolve().then(async () => {
			if (signal?.aborted) {
				terminating = true;
				return;
			}
			try {
				const shellArgs = getCodexShellArgs(shell, input.executionCommand, input.login ?? false, Boolean(input.tty));
				await bridge.request({
					op: "exec",
					process_id: processId,
					argv: [shell, ...shellArgs],
					cwd: workdir,
					env: input.executionEnv,
					tty: Boolean(input.tty),
					pipe_stdin: Boolean(input.tty),
					arg0: null,
					...(input.sanitizePipe ? { sanitize_pipe: true } : {}),
					...(input.archivePath ? { archive_path: input.archivePath } : {}),
					...(input.delivery ? { delivery: input.delivery } : {}),
					...(input.archiveThresholdBytes !== undefined
						? { archive_threshold_bytes: input.archiveThresholdBytes }
						: {}),
				});
				started = true;
				if (signal?.aborted) {
					terminating = true;
					await bridge.request({ op: "terminate", process_id: processId });
				}
				void pollLoop();
			} catch (error) {
				fail(error);
			}
		});

		async function waitForStartup(signal?: AbortSignal): Promise<void> {
			if (!signal) return startup;
			if (signal.aborted) throw new Error("Command aborted");
			let removeAbortListener = () => {};
			const aborted = new Promise<never>((_, reject) => {
				const onAbort = () => reject(new Error("Command aborted"));
				signal.addEventListener("abort", onAbort, { once: true });
				removeAbortListener = () => signal.removeEventListener("abort", onAbort);
			});
			try {
				await Promise.race([startup, aborted]);
			} finally {
				removeAbortListener();
			}
		}

		async function requestArchive(action: "preserve_open" | "preserve" | "close", incompleteReason?: string) {
			const receipt = await bridge.request<BridgeArchiveResponse>({
				op: "archive", process_id: processId, action,
				...(incompleteReason ? { incomplete_reason: incompleteReason } : {}),
			});
			if (receipt.path || receipt.error) {
				cachedArchive = receipt;
				return receipt;
			}
			if (action === "preserve_open") return cachedArchive ?? receipt;
			if (!cachedArchive?.path) return receipt;
			return incompleteReason && !cachedArchive.error
				? { ...cachedArchive, complete: false, error: incompleteReason }
				: cachedArchive;
		}

		return {
			get started() { return started; },
			get exitCode() { return exitCode; },
			get terminating() { return terminating; },
			get outputError() {
				return outputFailure ?? (started && exitCode !== undefined && !outputDecodersFlushed
					? "Output capture ended before all output streams closed; later output may be omitted."
					: undefined);
			},
			get usesNativeArchive() { return usesNativeArchive; },
			get cachedArchive() { return cachedArchive; },
			poll,
			waitForStartup,
			write: async (chars) => {
				await startup;
				const { status } = await bridge.request<{ status: string }>({
					op: "write", process_id: processId, chunk: Array.from(Buffer.from(chars, "utf8")),
				});
				if (status !== "accepted") throw new Error(`Process stdin write not accepted: ${status}`);
			},
			terminate: async (terminateSignal?: AbortSignal) => {
				terminating = true;
				await waitForStartup(terminateSignal);
				if (started && exitCode === undefined) await bridge.request({ op: "terminate", process_id: processId });
			},
			preserveArchive: async reason => usesNativeArchive ? requestArchive("preserve_open", reason) : undefined,
			finalizeArchive: async (action, reason) => {
				if (!usesNativeArchive) return undefined;
				if (!finalizeArchivePromise) {
					const pending = requestArchive(action, reason).catch((error) => {
						if (finalizeArchivePromise === pending) finalizeArchivePromise = undefined;
						throw error;
					});
					finalizeArchivePromise = pending;
				}
				return finalizeArchivePromise;
			},
		};
	}

	return { create, shutdown: () => bridge.shutdown() };
}

function signalNumber(signal: string): number {
	if (signal === "SIGTERM") return 15;
	if (signal === "SIGKILL") return 9;
	if (signal === "SIGINT") return 2;
	const numericSignal = /^SIG(\d+)$/.exec(signal)?.[1];
	return numericSignal ? Number.parseInt(numericSignal, 10) : 1;
}
