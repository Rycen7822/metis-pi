#!/usr/bin/env node
/**
 * Standalone release-paired Node headless host CLI entrypoint (`metis-tui-host.mjs`).
 *
 * Resolves the paired `@earendil-works/pi-coding-agent` native-host module strictly from
 * the same release directory first (zero `@earendil-works/pi-tui` loaded), routes all
 * pre-session trust/fork/cwd/resume prompts over IPC fail-closed, and adapts
 * `AgentSessionRuntime` to `NativeHostServer`.
 */
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { type NativeHostCliArgs, parseNativeHostArgs, startNativeHost } from "./launch.ts";
import type {
	HeadlessSessionAdapter,
	HeadlessSessionEvent,
	HostBootstrapContext,
	SessionAppendNotification,
} from "./host-server.ts";
import type { DiagnosticItem, TurnPromptPayload } from "./protocol-types.ts";

interface PiEntryAppendedEvent {
	entry: { id: string; parentId?: string | null; type: string; message?: unknown };
	durability: "memory" | "written" | "synced";
}

interface PiSessionManagerLike {
	getSessionId(): string;
	getLeafId(): string | null;
	getEntryMetadata(id: string): unknown;
	getEntriesMetadata(): unknown[];
	getBranchMetadata(fromId?: string | null): unknown[];
	getRawLineByteLength?(id: string): number | undefined;
	readRawLineSlice?(
		id: string,
		byteOffset: number,
		maxBytes: number,
	): { bytes: Buffer; totalBytes: number; eof: boolean } | undefined;
	getEntryForScan?(id: string): unknown;
	getEntry?(id: string): unknown;
	onEntryAppended?(listener: (event: PiEntryAppendedEvent) => void): () => void;
	appendSessionInfo?(name: string): void;
}

interface PiAgentSessionLike {
	readonly sessionManager: PiSessionManagerLike;
	readonly model?: { provider?: string; id?: string; name?: string };
	readonly isStreaming?: boolean;
	subscribe(listener: (event: Record<string, unknown>) => void): () => void;
	bindExtensions(bindings: { uiContext: unknown; mode: "native-ui"; uiCapabilities?: readonly string[] }): Promise<void>;
	prompt(text: string, options?: { images?: unknown[] }): Promise<void>;
	steer?(text: string): Promise<void>;
	followUp?(text: string): Promise<void>;
	abort(): Promise<void>;
	compact?(customInstructions?: string): Promise<unknown>;
	executeBash?(
		command: string,
		onChunk?: (chunk: string) => void,
		options?: { excludeFromContext?: boolean; signal?: AbortSignal },
	): Promise<unknown>;
	abortBash?(): void;
	setModel?(model: unknown): Promise<void>;
	setThinkingLevel?(level: string): void;
	reload?(): Promise<void>;
}

interface PiRuntimeLike {
	readonly session: PiAgentSessionLike;
	readonly services: {
		settingsManager: { isProjectTrusted?(): boolean };
		modelRuntime?: { getAvailableModels?(): Promise<Array<{ provider: string; id: string; name?: string }>> };
	};
	newSession?(): Promise<{ cancelled: boolean }>;
	dispose(): Promise<void>;
}

interface PiNativeHostModule {
	bootstrapNativeHostRuntime(
		cliArgs: string[],
		options: { cwd?: string; prompter: Record<string, unknown> },
	): Promise<{
		runtime: PiRuntimeLike;
		startupDiagnostics?: Array<{ type: "error" | "warning" | "info"; message: string }>;
	}>;
}

/** Resolve the paired Pi SDK native-host module strictly from the release layout first. */
export function resolvePairedPiNativeHostUrl(baseUrl: string = import.meta.url): string | undefined {
	const candidates = [
		new URL("../@earendil-works/pi-coding-agent/dist/modes/native-host/index.js", baseUrl),
		new URL("../../../node_modules/@earendil-works/pi-coding-agent/dist/modes/native-host/index.js", baseUrl),
	];
	for (const url of candidates) {
		if (existsSync(fileURLToPath(url))) return url.href;
	}
	return undefined;
}

async function loadPiNativeHostModule(): Promise<PiNativeHostModule> {
	const pairedUrl = resolvePairedPiNativeHostUrl(import.meta.url);
	const specifier = pairedUrl ?? "@earendil-works/pi-coding-agent/native-host";
	const mod = (await import(specifier)) as Partial<PiNativeHostModule>;
	if (typeof mod.bootstrapNativeHostRuntime !== "function") {
		throw new Error(`Paired Pi native-host module missing bootstrapNativeHostRuntime: ${specifier}`);
	}
	return mod as PiNativeHostModule;
}

function createBootPrompter(ctx: HostBootstrapContext) {
	return {
		createProjectTrustContext({ cwd }: { cwd: string }) {
			return {
				cwd,
				mode: "native-ui" as const,
				hasUI: true,
				ui: {
					select: async (title: string, options: string[]) => {
						const reply = await ctx.requestBootDecision({
							kind: "trust",
							cwd,
							title,
							blockedKind: "trust",
							options: options.map((label, idx) => ({ id: String(idx), label })),
						});
						if (!reply.accepted || reply.choiceId === undefined) return undefined;
						return options[Number(reply.choiceId)];
					},
					confirm: async (title: string, message: string) => {
						const reply = await ctx.requestBootDecision({
							kind: "trust",
							cwd,
							title,
							message,
							blockedKind: "trust",
							options: [
								{ id: "allow", label: "Allow" },
								{ id: "deny", label: "Deny" },
							],
						});
						return reply.accepted && reply.choiceId === "allow";
					},
					input: async () => undefined,
					notify: (message: string, type?: "info" | "warning" | "error") => {
						ctx.uiContext.notify(message, type ?? "info");
					},
				},
			};
		},
		confirmCrossProjectFork: async (sourceCwd: string, _sourcePath: string, currentCwd: string) => {
			const reply = await ctx.requestBootDecision({
				kind: "fork",
				cwd: currentCwd,
				title: `Fork session from ${sourceCwd}?`,
				options: [
					{ id: "fork", label: "Fork into current directory" },
					{ id: "cancel", label: "Cancel" },
				],
			});
			return reply.accepted && reply.choiceId === "fork";
		},
		resolveMissingSessionCwd: async (issue: { sessionCwd: string; fallbackCwd: string }) => {
			const reply = await ctx.requestBootDecision({
				kind: "missing_cwd",
				cwd: issue.fallbackCwd,
				title: `Session directory missing: ${issue.sessionCwd}`,
				options: [
					{ id: "continue", label: `Continue in ${issue.fallbackCwd}` },
					{ id: "fork", label: `Fork into ${issue.fallbackCwd}` },
					{ id: "cancel", label: "Cancel" },
				],
			});
			if (!reply.accepted) return undefined;
			if (reply.choiceId === "continue" || reply.choiceId === "fork") return reply.choiceId;
			return undefined;
		},
		selectResumeSession: async (cwd: string) => {
			const reply = await ctx.requestBootDecision({
				kind: "resume",
				cwd,
				title: "Resume session",
				options: [],
			});
			return reply.accepted ? reply.choiceId : undefined;
		},
	};
}

function adaptSessionManager(sm: PiSessionManagerLike): HeadlessSessionAdapter["sessionManager"] {
	return {
		getSessionId: () => sm.getSessionId(),
		getLeafId: () => sm.getLeafId(),
		getEntryMetadata: (id) => sm.getEntryMetadata(id) as never,
		getEntriesMetadata: () => sm.getEntriesMetadata() as never,
		getBranchMetadata: (fromId) => sm.getBranchMetadata(fromId) as never,
		getRawLineByteLength: (id) => sm.getRawLineByteLength?.(id),
		readRawLineSlice: (id, off, max) => sm.readRawLineSlice?.(id, off, max),
		getEntryForScan: (id) => sm.getEntryForScan?.(id) as never,
		getEntry: (id) => sm.getEntry?.(id) as never,
		onEntryAppended: sm.onEntryAppended
			? (listener: (info: SessionAppendNotification) => void) =>
					sm.onEntryAppended!((ev) => {
						listener({
							entryId: ev.entry.id,
							parentId: ev.entry.parentId ?? null,
							entryType: ev.entry.type,
							durability: ev.durability,
							message: ev.entry.message,
						});
					})
			: undefined,
	};
}

function adaptRuntimeToAdapter(runtime: PiRuntimeLike, startupDiagnostics: DiagnosticItem[]): HeadlessSessionAdapter {
	const session = runtime.session;
	let currentRunId: string | undefined;

	return {
		sessionManager: adaptSessionManager(session.sessionManager),
		hasModel: Boolean(session.model),
		projectTrusted: Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true),
		diagnostics: startupDiagnostics,
		subscribe(listener: (event: HeadlessSessionEvent) => void) {
			return session.subscribe((ev) => {
				const type = String(ev.type ?? "");
				if (type === "agent_start") {
					currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
					listener({ type: "agent_start", runId: currentRunId });
				} else if (type === "message_update") {
					const ame = ev.assistantMessageEvent as { type?: string; delta?: string; contentIndex?: number } | undefined;
					if (ame && (ame.type === "text_delta" || ame.type === "thinking_delta") && typeof ame.delta === "string") {
						listener({
							type: "message_update",
							runId: currentRunId,
							partId: String(ame.contentIndex ?? 0),
							blockKind: ame.type === "thinking_delta" ? "thinking" : "text",
							delta: ame.delta,
						});
					}
				} else if (type === "tool_execution_start") {
					listener({
						type: "tool_execution_start",
						runId: currentRunId,
						toolCallId: String(ev.toolCallId ?? ""),
						toolName: String(ev.toolName ?? ""),
						args: ev.args,
					});
				} else if (type === "tool_execution_update") {
					listener({
						type: "tool_execution_update",
						runId: currentRunId,
						toolCallId: String(ev.toolCallId ?? ""),
						partialResult: ev.partialResult,
					});
				} else if (type === "tool_execution_end") {
					listener({
						type: "tool_execution_end",
						runId: currentRunId,
						toolCallId: String(ev.toolCallId ?? ""),
						toolName: String(ev.toolName ?? ""),
						isError: Boolean(ev.isError),
						result: ev.result,
					});
				} else if (type === "agent_end") {
					const settledRunId = currentRunId;
					currentRunId = undefined;
					listener({
						type: "agent_settled",
						runId: settledRunId,
						aborted: Boolean(ev.aborted),
						willRetry: Boolean(ev.willRetry),
					});
				}
			});
		},
		async bindExtensions(uiContext, mode) {
			await session.bindExtensions({ uiContext, mode, uiCapabilities: uiContext.capabilities });
		},
		async prompt(req: TurnPromptPayload) {
			if (session.isStreaming && session.followUp) {
				await session.followUp(req.text);
				return { disposition: "queued" };
			}
			const runId = `run-${randomUUID().slice(0, 8)}`;
			currentRunId = runId;
			void session.prompt(req.text).catch(() => {});
			return { disposition: "started", runId };
		},
		async steer(req) {
			await session.steer?.(req.text);
		},
		async followUp(req) {
			await session.followUp?.(req.text);
		},
		async abort() {
			await session.abort();
		},
		async compact(customInstructions) {
			await session.compact?.(customInstructions);
		},
		async runBash(command, excludeFromContext, signal) {
			return session.executeBash?.(command, undefined, { excludeFromContext, signal });
		},
		async abortBash() {
			session.abortBash?.();
		},
		async handleControlOp(type, payload) {
			const data = (payload ?? {}) as Record<string, unknown>;
			if (type === "models.list") {
				const models = (await runtime.services.modelRuntime?.getAvailableModels?.()) ?? [];
				return {
					models: models.map((m) => ({
						provider: m.provider,
						modelId: m.id,
						displayName: m.name ?? m.id,
					})),
				};
			}
			if (type === "model.set" && session.setModel) {
				const models = (await runtime.services.modelRuntime?.getAvailableModels?.()) ?? [];
				const found = models.find((m) => m.provider === data.provider && m.id === data.modelId);
				if (!found) throw new Error(`Model not found: ${String(data.provider)}/${String(data.modelId)}`);
				await session.setModel(found);
				return { provider: found.provider, modelId: found.id };
			}
			if (type === "thinking.set" && typeof data.level === "string") {
				session.setThinkingLevel?.(data.level);
				return { level: data.level };
			}
			if (type === "session.new" && runtime.newSession) {
				return runtime.newSession();
			}
			if (type === "session.reload" && session.reload) {
				await session.reload();
				return { ok: true };
			}
			if (type === "session.set_name" && typeof data.name === "string") {
				session.sessionManager.appendSessionInfo?.(data.name);
				return { name: data.name };
			}
			return { ok: true };
		},
		async dispose() {
			await runtime.dispose();
		},
	};
}

export function createPiNativeHostBootstrap(cliArgs: NativeHostCliArgs) {
	return async (ctx: HostBootstrapContext): Promise<HeadlessSessionAdapter> => {
		const mod = await loadPiNativeHostModule();
		const result = await mod.bootstrapNativeHostRuntime(cliArgs.piArgs, {
			cwd: process.cwd(),
			prompter: createBootPrompter(ctx),
		});
		const diagnostics: DiagnosticItem[] = (result.startupDiagnostics ?? []).map((d) => ({
			level: d.type === "error" ? "error" : d.type === "warning" ? "warning" : "info",
			message: d.message,
		}));
		return adaptRuntimeToAdapter(result.runtime, diagnostics);
	};
}

export async function runNativeHostCli(argv: readonly string[] = process.argv.slice(2)): Promise<void> {
	const cliArgs = parseNativeHostArgs(argv);
	await startNativeHost(cliArgs, createPiNativeHostBootstrap(cliArgs));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
	runNativeHostCli().catch((err) => {
		process.stderr.write(`metis-tui-host: ${err instanceof Error ? err.message : String(err)}\n`);
		process.exitCode = 1;
	});
}
