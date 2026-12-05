#!/usr/bin/env node
import { randomUUID } from "node:crypto";
import { existsSync, realpathSync } from "node:fs";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type {
	HeadlessSessionAdapter,
	HeadlessSessionEvent,
	HostBootstrapContext,
	SessionAppendNotification,
} from "./host-server.ts";
import { type NativeHostCliArgs, parseNativeHostArgs, startNativeHost } from "./launch.ts";
import type { AttachmentRef, DiagnosticItem, TurnPromptPayload } from "./protocol-types.ts";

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
	getLabel?(id: string): string | undefined;
	getStoreGeneration?(): number;
	getBranchViewEpoch?(): number;
	onEntryAppended?(listener: (event: PiEntryAppendedEvent) => void): () => void;
	appendSessionInfo?(name: string): void;
}

interface PiImageContent {
	type: "image";
	data: string;
	mimeType: string;
}

export interface PiAgentSessionLike {
	readonly sessionManager: PiSessionManagerLike;
	readonly model?: { provider?: string; id?: string; name?: string };
	readonly isStreaming?: boolean;
	subscribe(listener: (event: Record<string, unknown>) => void): () => void;
	bindExtensions(bindings: { uiContext: unknown; mode: "native-ui"; uiCapabilities?: readonly string[] }): Promise<void>;
	prompt(text: string, options?: { images?: PiImageContent[]; expandPromptTemplates?: boolean }): Promise<void>;
	steer?(text: string, images?: PiImageContent[]): Promise<void>;
	followUp?(text: string, images?: PiImageContent[]): Promise<void>;
	abort(): Promise<void>;
	compact?(customInstructions?: string): Promise<unknown>;
	executeBash?(
		command: string,
		onChunk?: (chunk: string) => void,
		options?: { excludeFromContext?: boolean; signal?: AbortSignal },
	): Promise<unknown>;
	abortBash?(): void;
	setModel?(model: unknown): Promise<void>;
	cycleModel?(direction?: "forward" | "backward"): Promise<unknown>;
	setThinkingLevel?(level: string): void;
	cycleThinkingLevel?(): unknown;
	navigateTree?(targetId: string, options?: Record<string, unknown>): Promise<unknown>;
	getSessionStats?(): unknown;
	reload?(): Promise<void>;
}

export interface PiModelLike {
	provider: string;
	id: string;
	name?: string;
	contextWindow?: number;
	reasoning?: boolean;
	cost?: { input?: number; output?: number; cacheRead?: number; cacheWrite?: number };
}

export interface PiModelRuntimeLike {
	getAvailable?(): Promise<readonly PiModelLike[]>;
	getAvailableSnapshot?(): readonly PiModelLike[];
	getAllModels?(): readonly PiModelLike[];
	getModel?(providerId: string, modelId: string): PiModelLike | undefined;
	refresh?(options?: { allowNetwork?: boolean }): Promise<unknown>;
}

export interface PiRuntimeLike {
	readonly session: PiAgentSessionLike;
	readonly services: {
		settingsManager: { isProjectTrusted?(): boolean };
		modelRuntime?: PiModelRuntimeLike;
	};
	setRebindSession?(fn?: (session: PiAgentSessionLike) => Promise<void>): void;
	newSession?(): Promise<{ cancelled: boolean }>;
	switchSession?(sessionPath: string): Promise<{ cancelled: boolean }>;
	fork?(entryId: string, options?: { position?: "before" | "at" }): Promise<{ cancelled: boolean; selectedText?: string }>;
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

class UnsupportedControlOpError extends Error {
	readonly code = "UNSUPPORTED_MESSAGE" as const;
	constructor(op: string) {
		super(`Unsupported native-host control operation: "${op}"`);
		this.name = "UnsupportedControlOpError";
	}
}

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

export function createBootPrompter(ctx: HostBootstrapContext) {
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
							blockedKind: "permission",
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
							blockedKind: "permission",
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
				kind: "cross_project_session",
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

function adaptSessionManager(
	getSm: () => PiSessionManagerLike,
	resolveLiveId?: (entry: PiEntryAppendedEvent["entry"]) => string | undefined,
): HeadlessSessionAdapter["sessionManager"] {
	return {
		getSessionId: () => getSm().getSessionId(),
		getLeafId: () => getSm().getLeafId(),
		getEntryMetadata: (id) => getSm().getEntryMetadata(id) as never,
		getEntriesMetadata: () => getSm().getEntriesMetadata() as never,
		getBranchMetadata: (fromId) => getSm().getBranchMetadata(fromId) as never,
		getRawLineByteLength: (id) => getSm().getRawLineByteLength?.(id),
		readRawLineSlice: (id, off, max) => getSm().readRawLineSlice?.(id, off, max),
		getEntryForScan: (id) => getSm().getEntryForScan?.(id) as never,
		getEntry: (id) => getSm().getEntry?.(id) as never,
		getLabel: (id) => getSm().getLabel?.(id),
		getStoreGeneration: () => getSm().getStoreGeneration?.() ?? 0,
		getBranchViewEpoch: () => getSm().getBranchViewEpoch?.() ?? 0,
		onEntryAppended(listener: (info: SessionAppendNotification) => void) {
			const sm = getSm();
			if (!sm.onEntryAppended) return () => {};
			return sm.onEntryAppended((ev) => {
				const liveId = resolveLiveId?.(ev.entry);
				listener({
					entryId: ev.entry.id,
					parentId: ev.entry.parentId ?? null,
					entryType: ev.entry.type,
					durability: ev.durability,
					...(liveId !== undefined ? { liveId } : {}),
					message: ev.entry.message,
				});
			});
		},
	};
}

async function loadPromptImages(req: TurnPromptPayload): Promise<PiImageContent[] | undefined> {
	const extra = req as TurnPromptPayload & { attachments?: AttachmentRef[] };
	const refs = req.images ?? extra.attachments;
	if (!Array.isArray(refs) || refs.length === 0) return undefined;
	const images: PiImageContent[] = [];
	for (const ref of refs) {
		if (!ref?.path) continue;
		const bytes = await readFile(ref.path);
		images.push({
			type: "image",
			data: bytes.toString("base64"),
			mimeType: ref.mimeType || "image/png",
		});
	}
	return images.length > 0 ? images : undefined;
}

function extractOpParams(payload: unknown): Record<string, unknown> {
	const data = (payload ?? {}) as Record<string, unknown>;
	if (data.params && typeof data.params === "object") {
		return { ...data, ...(data.params as Record<string, unknown>) };
	}
	return data;
}

async function resolveAvailableModels(modelRuntime: PiModelRuntimeLike | undefined): Promise<readonly PiModelLike[]> {
	if (!modelRuntime) return [];
	if (typeof modelRuntime.getAvailable === "function") {
		try {
			return await modelRuntime.getAvailable();
		} catch {
			if (typeof modelRuntime.getAvailableSnapshot === "function") {
				return modelRuntime.getAvailableSnapshot();
			}
			return [];
		}
	}
	if (typeof modelRuntime.getAvailableSnapshot === "function") {
		return modelRuntime.getAvailableSnapshot();
	}
	if (typeof modelRuntime.getAllModels === "function") {
		return modelRuntime.getAllModels();
	}
	return [];
}

function serializeModelChoice(m: PiModelLike, current?: { provider?: string; id?: string }) {
	const isCurrent = Boolean(current && current.provider === m.provider && current.id === m.id);
	return {
		provider: m.provider,
		modelId: m.id,
		displayName: m.name ?? m.id,
		...(typeof m.contextWindow === "number" ? { contextWindow: m.contextWindow } : {}),
		...(typeof m.reasoning === "boolean" ? { reasoning: m.reasoning } : {}),
		...(m.cost ? { cost: m.cost } : {}),
		...(typeof m.cost?.input === "number" ? { inputCostPerM: m.cost.input } : {}),
		...(typeof m.cost?.output === "number" ? { outputCostPerM: m.cost.output } : {}),
		isCurrent,
	};
}

export function adaptRuntimeToAdapter(
	runtime: PiRuntimeLike,
	startupDiagnostics: DiagnosticItem[],
): HeadlessSessionAdapter {
	const currentSession = () => runtime.session;
	let currentRunId: string | undefined;
	let assistantMsgSeq = 0;
	let currentAssistantLiveId: string | undefined;
	const pendingAssistantLiveIds: string[] = [];
	const allocateAssistantLiveId = (): string => {
		currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
		assistantMsgSeq += 1;
		const liveId = `${currentRunId}:msg:${assistantMsgSeq}`;
		currentAssistantLiveId = liveId;
		pendingAssistantLiveIds.push(liveId);
		return liveId;
	};
	const resolveLiveId = (entry: PiEntryAppendedEvent["entry"]): string | undefined => {
		if (entry.type !== "message" || !entry.message || typeof entry.message !== "object") return undefined;
		const msg = entry.message as { role?: unknown; toolCallId?: unknown };
		if (msg.role === "assistant") {
			const liveId = pendingAssistantLiveIds.shift();
			if (liveId && currentAssistantLiveId === liveId) {
				currentAssistantLiveId = undefined;
			}
			return liveId;
		}
		if (msg.role === "toolResult" && typeof msg.toolCallId === "string" && msg.toolCallId.length > 0) {
			return msg.toolCallId;
		}
		return undefined;
	};
	const boundSessions = new WeakSet<PiAgentSessionLike>();
	const listeners = new Set<(event: HeadlessSessionEvent) => void>();
	const emitEvent = (event: HeadlessSessionEvent) => {
		for (const listener of listeners) listener(event);
	};
	const ensureBound = async (
		target: PiAgentSessionLike,
		uiContext: unknown,
		mode: "native-ui",
		uiCapabilities?: readonly string[],
	) => {
		if (boundSessions.has(target)) return;
		boundSessions.add(target);
		await target.bindExtensions({ uiContext, mode, uiCapabilities });
	};

	return {
		sessionManager: adaptSessionManager(() => currentSession().sessionManager, resolveLiveId),
		get hasModel() {
			return Boolean(currentSession().model);
		},
		get projectTrusted() {
			return Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
		},
		diagnostics: startupDiagnostics,
		subscribe(listener: (event: HeadlessSessionEvent) => void) {
			listeners.add(listener);
			const unsub = currentSession().subscribe((ev) => {
				const type = String(ev.type ?? "");
				if (type === "agent_start") {
					currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
					assistantMsgSeq = 0;
					currentAssistantLiveId = undefined;
					pendingAssistantLiveIds.length = 0;
					listener({ type: "agent_start", runId: currentRunId });
				} else if (type === "message_start") {
					const msg = ev.message as { role?: unknown } | undefined;
					if (msg?.role === "assistant") {
						const liveId = allocateAssistantLiveId();
						listener({ type: "message_start", runId: currentRunId, liveId, role: "assistant" });
					}
				} else if (type === "message_update") {
					const ame = ev.assistantMessageEvent as
						| { type?: string; delta?: string; contentIndex?: number }
						| undefined;
					if (ame && (ame.type === "text_delta" || ame.type === "thinking_delta") && typeof ame.delta === "string") {
						const liveId = currentAssistantLiveId ?? allocateAssistantLiveId();
						listener({
							type: "message_update",
							runId: currentRunId,
							liveId,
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
				} else if (type === "turn_end") {
					listener({
						type: "turn_end",
						messages: Array.isArray(ev.messages) ? ev.messages : undefined,
						toolResults: Array.isArray(ev.toolResults) ? ev.toolResults : undefined,
					});
				} else if (type === "agent_end") {
					const settledRunId = currentRunId;
					currentRunId = undefined;
					assistantMsgSeq = 0;
					currentAssistantLiveId = undefined;
					pendingAssistantLiveIds.length = 0;
					listener({
						type: "agent_settled",
						runId: settledRunId,
						aborted: Boolean(ev.aborted),
						willRetry: Boolean(ev.willRetry),
					});
				}
			});
			return () => {
				listeners.delete(listener);
				unsub();
			};
		},
		async bindExtensions(uiContext, mode) {
			runtime.setRebindSession?.(async (nextSession) => {
				await ensureBound(nextSession, uiContext, mode, uiContext.capabilities);
			});
			await ensureBound(currentSession(), uiContext, mode, uiContext.capabilities);
		},
		async prompt(req: TurnPromptPayload) {
			const session = currentSession();
			const images = await loadPromptImages(req);
			const reqMode = (req as TurnPromptPayload & { mode?: string }).mode;
			if (session.isStreaming) {
				if (reqMode === "steer" && session.steer) {
					await session.steer(req.text, images);
					return { disposition: "queued" };
				}
				if (session.followUp) {
					await session.followUp(req.text, images);
					return { disposition: "queued" };
				}
			}
			const runId = `run-${randomUUID().slice(0, 8)}`;
			currentRunId = runId;
			const promptOptions = {
				...(images ? { images } : {}),
				...(req.expandTemplates !== undefined ? { expandPromptTemplates: req.expandTemplates } : {}),
			};
			void session.prompt(req.text, Object.keys(promptOptions).length > 0 ? promptOptions : undefined).catch(
				(error: unknown) => {
					if (currentRunId !== runId) return;
					currentRunId = undefined;
					emitEvent({
						type: "agent_settled",
						runId,
						aborted: false,
						error: error instanceof Error ? error.message : String(error),
					});
				},
			);
			return { disposition: "started", runId };
		},
		async steer(req) {
			const images = await loadPromptImages(req);
			await currentSession().steer?.(req.text, images);
		},
		async followUp(req) {
			const images = await loadPromptImages(req);
			await currentSession().followUp?.(req.text, images);
		},
		async abort() {
			await currentSession().abort();
		},
		async compact(customInstructions) {
			await currentSession().compact?.(customInstructions);
		},
		async runBash(command, excludeFromContext, signal) {
			return currentSession().executeBash?.(command, undefined, { excludeFromContext, signal });
		},
		async abortBash() {
			currentSession().abortBash?.();
		},
		async handleControlOp(type, payload) {
			const session = currentSession();
			const params = extractOpParams(payload);
			const listSerializedModels = async () => {
				const models = await resolveAvailableModels(runtime.services.modelRuntime);
				return { models: models.map((m) => serializeModelChoice(m, session.model)) };
			};
			const runReplaceOp = async (res: { cancelled: boolean; selectedText?: string }) => ({
				...res,
				replaced: !res.cancelled,
			});

			switch (type) {
				case "models.list":
					return listSerializedModels();
				case "models.refresh":
					await runtime.services.modelRuntime?.refresh?.();
					return listSerializedModels();
				case "model.set": {
					if (!session.setModel) throw new UnsupportedControlOpError(type);
					const provider = typeof params.provider === "string" ? params.provider : "";
					const modelId = typeof params.modelId === "string" ? params.modelId : "";
					const models = await resolveAvailableModels(runtime.services.modelRuntime);
					const found =
						models.find((m) => m.provider === provider && m.id === modelId) ??
						runtime.services.modelRuntime?.getModel?.(provider, modelId);
					if (!found) throw new Error(`Model not found: ${provider}/${modelId}`);
					await session.setModel(found);
					return serializeModelChoice(found, found);
				}
				case "model.cycle": {
					if (!session.cycleModel) throw new UnsupportedControlOpError(type);
					const dir = params.direction === "backward" ? "backward" : "forward";
					return (await session.cycleModel(dir)) ?? { unchanged: true };
				}
				case "thinking.set":
					if (typeof params.level !== "string" || !session.setThinkingLevel) throw new UnsupportedControlOpError(type);
					session.setThinkingLevel(params.level);
					return { level: params.level };
				case "thinking.cycle":
					if (!session.cycleThinkingLevel) throw new UnsupportedControlOpError(type);
					return { level: session.cycleThinkingLevel() };
				case "session.new":
					if (!runtime.newSession) throw new UnsupportedControlOpError(type);
					return runReplaceOp(await runtime.newSession());
				case "session.switch":
					if (typeof params.sessionPath !== "string" || !runtime.switchSession) throw new UnsupportedControlOpError(type);
					return runReplaceOp(await runtime.switchSession(params.sessionPath));
				case "session.fork":
					if (typeof params.entryId !== "string" || !runtime.fork) throw new UnsupportedControlOpError(type);
					return runReplaceOp(await runtime.fork(params.entryId));
				case "session.navigate_tree":
					if (typeof params.targetId !== "string" || !session.navigateTree) throw new UnsupportedControlOpError(type);
					return session.navigateTree(params.targetId);
				case "session.reload":
					if (!session.reload) throw new UnsupportedControlOpError(type);
					await session.reload();
					return { reloaded: true };
				case "session.set_name":
					if (typeof params.name !== "string") throw new UnsupportedControlOpError(type);
					session.sessionManager.appendSessionInfo?.(params.name);
					return { name: params.name };
				case "session.stats":
					if (!session.getSessionStats) throw new UnsupportedControlOpError(type);
					return session.getSessionStats();
				default:
					throw new UnsupportedControlOpError(type);
			}
		},
		async dispose() {
			runtime.setRebindSession?.(undefined);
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

function isMainModule(entryArg: string | undefined, moduleUrl: string): boolean {
	if (!entryArg) return false;
	const target = fileURLToPath(moduleUrl);
	try {
		return realpathSync(entryArg) === realpathSync(target);
	} catch {
		return path.resolve(entryArg) === path.resolve(target);
	}
}

if (isMainModule(process.argv[1], import.meta.url)) {
	runNativeHostCli().catch((err) => {
		process.stderr.write(`metis-tui-host: ${err instanceof Error ? err.message : String(err)}\n`);
		process.exitCode = 1;
	});
}
