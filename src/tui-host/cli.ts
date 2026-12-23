#!/usr/bin/env node
import { randomUUID } from "node:crypto";
import { existsSync, realpathSync } from "node:fs";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { registerGlobalSessionStoreBridge } from "../session-store/index.ts";
import { NativeAuthController } from "./auth-ops.ts";
import {
	createBootPrompter,
	deleteSessionFileOnDisk,
	firstLinePreview,
	renameSessionFileOnDisk,
	RESUME_PAGE_MAX_BYTES,
	RESUME_PAGE_MIN_BYTES,
	toEpochMs,
} from "./boot-prompter.ts";
import { HostCompletionEngine } from "./completions-engine.ts";
import {
	applyHostSettingsPatch,
	applyScopedModelsUpdate,
	enrichSessionStatsByModel,
	extractOpParams,
	getScopedModelsResponse,
	readExtensionShortcuts,
	readHostSettings,
	resolveActiveScopedModels,
	resolveAvailableModels,
	serializeModelChoice,
	stripSurroundingQuotes,
	UnsupportedControlOpError,
	type ScopedModelsSnapshot,
} from "./control-ops.ts";
import {
	ExtensionRenderHost,
	type ExtensionRunnerLike,
	resolveMetisPackageRoots,
} from "./ext-render.ts";
import type {
	HeadlessSessionAdapter,
	HeadlessSessionEvent,
	HostBootstrapContext,
	SessionAppendNotification,
} from "./host-server.ts";
import {
	loadEffectivePiKeybindings,
	loadEffectivePiKeybindingsWithDiagnostic,
	normalizeKeyId,
} from "./keybindings-config.ts";
import { type NativeHostCliArgs, parseNativeHostArgs, startNativeHost } from "./launch.ts";
import type { NativeExtensionUIContext } from "./native-ui-context.ts";
import type {
	AdaptRuntimeOptions,
	PiAgentSessionLike,
	PiEntryAppendedEvent,
	PiImageContent,
	PiModelLike,
	PiModelRuntimeLike,
	PiModelScopeResolver,
	PiRuntimeLike,
	PiScopedModelEntry,
	PiSessionInfoLike,
	PiSessionLister,
	PiSessionManagerLike,
	PiSettingsManagerLike,
	StartupPromptSpec,
} from "./pi-runtime-types.ts";
import type {
	AttachmentRef,
	CompletionQueryPayload,
	CompletionResultPayload,
	DiagnosticItem,
	TurnPromptPayload,
} from "./protocol-types.ts";
import {
	extractToolLivePreview,
	extractToolSummary,
	findToolCallArgsInEntry,
	summarizeToolArgsFor,
} from "./stream-helpers.ts";

export { createBootPrompter };
export type {
	AdaptRuntimeOptions,
	PiAgentSessionLike,
	PiModelLike,
	PiModelRuntimeLike,
	PiModelScopeResolver,
	PiRuntimeLike,
	PiScopedModelEntry,
	PiSessionInfoLike,
	PiSessionLister,
	PiSettingsManagerLike,
	StartupPromptSpec,
};

interface PiParsedArgsLike {
	messages?: string[];
	fileArgs?: string[];
}

interface PiHeadlessModule {
	bootstrapNativeHostRuntime(
		cliArgs: string[],
		options: { cwd?: string; prompter: Record<string, unknown> },
	): Promise<{
		runtime: PiRuntimeLike;
		sessionDir?: string;
		parsed?: PiParsedArgsLike;
		startupDiagnostics?: Array<{ type: "error" | "warning" | "info"; message: string }>;
		setProjectTrust?(cwd: string, trusted: boolean, remember?: boolean): Promise<boolean>;
	}>;
	SessionManager?: {
		list(
			cwd: string,
			sessionDir?: string,
			onProgress?: unknown,
			signal?: AbortSignal,
			options?: { includeMessageText?: boolean },
		): Promise<PiSessionInfoLike[]>;
		listAll?(
			sessionDirOrOnProgress?: string | unknown,
			onProgressOrSignal?: unknown,
			signal?: AbortSignal,
			options?: { includeMessageText?: boolean },
		): Promise<PiSessionInfoLike[]>;
	};
	prepareInitialMessage?(
		parsed: PiParsedArgsLike,
	): Promise<{ initialMessage?: string; initialImages?: PiImageContent[] }>;
	ProjectTrustStore?: new (agentDir?: string) => {
		set?(cwd: string, trusted: boolean): void;
		trust?(cwd: string): void;
		deny?(cwd: string): void;
		revoke?(cwd: string): void;
	};
	getAgentDir?(): string;
	resolveModelScopeWithDiagnostics?: PiModelScopeResolver;
}

function resolvePairedPiModuleUrl(relPath: string, baseUrl: string = import.meta.url): string | undefined {
	const candidates = [
		new URL(`../@earendil-works/pi-coding-agent/dist/${relPath}`, baseUrl),
		new URL(`../../../node_modules/@earendil-works/pi-coding-agent/dist/${relPath}`, baseUrl),
	];
	for (const url of candidates) {
		if (existsSync(fileURLToPath(url))) return url.href;
	}
	return undefined;
}

export function resolvePairedPiNativeHostUrl(baseUrl: string = import.meta.url): string | undefined {
	return resolvePairedPiModuleUrl("modes/native-host/index.js", baseUrl);
}

async function loadPiHeadlessModule(): Promise<PiHeadlessModule> {
	const headlessUrl = resolvePairedPiModuleUrl("headless.js", import.meta.url);
	if (headlessUrl) {
		const mod = (await import(headlessUrl)) as Partial<PiHeadlessModule>;
		if (typeof mod.bootstrapNativeHostRuntime === "function") return mod as PiHeadlessModule;
	}
	try {
		const mod = (await import("@earendil-works/pi-coding-agent/headless")) as unknown as Partial<PiHeadlessModule>;
		if (typeof mod.bootstrapNativeHostRuntime === "function") return mod as PiHeadlessModule;
	} catch {}
	const pairedUrl = resolvePairedPiNativeHostUrl(import.meta.url);
	const specifier = pairedUrl ?? "@earendil-works/pi-coding-agent/native-host";
	const mod = (await import(specifier)) as Partial<PiHeadlessModule>;
	if (typeof mod.bootstrapNativeHostRuntime !== "function") {
		throw new Error(`Paired Pi native-host module missing bootstrapNativeHostRuntime: ${specifier}`);
	}
	return mod as PiHeadlessModule;
}

function adaptSessionManager(
	getSm: () => PiSessionManagerLike,
	resolveLiveId?: (entry: PiEntryAppendedEvent["entry"], clientSubmissionId?: string) => string | undefined,
): HeadlessSessionAdapter["sessionManager"] {
	return {
		getSessionId: () => getSm().getSessionId(),
		getLeafId: () => getSm().getLeafId(),
		getCwd: () => getSm().getCwd?.(),
		getEntryMetadata: (id) => getSm().getEntryMetadata(id) as never,
		getEntriesMetadata: () => getSm().getEntriesMetadata() as never,
		getBranchMetadata: (fromId) => getSm().getBranchMetadata(fromId) as never,
		getActiveWindowBranch: (fromId) => getSm().getActiveWindowBranch?.(fromId ?? undefined) as never,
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
				const liveId = resolveLiveId?.(ev.entry, ev.clientSubmissionId);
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
	const validRefs = refs.filter((ref): ref is AttachmentRef & { path: string } => Boolean(ref?.path));
	if (validRefs.length === 0) return undefined;
	return Promise.all(
		validRefs.map(async (ref): Promise<PiImageContent> => {
			const bytes = await readFile(ref.path);
			return {
				type: "image",
				data: bytes.toString("base64"),
				mimeType: ref.mimeType || "image/png",
			};
		}),
	);
}

function extractUserText(message: { content?: unknown }): string {
	if (typeof message.content === "string") return message.content;
	if (Array.isArray(message.content)) {
		return message.content
			.filter((b): b is { type?: unknown; text?: unknown } => Boolean(b && typeof b === "object"))
			.filter((b) => b.type === "text" && typeof b.text === "string")
			.map((b) => b.text as string)
			.join("\n");
	}
	return "";
}

export function adaptRuntimeToAdapter(
	runtime: PiRuntimeLike,
	startupDiagnostics: DiagnosticItem[],
	options: AdaptRuntimeOptions = {},
): HeadlessSessionAdapter {
	const currentSession = () => runtime.session;
	let currentRunId: string | undefined;
	let runStartedEmittedForId: string | undefined;
	let assistantMsgSeq = 0;
	let currentAssistantLiveId: string | undefined;
	let boundUiContext: NativeExtensionUIContext | undefined;
	let compactionInFlight: Promise<unknown> | undefined;
	let compactionNotifySeq = 0;
	let compactionAbortedByUser = false;
	let startupPromptConsumed = false;
	let retryCountdownTimer: ReturnType<typeof setInterval> | undefined;
	const pendingAssistantLiveIds: string[] = [];
	const pendingBashLiveIds: Array<{ liveId: string; command: string }> = [];
	const pendingClientPrompts: Array<{ liveId: string; text: string }> = [];
	const sessionPathById = new Map<string, string>();
	const cachedSessionLists = new Map<string, { expiresAt: number; sessions: readonly PiSessionInfoLike[] }>();
	const completions = new HostCompletionEngine();
	let billingLabelFn: ((session: unknown) => string | undefined) | undefined;
	const billingSpecifier = resolvePairedPiModuleUrl("core/billing.js") ?? "@earendil-works/pi-coding-agent/native-host";
	void import(billingSpecifier)
		.then((mod: { getBillingLabel?: (session: unknown) => string | undefined }) => {
			if (typeof mod.getBillingLabel === "function") billingLabelFn = mod.getBillingLabel;
		})
		.catch(() => {});

	const resetRunTracking = () => {
		currentRunId = undefined;
		runStartedEmittedForId = undefined;
		assistantMsgSeq = 0;
		currentAssistantLiveId = undefined;
		pendingAssistantLiveIds.length = 0;
	};
	const restoreWorkingIndicator = () => {
		if (currentRunId) {
			boundUiContext?.setWorkingMessage("Working");
			boundUiContext?.setWorkingVisible(true);
		} else {
			boundUiContext?.setWorkingMessage(undefined);
			boundUiContext?.setWorkingVisible(false);
		}
	};
	const clearCompactionIndicator = () => {
		boundUiContext?.setStatus("metis:compaction-active", undefined);
		restoreWorkingIndicator();
	};
	const stopRetryTimer = () => {
		if (retryCountdownTimer) {
			clearInterval(retryCountdownTimer);
			retryCountdownTimer = undefined;
		}
	};
	const clearRetryIndicator = () => {
		stopRetryTimer();
		boundUiContext?.setStatus("metis:retry-active", undefined);
		restoreWorkingIndicator();
	};
	const startRetryCountdown = (prefix: string, delayMs: number) => {
		stopRetryTimer();
		let remainingSec = Math.max(1, Math.ceil(delayMs / 1000));
		const push = () => {
			boundUiContext?.setStatus("metis:retry-active", "1");
			boundUiContext?.setWorkingMessage(`${prefix} in ${remainingSec}s…`);
			boundUiContext?.setWorkingVisible(true);
		};
		push();
		retryCountdownTimer = setInterval(() => {
			remainingSec = Math.max(0, remainingSec - 1);
			if (remainingSec <= 0) {
				stopRetryTimer();
				return;
			}
			push();
		}, 1000);
	};
	const invalidateSessionListCache = () => {
		cachedSessionLists.clear();
		pendingClientPrompts.length = 0;
		completions.invalidate();
	};
	const removePendingPrompt = (liveId: string | undefined) => {
		if (!liveId) return;
		const idx = pendingClientPrompts.findIndex((p) => p.liveId === liveId);
		if (idx >= 0) pendingClientPrompts.splice(idx, 1);
	};

	const auth = new NativeAuthController({
		getModelRuntime: () => runtime.services.modelRuntime,
		getUiContext: () => boundUiContext,
		getDeviceId: runtime.services.settingsManager.getOrCreateDeviceId
			? () => runtime.services.settingsManager.getOrCreateDeviceId!()
			: undefined,
		onAuthenticated: async (providerId) => {
			const session = currentSession();
			const mr = runtime.services.modelRuntime;
			await mr?.refresh?.({ providers: [providerId], signal: AbortSignal.timeout(15_000) }).catch(() => {});
			if (!session.model && session.setModel) {
				const available = await resolveAvailableModels(mr);
				const first = available.find((m) => m.provider === providerId);
				if (first) {
					await session.setModel(first);
					return serializeModelChoice(first, first);
				}
			}
			return undefined;
		},
		onAsyncFinish: options.sendAuthResult
			? (loginId, ok, result, error) => {
					options.sendAuthResult!(
						loginId,
						ok,
						result,
						ok ? undefined : { code: "AUTH_ERROR", message: error ?? "Authentication failed" },
					);
				}
			: undefined,
	});

	const listAvailableSessions = async (
		scope: "local" | "all",
		forceRefresh: boolean = false,
		signal?: AbortSignal,
	): Promise<readonly PiSessionInfoLike[]> => {
		const lister = scope === "all" ? (options.listAllSessions ?? options.listSessions) : options.listSessions;
		if (!lister) return [];
		const sm = currentSession().sessionManager;
		const cwd = sm.getCwd?.() ?? process.cwd();
		const dir = sm.getCustomSessionDir ? sm.getCustomSessionDir() : options.sessionDir;
		const key = `${scope}\0${cwd}\0${dir ?? ""}`;
		const now = Date.now();
		const cached = cachedSessionLists.get(key);
		if (!forceRefresh && cached && cached.expiresAt > now) return cached.sessions;
		const sessions = await lister(cwd, dir, signal);
		cachedSessionLists.set(key, { expiresAt: now + 30_000, sessions });
		for (const s of sessions) {
			sessionPathById.set(s.id, s.path);
			sessionPathById.set(s.path, s.path);
		}
		return sessions;
	};

	let pendingPromptStarter: ((result: "handled" | "queued" | "started") => void) | undefined;
	const startPromptRun = (
		text: string,
		images?: PiImageContent[],
		expandTemplates?: boolean,
		streamingBehavior?: "steer" | "followUp",
		submitLiveId?: string,
	): {
		ack: Promise<{ disposition: "started" | "queued" | "handled" | "error"; runId?: string; error?: string }>;
		done: Promise<void>;
	} => {
		const session = currentSession();
		const candidateRunId = `run-${randomUUID().slice(0, 8)}`;
		let settled = false;
		let startedRun = false;
		if (submitLiveId) pendingClientPrompts.push({ liveId: submitLiveId, text });
		let resolveAck!: (ack: {
			disposition: "started" | "queued" | "handled" | "error";
			runId?: string;
			error?: string;
		}) => void;
		const ack = new Promise<{
			disposition: "started" | "queued" | "handled" | "error";
			runId?: string;
			error?: string;
		}>((resolve) => {
			resolveAck = resolve;
		});
		const finishPreflight = (result: "handled" | "queued" | "started") => {
			if (settled) return;
			settled = true;
			if (pendingPromptStarter === finishPreflight) pendingPromptStarter = undefined;
			if (result === "handled") {
				removePendingPrompt(submitLiveId);
				resolveAck({ disposition: result });
			} else if (result === "started") {
				startedRun = true;
				currentRunId = candidateRunId;
				resolveAck({ disposition: "started", runId: candidateRunId });
			} else {
				resolveAck({ disposition: result });
			}
		};
		if (!currentRunId) pendingPromptStarter = finishPreflight;
		const promptOptions = {
			...(images && images.length > 0 ? { images } : {}),
			...(expandTemplates !== undefined ? { expandPromptTemplates: expandTemplates } : {}),
			...(streamingBehavior ? { streamingBehavior } : {}),
			...(submitLiveId ? { clientSubmissionId: submitLiveId } : {}),
			preflightResult: finishPreflight,
		};
		const done = Promise.resolve()
			.then(() => session.prompt(text, promptOptions))
			.then(() => {
				if (!settled) finishPreflight("started");
			})
			.catch((error: unknown) => {
				const message = error instanceof Error ? error.message : String(error);
				if (!settled) {
					settled = true;
					if (pendingPromptStarter === finishPreflight) pendingPromptStarter = undefined;
					removePendingPrompt(submitLiveId);
					resolveAck({ disposition: "error", error: message });
					return;
				}
				if (!startedRun || currentRunId !== candidateRunId) {
					if (message) boundUiContext?.notify(message, "error");
					return;
				}
				resetRunTracking();
				emitEvent({ type: "agent_settled", runId: candidateRunId, aborted: false, error: message });
			});
		return { ack, done };
	};

	const allocateAssistantLiveId = (): string => {
		currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
		assistantMsgSeq += 1;
		const liveId = `${currentRunId}:msg:${assistantMsgSeq}`;
		currentAssistantLiveId = liveId;
		pendingAssistantLiveIds.push(liveId);
		return liveId;
	};

	const resolveLiveId = (
		entry: PiEntryAppendedEvent["entry"],
		clientSubmissionId?: string,
	): string | undefined => {
		if (clientSubmissionId) {
			removePendingPrompt(clientSubmissionId);
			return clientSubmissionId;
		}
		if (entry.type === "custom_message" && entry.display !== false) {
			const customType = typeof entry.customType === "string" && entry.customType ? entry.customType : "custom";
			return `external-custom:${customType}`;
		}
		if (entry.type !== "message" || !entry.message || typeof entry.message !== "object") return undefined;
		const msg = entry.message as { role?: unknown; toolCallId?: unknown; content?: unknown };
		if (msg.role === "user") {
			const entryText = extractUserText(msg).trim();
			let idx = pendingClientPrompts.findIndex((p) => {
				const raw = p.text.trim();
				return raw === entryText || (raw.length > 0 && entryText.startsWith(`${raw}\n\n`));
			});
			if (idx < 0 && entryText.length > 0) {
				idx = pendingClientPrompts.findIndex((p) => {
					const trimmed = p.text.trimStart();
					return trimmed.startsWith("/") || trimmed.startsWith("￥");
				});
			}
			if (idx >= 0) return pendingClientPrompts.splice(idx, 1)[0]!.liveId;
			return `external-user:${entry.id}`;
		}
		if (msg.role === "assistant") {
			const liveId = pendingAssistantLiveIds.shift();
			if (liveId && currentAssistantLiveId === liveId) currentAssistantLiveId = undefined;
			return liveId;
		}
		if (msg.role === "toolResult" && typeof msg.toolCallId === "string" && msg.toolCallId.length > 0) {
			return msg.toolCallId;
		}
		if (msg.role === "bashExecution") {
			const cmd = typeof (msg as { command?: unknown }).command === "string" ? (msg as { command: string }).command : undefined;
			const idx = cmd !== undefined ? pendingBashLiveIds.findIndex((b) => b.command === cmd) : 0;
			return (idx >= 0 ? pendingBashLiveIds.splice(idx, 1)[0] : pendingBashLiveIds.shift())?.liveId;
		}
		return undefined;
	};

	const boundSessions = new WeakSet<PiAgentSessionLike>();
	let lastScopedSnapshot: ScopedModelsSnapshot | undefined;
	const listeners = new Set<(event: HeadlessSessionEvent) => void>();
	const emitEvent = (event: HeadlessSessionEvent) => {
		for (const listener of listeners) listener(event);
	};

	const themeSearchDirs: string[] = [];
	if (options.agentDir) themeSearchDirs.push(path.join(options.agentDir, "themes"));
	for (const root of resolveMetisPackageRoots(import.meta.url)) {
		const cand = path.join(root, "themes");
		if (existsSync(cand) && !themeSearchDirs.includes(cand)) {
			themeSearchDirs.push(cand);
			break;
		}
	}
	const piThemeUrl = resolvePairedPiModuleUrl("modes/interactive/theme/dark.json", import.meta.url);
	if (piThemeUrl) themeSearchDirs.push(path.dirname(fileURLToPath(piThemeUrl)));

	const findToolArgsFromSession = (toolCallId: string): unknown => {
		const sm = currentSession().sessionManager;
		const branch = sm.getBranchMetadata?.() ?? sm.getEntriesMetadata?.() ?? [];
		for (let i = branch.length - 1; i >= 0 && i >= branch.length - 200; i--) {
			const meta = branch[i] as { id?: unknown; type?: unknown; message?: { role?: unknown } } | undefined;
			if (!meta || meta.type !== "message" || meta.message?.role !== "assistant" || typeof meta.id !== "string") {
				continue;
			}
			const found = findToolCallArgsInEntry(sm.getEntryForScan?.(meta.id) ?? sm.getEntry?.(meta.id), toolCallId);
			if (found !== undefined) return found;
		}
		return undefined;
	};

	const extRender =
		options.uiController && options.bridges
			? new ExtensionRenderHost({
					getRunner: () => currentSession().extensionRunner as ExtensionRunnerLike | undefined,
					getCwd: () => currentSession().sessionManager.getCwd?.() ?? process.cwd(),
					getThemeName: () => runtime.services.settingsManager.getTheme?.() ?? "metis-pi",
					getEntryById: (entryId) => {
						const sm = currentSession().sessionManager;
						return sm.getEntryForScan?.(entryId) ?? sm.getEntry?.(entryId);
					},
					findToolArgs: findToolArgsFromSession,
					themeSearchDirs,
					ui: options.uiController.context,
					uiBridge: options.uiController.uiBridge,
					bridges: options.bridges,
				})
			: undefined;
	if (extRender && options.uiController) {
		options.uiController.attachExtensionAdapter({
			getTheme: () => extRender.currentTheme,
			getThemeByName: (name) => extRender.getThemeByName(name),
			listThemes: () => extRender.listThemes(),
			setComponentWidget: (key, factory, placement, sendClear) =>
				extRender.setComponentWidget(key, factory as never, placement, sendClear),
			openCustomOverlay: (factory, opts) => extRender.openCustomOverlay(factory as never, opts as never),
			addAutocompleteProvider: (factory) => extRender.addAutocompleteProvider(factory as never),
			getToolsExpanded: () => extRender.isToolsExpanded,
			setToolsExpanded: (expanded) => extRender.setToolsExpanded(expanded),
			replayComponentWidgets: () => extRender.replayComponentWidgets(),
		});
	}

	const clearUiForReload = async (gen: number | undefined, afterClear?: () => void) => {
		options.uiController?.cancelAllPending("session_reload");
		await options.bridges?.onSessionTransition("session_reload");
		if (gen !== undefined) options.uiController?.clearTrackedUiBefore(gen);
		afterClear?.();
		extRender?.refreshTheme(undefined, true);
	};
	const reloadSession = async (target: PiAgentSessionLike) => {
		const gen = options.uiController?.markTransitionStart();
		await target.reload?.({ beforeSessionStart: () => clearUiForReload(gen) });
		const reloadedKeybindings = loadEffectivePiKeybindingsWithDiagnostic(options.agentDir);
		if (reloadedKeybindings.error) boundUiContext?.notify(reloadedKeybindings.error, "warning");
	};
	const reloadAndInvalidate = async (target: PiAgentSessionLike) => {
		lastScopedSnapshot = undefined;
		completions.invalidate();
		try {
			await reloadSession(target);
		} finally {
			completions.invalidate();
		}
	};
	const wrapCommandTransition = <T>(
		reason: string,
		op: () => Promise<T>,
		opts?: { kind?: "replace" | "reload" | "branch_switch" },
	): Promise<T> => (options.runSessionTransition ? options.runSessionTransition(reason, op, opts) : op());
	const runRuntimeReplace = (
		reason: string,
		op: (() => Promise<{ cancelled?: boolean }>) | undefined,
	): Promise<{ cancelled: boolean }> =>
		op
			? wrapCommandTransition(reason, async () => {
					invalidateSessionListCache();
					const res = await op();
					return { cancelled: Boolean(res?.cancelled) };
				})
			: Promise.resolve({ cancelled: true });

	const ensureBound = async (
		target: PiAgentSessionLike,
		uiContext: unknown,
		mode: "native-ui",
		uiCapabilities?: readonly string[],
	) => {
		if (boundSessions.has(target)) return;
		boundSessions.add(target);
		await target.bindExtensions({
			uiContext,
			mode,
			uiCapabilities,
			commandContextActions: {
				waitForIdle: () => currentSession().waitForIdle?.() ?? Promise.resolve(),
				newSession: (newOpts) => runRuntimeReplace("session.new", runtime.newSession && (() => runtime.newSession!(newOpts))),
				fork: (entryId, forkOpts) => runRuntimeReplace("session.fork", runtime.fork && (() => runtime.fork!(entryId, forkOpts))),
				navigateTree: (targetId, navOpts) =>
					wrapCommandTransition(
						"session.navigate_tree",
						async () => {
							const active = currentSession();
							if (!active.navigateTree) return { cancelled: true };
							const res = (await active.navigateTree(targetId, navOpts)) as { cancelled?: boolean } | undefined;
							return { cancelled: Boolean(res?.cancelled) };
						},
						{ kind: "branch_switch" },
					),
				switchSession: (sessionPath, switchOpts) =>
					runRuntimeReplace("session.switch", runtime.switchSession && (() => runtime.switchSession!(sessionPath, switchOpts))),
				reload: () => wrapCommandTransition("session.reload", () => reloadAndInvalidate(currentSession()), { kind: "reload" }),
			},
			onError: (err) => {
				const detail = err?.error?.trim();
				if (!detail) return;
				const source = err?.extensionPath ? `Extension error (${err.extensionPath}): ` : "Extension error: ";
				boundUiContext?.notify(`${source}${detail}`, "error");
			},
		});
	};
	const enqueueStreamingPrompt = async (req: TurnPromptPayload, streamingBehavior: "steer" | "followUp") => {
		const images = await loadPromptImages(req);
		const sess = currentSession();
		if (typeof sess.prompt === "function") {
			const { ack, done } = startPromptRun(req.text, images, req.expandTemplates, streamingBehavior);
			void done;
			const res = await ack;
			if (res.disposition === "error") {
				throw new Error(res.error ?? "Failed to submit prompt");
			}
			return;
		}
		await (streamingBehavior === "steer" ? sess.steer : sess.followUp)?.(req.text, images);
	};

	const initialKeybindings = loadEffectivePiKeybindingsWithDiagnostic(options.agentDir);
	const initialDiagnostics: DiagnosticItem[] =
		initialKeybindings.error && !startupDiagnostics.some((d) => d.message === initialKeybindings.error)
			? [...startupDiagnostics, { level: "warning", message: initialKeybindings.error }]
			: startupDiagnostics;

	return {
		sessionManager: adaptSessionManager(() => currentSession().sessionManager, resolveLiveId),
		get hasModel() {
			return Boolean(currentSession().model);
		},
		get projectTrusted() {
			return Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
		},
		getBillingLabel() {
			const session = currentSession() as unknown as { state?: { model?: unknown } };
			if (!billingLabelFn || !session.state?.model) return undefined;
			try {
				return billingLabelFn(session);
			} catch {
				return undefined;
			}
		},
		diagnostics: initialDiagnostics,
		subscribe(listener: (event: HeadlessSessionEvent) => void) {
			listeners.add(listener);
			let lastAssistantStopReason: string | undefined;
			let lastAssistantError: string | undefined;
			const toolStartTimes = new Map<string, number>();
			const nonEmptyString = (v: unknown): string | undefined => (typeof v === "string" && v ? v : undefined);
			const unsub = currentSession().subscribe((ev) => {
				const type = String(ev.type ?? "");
				if (type === "agent_start") {
					lastAssistantStopReason = undefined;
					lastAssistantError = undefined;
					if (!currentRunId) {
						pendingPromptStarter?.("started");
						currentRunId = currentRunId ?? `run-${randomUUID().slice(0, 8)}`;
					}
					if (runStartedEmittedForId !== currentRunId) {
						runStartedEmittedForId = currentRunId;
						assistantMsgSeq = 0;
						currentAssistantLiveId = undefined;
						pendingAssistantLiveIds.length = 0;
						listener({ type: "agent_start", runId: currentRunId });
					} else {
						currentAssistantLiveId = undefined;
					}
				} else if (type === "message_start") {
					const msg = ev.message as { role?: unknown } | undefined;
					if (msg?.role === "assistant") {
						lastAssistantStopReason = undefined;
						lastAssistantError = undefined;
						const liveId = allocateAssistantLiveId();
						listener({ type: "message_start", runId: currentRunId, liveId, role: "assistant" });
					}
				} else if (type === "message_end") {
					const msg = ev.message as { role?: unknown; stopReason?: unknown; errorMessage?: unknown } | undefined;
					if (msg?.role === "assistant") {
						const stopReason = nonEmptyString(msg.stopReason);
						const errorMessage = nonEmptyString(msg.errorMessage);
						lastAssistantStopReason = stopReason;
						lastAssistantError =
							stopReason === "error" || (errorMessage && stopReason !== "aborted")
								? (errorMessage ?? "Assistant request failed")
								: undefined;
					}
				} else if (type === "message_update") {
					const ame = ev.assistantMessageEvent as
						| {
								type?: string;
								delta?: string;
								contentIndex?: number;
								toolCall?: { name?: unknown };
								partial?: { content?: Array<Record<string, unknown>> };
						  }
						| undefined;
					const ameType = ame?.type;
					if (ame && (ameType === "text_delta" || ameType === "thinking_delta") && typeof ame.delta === "string") {
						const liveId = currentAssistantLiveId ?? allocateAssistantLiveId();
						listener({
							type: "message_update",
							runId: currentRunId,
							liveId,
							partId: String(ame.contentIndex ?? 0),
							blockKind: ameType === "thinking_delta" ? "thinking" : "text",
							delta: ame.delta,
						});
					} else if (ame && ameType === "toolcall_delta") {
						if (typeof ame.delta === "string" && ame.delta.length > 0) {
							listener({
								type: "message_update",
								runId: currentRunId,
								liveId: currentAssistantLiveId,
								blockKind: "toolcall",
								toolcallDeltaChars: ame.delta.length,
							});
						}
						const idx = typeof ame.contentIndex === "number" ? ame.contentIndex : -1;
						const tc = idx >= 0 ? ame.partial?.content?.[idx] : undefined;
						const tcName = typeof tc?.name === "string" ? tc.name : "";
						const tcId = typeof tc?.id === "string" && tc.id ? tc.id : "";
						const lowerTc = tcName.toLowerCase();
						if (tcId && (lowerTc === "write" || lowerTc === "codemode")) {
							const args = tc?.arguments;
							const livePreview = extractToolLivePreview(tcName, args);
							const argsSummary = summarizeToolArgsFor(tcName, args);
							const toolSummary = extractToolSummary(args);
							if (livePreview || argsSummary || toolSummary) {
								listener({
									type: "tool_args_received",
									runId: currentRunId,
									toolCallId: tcId,
									toolName: tcName,
									...(argsSummary ? { argsSummary } : {}),
									...(toolSummary ? { toolSummary } : {}),
								});
								if (livePreview) {
									listener({
										type: "tool_execution_update",
										runId: currentRunId,
										toolCallId: tcId,
										toolName: tcName,
										previewText: livePreview,
									});
								}
							}
						}
					} else if (
						ame &&
						(ameType === "thinking_start" ||
							ameType === "thinking_end" ||
							ameType === "text_start" ||
							ameType === "text_end" ||
							ameType === "toolcall_start" ||
							ameType === "toolcall_end")
					) {
						listener({
							type: "message_update",
							runId: currentRunId,
							liveId: currentAssistantLiveId,
							assistantMessageEvent: ame,
							message: ev.message as Record<string, unknown> | undefined,
						});
					}
				} else if (type === "tool_execution_start") {
					const toolCallId = String(ev.toolCallId ?? "");
					const parentToolCallId = nonEmptyString(ev.parentToolCallId);
					const groupId = nonEmptyString(ev.groupId);
					if (toolCallId) toolStartTimes.set(toolCallId, Date.now());
					listener({
						type: "tool_execution_start",
						runId: currentRunId,
						toolCallId,
						...(parentToolCallId ? { parentToolCallId } : {}),
						...(groupId ? { groupId } : {}),
						toolName: String(ev.toolName ?? ""),
						args: ev.args,
					});
				} else if (type === "tool_execution_update") {
					const parentToolCallId = nonEmptyString(ev.parentToolCallId);
					const toolName = nonEmptyString(ev.toolName);
					listener({
						type: "tool_execution_update",
						runId: currentRunId,
						toolCallId: String(ev.toolCallId ?? ""),
						...(parentToolCallId ? { parentToolCallId } : {}),
						...(toolName ? { toolName } : {}),
						partialResult: ev.partialResult,
					});
				} else if (type === "tool_execution_end") {
					const toolCallId = String(ev.toolCallId ?? "");
					const parentToolCallId = nonEmptyString(ev.parentToolCallId);
					const startedAt = toolCallId ? toolStartTimes.get(toolCallId) : undefined;
					if (toolCallId) toolStartTimes.delete(toolCallId);
					const durationMs =
						typeof ev.durationMs === "number" && Number.isFinite(ev.durationMs)
							? Math.max(0, Math.round(ev.durationMs))
							: startedAt !== undefined
								? Math.max(0, Date.now() - startedAt)
								: undefined;
					listener({
						type: "tool_execution_end",
						runId: currentRunId,
						toolCallId,
						...(parentToolCallId ? { parentToolCallId } : {}),
						toolName: String(ev.toolName ?? ""),
						isError: Boolean(ev.isError),
						result: ev.result,
						...(durationMs !== undefined ? { durationMs } : {}),
					});
				} else if (type === "turn_end") {
					listener({
						type: "turn_end",
						messages: Array.isArray(ev.messages) ? ev.messages : undefined,
						toolResults: Array.isArray(ev.toolResults) ? ev.toolResults : undefined,
					});
				} else if (type === "agent_end") {
					listener({
						type: "agent_end",
						messages: Array.isArray(ev.messages) ? ev.messages : undefined,
						willRetry: Boolean(ev.willRetry),
					});
				} else if (type === "queue_update") {
					listener({
						type: "queue_update",
						steering: Array.isArray(ev.steering) ? ev.steering.map(String) : [],
						followUp: Array.isArray(ev.followUp) ? ev.followUp.map(String) : [],
					});
				} else if (type === "agent_settled") {
					const settledRunId = currentRunId;
					const aborted = Boolean(ev.aborted);
					const stopReason = typeof ev.stopReason === "string" ? ev.stopReason : lastAssistantStopReason;
					const error =
						typeof ev.error === "string"
							? ev.error
							: !aborted && stopReason !== "aborted"
								? lastAssistantError
								: undefined;
					resetRunTracking();
					toolStartTimes.clear();
					lastAssistantStopReason = undefined;
					lastAssistantError = undefined;
					listener({
						type: "agent_settled",
						runId: settledRunId,
						aborted,
						willRetry: Boolean(ev.willRetry),
						...(stopReason ? { stopReason } : {}),
						...(error ? { error } : {}),
					});
				} else if (type === "compaction_start") {
					compactionNotifySeq = boundUiContext?.getNotifySeq?.() ?? 0;
					compactionAbortedByUser = false;
					const reason = typeof ev.reason === "string" ? ev.reason : "manual";
					const label =
						reason === "overflow"
							? "Context overflow detected, Auto-compacting…"
							: reason === "manual"
								? "Compacting context…"
								: "Auto-compacting…";
					boundUiContext?.setStatus("metis:compaction-active", "1");
					boundUiContext?.setWorkingMessage(label);
					boundUiContext?.setWorkingVisible(true);
				} else if (type === "compaction_end") {
					clearCompactionIndicator();
					const reason = typeof ev.reason === "string" ? ev.reason : "manual";
					if (ev.aborted) {
						const extensionNotified = (boundUiContext?.getNotifySeq?.() ?? 0) > compactionNotifySeq;
						if (compactionAbortedByUser || !extensionNotified) {
							boundUiContext?.notify(
								reason === "manual" ? "Compaction cancelled" : "Auto-compaction cancelled",
								"warning",
							);
						}
					} else if (typeof ev.errorMessage === "string" && ev.errorMessage.trim().length > 0) {
						boundUiContext?.notify(ev.errorMessage, "error");
					} else if (ev.result && typeof ev.result === "object") {
						const resObj = ev.result as Record<string, unknown>;
						const usage = resObj.usage as Record<string, unknown> | undefined;
						if (usage && typeof usage === "object") {
							const total =
								(typeof usage.totalTokens === "number" ? usage.totalTokens : 0) ||
								(typeof usage.input === "number" ? usage.input : 0) +
									(typeof usage.output === "number" ? usage.output : 0) +
									(typeof usage.cacheRead === "number" ? usage.cacheRead : 0) +
									(typeof usage.cacheWrite === "number" ? usage.cacheWrite : 0);
							const costObj = usage.cost as Record<string, unknown> | undefined;
							const costTotal = typeof costObj?.total === "number" ? costObj.total : 0;
							if (total > 0) {
								const costPart = costTotal > 0 ? ` (~$${costTotal.toFixed(4)})` : "";
								boundUiContext?.notify(
									`Compaction: ${total.toLocaleString("en-US")} tokens billed${costPart}`,
									"info",
								);
							}
						}
					}
					compactionAbortedByUser = false;
				} else if (type === "auto_retry_start") {
					const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
					const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
					const delayMs = typeof ev.delayMs === "number" ? ev.delayMs : 1000;
					startRetryCountdown(`Retrying (${attempt}/${maxAttempts})`, delayMs);
				} else if (type === "auto_retry_end") {
					clearRetryIndicator();
					if (ev.success === false) {
						const attempts = typeof ev.attempt === "number" ? ev.attempt : 1;
						const errMsg = typeof ev.finalError === "string" && ev.finalError ? ev.finalError : "Unknown error";
						boundUiContext?.notify(`Retry failed after ${attempts} attempts: ${errMsg}`, "error");
					}
				} else if (type === "summarization_retry_scheduled") {
					const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
					const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
					const delayMs = typeof ev.delayMs === "number" ? ev.delayMs : 1000;
					const label = ev.operation === "branch_summary" ? "Retrying branch summary" : "Retrying compaction";
					startRetryCountdown(`${label} (${attempt}/${maxAttempts})`, delayMs);
				} else if (type === "summarization_retry_attempt_start") {
					const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
					const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
					stopRetryTimer();
					const label =
						ev.operation === "branch_summary"
							? `Summarizing branch… (attempt ${attempt}/${maxAttempts})`
							: `Compacting context… (attempt ${attempt}/${maxAttempts})`;
					boundUiContext?.setStatus("metis:compaction-active", "1");
					boundUiContext?.setWorkingMessage(label);
					boundUiContext?.setWorkingVisible(true);
				} else if (type === "summarization_retry_finished") {
					clearCompactionIndicator();
					clearRetryIndicator();
				}
			});
			return () => {
				listeners.delete(listener);
				unsub();
			};
		},
		async bindExtensions(uiContext, mode) {
			boundUiContext = uiContext;
			runtime.setRebindSession?.(async (nextSession) => {
				stopRetryTimer();
				compactionInFlight = undefined;
				resetRunTracking();
				completions.invalidate();
				options.uiController?.cancelAllPending("session_rebind");
				await options.bridges?.onSessionTransition("session_rebind");
				await ensureBound(nextSession, uiContext, mode, uiContext.capabilities);
			});
			await ensureBound(currentSession(), uiContext, mode, uiContext.capabilities);
		},
		async onReady() {
			if (startupPromptConsumed || !options.initialPrompt) return;
			startupPromptConsumed = true;
			const runStartup = async (promptText: string, promptImages?: PiImageContent[]) => {
				const { ack, done } = startPromptRun(promptText, promptImages);
				const res = await ack;
				if (res.disposition === "error") {
					boundUiContext?.notify(res.error ?? "Failed to submit startup prompt", "error");
					return;
				}
				await done;
			};
			const { text, images, extraMessages } = options.initialPrompt;
			if ((text && text.length > 0) || (images && images.length > 0)) {
				await runStartup(text ?? "", images);
			}
			for (const msg of extraMessages ?? []) {
				if (msg.length > 0) await runStartup(msg);
			}
		},
		async prompt(req: TurnPromptPayload, _signal: AbortSignal, requestId?: string) {
			const images = await loadPromptImages(req);
			const reqMode = (req as TurnPromptPayload & { mode?: string }).mode;
			const streamingBehavior = reqMode === "steer" ? "steer" : "followUp";
			const submitLiveId = requestId ? `local-${requestId}` : undefined;
			const { ack, done } = startPromptRun(req.text, images, req.expandTemplates, streamingBehavior, submitLiveId);
			void done;
			return ack;
		},
		steer: (req) => enqueueStreamingPrompt(req, "steer"),
		followUp: (req) => enqueueStreamingPrompt(req, "followUp"),
		async clearQueue() {
			return currentSession().clearQueue?.() ?? { steering: [], followUp: [] };
		},
		async abort(targetRunId?: string) {
			if (targetRunId && currentRunId && targetRunId !== currentRunId) return;
			compactionAbortedByUser = true;
			await currentSession().abort();
			currentSession().abortCompaction?.();
			currentSession().abortRetry?.();
		},
		async abortCompaction() {
			compactionAbortedByUser = true;
			currentSession().abortCompaction?.();
		},
		async abortRetry() {
			currentSession().abortRetry?.();
		},
		async compact(customInstructions) {
			const session = currentSession();
			if (compactionInFlight || session.isCompacting) {
				boundUiContext?.notify("Compaction is already in progress (press Esc to cancel)", "info");
				return { cancelled: true };
			}
			const task = Promise.resolve(session.compact?.(customInstructions));
			compactionInFlight = task;
			try {
				const res = await task;
				if (res && typeof res === "object" && (res as Record<string, unknown>).aborted === true) {
					return { cancelled: true };
				}
				return res;
			} finally {
				if (compactionInFlight === task) compactionInFlight = undefined;
				clearCompactionIndicator();
			}
		},
		async runBash(command, excludeFromContext, signal, liveId) {
			const sess = currentSession();
			const userBashResult = await sess.extensionRunner?.emitUserBash?.({
				type: "user_bash",
				command,
				excludeFromContext,
				cwd: sess.sessionManager.getCwd?.() ?? process.cwd(),
			});
			const bashEntry = liveId ? { liveId, command } : undefined;
			if (bashEntry) pendingBashLiveIds.push(bashEntry);
			let shouldDropPending = true;
			try {
				if (userBashResult?.result !== undefined) {
					sess.recordBashResult?.(command, userBashResult.result, { excludeFromContext });
					const bashRes = userBashResult.result as { cancelled?: unknown } | null;
					shouldDropPending = Boolean(bashRes?.cancelled) || !sess.isStreaming;
					return userBashResult.result;
				}
				const result = await sess.executeBash?.(
					command,
					(chunk) => {
						if (chunk) boundUiContext?.setStatus("metis:bash-chunk", chunk.slice(-2048));
					},
					{
						excludeFromContext,
						signal,
						...(userBashResult?.operations !== undefined ? { operations: userBashResult.operations } : {}),
					},
				);
				shouldDropPending = !result || Boolean((result as { cancelled?: unknown }).cancelled) || !sess.isStreaming;
				return result;
			} finally {
				if (bashEntry && shouldDropPending) {
					const idx = pendingBashLiveIds.indexOf(bashEntry);
					if (idx >= 0) pendingBashLiveIds.splice(idx, 1);
				}
			}
		},
		async abortBash() {
			currentSession().abortBash?.();
		},
		async handleControlOp(type, payload, signal) {
			const session = currentSession();
			const params = extractOpParams(payload);
			const listSerializedModels = async () => {
				const models = await resolveAvailableModels(runtime.services.modelRuntime);
				const scoped = await resolveActiveScopedModels(
					session,
					models,
					runtime.services.settingsManager,
					runtime.services.modelRuntime,
					options.resolveModelScope,
				);
				return {
					models: models.map((m) => serializeModelChoice(m, session.model)),
					...(scoped.hasScope ? { scopedModels: scoped.entries.map((e) => `${e.model.provider}/${e.model.id}`) } : {}),
				};
			};
			const runReplaceOp = (res: { cancelled: boolean; selectedText?: string }) => ({
				...res,
				replaced: !res.cancelled,
			});

			switch (type) {
				case "models.list":
					return listSerializedModels();
				case "models.refresh":
					lastScopedSnapshot = undefined;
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
					await session.setModel(found, params.persist === true ? { persist: true } : undefined);
					return serializeModelChoice(found, found);
				}
				case "model.cycle": {
					if (!session.cycleModel) throw new UnsupportedControlOpError(type);
					const dir = params.direction === "backward" ? "backward" : "forward";
					return (await session.cycleModel(dir)) ?? { unchanged: true };
				}
				case "thinking.set": {
					if (typeof params.level !== "string" || !session.setThinkingLevel) throw new UnsupportedControlOpError(type);
					session.setThinkingLevel(params.level, params.persist === true ? { persist: true } : undefined);
					return { level: session.getThinkingLevel?.() ?? session.thinkingLevel ?? params.level };
				}
				case "scoped_models.get": {
					const { models, snapshot } = await getScopedModelsResponse(
						session,
						runtime.services.settingsManager,
						runtime.services.modelRuntime,
						options.resolveModelScope,
					);
					lastScopedSnapshot = snapshot;
					return { models };
				}
				case "scoped_models.set": {
					const { response, snapshot } = await applyScopedModelsUpdate(
						session,
						params.models,
						lastScopedSnapshot,
						runtime.services.settingsManager,
						runtime.services.modelRuntime,
						options.resolveModelScope,
					);
					lastScopedSnapshot = snapshot;
					return response;
				}
				case "thinking.cycle": {
					if (!session.cycleThinkingLevel) throw new UnsupportedControlOpError(type);
					const level = session.cycleThinkingLevel();
					return { level: level ?? null, supported: level !== undefined };
				}
				case "session.list": {
					const cwd = session.sessionManager.getCwd?.() ?? process.cwd();
					const resolvedCwd = path.resolve(cwd);
					const scope: "local" | "all" =
						params.scope === "global" || params.scope === "all" ? "all" : "local";
					const rawCursor = typeof params.cursor === "string" ? Number(params.cursor) : Number(params.offset ?? 0);
					const start = Number.isInteger(rawCursor) && rawCursor >= 0 ? rawCursor : 0;
					const sessions = await listAvailableSessions(scope, start === 0, signal);
					const clampedStart = Math.min(start, sessions.length);
					const requestedBytes = typeof params.maxBytes === "number" ? Math.floor(params.maxBytes) : RESUME_PAGE_MAX_BYTES;
					const byteBudget = Math.min(Math.max(requestedBytes, RESUME_PAGE_MIN_BYTES), RESUME_PAGE_MAX_BYTES);
					const page: Array<Record<string, unknown>> = [];
					let usedBytes = 256;
					let next = clampedStart;
					while (next < sessions.length) {
						const s = sessions[next]!;
						const item = {
							sessionId: s.id,
							id: s.id,
							path: s.path,
							cwd: s.cwd,
							...(s.name ? { name: s.name } : {}),
							...(s.parentSessionPath ? { parentSessionPath: s.parentSessionPath } : {}),
							updatedAtMs: toEpochMs(s.modified),
							messageCount: s.messageCount,
							preview: firstLinePreview(s.firstMessage, 120) || s.id,
							isLocal: !s.cwd || path.resolve(s.cwd) === resolvedCwd,
						};
						const itemBytes = Buffer.byteLength(JSON.stringify(item), "utf8") + 2;
						if (page.length > 0 && usedBytes + itemBytes > byteBudget) break;
						page.push(item);
						usedBytes += itemBytes;
						next += 1;
					}
					const hasMore = next < sessions.length;
					return {
						scope: scope === "all" ? "global" : "local",
						sessions: page,
						total: sessions.length,
						hasMore,
						...(hasMore ? { nextCursor: String(next) } : {}),
						currentSessionPath: session.sessionManager.getSessionFile?.(),
						capabilities: { rename: true, delete: true },
					};
				}
				case "session.rename":
				case "session.delete": {
					const targetId = typeof params.sessionId === "string" ? params.sessionId : "";
					let targetPath = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : undefined;
					if (!targetPath && targetId) targetPath = sessionPathById.get(targetId);
					const currentPath = session.sessionManager.getSessionFile?.();
					const isCurrent = Boolean(
						currentPath &&
							((targetPath && path.resolve(currentPath) === path.resolve(targetPath)) ||
								(targetId && targetId === session.sessionManager.getSessionId())),
					);
					if (type === "session.rename") {
						const nextName = typeof params.name === "string" ? params.name.trim() : "";
						if (isCurrent) {
							session.sessionManager.appendSessionInfo?.(nextName);
						} else if (targetPath && existsSync(targetPath)) {
							await renameSessionFileOnDisk(targetPath, nextName);
						} else {
							throw new Error(`Session not found: ${targetId}`);
						}
						invalidateSessionListCache();
						return { ok: true, name: nextName };
					}
					if (isCurrent) throw new Error("Cannot delete the currently active session");
					if (!targetPath || !existsSync(targetPath)) throw new Error(`Session not found: ${targetId}`);
					await deleteSessionFileOnDisk(targetPath, options.agentDir);
					invalidateSessionListCache();
					return { ok: true, deleted: targetPath };
				}
				case "session.new":
					if (!runtime.newSession) throw new UnsupportedControlOpError(type);
					lastScopedSnapshot = undefined;
					invalidateSessionListCache();
					return runReplaceOp(await runtime.newSession());
				case "session.switch": {
					if (!runtime.switchSession) throw new UnsupportedControlOpError(type);
					let targetPath = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : undefined;
					if (!targetPath && typeof params.sessionId === "string" && params.sessionId) {
						targetPath = sessionPathById.get(params.sessionId);
						if (!targetPath) {
							const listed = await listAvailableSessions("local", true, signal);
							targetPath = listed.find((s) => s.id === params.sessionId || s.path === params.sessionId)?.path;
						}
						if (!targetPath && options.listAllSessions) {
							const listedAll = await listAvailableSessions("all", true, signal);
							targetPath = listedAll.find((s) => s.id === params.sessionId || s.path === params.sessionId)?.path;
						}
					}
					if (!targetPath) throw new Error(`Session not found: ${String(params.sessionId ?? "")}`);
					lastScopedSnapshot = undefined;
					invalidateSessionListCache();
					return runReplaceOp(await runtime.switchSession(targetPath));
				}
				case "session.import_jsonl": {
					if (!runtime.importFromJsonl) throw new UnsupportedControlOpError(type);
					const inputPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
					if (!inputPath) throw new Error("Usage: /import <path.jsonl>");
					const cwdOverride = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
					if (params.confirm === true && params.confirmed !== true && boundUiContext) {
						const existing = session.sessionManager.getEntriesMetadata?.() ?? [];
						if (existing.length > 0) {
							const proceed = await boundUiContext.confirm(
								"Import session",
								`Replace current session with ${path.basename(inputPath)}?`,
							);
							if (!proceed) return { cancelled: true, replaced: false };
						}
					}
					lastScopedSnapshot = undefined;
					invalidateSessionListCache();
					try {
						return runReplaceOp(await runtime.importFromJsonl(inputPath, cwdOverride));
					} catch (err) {
						const fallbackCwd =
							err && typeof err === "object"
								? (err as { issue?: { fallbackCwd?: unknown } }).issue?.fallbackCwd
								: undefined;
						if (typeof fallbackCwd === "string" && fallbackCwd && !cwdOverride && boundUiContext) {
							const currentCwd = session.sessionManager.getCwd?.() || process.cwd();
							const optFallback = `Use fallback directory (${fallbackCwd})`;
							const optCurrent = `Use current directory (${currentCwd})`;
							const optionsList =
								fallbackCwd === currentCwd ? [optFallback, "Cancel"] : [optFallback, optCurrent, "Cancel"];
							const picked = await boundUiContext.select("Imported session directory not found", optionsList);
							if (picked === optFallback) return runReplaceOp(await runtime.importFromJsonl(inputPath, fallbackCwd));
							if (picked === optCurrent) return runReplaceOp(await runtime.importFromJsonl(inputPath, currentCwd));
							return { cancelled: true, replaced: false };
						}
						throw err;
					}
				}
				case "session.fork": {
					if (!runtime.fork) throw new UnsupportedControlOpError(type);
					let entryId = typeof params.entryId === "string" && params.entryId ? params.entryId : undefined;
					if (!entryId) {
						const forkable = session.getUserMessagesForForking?.() ?? [];
						if (forkable.length === 0) throw new Error("No messages to fork from");
						if (!boundUiContext) throw new Error("session.fork requires entryId");
						const labels = forkable.map((m, idx) => `${idx + 1}. ${firstLinePreview(m.text, 80) || m.entryId}`);
						const picked = await boundUiContext.select("Select message to fork from", labels);
						if (!picked) return { cancelled: true, replaced: false };
						const idx = labels.indexOf(picked);
						if (idx < 0) return { cancelled: true, replaced: false };
						entryId = forkable[idx]!.entryId;
					}
					const forked = await runtime.fork(entryId);
					if (!forked.cancelled && forked.selectedText && boundUiContext) {
						boundUiContext.setEditorText(forked.selectedText);
					}
					invalidateSessionListCache();
					return runReplaceOp(forked);
				}
				case "session.clone": {
					if (!runtime.fork) throw new UnsupportedControlOpError(type);
					const leafId = session.sessionManager.getLeafId();
					if (!leafId) throw new Error("Nothing to clone yet");
					invalidateSessionListCache();
					return runReplaceOp(await runtime.fork(leafId, { position: "at" }));
				}
				case "session.navigate_tree": {
					if (typeof params.targetId !== "string" || !session.navigateTree) throw new UnsupportedControlOpError(type);
					if (session.isStreaming) await session.abort();
					const navOpts: Record<string, unknown> = {};
					if (typeof params.summarize === "boolean") navOpts.summarize = params.summarize;
					if (typeof params.customInstructions === "string" && params.customInstructions.trim()) {
						navOpts.customInstructions = params.customInstructions.trim();
					}
					return Object.keys(navOpts).length > 0
						? session.navigateTree(params.targetId, navOpts)
						: session.navigateTree(params.targetId);
				}
				case "trust.get": {
					const activeCwd = session.sessionManager.getCwd?.();
					const cwd = activeCwd || (typeof params.cwd === "string" && params.cwd ? params.cwd : process.cwd());
					return { cwd, trusted: Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true) };
				}
				case "trust.set": {
					const activeCwd = session.sessionManager.getCwd?.();
					const cwd = activeCwd || (typeof params.cwd === "string" && params.cwd ? params.cwd : process.cwd());
					const trusted = Boolean(params.trusted);
					const remember = params.remember !== false;
					if (session.isStreaming || session.isCompacting) {
						throw new Error("Wait for the current response to finish before reloading.");
					}
					lastScopedSnapshot = undefined;
					if (options.setProjectTrust) {
						const prevTrusted = Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
						await clearUiForReload(options.uiController?.markTransitionStart(), () =>
							runtime.services.settingsManager.setProjectTrusted?.(trusted),
						);
						completions.invalidate();
						try {
							return { cwd, trusted: await options.setProjectTrust(cwd, trusted, remember) };
						} catch (err) {
							runtime.services.settingsManager.setProjectTrusted?.(prevTrusted);
							throw err;
						} finally {
							extRender?.refreshTheme(undefined, true);
							completions.invalidate();
						}
					}
					runtime.services.settingsManager.setProjectTrusted?.(trusted);
					if (remember) options.persistProjectTrust?.(cwd, trusted);
					await reloadSession(session);
					completions.invalidate();
					return { cwd, trusted: Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? trusted) };
				}
				case "session.reload":
					if (!session.reload) throw new UnsupportedControlOpError(type);
					await reloadAndInvalidate(session);
					return { reloaded: true };
				case "session.set_name":
					if (typeof params.name !== "string") throw new UnsupportedControlOpError(type);
					session.sessionManager.appendSessionInfo?.(params.name);
					return { name: params.name };
				case "session.set_label": {
					const entryId = typeof params.entryId === "string" ? params.entryId.trim() : "";
					if (!entryId || !session.sessionManager.appendLabelChange) throw new UnsupportedControlOpError(type);
					const rawLabel = typeof params.label === "string" ? params.label.trim() : "";
					const label = rawLabel.length > 0 ? rawLabel : undefined;
					session.sessionManager.appendLabelChange(entryId, label);
					return { entryId, label: label ?? null };
				}
				case "session.stats":
					if (!session.getSessionStats) throw new UnsupportedControlOpError(type);
					return enrichSessionStatsByModel(session, session.getSessionStats());
				case "session.context_usage": {
					const usage = session.getContextUsage?.();
					return usage && typeof usage === "object" ? usage : { tokens: 0, contextWindow: 0, percent: 0 };
				}
				case "session.cache_waste":
					return { breakdown: [], supported: false };
				case "session.export_html": {
					if (!session.exportToHtml) throw new UnsupportedControlOpError(type);
					const outPath = (typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "") || undefined;
					const themeName = runtime.services.settingsManager.getTheme?.();
					return { path: await session.exportToHtml(outPath, themeName ? { themeName } : undefined) };
				}
				case "session.export_jsonl": {
					if (!session.exportToJsonl) throw new UnsupportedControlOpError(type);
					const outPath = (typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "") || undefined;
					return { path: session.exportToJsonl(outPath) };
				}
				case "shortcuts.list": {
					const effectiveKeybindings = loadEffectivePiKeybindings(options.agentDir);
					const shortcuts = readExtensionShortcuts(session, effectiveKeybindings).map(({ key, description }) => ({
						key,
						description,
					}));
					return { shortcuts, effectiveKeybindings };
				}
				case "shortcut.invoke": {
					const rawKey = typeof params.key === "string" ? normalizeKeyId(params.key) : "";
					if (!rawKey) return { handled: false };
					const effectiveKeybindings = loadEffectivePiKeybindings(options.agentDir);
					const match = readExtensionShortcuts(session, effectiveKeybindings).find(
						(entry) => normalizeKeyId(entry.key) === rawKey,
					);
					if (!match?.handler) return { handled: false };
					const ctx =
						session.extensionRunner?.createContext?.() ?? {
							ui: boundUiContext,
							mode: "native-ui",
							hasUI: Boolean(boundUiContext),
							cwd: session.sessionManager.getCwd?.() ?? process.cwd(),
							sessionManager: session.sessionManager,
							model: session.model,
							scopedModels: session.scopedModels ?? [],
							thinkingLevel: session.getThinkingLevel?.() ?? session.thinkingLevel ?? "off",
							isIdle: () => !session.isStreaming,
							isProjectTrusted: () => Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true),
							hasPendingMessages: () => false,
							abort: () => {
								void session.abort?.();
							},
						};
					await match.handler(ctx);
					return { handled: true };
				}
				case "settings.get": {
					const settings = readHostSettings(runtime.services.settingsManager, options.agentDir);
					const effectiveKeybindings = loadEffectivePiKeybindings(options.agentDir);
					const extensionShortcuts = readExtensionShortcuts(session, effectiveKeybindings).map(
						({ key, description }) => ({ key, description }),
					);
					const availableThinkingLevels =
						typeof session.getAvailableThinkingLevels === "function"
							? [...session.getAvailableThinkingLevels()]
							: session.model?.reasoning === false
								? ["off"]
								: undefined;
					const availableThemes = extRender
						? extRender.listThemes().map((t) => t.name)
						: ["metis-pi", "dark", "light"];
					return {
						theme: "metis-pi",
						...settings,
						availableThemes,
						effectiveKeybindings,
						...(extensionShortcuts.length > 0 ? { extensionShortcuts } : {}),
						...(availableThinkingLevels && availableThinkingLevels.length > 0 ? { availableThinkingLevels } : {}),
					};
				}
				case "settings.update": {
					const patch =
						params.patch && typeof params.patch === "object"
							? (params.patch as Record<string, unknown>)
							: params;
					await applyHostSettingsPatch(runtime.services.settingsManager, patch, options.agentDir);
					if (typeof patch.theme === "string") extRender?.refreshTheme(patch.theme);
					return { updated: true, settings: readHostSettings(runtime.services.settingsManager, options.agentDir) };
				}
				case "auth.list_providers":
					return auth.listProviders();
				case "auth.list_credentials":
					return auth.listCredentials();
				case "auth.login_begin": {
					const provider = typeof params.provider === "string" ? params.provider.trim() : "";
					if (!provider) throw new Error("auth.login_begin requires a provider");
					return auth.loginBegin(provider);
				}
				case "auth.login_reply": {
					const loginId = typeof params.loginId === "string" ? params.loginId : "";
					if (!loginId) throw new Error("auth.login_reply requires loginId");
					const value = typeof params.value === "string" ? params.value : undefined;
					return auth.loginReply(loginId, value, Boolean(params.cancelled));
				}
				case "auth.login_cancel": {
					const loginId = typeof params.loginId === "string" ? params.loginId : "";
					return auth.loginCancel(loginId);
				}
				case "auth.logout": {
					const provider = typeof params.provider === "string" ? params.provider.trim() : "";
					if (!provider) throw new Error("auth.logout requires a provider");
					return auth.logout(provider);
				}
				default:
					throw new UnsupportedControlOpError(type);
			}
		},
		queryCompletions(req: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload> {
			return completions.query(req, signal, currentSession(), auth, runtime.services.modelRuntime);
		},
		enrichHistoryItem(entry, entryId, findToolArgs) {
			if (!extRender) return entry;
			return extRender.enrichHistoryBody(entry, entryId, findToolArgs).body;
		},
		renderLiveTool(input) {
			if (!extRender) return undefined;
			if (input.args !== undefined) extRender.recordToolArgs(input.toolCallId, input.toolName, input.args);
			const lines = extRender.renderTool({
				toolCallId: input.toolCallId,
				toolName: input.toolName,
				args: input.args,
				result: input.result,
				isError: input.isError,
				isPartial: input.isPartial,
				durationMs: input.durationMs,
			});
			return lines ? { lines, width: extRender.currentWidth } : undefined;
		},
		async dispose() {
			stopRetryTimer();
			compactionInFlight = undefined;
			extRender?.dispose("session_dispose");
			options.uiController?.attachExtensionAdapter(undefined);
			auth.dispose();
			runtime.setRebindSession?.(undefined);
			await runtime.dispose();
		},
	};
}

let extensionsBundlePreloaded = false;

function preloadExtensionsBundleBestEffort(): void {
	if (extensionsBundlePreloaded) return;
	extensionsBundlePreloaded = true;
	try {
		const here = path.dirname(fileURLToPath(import.meta.url));
		const candidates = [
			path.resolve(here, "../../extensions-bundle/dist/metis-extensions.mjs"),
			path.resolve(here, "../extensions-bundle/dist/metis-extensions.mjs"),
		];
		for (const candidate of candidates) {
			if (existsSync(candidate)) {
				void import(pathToFileURL(candidate).href).catch(() => {});
				return;
			}
		}
	} catch {}
}

export function createPiNativeHostBootstrap(
	cliArgs: NativeHostCliArgs,
	options?: { preloadedHeadless?: Promise<PiHeadlessModule> },
) {
	return async (ctx: HostBootstrapContext): Promise<HeadlessSessionAdapter> => {
		registerGlobalSessionStoreBridge();
		const mod = await (options?.preloadedHeadless ?? loadPiHeadlessModule());
		const listLocalSessions: PiSessionLister | undefined = mod.SessionManager
			? (cwd, sessionDir, signal) =>
					mod.SessionManager!.list(cwd, sessionDir, undefined, signal, { includeMessageText: false })
			: undefined;
		const listAllSessions: PiSessionLister | undefined = mod.SessionManager
			? (cwd, sessionDir, signal) =>
					mod.SessionManager!.listAll
						? mod.SessionManager!.listAll(sessionDir, undefined, signal, { includeMessageText: false })
						: mod.SessionManager!.list(cwd, sessionDir, undefined, signal, { includeMessageText: false })
			: undefined;
		let effectivePiArgs = cliArgs.piArgs;
		if (effectivePiArgs.includes("--prewarm-resume")) {
			preloadExtensionsBundleBestEffort();
			const stripped = effectivePiArgs.filter((arg) => arg !== "--prewarm-resume" && arg !== "-r" && arg !== "--resume");
			const pick = await ctx.requestBootDecision({
				kind: "resume",
				cwd: process.cwd(),
				title: "__metis_prewarm_resume__",
				options: [{ id: "__prewarm_resume__", label: "Prewarm Resume" }],
			});
			if (!pick.accepted || pick.cancelled || !pick.choiceId?.startsWith("__session__:")) {
				const cancelledErr = new Error("Resume cancelled") as Error & { code: string };
				cancelledErr.code = "BOOT_CANCELLED";
				throw cancelledErr;
			}
			const selectedPath = pick.choiceId.slice("__session__:".length);
			effectivePiArgs = [...stripped, "--session", selectedPath];
		}
		let bootCancelledMessage: string | undefined;
		let result: Awaited<ReturnType<PiHeadlessModule["bootstrapNativeHostRuntime"]>>;
		try {
			result = await mod.bootstrapNativeHostRuntime(effectivePiArgs, {
				cwd: process.cwd(),
				prompter: createBootPrompter(ctx, listLocalSessions, listAllSessions, (msg) => {
					bootCancelledMessage = msg;
				}),
			});
		} catch (err) {
			if (bootCancelledMessage) {
				const cancelledErr = new Error(bootCancelledMessage) as Error & { code: string };
				cancelledErr.code = "BOOT_CANCELLED";
				throw cancelledErr;
			}
			throw err;
		}
		const diagnostics: DiagnosticItem[] = (result.startupDiagnostics ?? []).map((d) => ({
			level: d.type === "error" ? "error" : d.type === "warning" ? "warning" : "info",
			message: d.message,
		}));
		let initialPrompt: StartupPromptSpec | undefined;
		const parsed = result.parsed;
		if (parsed && ((parsed.messages?.length ?? 0) > 0 || (parsed.fileArgs?.length ?? 0) > 0)) {
			const prepared = mod.prepareInitialMessage
				? await mod.prepareInitialMessage(parsed)
				: { initialMessage: parsed.messages?.shift(), initialImages: undefined };
			initialPrompt = {
				...(prepared.initialMessage !== undefined ? { text: prepared.initialMessage } : {}),
				...(prepared.initialImages ? { images: prepared.initialImages } : {}),
				...(parsed.messages && parsed.messages.length > 0 ? { extraMessages: [...parsed.messages] } : {}),
			};
		}
		const persistProjectTrust = mod.ProjectTrustStore
			? (cwd: string, trusted: boolean) => {
					const store = new mod.ProjectTrustStore!(mod.getAgentDir?.());
					if (store.set) store.set(cwd, trusted);
					else if (trusted && store.trust) store.trust(cwd);
					else if (!trusted && store.deny) store.deny(cwd);
					else if (!trusted && store.revoke) store.revoke(cwd);
				}
			: undefined;
		return adaptRuntimeToAdapter(result.runtime, diagnostics, {
			listSessions: listLocalSessions,
			listAllSessions,
			sessionDir: result.sessionDir,
			initialPrompt,
			sendAuthResult: ctx.sendAuthResult,
			runSessionTransition: ctx.runSessionTransition,
			persistProjectTrust,
			setProjectTrust: result.setProjectTrust,
			resolveModelScope: mod.resolveModelScopeWithDiagnostics,
			uiController: ctx.uiController,
			bridges: ctx.bridges,
			agentDir: mod.getAgentDir?.(),
		});
	};
}

export async function runNativeHostCli(argv: readonly string[] = process.argv.slice(2)): Promise<void> {
	const cliArgs = parseNativeHostArgs(argv);
	const preloadedHeadless = loadPiHeadlessModule();
	preloadedHeadless.catch(() => {});
	if (cliArgs.piArgs.includes("--prewarm-resume")) {
		preloadExtensionsBundleBestEffort();
	}
	await startNativeHost(cliArgs, createPiNativeHostBootstrap(cliArgs, { preloadedHeadless }));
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
