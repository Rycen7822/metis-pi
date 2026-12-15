use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{
    AttachmentRef, BlockedKind, BodyRef, BootDecisionKind, BootDecisionOption, CompletionItem,
    CompletionTrigger, CoordUnit, CycleDirection, DecisionField, DecisionKind, DecisionOption,
    DiagnosticItem, Durability, HistoryItem, HistoryViewKind, InvalidationReason, Lane,
    NativeViewKind, NotifyLevel, PROTOCOL_MAJOR, ProtocolError, ResetReason, SnapshotKey,
    StreamKind, ToolPhase, TreeChildItem, TurnDisposition, WidgetPlacement, WireLimits,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloPayload {
    pub major: u16,
    pub minor: u16,
    pub release: String,
    pub client_name: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub limits: WireLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NegotiatedPayload {
    pub major: u16,
    pub minor: u16,
    pub release: String,
    pub connection_id: String,
    pub mode: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub limits: WireLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootDecisionPayload {
    pub request_id: String,
    pub boot_id: String,
    pub kind: BootDecisionKind,
    pub canonical_cwd: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub options: Vec<BootDecisionOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    pub blocked_kind: BlockedKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootReplyPayload {
    pub request_id: String,
    pub boot_id: String,
    pub canonical_cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice_id: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostReadyPayload {
    pub snapshot: SnapshotKey,
    pub has_model: bool,
    pub needs_login: bool,
    pub project_trusted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub diagnostics: Vec<DiagnosticItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostShutdownPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryOpenPayload {
    pub view_kind: HistoryViewKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_entry_id: Option<String>,
    pub max_items: u32,
    pub max_bytes: u32,
    #[serde(default)]
    pub viewport_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPageRequestPayload {
    pub snapshot: SnapshotKey,
    pub cursor: String,
    pub max_items: u32,
    pub max_bytes: u32,
    #[serde(default)]
    pub viewport_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPagePayload {
    pub snapshot: SnapshotKey,
    pub items: Vec<HistoryItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub older_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer_cursor: Option<String>,
    pub has_more_older: bool,
    pub has_more_newer: bool,
    pub high_water_seq: u64,
    #[serde(default)]
    pub active_run_ids: Vec<String>,
    #[serde(default)]
    pub skipped_hidden: u32,
    #[serde(default)]
    pub budget_exhausted: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub viewport_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyPartRequestPayload {
    pub snapshot: SnapshotKey,
    pub entry_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    pub byte_offset: u64,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyPartResultPayload {
    pub entry_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    pub byte_offset: u64,
    pub total_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    pub eof: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeChildrenRequestPayload {
    pub snapshot: SnapshotKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub max_items: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeChildrenResultPayload {
    pub snapshot: SnapshotKey,
    pub items: Vec<TreeChildItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_complete: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOpPayload {
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReplacedPayload {
    pub snapshot: SnapshotKey,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_trusted: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnPromptPayload {
    pub text: String,
    #[serde(default)]
    pub images: Vec<AttachmentRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand_templates: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnAckPayload {
    pub disposition: TurnDisposition,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnAbortPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnCompactPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashPayload {
    pub command: String,
    #[serde(default)]
    pub exclude_from_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpCancelPayload {
    pub target_request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSetPayload {
    pub provider: String,
    pub model_id: String,
    #[serde(default)]
    pub persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCyclePayload {
    pub direction: CycleDirection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingSetPayload {
    pub level: String,
    #[serde(default)]
    pub persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedModelsSetPayload {
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthProviderPayload {
    pub provider: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthLoginReplyPayload {
    pub login_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthLoginCancelPayload {
    pub login_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsUpdatePayload {
    pub patch: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustGetPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustSetPayload {
    pub cwd: String,
    pub trusted: bool,
    #[serde(default)]
    pub remember: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionQueryPayload {
    pub session_epoch: u64,
    pub draft_rev: u64,
    pub trigger: CompletionTrigger,
    pub cursor: u32,
    pub coord_unit: CoordUnit,
    pub prefix: String,
    pub line_text: String,
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionResultPayload {
    pub draft_rev: u64,
    pub coord_unit: CoordUnit,
    pub replace_start: u32,
    pub replace_end: u32,
    pub items: Vec<CompletionItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutInvokePayload {
    pub key: String,
    pub session_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorReadTextPayload {
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorReadTextReplyPayload {
    pub request_id: String,
    pub draft_rev: u64,
    pub text: String,
    #[serde(default)]
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorSetTextPayload {
    pub text: String,
    pub paste: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionOpenPayload {
    pub request_id: String,
    pub kind: DecisionKind,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<DecisionOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<DecisionField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    pub blocked_kind: BlockedKind,
    #[serde(default = "default_true")]
    pub cancellable: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionReplyPayload {
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Value>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionClosePayload {
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewOpenPayload {
    pub view_id: String,
    pub kind: NativeViewKind,
    pub title: String,
    pub generation: u64,
    pub state: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewStatePatchPayload {
    pub view_id: String,
    pub generation: u64,
    pub patch: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewClosePayload {
    pub view_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionPayload {
    pub target: String,
    pub generation: u64,
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyPayload {
    pub level: NotifyLevel,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusPayload {
    pub key: String,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WidgetPayload {
    pub key: String,
    pub lines: Option<Vec<String>>,
    pub placement: WidgetPlacement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingPayload {
    pub visible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden_thinking_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitlePayload {
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStartedPayload {
    pub run_id: String,
    pub session_id: String,
    pub stream_kind: StreamKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockDeltaPayload {
    pub run_id: String,
    pub live_id: String,
    pub part_id: String,
    pub block_kind: String,
    pub offset: u64,
    pub delta: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeGroupWire {
    pub id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_group_id: Option<String>,
    pub status: String,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStartedPayload {
    pub run_id: String,
    pub live_id: String,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub tool_name: String,
    pub phase: ToolPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_width: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPreviewPayload {
    pub run_id: String,
    pub live_id: String,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    /// Always true: previews are bounded replacement snapshots, never incremental appends.
    #[serde(default = "default_true")]
    pub replace: bool,
    pub preview_text: String,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_ref: Option<BodyRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_width: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode_groups: Option<Vec<CodemodeGroupWire>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode_call_groups: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolImagePayload {
    pub mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolFinishedPayload {
    pub run_id: String,
    pub live_id: String,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub tool_name: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    pub preview_text: String,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_ref: Option<BodyRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImagePayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_width: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode_groups: Option<Vec<CodemodeGroupWire>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode_call_groups: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryLinkPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_id: Option<String>,
    pub entry_id: String,
    pub parent_id: Option<String>,
    pub entry_type: String,
    pub durability: Durability,
    pub snapshot_leaf_id: Option<String>,
    pub store_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueUpdatePayload {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheNoticePayload {
    pub kind: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wasted_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewInvalidatedPayload {
    pub snapshot: SnapshotKey,
    pub reason: InvalidationReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSettledPayload {
    pub run_id: String,
    pub aborted: bool,
    pub will_retry: bool,
    pub turn_count: u32,
    pub message_count: u32,
    pub tool_result_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditPayload {
    pub lane: Lane,
    pub bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AckPayload {
    pub lane: Lane,
    pub through_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetRequiredPayload {
    pub lane: Lane,
    pub reason: ResetReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_snapshot: Option<SnapshotKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_through_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponsePayload {
    pub request_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ProtocolError>,
}

macro_rules! define_messages {
    ($( $variant:ident($payload:ty) => $wire:literal ),+ $(,)?) => {
        #[derive(Debug, Clone, PartialEq)]
        pub enum Message {
            $($variant($payload),)+
            Unknown { msg_type: String, payload: Value },
        }

        impl Message {
            pub const KNOWN_TYPES: &'static [&'static str] = &[$($wire),+];

            pub fn msg_type(&self) -> &str {
                match self {
                    $(Self::$variant(_) => $wire,)+
                    Self::Unknown { msg_type, .. } => msg_type.as_str(),
                }
            }

            fn serialize_payload<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $(Self::$variant(p) => p.serialize(serializer),)+
                    Self::Unknown { payload, .. } => payload.serialize(serializer),
                }
            }

            pub fn from_wire_parts(msg_type: &str, payload: Value) -> Result<Self, serde_json::Error> {
                match msg_type {
                    $($wire => Ok(Self::$variant(serde_json::from_value(payload)?)),)+
                    other => Ok(Self::Unknown { msg_type: other.to_owned(), payload }),
                }
            }

            pub fn deserialize_payload_seed<'de, D: serde::Deserializer<'de>>(
                msg_type: &str,
                deserializer: D,
            ) -> Result<Self, D::Error> {
                match msg_type {
                    $($wire => Ok(Self::$variant(<$payload>::deserialize(deserializer)?)),)+
                    other => Ok(Self::Unknown {
                        msg_type: other.to_owned(),
                        payload: Value::deserialize(deserializer)?,
                    }),
                }
            }

            pub fn from_wire_json_str(
                msg_type: &str,
                raw_json: &str,
            ) -> Result<Self, serde_json::Error> {
                match msg_type {
                    $($wire => Ok(Self::$variant(serde_json::from_str(raw_json)?)),)+
                    other => Ok(Self::Unknown {
                        msg_type: other.to_owned(),
                        payload: serde_json::from_str(raw_json)?,
                    }),
                }
            }
        }
    };
}

define_messages! {
    Hello(HelloPayload) => "hello",
    Negotiated(NegotiatedPayload) => "negotiated",
    BootDecision(BootDecisionPayload) => "boot.decision",
    BootReply(BootReplyPayload) => "boot.reply",
    HostReady(HostReadyPayload) => "host.ready",
    HostShutdown(HostShutdownPayload) => "host.shutdown",
    HistoryOpen(HistoryOpenPayload) => "history.open",
    HistoryBefore(HistoryPageRequestPayload) => "history.before",
    HistoryAfter(HistoryPageRequestPayload) => "history.after",
    HistoryPage(HistoryPagePayload) => "history.page",
    BodyPart(BodyPartRequestPayload) => "body.part",
    BodyPartResult(BodyPartResultPayload) => "body.part.result",
    TreeChildren(TreeChildrenRequestPayload) => "tree.children",
    TreeChildrenResult(TreeChildrenResultPayload) => "tree.children.result",
    SessionList(SessionOpPayload) => "session.list",
    SessionRename(SessionOpPayload) => "session.rename",
    SessionDelete(SessionOpPayload) => "session.delete",
    SessionNew(SessionOpPayload) => "session.new",
    SessionSwitch(SessionOpPayload) => "session.switch",
    SessionFork(SessionOpPayload) => "session.fork",
    SessionClone(SessionOpPayload) => "session.clone",
    SessionNavigateTree(SessionOpPayload) => "session.navigate_tree",
    SessionSetLabel(SessionOpPayload) => "session.set_label",
    SessionImportJsonl(SessionOpPayload) => "session.import_jsonl",
    SessionExportHtml(SessionOpPayload) => "session.export_html",
    SessionExportJsonl(SessionOpPayload) => "session.export_jsonl",
    SessionSetName(SessionOpPayload) => "session.set_name",
    SessionReload(SessionOpPayload) => "session.reload",
    SessionStats(SessionOpPayload) => "session.stats",
    SessionContextUsage(SessionOpPayload) => "session.context_usage",
    SessionCacheWaste(SessionOpPayload) => "session.cache_waste",
    SessionReplaced(SessionReplacedPayload) => "session.replaced",
    TurnPrompt(TurnPromptPayload) => "turn.prompt",
    TurnAck(TurnAckPayload) => "turn.ack",
    TurnSteer(TurnPromptPayload) => "turn.steer",
    TurnFollowUp(TurnPromptPayload) => "turn.follow_up",
    TurnClearQueue(SessionOpPayload) => "turn.clear_queue",
    TurnAbort(TurnAbortPayload) => "turn.abort",
    TurnCompact(TurnCompactPayload) => "turn.compact",
    TurnAbortCompaction(SessionOpPayload) => "turn.abort_compaction",
    TurnAbortRetry(SessionOpPayload) => "turn.abort_retry",
    Bash(BashPayload) => "bash",
    AbortBash(SessionOpPayload) => "abort_bash",
    OpCancel(OpCancelPayload) => "op.cancel",
    ModelsList(SessionOpPayload) => "models.list",
    ModelsRefresh(SessionOpPayload) => "models.refresh",
    ModelSet(ModelSetPayload) => "model.set",
    ModelCycle(ModelCyclePayload) => "model.cycle",
    ThinkingSet(ThinkingSetPayload) => "thinking.set",
    ThinkingCycle(SessionOpPayload) => "thinking.cycle",
    ScopedModelsGet(SessionOpPayload) => "scoped_models.get",
    ScopedModelsSet(ScopedModelsSetPayload) => "scoped_models.set",
    AuthListProviders(SessionOpPayload) => "auth.list_providers",
    AuthListCredentials(SessionOpPayload) => "auth.list_credentials",
    AuthLoginBegin(AuthProviderPayload) => "auth.login_begin",
    AuthLoginReply(AuthLoginReplyPayload) => "auth.login_reply",
    AuthLoginCancel(AuthLoginCancelPayload) => "auth.login_cancel",
    AuthLogout(AuthProviderPayload) => "auth.logout",
    SettingsGet(SessionOpPayload) => "settings.get",
    SettingsUpdate(SettingsUpdatePayload) => "settings.update",
    TrustGet(TrustGetPayload) => "trust.get",
    TrustSet(TrustSetPayload) => "trust.set",
    CompletionQuery(CompletionQueryPayload) => "completion.query",
    CompletionResult(CompletionResultPayload) => "completion.result",
    ShortcutsList(SessionOpPayload) => "shortcuts.list",
    ShortcutInvoke(ShortcutInvokePayload) => "shortcut.invoke",
    EditorReadText(EditorReadTextPayload) => "editor.read_text",
    EditorReadTextReply(EditorReadTextReplyPayload) => "editor.read_text.reply",
    EditorSetText(EditorSetTextPayload) => "editor.set_text",
    DecisionOpen(DecisionOpenPayload) => "decision.open",
    DecisionReply(DecisionReplyPayload) => "decision.reply",
    DecisionDismiss(DecisionClosePayload) => "decision.dismiss",
    ViewOpen(ViewOpenPayload) => "view.open",
    ViewStatePatch(ViewStatePatchPayload) => "view.state_patch",
    ViewClose(ViewClosePayload) => "view.close",
    Action(ActionPayload) => "action",
    Notify(NotifyPayload) => "notify",
    Status(StatusPayload) => "status",
    Widget(WidgetPayload) => "widget",
    Working(WorkingPayload) => "working",
    Title(TitlePayload) => "title",
    RunStarted(RunStartedPayload) => "run.started",
    BlockDelta(BlockDeltaPayload) => "block.delta",
    ToolStarted(ToolStartedPayload) => "tool.started",
    ToolPreview(ToolPreviewPayload) => "tool.preview",
    ToolFinished(ToolFinishedPayload) => "tool.finished",
    EntryLink(EntryLinkPayload) => "entry.link",
    QueueUpdate(QueueUpdatePayload) => "queue_update",
    CacheNotice(CacheNoticePayload) => "cache_notice",
    ViewInvalidated(ViewInvalidatedPayload) => "view.invalidated",
    RunSettled(RunSettledPayload) => "run.settled",
    Credit(CreditPayload) => "credit",
    Ack(AckPayload) => "ack",
    ResetRequired(ResetRequiredPayload) => "reset_required",
    Response(ResponsePayload) => "response",
}

#[derive(Debug, Clone, PartialEq)]
pub struct WireEnvelope {
    pub v: u16,
    pub lane: Lane,
    pub seq: Option<u64>,
    pub id: Option<String>,
    pub message: Message,
}

impl WireEnvelope {
    pub fn control(id: Option<String>, seq: Option<u64>, message: Message) -> Self {
        Self { v: PROTOCOL_MAJOR, lane: Lane::Control, seq, id, message }
    }

    pub fn data(id: Option<String>, seq: Option<u64>, message: Message) -> Self {
        Self { v: PROTOCOL_MAJOR, lane: Lane::Data, seq, id, message }
    }
}

fn default_empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

struct MessagePayloadSeed<'a>(&'a str);

impl<'de> serde::de::DeserializeSeed<'de> for MessagePayloadSeed<'_> {
    type Value = Message;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        Message::deserialize_payload_seed(self.0, deserializer)
    }
}

enum EnvelopeField {
    V,
    Lane,
    Seq,
    Id,
    Type,
    Payload,
    Ignore,
}

impl<'de> Deserialize<'de> for EnvelopeField {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;

        impl serde::de::Visitor<'_> for FieldVisitor {
            type Value = EnvelopeField;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("field identifier")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<EnvelopeField, E> {
                Ok(match value {
                    "v" => EnvelopeField::V,
                    "lane" => EnvelopeField::Lane,
                    "seq" => EnvelopeField::Seq,
                    "id" => EnvelopeField::Id,
                    "type" => EnvelopeField::Type,
                    "payload" => EnvelopeField::Payload,
                    _ => EnvelopeField::Ignore,
                })
            }
        }

        deserializer.deserialize_identifier(FieldVisitor)
    }
}

struct WireEnvelopeVisitor;

impl<'de> serde::de::Visitor<'de> for WireEnvelopeVisitor {
    type Value = WireEnvelope;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("struct WireEnvelope")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq_acc: A,
    ) -> Result<WireEnvelope, A::Error> {
        let v: u16 = seq_acc
            .next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
        let lane: Lane = seq_acc
            .next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
        let seq: Option<u64> = seq_acc
            .next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(2, &self))?;
        let id: Option<String> = seq_acc
            .next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(3, &self))?;
        let msg_type: String = seq_acc
            .next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(4, &self))?;
        let message = match seq_acc.next_element_seed(MessagePayloadSeed(&msg_type))? {
            Some(msg) => msg,
            None => Message::from_wire_parts(&msg_type, default_empty_object())
                .map_err(serde::de::Error::custom)?,
        };
        Ok(WireEnvelope { v, lane, seq, id, message })
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> Result<WireEnvelope, A::Error> {
        let mut v: Option<u16> = None;
        let mut lane: Option<Lane> = None;
        let mut seq: Option<Option<u64>> = None;
        let mut id: Option<Option<String>> = None;
        let mut msg_type: Option<String> = None;
        let mut message: Option<Message> = None;
        let mut deferred_payload: Option<Box<serde_json::value::RawValue>> = None;

        while let Some(key) = map.next_key::<EnvelopeField>()? {
            match key {
                EnvelopeField::V => {
                    if v.is_some() {
                        return Err(serde::de::Error::duplicate_field("v"));
                    }
                    v = Some(map.next_value()?);
                }
                EnvelopeField::Lane => {
                    if lane.is_some() {
                        return Err(serde::de::Error::duplicate_field("lane"));
                    }
                    lane = Some(map.next_value()?);
                }
                EnvelopeField::Seq => {
                    if seq.is_some() {
                        return Err(serde::de::Error::duplicate_field("seq"));
                    }
                    seq = Some(map.next_value()?);
                }
                EnvelopeField::Id => {
                    if id.is_some() {
                        return Err(serde::de::Error::duplicate_field("id"));
                    }
                    id = Some(map.next_value()?);
                }
                EnvelopeField::Type => {
                    if msg_type.is_some() {
                        return Err(serde::de::Error::duplicate_field("type"));
                    }
                    msg_type = Some(map.next_value()?);
                }
                EnvelopeField::Payload => {
                    if message.is_some() || deferred_payload.is_some() {
                        return Err(serde::de::Error::duplicate_field("payload"));
                    }
                    if let Some(ty) = msg_type.as_deref() {
                        message = Some(map.next_value_seed(MessagePayloadSeed(ty))?);
                    } else {
                        deferred_payload = Some(map.next_value()?);
                    }
                }
                EnvelopeField::Ignore => {
                    let _ = map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }

        let v = v.ok_or_else(|| serde::de::Error::missing_field("v"))?;
        let lane = lane.ok_or_else(|| serde::de::Error::missing_field("lane"))?;
        let msg_type = msg_type.ok_or_else(|| serde::de::Error::missing_field("type"))?;
        let message = if let Some(msg) = message {
            msg
        } else if let Some(raw) = deferred_payload {
            Message::from_wire_json_str(&msg_type, raw.get()).map_err(serde::de::Error::custom)?
        } else {
            Message::from_wire_parts(&msg_type, default_empty_object())
                .map_err(serde::de::Error::custom)?
        };
        Ok(WireEnvelope { v, lane, seq: seq.flatten(), id: id.flatten(), message })
    }
}

struct MessagePayloadRef<'a>(&'a Message);

impl Serialize for MessagePayloadRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_payload(serializer)
    }
}

impl Serialize for WireEnvelope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let len = 4 + usize::from(self.seq.is_some()) + usize::from(self.id.is_some());
        let mut st = serializer.serialize_struct("WireEnvelope", len)?;
        st.serialize_field("v", &self.v)?;
        st.serialize_field("lane", &self.lane)?;
        if let Some(seq) = self.seq {
            st.serialize_field("seq", &seq)?;
        }
        if let Some(id) = &self.id {
            st.serialize_field("id", id)?;
        }
        st.serialize_field("type", self.message.msg_type())?;
        st.serialize_field("payload", &MessagePayloadRef(&self.message))?;
        st.end()
    }
}

impl<'de> Deserialize<'de> for WireEnvelope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const FIELDS: &[&str] = &["v", "lane", "seq", "id", "type", "payload"];
        deserializer.deserialize_struct("WireEnvelope", FIELDS, WireEnvelopeVisitor)
    }
}
