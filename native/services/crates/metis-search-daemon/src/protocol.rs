//! NDJSON wire protocol and FFF result projections for `metis_search_daemon`.
//! Matches the exact semantics of `fff-c` (Metis private ABI v7) and `binding/api.ts`.

use fff::file_picker::{FilePicker, ScanProgress};
use fff::git::format_git_status;
use fff::types::{MixedItemRef, MixedSearchResult, SearchResult};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub struct Request {
    pub request_id: u64,
    pub op: Operation,
}

#[derive(Debug)]
pub enum Operation {
    Create(CreateParams),
    Destroy(HandleParams),
    Files(FilesParams),
    Mixed(MixedParams),
    Grep(GrepParams),
    MultiGrep(MultiGrepParams),
    Scan(HandleParams),
    Progress(HandleParams),
    WaitForScan(WaitForScanParams),
    Health(HealthParams),
    Ping,
    Shutdown,
}

#[derive(Debug, Deserialize)]
struct RawRequest {
    request_id: u64,
    op: String,
    #[serde(default)]
    params: serde_json::Value,
}

impl Request {
    /// Parse one NDJSON request line. Always preserves `request_id` when present
    /// so malformed ops/params still return a correlated error response.
    pub fn parse(line: &str) -> Result<Self, (u64, String)> {
        let raw: RawRequest = serde_json::from_str(line).map_err(|error| {
            let id = serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|value| value.get("request_id").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            (id, format!("Invalid request: {error}"))
        })?;
        let request_id = raw.request_id;
        let params = if raw.params.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            raw.params
        };
        fn decode<T: DeserializeOwned>(
            request_id: u64,
            op: &str,
            value: serde_json::Value,
        ) -> Result<T, (u64, String)> {
            serde_json::from_value(value)
                .map_err(|error| (request_id, format!("Invalid params for op '{op}': {error}")))
        }
        let op = match raw.op.as_str() {
            "create" => Operation::Create(decode(request_id, &raw.op, params)?),
            "destroy" => Operation::Destroy(decode(request_id, &raw.op, params)?),
            "files" => Operation::Files(decode(request_id, &raw.op, params)?),
            "mixed" => Operation::Mixed(decode(request_id, &raw.op, params)?),
            "grep" => Operation::Grep(decode(request_id, &raw.op, params)?),
            "multi_grep" => Operation::MultiGrep(decode(request_id, &raw.op, params)?),
            "scan" => Operation::Scan(decode(request_id, &raw.op, params)?),
            "progress" => Operation::Progress(decode(request_id, &raw.op, params)?),
            "wait_for_scan" => Operation::WaitForScan(decode(request_id, &raw.op, params)?),
            "health" => Operation::Health(decode(request_id, &raw.op, params)?),
            "ping" => Operation::Ping,
            "shutdown" => Operation::Shutdown,
            other => return Err((request_id, format!("Unknown search daemon op: {other}"))),
        };
        Ok(Self { request_id, op })
    }
}

fn default_smart_case() -> bool {
    true
}

fn default_wait_timeout_ms() -> u64 {
    5_000
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateParams {
    pub base_path: String,
    #[serde(default)]
    pub frecency_db_path: String,
    #[serde(default)]
    pub history_db_path: String,
    #[serde(default)]
    pub enable_fs_root_scanning: bool,
    #[serde(default)]
    pub enable_home_dir_scanning: bool,
    #[serde(default)]
    pub follow_symlinks: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandleParams {
    pub handle: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesParams {
    pub handle: u64,
    pub query: String,
    #[serde(default)]
    pub offset: u32,
    #[serde(default)]
    pub page_size: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MixedParams {
    pub handle: u64,
    pub query: String,
    #[serde(default)]
    pub page_size: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrepModeWire {
    #[default]
    Plain,
    Regex,
    Fuzzy,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepParams {
    pub handle: u64,
    pub pattern: String,
    #[serde(default)]
    pub constraints: String,
    #[serde(default)]
    pub mode: GrepModeWire,
    #[serde(default)]
    pub max_file_size: u64,
    #[serde(default)]
    pub max_matches_per_file: u32,
    #[serde(default = "default_smart_case")]
    pub smart_case: bool,
    #[serde(default)]
    pub file_offset: u32,
    #[serde(default)]
    pub page_size: u32,
    #[serde(default)]
    pub time_budget_ms: u64,
    #[serde(default)]
    pub enforce_time_budget: bool,
    #[serde(default)]
    pub before_context: u32,
    #[serde(default)]
    pub after_context: u32,
    #[serde(default)]
    pub expected_index_version: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiGrepParams {
    pub handle: u64,
    pub patterns: Vec<String>,
    #[serde(default)]
    pub constraints: String,
    #[serde(default)]
    pub max_file_size: u64,
    #[serde(default)]
    pub max_matches_per_file: u32,
    #[serde(default = "default_smart_case")]
    pub smart_case: bool,
    #[serde(default)]
    pub file_offset: u32,
    #[serde(default)]
    pub page_size: u32,
    #[serde(default)]
    pub time_budget_ms: u64,
    #[serde(default)]
    pub enforce_time_budget: bool,
    #[serde(default)]
    pub before_context: u32,
    #[serde(default)]
    pub after_context: u32,
    #[serde(default)]
    pub expected_index_version: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitForScanParams {
    pub handle: u64,
    #[serde(default = "default_wait_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthParams {
    pub handle: u64,
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub request_id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok<T: Serialize>(request_id: u64, value: T) -> Self {
        match serde_json::to_value(value) {
            Ok(data) => Self {
                request_id,
                ok: true,
                data: Some(data),
                error: None,
            },
            Err(error) => Self::err(request_id, format!("Failed to serialize response: {error}")),
        }
    }

    pub fn ok_empty(request_id: u64) -> Self {
        Self {
            request_id,
            ok: true,
            data: None,
            error: None,
        }
    }

    pub fn err(request_id: u64, message: impl Into<String>) -> Self {
        Self {
            request_id,
            ok: false,
            data: None,
            error: Some(message.into()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateData {
    pub handle: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingData {
    pub pid: u32,
    pub active_handles: usize,
    pub shared_workspaces: usize,
    pub cache_budget_mb: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitForScanData {
    pub ready: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileItemData {
    pub relative_path: String,
    pub git_status: String,
    pub total_frecency_score: i64,
}

impl FileItemData {
    pub fn new(file: &fff::types::FileItem, picker: &FilePicker) -> Self {
        Self {
            relative_path: file.relative_path(picker),
            git_status: format_git_status(file.git_status).to_owned(),
            total_frecency_score: file.total_frecency_score() as i64,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResultData {
    pub items: Vec<FileItemData>,
    pub total_matched: u32,
    pub total_files: u32,
    pub top_score: i32,
}

impl SearchResultData {
    pub fn new(result: &SearchResult, picker: &FilePicker) -> Self {
        Self {
            items: result
                .items
                .iter()
                .map(|file| FileItemData::new(file, picker))
                .collect(),
            total_matched: result.total_matched as u32,
            total_files: result.total_files as u32,
            top_score: result.scores.first().map_or(0, |score| score.total),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "item", rename_all = "lowercase")]
pub enum MixedItemData {
    File {
        #[serde(rename = "relativePath")]
        relative_path: String,
        #[serde(rename = "fileName")]
        file_name: String,
    },
    Directory {
        #[serde(rename = "relativePath")]
        relative_path: String,
        #[serde(rename = "dirName")]
        dir_name: String,
    },
}

impl MixedItemData {
    pub fn new(item: &MixedItemRef<'_>, picker: &FilePicker) -> Self {
        match item {
            MixedItemRef::File(file) => Self::File {
                relative_path: file.relative_path(picker),
                file_name: file.file_name(picker),
            },
            MixedItemRef::Dir(dir) => Self::Directory {
                relative_path: dir.relative_path(picker),
                dir_name: dir.dir_name(picker),
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MixedSearchResultData {
    pub items: Vec<MixedItemData>,
}

impl MixedSearchResultData {
    pub fn new(result: &MixedSearchResult, picker: &FilePicker) -> Self {
        Self {
            items: result
                .items
                .iter()
                .map(|item| MixedItemData::new(item, picker))
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepMatchData {
    pub relative_path: String,
    pub git_status: String,
    pub total_frecency_score: i64,
    pub line_number: u64,
    pub line_content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_before: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_after: Option<Vec<String>>,
}

impl GrepMatchData {
    pub fn new(line: &fff::GrepMatch, file: &fff::types::FileItem, picker: &FilePicker) -> Self {
        Self {
            relative_path: file.relative_path(picker),
            git_status: format_git_status(file.git_status).to_owned(),
            total_frecency_score: file.total_frecency_score() as i64,
            line_number: line.line_number,
            line_content: line.line_content.clone(),
            context_before: if line.context_before.is_empty() {
                None
            } else {
                Some(line.context_before.clone())
            },
            context_after: if line.context_after.is_empty() {
                None
            } else {
                Some(line.context_after.clone())
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepResultData {
    pub items: Vec<GrepMatchData>,
    pub total_files_searched: u32,
    pub total_files: u32,
    pub filtered_file_count: u32,
    pub next_file_offset: u32,
    /// Bit 0: limited multiline projection; bit 1: native display/context clipping.
    pub output_limits: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex_fallback_error: Option<String>,
    pub index_version: u64,
}

impl GrepResultData {
    pub fn new(result: &fff::GrepResult<'_>, picker: &FilePicker) -> Self {
        let items = result
            .matches
            .iter()
            .map(|line| GrepMatchData::new(line, result.files[line.file_index], picker))
            .collect();
        let output_limits = result.matches.iter().fold(0u8, |limits, line| {
            limits
                | u8::from(line.native_multiline_limited)
                | (u8::from(line.native_output_truncated) << 1)
        });
        Self {
            items,
            total_files_searched: result.total_files_searched as u32,
            total_files: result.total_files as u32,
            filtered_file_count: result.filtered_file_count as u32,
            next_file_offset: result.next_file_offset as u32,
            output_limits,
            regex_fallback_error: result
                .regex_fallback_error
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            // Captured under the same picker read guard as matching/serialization.
            index_version: picker.index_version(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressData {
    pub scanned_files_count: u64,
    pub is_scanning: bool,
    pub is_watcher_ready: bool,
    pub is_ready: bool,
    pub index_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_status_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watcher_error: Option<String>,
}

impl From<ScanProgress> for ProgressData {
    fn from(value: ScanProgress) -> Self {
        Self {
            scanned_files_count: value.scanned_files_count as u64,
            is_scanning: value.is_scanning,
            is_watcher_ready: value.is_watcher_ready,
            is_ready: value.is_ready,
            index_version: value.index_version,
            scan_error: value
                .scan_error
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            git_status_error: value
                .git_status_error
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            watcher_error: value
                .watcher_error
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }
    }
}
