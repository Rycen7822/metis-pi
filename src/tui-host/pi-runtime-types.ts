import type { PiAuthRuntimeLike } from "./auth-ops.ts";
import type { HostBootstrapContext } from "./host-server.ts";
import type { MetisBridgeRegistry } from "./metis-bridges/registry.ts";
import type { NativeUiController } from "./native-ui-context.ts";

export interface PiEntryAppendedEvent {
	entry: {
		id: string;
		parentId?: string | null;
		type: string;
		message?: unknown;
		customType?: string;
		display?: boolean;
	};
	durability: "memory" | "written" | "synced";
	clientSubmissionId?: string;
}

export interface PiSessionManagerLike {
	getSessionId(): string;
	getLeafId(): string | null;
	getCwd?(): string;
	getSessionDir?(): string;
	getSessionFile?(): string | undefined;
	getCustomSessionDir?(): string | undefined;
	getEntryMetadata(id: string): unknown;
	getEntriesMetadata(): unknown[];
	getBranchMetadata(fromId?: string | null): unknown[];
	getActiveWindowBranch?(fromId?: string): { path: unknown[]; stoppedAtHotTail: boolean };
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
	appendLabelChange?(targetId: string, label: string | undefined): string;
}

export interface PiImageContent {
	type: "image";
	data: string;
	mimeType: string;
}

export interface PiRegisteredCommandLike {
	name: string;
	invocationName?: string;
	description?: string;
	argumentHint?: string;
	getArgumentCompletions?: (
		argumentPrefix: string,
	) =>
		| Array<{ value: string; label?: string; description?: string }>
		| null
		| undefined
		| Promise<Array<{ value: string; label?: string; description?: string }> | null | undefined>;
}

export interface PiAgentSessionLike {
	readonly sessionManager: PiSessionManagerLike;
	readonly model?: { provider?: string; id?: string; name?: string; reasoning?: boolean };
	readonly isStreaming?: boolean;
	readonly extensionRunner?: {
		getRegisteredCommands?(): readonly PiRegisteredCommandLike[];
		getShortcuts?(resolvedKeybindings?: Record<string, string[]>):
			| ReadonlyMap<string, { description?: string; handler?: (ctx: unknown) => Promise<void> | void }>
			| Record<string, { description?: string; handler?: (ctx: unknown) => Promise<void> | void }>;
		createContext?(): unknown;
		emitUserBash?(event: { type: "user_bash"; command: string; excludeFromContext: boolean; cwd: string }): Promise<{
			result?: unknown;
			operations?: unknown;
		} | undefined>;
	};
	readonly promptTemplates?: ReadonlyArray<{ name: string; description?: string }>;
	readonly resourceLoader?: {
		getSkills?(): { skills?: ReadonlyArray<{ name: string; description?: string }> };
	};
	subscribe(listener: (event: Record<string, unknown>) => void): () => void;
	bindExtensions(bindings: {
		uiContext: unknown;
		mode: "native-ui";
		uiCapabilities?: readonly string[];
		commandContextActions?: {
			waitForIdle: () => Promise<void>;
			newSession: (options?: Record<string, unknown>) => Promise<{ cancelled: boolean }>;
			fork: (entryId: string, options?: Record<string, unknown>) => Promise<{ cancelled: boolean }>;
			navigateTree: (targetId: string, options?: Record<string, unknown>) => Promise<{ cancelled: boolean }>;
			switchSession: (sessionPath: string, options?: Record<string, unknown>) => Promise<{ cancelled: boolean }>;
			reload: () => Promise<void>;
		};
		onError?: (err: { extensionPath?: string; event?: string; error?: string }) => void;
	}): Promise<void>;
	waitForIdle?(): Promise<void>;
	prompt(
		text: string,
		options?: {
			images?: PiImageContent[];
			expandPromptTemplates?: boolean;
			streamingBehavior?: "steer" | "followUp";
			preflightResult?: (result: "handled" | "queued" | "started") => void;
			clientSubmissionId?: string;
		},
	): Promise<void>;
	steer?(text: string, images?: PiImageContent[]): Promise<void>;
	followUp?(text: string, images?: PiImageContent[]): Promise<void>;
	clearQueue?(): { steering: string[]; followUp: string[] } | void;
	abort(): Promise<void>;
	abortCompaction?(): void;
	abortRetry?(): void;
	readonly isCompacting?: boolean;
	compact?(customInstructions?: string): Promise<unknown>;
	executeBash?(
		command: string,
		onChunk?: (chunk: string) => void,
		options?: { excludeFromContext?: boolean; signal?: AbortSignal; operations?: unknown },
	): Promise<unknown>;
	recordBashResult?(
		command: string,
		result: unknown,
		options?: { excludeFromContext?: boolean },
	): void;
	abortBash?(): void;
	setModel?(model: unknown, options?: { persist?: boolean }): Promise<void>;
	cycleModel?(direction?: "forward" | "backward"): Promise<unknown>;
	readonly thinkingLevel?: string;
	getThinkingLevel?(): string;
	getAvailableThinkingLevels?(): readonly string[];
	setThinkingLevel?(level: string, options?: { persist?: boolean }): void;
	cycleThinkingLevel?(): unknown;
	readonly sessionName?: string;
	readonly scopedModels?: ReadonlyArray<{ model: PiModelLike; thinkingLevel?: string }>;
	setScopedModels?(scopedModels: Array<{ model: PiModelLike; thinkingLevel?: string }>): void;
	exportToHtml?(outputPath?: string, options?: { themeName?: string }): Promise<string>;
	exportToJsonl?(outputPath?: string): string;
	navigateTree?(targetId: string, options?: Record<string, unknown>): Promise<unknown>;
	getUserMessagesForForking?(): Array<{ entryId: string; text: string }>;
	getSessionStats?(): unknown;
	getContextUsage?(): { tokens?: number; contextWindow?: number; percent?: number } | undefined;
	reload?(options?: { beforeSessionStart?: () => Promise<void> | void }): Promise<void>;
}

export interface PiModelLike {
	provider: string;
	id: string;
	name?: string;
	label?: string;
	rank?: number;
	contextWindow?: number;
	reasoning?: boolean;
	cost?: { input?: number; output?: number; cacheRead?: number; cacheWrite?: number };
}

export interface PiModelRuntimeLike extends PiAuthRuntimeLike {
	ensureAllBuiltinsLoaded?(): Promise<void>;
	getAvailable?(): Promise<readonly PiModelLike[]>;
	getAvailableSnapshot?(): readonly PiModelLike[];
	getAllModels?(): readonly PiModelLike[];
	getModel?(providerId: string, modelId: string): PiModelLike | undefined;
	refresh?(options?: { allowNetwork?: boolean; providers?: readonly string[]; signal?: AbortSignal }): Promise<unknown>;
}

export interface PiSettingsManagerLike {
	isProjectTrusted?(): boolean;
	setProjectTrusted?(trusted: boolean): void;
	getOrCreateDeviceId?(): string;
	getSettings?(): Record<string, unknown>;
	applyOverrides?(overrides: Record<string, unknown>): void;
	flush?(): Promise<void>;
	getCompactionEnabled?(): boolean;
	setCompactionEnabled?(enabled: boolean): void;
	getRetryEnabled?(): boolean;
	setRetryEnabled?(enabled: boolean): void;
	getHideThinkingBlock?(): boolean;
	setHideThinkingBlock?(hide: boolean): void;
	getShowImages?(): boolean;
	setShowImages?(show: boolean): void;
	getImageAutoResize?(): boolean;
	setImageAutoResize?(enabled: boolean): void;
	getBlockImages?(): boolean;
	setBlockImages?(blocked: boolean): void;
	getEnableSkillCommands?(): boolean;
	setEnableSkillCommands?(enabled: boolean): void;
	getFullscreenCopyOnSelect?(): boolean;
	setFullscreenCopyOnSelect?(enabled: boolean): void;
	getShowHardwareCursor?(): boolean;
	setShowHardwareCursor?(enabled: boolean): void;
	getEditorPaddingX?(): number;
	setEditorPaddingX?(padding: number): void;
	getAutocompleteMaxVisible?(): number;
	setAutocompleteMaxVisible?(maxVisible: number): void;
	getFullscreenScrollbar?(): string;
	setFullscreenScrollbar?(mode: string): void;
	getDoubleEscapeAction?(): string;
	setDoubleEscapeAction?(action: string): void;
	getTheme?(): string | undefined;
	setTheme?(theme: string): void;
	getSteeringMode?(): string;
	setSteeringMode?(mode: string): void;
	getFollowUpMode?(): string;
	setFollowUpMode?(mode: string): void;
	getExternalEditor?(): string | undefined;
	setExternalEditor?(editor: string): void;
	getEnabledModels?(): string[] | undefined;
	setEnabledModels?(patterns: string[] | undefined): void;
}

export interface PiRuntimeLike {
	readonly session: PiAgentSessionLike;
	readonly services: {
		settingsManager: PiSettingsManagerLike;
		modelRuntime?: PiModelRuntimeLike;
	};
	setRebindSession?(fn?: (session: PiAgentSessionLike) => Promise<void>): void;
	newSession?(options?: Record<string, unknown>): Promise<{ cancelled: boolean }>;
	switchSession?(sessionPath: string, options?: Record<string, unknown>): Promise<{ cancelled: boolean }>;
	importFromJsonl?(inputPath: string, cwdOverride?: string): Promise<{ cancelled: boolean }>;
	fork?(
		entryId: string,
		options?: { position?: "before" | "at" } & Record<string, unknown>,
	): Promise<{ cancelled: boolean; selectedText?: string }>;
	dispose(): Promise<void>;
}

export interface PiSessionInfoLike {
	id: string;
	path: string;
	cwd: string;
	name?: string;
	modified?: Date | string | number;
	messageCount: number;
	firstMessage: string;
	parentSessionPath?: string;
}

export type PiSessionLister = (
	cwd: string,
	sessionDir?: string,
	signal?: AbortSignal,
) => Promise<readonly PiSessionInfoLike[]>;

export interface StartupPromptSpec {
	text?: string;
	images?: PiImageContent[];
	extraMessages?: string[];
}

export type PiScopedModelEntry = { model: PiModelLike; thinkingLevel?: string };
export type PiModelScopeResolver = (
	patterns: string[],
	modelRuntime: PiModelRuntimeLike,
) => Promise<{ scopedModels: readonly PiScopedModelEntry[] }>;

export interface AdaptRuntimeOptions {
	listSessions?: PiSessionLister;
	listAllSessions?: PiSessionLister;
	sessionDir?: string;
	initialPrompt?: StartupPromptSpec;
	sendAuthResult?: HostBootstrapContext["sendAuthResult"];
	runSessionTransition?: HostBootstrapContext["runSessionTransition"];
	persistProjectTrust?: (cwd: string, trusted: boolean) => void;
	setProjectTrust?: (cwd: string, trusted: boolean, remember?: boolean) => Promise<boolean>;
	resolveModelScope?: PiModelScopeResolver;
	uiController?: NativeUiController;
	bridges?: MetisBridgeRegistry;
	agentDir?: string;
}
