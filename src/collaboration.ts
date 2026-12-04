import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

export const METIS_EVENTS = {
  embeddedTranscript: "metis-pi:embedded-transcript",
  executionStatus: "metis:execution-status",
  subagentsStatus: "metis:subagents-status",
  goalSnapshot: "metis:goal-snapshot",
  goalOpen: "metis:goal-open",
  goalJudgeOpen: "metis:goal-judge-open",
  goalProject: "metis:goal-project",
  compactionToolRetention: "metis:compaction-tool-retention",
  occStatus: "metis:occ-status",
  occFinished: "metis:occ-finished",
  checkpointRequestCancelled: "metis:checkpoint-request-cancelled",
  codexCompactionOwner: "metis:codex-compaction-owner",
  beforeRemoteCompact: "metis:before-remote-compact",
  textCompaction: "metis:text-compaction",
  condenseProject: "metis:condense-project",
  condenseMaintenance: "metis:condense-maintenance",
  condenseContextUsage: "metis:condense-context-usage",
} as const;

// Shared status identities are consumed by both feature writers and chrome.
export const METIS_STATUS_IDS = { goal: "goal", condense: "context-prune" } as const;

// Listeners update the request object during emit. Condense can also attach a
// promise when projection or maintenance needs native I/O.
export interface ExecutionSessionInfo { readonly id: number; readonly command: string; readonly startedAt: number }
export interface ExecutionStatusRequest { busy: boolean; sessions?: ExecutionSessionInfo[] }
export interface SubagentsStatusRequest { activeCount: number; activeIds: string[] }
export interface GoalSnapshotRequest { snapshot: unknown }
export interface GoalJudgeOpenRequest { readonly turnId?: string }
export interface GoalProjectRequest { messages: unknown[] }
export interface CompactionToolRetentionRequest {
  readonly sessionId: string | undefined;
  readonly keepTools?: readonly string[];
}
export interface OccStatusRequest { deferGoal: boolean; running?: boolean }
export interface OccFinished { readonly cancelled: boolean }
export interface BeforeRemoteCompactRequest {
  readonly signal: AbortSignal;
  readonly waits: unknown[];
}
export interface CondenseProjectRequest<Message = unknown> {
  readonly sessionId: string | undefined;
  readonly api?: string;
  readonly maintenance?: boolean;
  readonly includeSummaries?: boolean;
  messages: Message[];
  busy?: boolean;
  pending?: Promise<void>;
}

export async function requestCondenseProjection<Message>(
  events: ExtensionAPI["events"], request: CondenseProjectRequest<Message>,
): Promise<CondenseProjectRequest<Message>> {
  events.emit(METIS_EVENTS.condenseProject, request);
  await request.pending;
  return request;
}

export interface CondenseMaintenanceRequest { pending?: Promise<void> }
/** Temporary estimate for the published model view; null restores the host's estimate. */
export interface CondenseContextUsage { readonly sessionId: string; readonly tokens: number | null }

// Ownership needs model identity and native history reads, not a full SDK ctx.
export interface CodexCompactionOwnerRequest {
  readonly model?: { readonly api: string; readonly provider: string };
  readonly sessionManager: Pick<ExtensionContext["sessionManager"], "buildSessionProjection" | "getBranchMetadata" | "getEntry">;
  owns: boolean;
  route?: "remote" | {
    preparePortable(ctx: ExtensionContext, signal: AbortSignal): ReturnType<ExtensionContext["sessionManager"]["buildSessionProjectionAsync"]>;
  };
}

export function codexCompactionOwner(pi: ExtensionAPI, ctx: ExtensionContext): CodexCompactionOwnerRequest {
  const model = ctx.model;
  const request: CodexCompactionOwnerRequest = {
    sessionManager: ctx.sessionManager,
    owns: false,
    ...(model ? { model: { api: model.api, provider: model.provider } } : {}),
  };
  pi.events.emit(METIS_EVENTS.codexCompactionOwner, request);
  return request;
}

export interface TextCompactionRequest { enabled: boolean; occ?: boolean }
export function textCompactionMode(pi: ExtensionAPI): TextCompactionRequest {
  const request: TextCompactionRequest = { enabled: false };
  pi.events.emit(METIS_EVENTS.textCompaction, request);
  return request;
}
const record = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);
const optionalBoolean = (value: unknown): boolean => value === undefined || typeof value === "boolean";

export function isExecutionStatusRequest(value: unknown): value is ExecutionStatusRequest {
  return record(value) && typeof value["busy"] === "boolean"
    && (value["sessions"] === undefined || Array.isArray(value["sessions"]));
}
export function isSubagentsStatusRequest(value: unknown): value is SubagentsStatusRequest {
  return record(value) && typeof value["activeCount"] === "number" && Number.isFinite(value["activeCount"])
    && Array.isArray(value["activeIds"]);
}
export function isGoalSnapshotRequest(value: unknown): value is GoalSnapshotRequest {
  return record(value) && Object.hasOwn(value, "snapshot");
}
export function isGoalJudgeOpenRequest(value: unknown): value is GoalJudgeOpenRequest {
  return record(value) && (value["turnId"] === undefined || typeof value["turnId"] === "string");
}
export function isGoalProjectRequest(value: unknown): value is GoalProjectRequest {
  return record(value) && Array.isArray(value["messages"]);
}
export function isCompactionToolRetentionRequest(value: unknown): value is CompactionToolRetentionRequest {
  return record(value) && (value["sessionId"] === undefined || typeof value["sessionId"] === "string")
    && (value["keepTools"] === undefined
      || (Array.isArray(value["keepTools"]) && value["keepTools"].every(item => typeof item === "string")));
}
export function isOccStatusRequest(value: unknown): value is OccStatusRequest {
  return record(value) && typeof value["deferGoal"] === "boolean" && optionalBoolean(value["running"]);
}
export function isOccFinished(value: unknown): value is OccFinished {
  return record(value) && typeof value["cancelled"] === "boolean";
}
export function isBeforeRemoteCompactRequest(value: unknown): value is BeforeRemoteCompactRequest {
  return record(value) && value["signal"] instanceof AbortSignal && Array.isArray(value["waits"]);
}
export function isCondenseProjectRequest(value: unknown): value is CondenseProjectRequest {
  return record(value) && (value["sessionId"] === undefined || typeof value["sessionId"] === "string")
    && (value["api"] === undefined || typeof value["api"] === "string") && Array.isArray(value["messages"])
    && optionalBoolean(value["maintenance"]) && optionalBoolean(value["includeSummaries"])
    && optionalBoolean(value["busy"])
    && (value["pending"] === undefined || value["pending"] instanceof Promise);
}
export function isCondenseMaintenanceRequest(value: unknown): value is CondenseMaintenanceRequest {
  return record(value) && (value["pending"] === undefined || value["pending"] instanceof Promise);
}
export function isCondenseContextUsage(value: unknown): value is CondenseContextUsage {
  if (!record(value) || typeof value["sessionId"] !== "string") return false;
  const tokens = value["tokens"];
  return tokens === null || (typeof tokens === "number" && Number.isFinite(tokens) && tokens >= 0);
}
export function isCodexCompactionOwnerRequest(value: unknown): value is CodexCompactionOwnerRequest {
  return record(value) && typeof value["owns"] === "boolean"
    && (value["model"] === undefined || (record(value["model"]) && typeof value["model"]["api"] === "string"
      && typeof value["model"]["provider"] === "string"))
    && record(value["sessionManager"]) && typeof value["sessionManager"]["buildSessionProjection"] === "function"
    && typeof value["sessionManager"]["getBranchMetadata"] === "function" && typeof value["sessionManager"]["getEntry"] === "function";
}
