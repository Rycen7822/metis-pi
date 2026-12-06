export const PROTOCOL_MAJOR = 1;
export const PROTOCOL_MINOR = 0;

export const DEFAULT_MAX_JSON_LINE_BYTES = 1024 * 1024;
export const DEFAULT_MAX_BINARY_FRAME_BYTES = 16 * 1024 * 1024;
export const DEFAULT_MAX_PAGE_ITEMS = 64;
export const DEFAULT_MAX_PAGE_BYTES = 128 * 1024;
export const DEFAULT_MAX_CONCURRENT_PAGES = 2;
export const DEFAULT_CONTROL_CREDIT_BYTES = 256 * 1024;
export const DEFAULT_DATA_CREDIT_BYTES = 512 * 1024;
export const BINARY_FRAME_SENTINEL = 0x00;
export const BINARY_HEADER_BYTES = 5;

export const KNOWN_LANES = ["control", "data"] as const;
export type KnownLane = (typeof KNOWN_LANES)[number];
export type Lane = KnownLane | (string & {});

export const KNOWN_BOOT_DECISION_KINDS = [
	"trust",
	"resume",
	"missing_cwd",
	"first_time",
	"cross_project_session",
] as const;
export type BootDecisionKind = (typeof KNOWN_BOOT_DECISION_KINDS)[number] | (string & {});

export const KNOWN_HISTORY_VIEW_KINDS = ["chat", "branch", "tree", "model_projection"] as const;
export type HistoryViewKind = (typeof KNOWN_HISTORY_VIEW_KINDS)[number] | (string & {});

export const KNOWN_DURABILITIES = ["memory", "written", "synced"] as const;
export type Durability = (typeof KNOWN_DURABILITIES)[number] | (string & {});

export const KNOWN_COORD_UNITS = ["utf8_byte", "utf16_code_unit"] as const;
export type CoordUnit = (typeof KNOWN_COORD_UNITS)[number] | (string & {});

export const KNOWN_DECISION_KINDS = [
	"permission",
	"select",
	"confirm",
	"input",
	"editor",
	"form",
	"questionnaire",
] as const;
export type DecisionKind = (typeof KNOWN_DECISION_KINDS)[number] | (string & {});

export const KNOWN_BLOCKED_KINDS = ["permission", "question", "login", "input"] as const;
export type BlockedKind = (typeof KNOWN_BLOCKED_KINDS)[number] | (string & {});

export const KNOWN_NATIVE_VIEW_KINDS = ["btw", "agents", "goal", "bg_shell", "mcp", "custom_providers", "usage", "context_view"] as const;
export type NativeViewKind = (typeof KNOWN_NATIVE_VIEW_KINDS)[number] | (string & {});

export const KNOWN_NOTIFY_LEVELS = ["info", "warning", "error"] as const;
export type NotifyLevel = (typeof KNOWN_NOTIFY_LEVELS)[number] | (string & {});

export const KNOWN_WIDGET_PLACEMENTS = ["above_editor", "below_editor"] as const;
export type WidgetPlacement = (typeof KNOWN_WIDGET_PLACEMENTS)[number] | (string & {});

export const KNOWN_TOOL_PHASES = ["args_received", "executing"] as const;
export type ToolPhase = (typeof KNOWN_TOOL_PHASES)[number] | (string & {});

export const KNOWN_STREAM_KINDS = ["main", "btw", "bash", "compaction", "branch_summary"] as const;
export type StreamKind = (typeof KNOWN_STREAM_KINDS)[number] | (string & {});

export const KNOWN_COMPLETION_TRIGGERS = ["slash", "path", "mention", "argument", "manual"] as const;
export type CompletionTrigger = (typeof KNOWN_COMPLETION_TRIGGERS)[number] | (string & {});

export const KNOWN_CYCLE_DIRECTIONS = ["forward", "backward"] as const;
export type CycleDirection = (typeof KNOWN_CYCLE_DIRECTIONS)[number] | (string & {});

export const KNOWN_TURN_DISPOSITIONS = ["started", "queued", "handled", "error"] as const;
export type TurnDisposition = (typeof KNOWN_TURN_DISPOSITIONS)[number] | (string & {});

export const KNOWN_INVALIDATION_REASONS = [
	"compaction",
	"context_edit",
	"branch_switch",
	"session_switch",
	"reload",
	"file_rewrite",
] as const;
export type InvalidationReason = (typeof KNOWN_INVALIDATION_REASONS)[number] | (string & {});

export const KNOWN_RESET_REASONS = [
	"slow_consumer",
	"snapshot_stale",
	"lane_overflow",
	"protocol_desync",
] as const;
export type ResetReason = (typeof KNOWN_RESET_REASONS)[number] | (string & {});

export const BINARY_BLOB_KIND = {
	IMAGE: 1,
	BODY_CHUNK: 2,
	ATTACHMENT: 3,
	BLOCK_DELTA: 4,
} as const;
export type BinaryBlobKindByte = number;

export const BINARY_BLOCK_DELTA_CAPABILITY = "binary_block_delta" as const;

export interface WireLimits {
	maxJsonLineBytes: number;
	maxBinaryFrameBytes: number;
	maxPageItems: number;
	maxPageBytes: number;
	maxConcurrentPages: number;
	controlCreditBytes: number;
	dataCreditBytes: number;
}

export function defaultWireLimits(): WireLimits {
	return {
		maxJsonLineBytes: DEFAULT_MAX_JSON_LINE_BYTES,
		maxBinaryFrameBytes: DEFAULT_MAX_BINARY_FRAME_BYTES,
		maxPageItems: DEFAULT_MAX_PAGE_ITEMS,
		maxPageBytes: DEFAULT_MAX_PAGE_BYTES,
		maxConcurrentPages: DEFAULT_MAX_CONCURRENT_PAGES,
		controlCreditBytes: DEFAULT_CONTROL_CREDIT_BYTES,
		dataCreditBytes: DEFAULT_DATA_CREDIT_BYTES,
	};
}

export interface SnapshotKey {
	connectionId: string;
	sessionId: string;
	storeGeneration: number;
	branchViewEpoch: number;
	snapshotLeafId: string | null;
	viewKind: HistoryViewKind;
	projectionRev: number;
}

export interface BodyRef {
	entryId: string;
	blockId?: string;
	totalBytes: number;
	mimeType?: string;
}

export interface AttachmentRef {
	id: string;
	mimeType: string;
	byteLen: number;
	blobId?: string;
	path?: string;
}

export interface BootDecisionOption {
	id: string;
	label: string;
	description?: string;
	destructive?: boolean;
}

export interface DecisionOption {
	id: string;
	label: string;
	description?: string;
	previewMarkdown?: string;
}

export interface DecisionField {
	id: string;
	label: string;
	kind: string;
	required?: boolean;
	secret?: boolean;
	placeholder?: string;
	defaultValue?: unknown;
	options?: DecisionOption[];
}

export interface HistoryItem {
	entryId: string;
	parentId: string | null;
	entryType: string;
	role?: string;
	timestamp: string;
	customType?: string;
	toolCallId?: string;
	parentToolCallId?: string;
	groupKey?: string;
	previewText?: string;
	truncated: boolean;
	oversized: boolean;
	rawBytes: number;
	bodyRef?: BodyRef;
	body?: unknown;
}

export interface TreeChildItem {
	entryId: string;
	parentId: string | null;
	entryType: string;
	role?: string;
	timestamp: string;
	label?: string;
	preview?: string;
	childCount: number;
}

export interface CompletionItem {
	value: string;
	label: string;
	description?: string;
	kind?: string;
}

export interface DiagnosticItem {
	level: NotifyLevel;
	message: string;
}

export interface ProtocolError {
	code: string;
	message: string;
	retryable?: boolean;
	details?: unknown;
}

export interface HelloPayload {
	major: number;
	minor: number;
	release: string;
	clientName: string;
	capabilities?: string[];
	limits?: Partial<WireLimits>;
}

export interface NegotiatedPayload {
	major: number;
	minor: number;
	release: string;
	connectionId: string;
	mode: string;
	capabilities: string[];
	limits: WireLimits;
}

export interface BootDecisionPayload {
	requestId: string;
	bootId: string;
	kind: BootDecisionKind;
	canonicalCwd: string;
	title: string;
	message?: string;
	options: BootDecisionOption[];
	deadlineMs?: number;
	blockedKind: BlockedKind;
}

export interface BootReplyPayload {
	requestId: string;
	bootId: string;
	canonicalCwd: string;
	choiceId?: string;
	cancelled?: boolean;
	reason?: string;
}

export interface HostReadyPayload {
	snapshot: SnapshotKey;
	hasModel: boolean;
	needsLogin: boolean;
	projectTrusted: boolean;
	cwd?: string;
	diagnostics: DiagnosticItem[];
}

export interface HostShutdownPayload {
	reason?: string;
}

export interface HistoryOpenPayload {
	viewKind: HistoryViewKind;
	anchorEntryId?: string;
	maxItems: number;
	maxBytes: number;
	viewportGeneration?: number;
}

export interface HistoryPageRequestPayload {
	snapshot: SnapshotKey;
	cursor: string;
	maxItems: number;
	maxBytes: number;
	viewportGeneration?: number;
}

export interface HistoryPagePayload {
	snapshot: SnapshotKey;
	items: HistoryItem[];
	olderCursor?: string;
	newerCursor?: string;
	hasMoreOlder: boolean;
	hasMoreNewer: boolean;
	highWaterSeq: number;
	activeRunIds: string[];
	skippedHidden: number;
	budgetExhausted: boolean;
	stale: boolean;
	viewportGeneration: number;
}

export interface BodyPartRequestPayload {
	snapshot: SnapshotKey;
	entryId: string;
	blockId?: string;
	byteOffset: number;
	maxBytes: number;
}

export interface BodyPartResultPayload {
	entryId: string;
	blockId?: string;
	byteOffset: number;
	totalBytes: number;
	text?: string;
	blobId?: string;
	eof: boolean;
	truncated: boolean;
}

export interface TreeChildrenRequestPayload {
	snapshot: SnapshotKey;
	parentId?: string;
	maxItems: number;
	cursor?: string;
	window?: boolean;
}

export interface TreeChildrenResultPayload {
	snapshot: SnapshotKey;
	items: TreeChildItem[];
	nextCursor?: string;
	hasMore: boolean;
	windowComplete?: boolean;
}

export interface SessionOpPayload {
	params?: Record<string, unknown>;
}

export interface SessionReplacedPayload {
	snapshot: SnapshotKey;
	reason: string;
	previousSessionId?: string;
	cwd?: string;
	projectTrusted?: boolean;
}

export interface TurnPromptPayload {
	text: string;
	images?: AttachmentRef[];
	expandTemplates?: boolean;
}

export interface TurnAckPayload {
	disposition: TurnDisposition;
	runId?: string;
	error?: string;
}

export interface TurnAbortPayload {
	targetRunId?: string;
}

export interface TurnCompactPayload {
	customInstructions?: string;
}

export interface BashPayload {
	command: string;
	excludeFromContext?: boolean;
}

export interface OpCancelPayload {
	targetRequestId: string;
	reason?: string;
}

export interface ModelSetPayload {
	provider: string;
	modelId: string;
	persist?: boolean;
}

export interface ModelCyclePayload {
	direction: CycleDirection;
}

export interface ThinkingSetPayload {
	level: string;
	persist?: boolean;
}

export interface ScopedModelsSetPayload {
	models: string[];
}

export interface AuthProviderPayload {
	provider: string;
}

export interface AuthLoginReplyPayload {
	loginId: string;
	value?: string;
	cancelled?: boolean;
}

export interface AuthLoginCancelPayload {
	loginId: string;
}

export interface SettingsUpdatePayload {
	patch: Record<string, unknown>;
}

export interface TrustGetPayload {
	cwd?: string;
}

export interface TrustSetPayload {
	cwd: string;
	trusted: boolean;
	remember?: boolean;
}

export interface CompletionQueryPayload {
	sessionEpoch: number;
	draftRev: number;
	trigger: CompletionTrigger;
	cursor: number;
	coordUnit: CoordUnit;
	prefix: string;
	lineText: string;
	limit?: number;
}

export interface CompletionResultPayload {
	draftRev: number;
	coordUnit: CoordUnit;
	replaceStart: number;
	replaceEnd: number;
	items: CompletionItem[];
}

export interface ShortcutInvokePayload {
	key: string;
	sessionEpoch: number;
}

export interface EditorReadTextPayload {
	requestId: string;
}

export interface EditorReadTextReplyPayload {
	requestId: string;
	draftRev: number;
	text: string;
	cancelled?: boolean;
}

export interface EditorSetTextPayload {
	text: string;
	paste: boolean;
}

export interface DecisionOpenPayload {
	requestId: string;
	kind: DecisionKind;
	title: string;
	message?: string;
	options?: DecisionOption[];
	fields?: DecisionField[];
	prefill?: string;
	placeholder?: string;
	deadlineMs?: number;
	blockedKind: BlockedKind;
	cancellable?: boolean;
}

export interface DecisionReplyPayload {
	requestId: string;
	choiceId?: string;
	confirmed?: boolean;
	value?: string;
	values?: Record<string, unknown>;
	cancelled?: boolean;
	timedOut?: boolean;
}

export interface DecisionClosePayload {
	requestId: string;
	reason?: string;
}

export interface ViewOpenPayload {
	viewId: string;
	kind: NativeViewKind;
	title: string;
	generation: number;
	state: unknown;
}

export interface ViewStatePatchPayload {
	viewId: string;
	generation: number;
	patch: unknown;
}

export interface ViewClosePayload {
	viewId: string;
	reason?: string;
}

export interface ActionPayload {
	target: string;
	generation: number;
	kind: string;
	payload?: unknown;
}

export interface NotifyPayload {
	level: NotifyLevel;
	message: string;
}

export interface StatusPayload {
	key: string;
	text: string | null;
}

export interface WidgetPayload {
	key: string;
	lines: string[] | null;
	placement: WidgetPlacement;
}

export interface WorkingPayload {
	visible: boolean;
	message?: string;
	hiddenThinkingLabel?: string;
}

export interface TitlePayload {
	title: string;
}

export interface RunStartedPayload {
	runId: string;
	sessionId: string;
	streamKind: StreamKind;
}

export interface BlockDeltaPayload {
	runId: string;
	liveId: string;
	partId: string;
	blockKind: string;
	offset: number;
	delta: string;
}

export interface ToolStartedPayload {
	runId: string;
	liveId: string;
	toolCallId: string;
	parentToolCallId?: string;
	toolName: string;
	phase: ToolPhase;
	argsSummary?: string;
	renderedLines?: string[];
	renderedWidth?: number;
}

export interface ToolPreviewPayload {
	runId: string;
	liveId: string;
	toolCallId: string;
	parentToolCallId?: string;
	replace: boolean;
	previewText: string;
	truncated: boolean;
	bodyRef?: BodyRef;
	renderedLines?: string[];
	renderedWidth?: number;
}

export interface ToolImagePayload {
	mimeType: string;
	data?: string;
	path?: string;
}

export interface ToolFinishedPayload {
	runId: string;
	liveId: string;
	toolCallId: string;
	parentToolCallId?: string;
	toolName: string;
	isError: boolean;
	previewText: string;
	truncated: boolean;
	bodyRef?: BodyRef;
	durationMs?: number;
	images?: ToolImagePayload[];
	diff?: string;
	renderedLines?: string[];
	renderedWidth?: number;
}

export interface EntryLinkPayload {
	liveId?: string;
	entryId: string;
	parentId: string | null;
	entryType: string;
	durability: Durability;
	snapshotLeafId: string | null;
	storeGeneration: number;
}

export interface QueueUpdatePayload {
	steering: string[];
	followUp: string[];
}

export interface CacheNoticePayload {
	kind: string;
	message: string;
	savedTokens?: number;
	wastedTokens?: number;
}

export interface ViewInvalidatedPayload {
	snapshot: SnapshotKey;
	reason: InvalidationReason;
}

export interface RunSettledPayload {
	runId: string;
	aborted: boolean;
	willRetry: boolean;
	turnCount: number;
	messageCount: number;
	toolResultCount: number;
	stopReason?: string;
	error?: string;
}

export interface CreditPayload {
	lane: Lane;
	bytes: number;
}

export interface AckPayload {
	lane: Lane;
	throughSeq: number;
}

export interface ResetRequiredPayload {
	lane: Lane;
	reason: ResetReason;
	latestSnapshot?: SnapshotKey;
	droppedThroughSeq?: number;
}

export interface ResponsePayload {
	requestId: string;
	ok: boolean;
	result?: unknown;
	error?: ProtocolError;
}

export interface PayloadByType {
	hello: HelloPayload;
	negotiated: NegotiatedPayload;
	"boot.decision": BootDecisionPayload;
	"boot.reply": BootReplyPayload;
	"host.ready": HostReadyPayload;
	"host.shutdown": HostShutdownPayload;
	"history.open": HistoryOpenPayload;
	"history.before": HistoryPageRequestPayload;
	"history.after": HistoryPageRequestPayload;
	"history.page": HistoryPagePayload;
	"body.part": BodyPartRequestPayload;
	"body.part.result": BodyPartResultPayload;
	"tree.children": TreeChildrenRequestPayload;
	"tree.children.result": TreeChildrenResultPayload;
	"session.search": SessionOpPayload;
	"session.list": SessionOpPayload;
	"session.search_list": SessionOpPayload;
	"session.rename": SessionOpPayload;
	"session.delete": SessionOpPayload;
	"session.new": SessionOpPayload;
	"session.switch": SessionOpPayload;
	"session.fork": SessionOpPayload;
	"session.clone": SessionOpPayload;
	"session.navigate_tree": SessionOpPayload;
	"session.abort_branch_summary": SessionOpPayload;
	"session.set_label": SessionOpPayload;
	"session.import_jsonl": SessionOpPayload;
	"session.export_html": SessionOpPayload;
	"session.export_jsonl": SessionOpPayload;
	"session.set_name": SessionOpPayload;
	"session.reload": SessionOpPayload;
	"session.stats": SessionOpPayload;
	"session.context_usage": SessionOpPayload;
	"session.cache_waste": SessionOpPayload;
	"session.replaced": SessionReplacedPayload;
	"turn.prompt": TurnPromptPayload;
	"turn.ack": TurnAckPayload;
	"turn.steer": TurnPromptPayload;
	"turn.follow_up": TurnPromptPayload;
	"turn.clear_queue": SessionOpPayload;
	"turn.abort": TurnAbortPayload;
	"turn.compact": TurnCompactPayload;
	"turn.abort_compaction": SessionOpPayload;
	"turn.abort_retry": SessionOpPayload;
	bash: BashPayload;
	abort_bash: SessionOpPayload;
	"op.cancel": OpCancelPayload;
	"models.list": SessionOpPayload;
	"models.refresh": SessionOpPayload;
	"model.set": ModelSetPayload;
	"model.cycle": ModelCyclePayload;
	"thinking.set": ThinkingSetPayload;
	"thinking.cycle": SessionOpPayload;
	"scoped_models.get": SessionOpPayload;
	"scoped_models.set": ScopedModelsSetPayload;
	"auth.list_providers": SessionOpPayload;
	"auth.list_credentials": SessionOpPayload;
	"auth.login_begin": AuthProviderPayload;
	"auth.login_reply": AuthLoginReplyPayload;
	"auth.login_cancel": AuthLoginCancelPayload;
	"auth.logout": AuthProviderPayload;
	"settings.get": SessionOpPayload;
	"settings.update": SettingsUpdatePayload;
	"trust.get": TrustGetPayload;
	"trust.set": TrustSetPayload;
	"commands.list": SessionOpPayload;
	"completion.query": CompletionQueryPayload;
	"completion.result": CompletionResultPayload;
	"shortcuts.list": SessionOpPayload;
	"shortcut.invoke": ShortcutInvokePayload;
	"editor.read_text": EditorReadTextPayload;
	"editor.read_text.reply": EditorReadTextReplyPayload;
	"editor.set_text": EditorSetTextPayload;
	"decision.open": DecisionOpenPayload;
	"decision.reply": DecisionReplyPayload;
	"decision.dismiss": DecisionClosePayload;
	"decision.closed": DecisionClosePayload;
	"view.open": ViewOpenPayload;
	"view.state_patch": ViewStatePatchPayload;
	"view.close": ViewClosePayload;
	action: ActionPayload;
	notify: NotifyPayload;
	status: StatusPayload;
	widget: WidgetPayload;
	working: WorkingPayload;
	title: TitlePayload;
	"run.started": RunStartedPayload;
	"block.delta": BlockDeltaPayload;
	"tool.started": ToolStartedPayload;
	"tool.preview": ToolPreviewPayload;
	"tool.finished": ToolFinishedPayload;
	"entry.link": EntryLinkPayload;
	queue_update: QueueUpdatePayload;
	cache_notice: CacheNoticePayload;
	"view.invalidated": ViewInvalidatedPayload;
	"run.settled": RunSettledPayload;
	credit: CreditPayload;
	ack: AckPayload;
	reset_required: ResetRequiredPayload;
	response: ResponsePayload;
}

export type KnownMessageType = keyof PayloadByType;

export const KNOWN_MESSAGE_TYPES: readonly KnownMessageType[] = [
	"hello",
	"negotiated",
	"boot.decision",
	"boot.reply",
	"host.ready",
	"host.shutdown",
	"history.open",
	"history.before",
	"history.after",
	"history.page",
	"body.part",
	"body.part.result",
	"tree.children",
	"tree.children.result",
	"session.search",
	"session.list",
	"session.search_list",
	"session.rename",
	"session.delete",
	"session.new",
	"session.switch",
	"session.fork",
	"session.clone",
	"session.navigate_tree",
	"session.abort_branch_summary",
	"session.set_label",
	"session.import_jsonl",
	"session.export_html",
	"session.export_jsonl",
	"session.set_name",
	"session.reload",
	"session.stats",
	"session.context_usage",
	"session.cache_waste",
	"session.replaced",
	"turn.prompt",
	"turn.ack",
	"turn.steer",
	"turn.follow_up",
	"turn.clear_queue",
	"turn.abort",
	"turn.compact",
	"turn.abort_compaction",
	"turn.abort_retry",
	"bash",
	"abort_bash",
	"op.cancel",
	"models.list",
	"models.refresh",
	"model.set",
	"model.cycle",
	"thinking.set",
	"thinking.cycle",
	"scoped_models.get",
	"scoped_models.set",
	"auth.list_providers",
	"auth.list_credentials",
	"auth.login_begin",
	"auth.login_reply",
	"auth.login_cancel",
	"auth.logout",
	"settings.get",
	"settings.update",
	"trust.get",
	"trust.set",
	"commands.list",
	"completion.query",
	"completion.result",
	"shortcuts.list",
	"shortcut.invoke",
	"editor.read_text",
	"editor.read_text.reply",
	"editor.set_text",
	"decision.open",
	"decision.reply",
	"decision.dismiss",
	"decision.closed",
	"view.open",
	"view.state_patch",
	"view.close",
	"action",
	"notify",
	"status",
	"widget",
	"working",
	"title",
	"run.started",
	"block.delta",
	"tool.started",
	"tool.preview",
	"tool.finished",
	"entry.link",
	"queue_update",
	"cache_notice",
	"view.invalidated",
	"run.settled",
	"credit",
	"ack",
	"reset_required",
	"response",
] as const;

export interface WireEnvelope<TType extends string = string, TPayload = unknown> {
	v: number;
	lane: Lane;
	seq?: number;
	id?: string;
	type: TType;
	payload: TPayload;
}

export interface BinaryFrame {
	kind: BinaryBlobKindByte;
	payload: Uint8Array;
}

export type WireFrame =
	| { kind: "json"; envelope: WireEnvelope }
	| { kind: "binary"; frame: BinaryFrame };

export function isWireEnvelope(value: unknown): value is WireEnvelope {
	if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
	const candidate = value as Record<string, unknown>;
	return (
		typeof candidate["v"] === "number" &&
		Number.isInteger(candidate["v"]) &&
		typeof candidate["lane"] === "string" &&
		typeof candidate["type"] === "string" &&
		(candidate["seq"] === undefined || typeof candidate["seq"] === "number") &&
		(candidate["id"] === undefined || typeof candidate["id"] === "string")
	);
}

/** Exact schema manifest matched against Rust `metis_tui_protocol::schema_manifest()`. */
export const PROTOCOL_SCHEMA_MANIFEST = {
	major: PROTOCOL_MAJOR,
	minor: PROTOCOL_MINOR,
	binaryFrameSentinel: BINARY_FRAME_SENTINEL,
	binaryHeaderBytes: BINARY_HEADER_BYTES,
	defaultMaxJsonLineBytes: DEFAULT_MAX_JSON_LINE_BYTES,
	defaultMaxBinaryFrameBytes: DEFAULT_MAX_BINARY_FRAME_BYTES,
	defaultMaxPageItems: DEFAULT_MAX_PAGE_ITEMS,
	defaultMaxPageBytes: DEFAULT_MAX_PAGE_BYTES,
	messageTypes: [...KNOWN_MESSAGE_TYPES],
	lanes: [...KNOWN_LANES],
	bootDecisionKinds: [...KNOWN_BOOT_DECISION_KINDS],
	historyViewKinds: [...KNOWN_HISTORY_VIEW_KINDS],
	durabilities: [...KNOWN_DURABILITIES],
	coordUnits: [...KNOWN_COORD_UNITS],
	decisionKinds: [...KNOWN_DECISION_KINDS],
	blockedKinds: [...KNOWN_BLOCKED_KINDS],
	nativeViewKinds: [...KNOWN_NATIVE_VIEW_KINDS],
	invalidationReasons: [...KNOWN_INVALIDATION_REASONS],
	resetReasons: [...KNOWN_RESET_REASONS],
} as const;
