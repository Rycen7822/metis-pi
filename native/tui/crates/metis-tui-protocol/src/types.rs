use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 0;

pub const DEFAULT_MAX_JSON_LINE_BYTES: usize = 1024 * 1024;
pub const HARD_MAX_JSON_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_BINARY_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_PAGE_ITEMS: u32 = 64;
pub const DEFAULT_MAX_PAGE_BYTES: u32 = 128 * 1024;
pub const DEFAULT_MAX_CONCURRENT_PAGES: u32 = 2;
pub const DEFAULT_CONTROL_CREDIT_BYTES: u32 = 256 * 1024;
pub const DEFAULT_DATA_CREDIT_BYTES: u32 = 512 * 1024;
pub const BINARY_FRAME_SENTINEL: u8 = 0x00;
pub const BINARY_HEADER_BYTES: usize = 5;
pub const BINARY_BLOCK_DELTA_CAPABILITY: &str = "binary_block_delta";

macro_rules! open_string_enum {
    ($name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant,)+
            Unknown(String),
        }

        impl $name {
            pub const KNOWN_WIRE_VALUES: &'static [&'static str] = &[$($wire),+];

            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::Unknown(other) => other.as_str(),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Ok(match raw.as_str() {
                    $($wire => Self::$variant,)+
                    _ => Self::Unknown(raw),
                })
            }
        }
    };
}

open_string_enum!(Lane {
    Control => "control",
    Data => "data",
});

open_string_enum!(BootDecisionKind {
    Trust => "trust",
    Resume => "resume",
    MissingCwd => "missing_cwd",
    FirstTime => "first_time",
    CrossProjectSession => "cross_project_session",
});

open_string_enum!(HistoryViewKind {
    Chat => "chat",
    Branch => "branch",
    Tree => "tree",
    ModelProjection => "model_projection",
});

open_string_enum!(Durability {
    Memory => "memory",
    Written => "written",
    Synced => "synced",
});

open_string_enum!(CoordUnit {
    Utf8Byte => "utf8_byte",
    Utf16CodeUnit => "utf16_code_unit",
});

open_string_enum!(DecisionKind {
    Permission => "permission",
    Select => "select",
    Confirm => "confirm",
    Input => "input",
    Editor => "editor",
    Form => "form",
    Questionnaire => "questionnaire",
});

open_string_enum!(BlockedKind {
    Permission => "permission",
    Question => "question",
    Login => "login",
    Input => "input",
});

open_string_enum!(NativeViewKind {
    Btw => "btw",
    Agents => "agents",
    Goal => "goal",
    BgShell => "bg_shell",
    Mcp => "mcp",
    CustomProviders => "custom_providers",
    Usage => "usage",
    ContextView => "context_view",
});

open_string_enum!(NotifyLevel {
    Info => "info",
    Warning => "warning",
    Error => "error",
});

open_string_enum!(WidgetPlacement {
    AboveEditor => "above_editor",
    BelowEditor => "below_editor",
});

open_string_enum!(ToolPhase {
    ArgsReceived => "args_received",
    Executing => "executing",
});

open_string_enum!(StreamKind {
    Main => "main",
    Btw => "btw",
    Bash => "bash",
    Compaction => "compaction",
    BranchSummary => "branch_summary",
});

open_string_enum!(CompletionTrigger {
    Slash => "slash",
    Path => "path",
    Mention => "mention",
    Argument => "argument",
    Manual => "manual",
});

open_string_enum!(CycleDirection {
    Forward => "forward",
    Backward => "backward",
});

open_string_enum!(TurnDisposition {
    Started => "started",
    Queued => "queued",
    Handled => "handled",
    Error => "error",
});

open_string_enum!(InvalidationReason {
    Compaction => "compaction",
    ContextEdit => "context_edit",
    BranchSwitch => "branch_switch",
    SessionSwitch => "session_switch",
    Reload => "reload",
    FileRewrite => "file_rewrite",
});

open_string_enum!(ResetReason {
    SlowConsumer => "slow_consumer",
    SnapshotStale => "snapshot_stale",
    LaneOverflow => "lane_overflow",
    ProtocolDesync => "protocol_desync",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryBlobKind {
    Image,
    BodyChunk,
    Attachment,
    BlockDelta,
    Unknown(u8),
}

impl BinaryBlobKind {
    pub fn to_byte(self) -> u8 {
        match self {
            Self::Image => 1,
            Self::BodyChunk => 2,
            Self::Attachment => 3,
            Self::BlockDelta => 4,
            Self::Unknown(b) => b,
        }
    }

    pub fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Self::Image,
            2 => Self::BodyChunk,
            3 => Self::Attachment,
            4 => Self::BlockDelta,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireLimits {
    pub max_json_line_bytes: usize,
    pub max_binary_frame_bytes: usize,
    pub max_page_items: u32,
    pub max_page_bytes: u32,
    pub max_concurrent_pages: u32,
    pub control_credit_bytes: u32,
    pub data_credit_bytes: u32,
}

impl Default for WireLimits {
    fn default() -> Self {
        Self {
            max_json_line_bytes: DEFAULT_MAX_JSON_LINE_BYTES,
            max_binary_frame_bytes: DEFAULT_MAX_BINARY_FRAME_BYTES,
            max_page_items: DEFAULT_MAX_PAGE_ITEMS,
            max_page_bytes: DEFAULT_MAX_PAGE_BYTES,
            max_concurrent_pages: DEFAULT_MAX_CONCURRENT_PAGES,
            control_credit_bytes: DEFAULT_CONTROL_CREDIT_BYTES,
            data_credit_bytes: DEFAULT_DATA_CREDIT_BYTES,
        }
    }
}

/// Composite snapshot identity K for bounded history paging and invalidation.
/// Pure tail appends do not invalidate older frozen pages at snapshot_leaf_id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotKey {
    pub connection_id: String,
    pub session_id: String,
    pub store_generation: u64,
    pub branch_view_epoch: u64,
    pub snapshot_leaf_id: Option<String>,
    pub view_kind: HistoryViewKind,
    pub projection_rev: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyRef {
    pub entry_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    pub total_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub id: String,
    pub mime_type: String,
    pub byte_len: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootDecisionOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub destructive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_markdown: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionField {
    pub id: String,
    pub label: String,
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<DecisionOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    pub entry_id: String,
    pub parent_id: Option<String>,
    pub entry_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_text: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub oversized: bool,
    pub raw_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_ref: Option<BodyRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeChildItem {
    pub entry_id: String,
    pub parent_id: Option<String>,
    pub entry_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub child_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionItem {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticItem {
    pub level: NotifyLevel,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}
