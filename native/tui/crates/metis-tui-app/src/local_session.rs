//! Zero-Node Instant Open & local reverse-tail JSONL reader.
//!
//! Opens gigabyte-scale Pi JSONL sessions directly in Rust in <1 ms by reading only the
//! header line, `$PI_CODING_AGENT_DIR/settings.json`, and a bounded reverse-tail window
//! from EOF. Supports local `history.before` pagination and `body.part` slicing at 0 MiB
//! Node RAM until an interactive action wakes the headless Pi host.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use metis_tui_protocol::{
    BodyPartRequestPayload, BodyPartResultPayload, BodyRef, DEFAULT_MAX_PAGE_BYTES,
    DEFAULT_MAX_PAGE_ITEMS, HistoryItem, HistoryPagePayload, HistoryPageRequestPayload,
    HistoryViewKind, SnapshotKey,
};
use metis_tui_tty::writer::EnvLookup;
use serde_json::Value;

pub const ENV_METIS_ZERO_NODE: &str = "METIS_ZERO_NODE";
pub const ENV_METIS_HIBERNATE_IDLE_MS: &str = "METIS_HIBERNATE_IDLE_MS";

const INITIAL_TAIL_CHUNK_BYTES: u64 = 64 * 1024;
const INITIAL_ZERO_NODE_MAX_ITEMS: usize = 12;
const INITIAL_ZERO_NODE_MAX_BYTES: usize = 24 * 1024;
const MAX_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INLINE_ENTRY_BYTES: usize = 64 * 1024;
const MAX_PREVIEW_CHARS: usize = 2048;
const MAX_HEADER_PROBE_BYTES: usize = 16 * 1024;

pub fn zero_node_enabled(env: &impl EnvLookup) -> bool {
    env.get(ENV_METIS_ZERO_NODE)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"))
}

pub fn hibernate_idle_duration(env: &impl EnvLookup) -> Option<Duration> {
    let raw = env.get(ENV_METIS_HIBERNATE_IDLE_MS)?;
    let ms = raw.trim().parse::<u64>().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalSessionPlan {
    /// Arguments require immediate Node host bootstrap (e.g. initial prompt, --resume, --fork).
    EagerHost,
    /// Empty instant-open session (either `--no-session` or bare `metis`).
    Empty { persisted: bool },
    /// Existing JSONL session file that can be hydrated immediately from disk in Rust.
    ExistingFile(PathBuf),
}

pub fn resolve_session_plan(
    passthrough_args: &[OsString],
    cwd: &Path,
    env: &impl EnvLookup,
) -> LocalSessionPlan {
    let mut session_arg: Option<String> = None;
    let mut session_dir_arg: Option<PathBuf> = None;
    let mut continue_recent = false;
    let mut no_session = false;
    let mut i = 0usize;

    while i < passthrough_args.len() {
        let Some(tok) = passthrough_args[i].to_str() else {
            return LocalSessionPlan::EagerHost;
        };
        if tok == "--" {
            if i + 1 < passthrough_args.len() {
                return LocalSessionPlan::EagerHost;
            }
            break;
        }
        match tok {
            "--no-session" => {
                no_session = true;
                i += 1;
            }
            "-c" | "--continue" => {
                continue_recent = true;
                i += 1;
            }
            "-r" | "--resume" | "--fork" | "--session-id" => {
                return LocalSessionPlan::EagerHost;
            }
            "--session" => {
                let Some(val) = passthrough_args.get(i + 1).and_then(|s| s.to_str()) else {
                    return LocalSessionPlan::EagerHost;
                };
                session_arg = Some(val.to_string());
                i += 2;
            }
            "--session-dir" => {
                let Some(val) = passthrough_args.get(i + 1).and_then(|s| s.to_str()) else {
                    return LocalSessionPlan::EagerHost;
                };
                session_dir_arg = Some(PathBuf::from(val));
                i += 2;
            }
            t if t.starts_with("--session=") => {
                session_arg = Some(t["--session=".len()..].to_string());
                i += 1;
            }
            t if t.starts_with("--session-dir=") => {
                session_dir_arg = Some(PathBuf::from(&t["--session-dir=".len()..]));
                i += 1;
            }
            t if t.starts_with("--resume=")
                || t.starts_with("--fork=")
                || t.starts_with("--session-id=") =>
            {
                return LocalSessionPlan::EagerHost;
            }
            t if flag_takes_value(t) => {
                i += 2;
            }
            t if t.starts_with('-') => {
                i += 1;
            }
            // Positional prompt or @file argument requires eager Pi host execution.
            _ => return LocalSessionPlan::EagerHost,
        }
    }

    if no_session {
        return LocalSessionPlan::Empty { persisted: false };
    }
    if let Some(raw) = session_arg {
        let candidate = PathBuf::from(&raw);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            cwd.join(candidate)
        };
        if resolved.is_file() {
            return LocalSessionPlan::ExistingFile(resolved);
        }
        return LocalSessionPlan::EagerHost;
    }
    if continue_recent {
        let dir = session_dir_arg.or_else(|| default_session_dir_for_cwd(cwd, env));
        if let Some(dir) = dir
            && let Some(latest) = find_latest_jsonl(&dir)
        {
            return LocalSessionPlan::ExistingFile(latest);
        }
        return LocalSessionPlan::Empty { persisted: true };
    }
    LocalSessionPlan::Empty { persisted: true }
}

fn flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-e" | "--extension"
            | "--skill"
            | "--theme"
            | "--model"
            | "--provider"
            | "--thinking"
            | "--api-key"
            | "--agent-dir"
            | "--cwd"
            | "--tools"
            | "--exclude-tools"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--prompt-template"
            | "--mode"
    )
}

fn resolve_agent_dir(env: &impl EnvLookup) -> Option<PathBuf> {
    if let Some(dir) = env.get("PI_CODING_AGENT_DIR").filter(|s| !s.trim().is_empty()) {
        return Some(PathBuf::from(dir.trim()));
    }
    let home = env.get("HOME").or_else(|| env.get("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".pi").join("agent"))
}

fn default_session_dir_for_cwd(cwd: &Path, env: &impl EnvLookup) -> Option<PathBuf> {
    let agent_dir = resolve_agent_dir(env)?;
    let cwd_str = cwd.to_string_lossy();
    let trimmed = cwd_str.trim_start_matches(['/', '\\']);
    let safe: String = trimmed
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c })
        .collect();
    Some(agent_dir.join("sessions").join(format!("--{safe}--")))
}

fn find_latest_jsonl(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

pub fn build_wake_passthrough_args(
    original: &[OsString],
    session_path: Option<&Path>,
) -> Vec<OsString> {
    let Some(path) = session_path else {
        return original.to_vec();
    };
    let mut has_session_flag = false;
    let mut out = Vec::with_capacity(original.len() + 2);
    let mut i = 0usize;
    while i < original.len() {
        let tok = original[i].to_str();
        match tok {
            Some("--session") => {
                has_session_flag = true;
                out.push(original[i].clone());
                if let Some(next) = original.get(i + 1) {
                    out.push(next.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            Some(t) if t.starts_with("--session=") => {
                has_session_flag = true;
                out.push(original[i].clone());
                i += 1;
            }
            Some("-c") | Some("--continue") => {
                i += 1;
            }
            _ => {
                out.push(original[i].clone());
                i += 1;
            }
        }
    }
    if !has_session_flag {
        out.push(OsString::from("--session"));
        out.push(path.as_os_str().to_os_string());
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct LocalChromeDefaults {
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub context_window: Option<u64>,
}

pub fn read_local_chrome_defaults(env: &impl EnvLookup) -> LocalChromeDefaults {
    let mut out = LocalChromeDefaults::default();
    let Some(agent_dir) = resolve_agent_dir(env) else {
        return out;
    };
    if let Ok(raw) = fs::read_to_string(agent_dir.join("settings.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        out.provider = val.get("defaultProvider").and_then(Value::as_str).map(String::from);
        out.model_id = val.get("defaultModel").and_then(Value::as_str).map(String::from);
        out.thinking_level = val
            .get("defaultThinkingLevel")
            .and_then(Value::as_str)
            .map(String::from);
    }
    if let (Some(prov), Some(mid)) = (&out.provider, &out.model_id)
        && let Ok(raw) = fs::read_to_string(agent_dir.join("models.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(models) = val
            .get("providers")
            .and_then(|p| p.get(prov))
            .and_then(|p| p.get("models"))
            .and_then(Value::as_array)
    {
        for m in models {
            if m.get("id").and_then(Value::as_str) == Some(mid.as_str()) {
                out.context_window = m.get("contextWindow").and_then(Value::as_u64);
                break;
            }
        }
    }
    out
}

#[derive(Debug)]
pub struct LocalSessionBootstrap {
    pub session_path: PathBuf,
    pub session_id: String,
    pub leaf_id: Option<String>,
    pub cwd: Option<String>,
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub session_name: Option<String>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub initial_page: HistoryPagePayload,
    pub reader: LocalSessionReader,
}

#[derive(Debug)]
pub struct LocalSessionReader {
    path: PathBuf,
    session_id: String,
    leaf_id: Option<String>,
    oversized_ranges: HashMap<String, (u64, u64)>,
}

struct ScannedLine {
    offset: u64,
    len: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct ChromeOverlay {
    provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    session_name: Option<String>,
    context_tokens: Option<u64>,
}

impl LocalSessionReader {
    pub fn open(
        path: PathBuf,
        env: &impl EnvLookup,
    ) -> io::Result<LocalSessionBootstrap> {
        let mut file = File::open(&path)?;
        let file_len = file.metadata()?.len();
        let (header_session_id, header_cwd) = read_session_header(&mut file);
        let defaults = read_local_chrome_defaults(env);

        let mut reader = Self {
            path: path.clone(),
            session_id: header_session_id.unwrap_or_else(|| "local-session".to_string()),
            leaf_id: None,
            oversized_ranges: HashMap::new(),
        };

        let mut chrome = ChromeOverlay::default();
        let page = reader.scan_backward_page(
            &mut file,
            file_len,
            None,
            INITIAL_ZERO_NODE_MAX_ITEMS,
            INITIAL_ZERO_NODE_MAX_BYTES,
            1,
            Some(&mut chrome),
        )?;

        Ok(LocalSessionBootstrap {
            session_path: path,
            session_id: reader.session_id.clone(),
            leaf_id: reader.leaf_id.clone(),
            cwd: header_cwd,
            provider: chrome.provider.or(defaults.provider),
            model_id: chrome.model_id.or(defaults.model_id),
            thinking_level: chrome.thinking_level.or(defaults.thinking_level),
            session_name: chrome.session_name,
            context_tokens: chrome.context_tokens,
            context_window: defaults.context_window,
            initial_page: page,
            reader,
        })
    }

    pub fn open_for_pagination(path: PathBuf, session_id: String, leaf_id: Option<String>) -> Self {
        Self {
            path,
            session_id,
            leaf_id,
            oversized_ranges: HashMap::new(),
        }
    }

    pub fn read_before(&mut self, req: &HistoryPageRequestPayload) -> io::Result<HistoryPagePayload> {
        let Some((end_offset, expected_id)) = decode_local_cursor(&req.cursor) else {
            return Ok(self.empty_page(req.viewport_generation));
        };
        let mut file = File::open(&self.path)?;
        self.scan_backward_page(
            &mut file,
            end_offset,
            expected_id,
            (req.max_items as usize).clamp(1, DEFAULT_MAX_PAGE_ITEMS as usize),
            (req.max_bytes as usize).clamp(4096, DEFAULT_MAX_PAGE_BYTES as usize),
            req.viewport_generation,
            None,
        )
    }

    pub fn read_body_part(&self, req: &BodyPartRequestPayload) -> Option<BodyPartResultPayload> {
        let &(offset, total_bytes) = self.oversized_ranges.get(&req.entry_id)?;
        let mut file = File::open(&self.path).ok()?;
        let start = req.byte_offset.min(total_bytes);
        let remaining = total_bytes.saturating_sub(start);
        let to_read = remaining.min(u64::from(req.max_bytes.max(1024))) as usize;
        let mut buf = vec![0u8; to_read];
        file.seek(SeekFrom::Start(offset + start)).ok()?;
        let n = file.read(&mut buf).ok()?;
        buf.truncate(n);
        let raw_eof = start + (n as u64) >= total_bytes;
        let trimmed = trim_incomplete_utf8_tail(&buf, raw_eof);
        let next_offset = start + (trimmed.len() as u64);
        Some(BodyPartResultPayload {
            entry_id: req.entry_id.clone(),
            block_id: req.block_id.clone(),
            byte_offset: start,
            total_bytes,
            text: Some(String::from_utf8_lossy(trimmed).into_owned()),
            blob_id: None,
            eof: next_offset >= total_bytes,
            truncated: next_offset < total_bytes,
        })
    }

    fn snapshot_key(&self) -> SnapshotKey {
        SnapshotKey {
            connection_id: "local-zero-node".to_string(),
            session_id: self.session_id.clone(),
            store_generation: 1,
            branch_view_epoch: 1,
            snapshot_leaf_id: self.leaf_id.clone(),
            view_kind: HistoryViewKind::Chat,
            projection_rev: 1,
        }
    }

    fn empty_page(&self, viewport_generation: u64) -> HistoryPagePayload {
        HistoryPagePayload {
            snapshot: self.snapshot_key(),
            items: Vec::new(),
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 0,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_backward_page(
        &mut self,
        file: &mut File,
        mut cursor_end: u64,
        mut expected_id: Option<String>,
        max_items: usize,
        max_bytes: usize,
        viewport_generation: u64,
        mut chrome: Option<&mut ChromeOverlay>,
    ) -> io::Result<HistoryPagePayload> {
        let mut items_rev: Vec<HistoryItem> = Vec::new();
        let mut used_bytes = 0usize;
        let mut skipped_hidden = 0u32;
        let mut budget_exhausted = false;
        let mut chunk_size = INITIAL_TAIL_CHUNK_BYTES;
        let mut reached_start = cursor_end == 0;
        let mut hit_compaction = false;
        let mut next_cursor_offset = cursor_end;

        while cursor_end > 0 && items_rev.len() < max_items && !budget_exhausted && !hit_compaction {
            let (lines, new_cursor_end) = read_chunk_lines_ending_at(file, cursor_end, chunk_size)?;
            if lines.is_empty() {
                if new_cursor_end == 0 {
                    reached_start = true;
                    break;
                }
                // Single line exceeded chunk_size: grow window and retry from same cursor_end.
                if chunk_size >= MAX_CHUNK_BYTES {
                    reached_start = true;
                    break;
                }
                chunk_size = (chunk_size * 2).min(MAX_CHUNK_BYTES);
                continue;
            }
            chunk_size = INITIAL_TAIL_CHUNK_BYTES;

            for line in lines.into_iter().rev() {
                if line.bytes.is_empty() {
                    continue;
                }
                let parsed = parse_entry_line(&line.bytes, line.offset, line.len);
                let Some(entry) = parsed else {
                    continue;
                };
                if entry.entry_type == "session" {
                    reached_start = true;
                    next_cursor_offset = line.offset;
                    break;
                }
                if self.leaf_id.is_none() {
                    self.leaf_id = Some(entry.entry_id.clone());
                }
                if let Some(exp) = &expected_id
                    && entry.entry_id != *exp
                {
                    // Skip side-branch entry not on the active parent chain.
                    continue;
                }
                expected_id = entry.parent_id.clone();
                next_cursor_offset = line.offset;

                if let Some(ch) = chrome.as_deref_mut() {
                    update_chrome_from_entry(ch, &entry);
                }

                if entry.entry_type == "compaction" {
                    hit_compaction = true;
                    if let Some(item) = entry.into_history_item(&mut self.oversized_ranges) {
                        items_rev.push(item);
                    }
                    break;
                }

                if !entry.is_chat_visible {
                    skipped_hidden = skipped_hidden.saturating_add(1);
                    if expected_id.is_none() {
                        reached_start = true;
                        break;
                    }
                    continue;
                }

                let est_bytes = entry.estimated_wire_bytes;
                if !items_rev.is_empty() && used_bytes + est_bytes > max_bytes {
                    budget_exhausted = true;
                    // Do not consume this entry; resume right after this line on next page.
                    expected_id = Some(entry.entry_id);
                    next_cursor_offset = line.offset + (line.len as u64) + 1;
                    break;
                }

                if let Some(item) = entry.into_history_item(&mut self.oversized_ranges) {
                    used_bytes += est_bytes;
                    items_rev.push(item);
                }

                if expected_id.is_none() {
                    reached_start = true;
                    break;
                }
                if items_rev.len() >= max_items {
                    break;
                }
            }

            if new_cursor_end == 0 {
                reached_start = true;
                break;
            }
            if !budget_exhausted && !hit_compaction {
                cursor_end = new_cursor_end;
            }
        }

        items_rev.reverse();
        let has_more_older = !reached_start && !hit_compaction && expected_id.is_some() && next_cursor_offset > 0;
        let older_cursor = has_more_older.then(|| encode_local_cursor(next_cursor_offset, expected_id.as_deref()));

        Ok(HistoryPagePayload {
            snapshot: self.snapshot_key(),
            items: items_rev,
            older_cursor,
            newer_cursor: None,
            has_more_older,
            has_more_newer: false,
            high_water_seq: 0,
            active_run_ids: Vec::new(),
            skipped_hidden,
            budget_exhausted,
            stale: false,
            viewport_generation,
        })
    }
}

fn encode_local_cursor(end_offset: u64, expected_id: Option<&str>) -> String {
    match expected_id {
        Some(id) => format!("local:{end_offset}:{id}"),
        None => format!("local:{end_offset}:"),
    }
}

fn decode_local_cursor(token: &str) -> Option<(u64, Option<String>)> {
    let rest = token.strip_prefix("local:")?;
    let (off_str, id_str) = rest.split_once(':')?;
    let offset = off_str.parse::<u64>().ok()?;
    let id = (!id_str.is_empty()).then(|| id_str.to_string());
    Some((offset, id))
}

fn read_session_header(file: &mut File) -> (Option<String>, Option<String>) {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return (None, None);
    }
    let mut buf = vec![0u8; MAX_HEADER_PROBE_BYTES];
    let Ok(n) = file.read(&mut buf) else {
        return (None, None);
    };
    buf.truncate(n);
    let line_end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    let slice = trim_cr(&buf[..line_end]);
    let Ok(val) = serde_json::from_slice::<Value>(slice) else {
        return (None, None);
    };
    if val.get("type").and_then(Value::as_str) != Some("session") {
        return (None, None);
    }
    let id = val.get("id").and_then(Value::as_str).map(String::from);
    let cwd = val.get("cwd").and_then(Value::as_str).map(String::from);
    (id, cwd)
}

fn read_chunk_lines_ending_at(
    file: &mut File,
    end_offset: u64,
    chunk_size: u64,
) -> io::Result<(Vec<ScannedLine>, u64)> {
    let start_offset = end_offset.saturating_sub(chunk_size);
    let read_len = (end_offset - start_offset) as usize;
    let mut buf = vec![0u8; read_len];
    file.seek(SeekFrom::Start(start_offset))?;
    file.read_exact(&mut buf)?;

    // Drop the leading partial line unless we are at byte 0 of the file.
    let first_complete_idx = if start_offset == 0 {
        0
    } else {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => pos + 1,
            None => return Ok((Vec::new(), start_offset)),
        }
    };

    let next_cursor_end = start_offset + (first_complete_idx as u64);
    let mut lines = Vec::new();
    let mut line_start = first_complete_idx;
    for (rel_idx, &b) in buf[first_complete_idx..].iter().enumerate() {
        if b == b'\n' {
            let line_end = first_complete_idx + rel_idx;
            let raw = trim_cr(&buf[line_start..line_end]);
            if !raw.is_empty() {
                lines.push(ScannedLine {
                    offset: start_offset + (line_start as u64),
                    len: raw.len(),
                    bytes: raw.to_vec(),
                });
            }
            line_start = line_end + 1;
        }
    }
    if line_start < buf.len() {
        let raw = trim_cr(&buf[line_start..]);
        if !raw.is_empty() {
            lines.push(ScannedLine {
                offset: start_offset + (line_start as u64),
                len: raw.len(),
                bytes: raw.to_vec(),
            });
        }
    }
    Ok((lines, next_cursor_end))
}

fn trim_cr(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

struct ParsedLineEntry {
    offset: u64,
    raw_bytes: u64,
    entry_id: String,
    parent_id: Option<String>,
    entry_type: String,
    role: Option<String>,
    timestamp: String,
    custom_type: Option<String>,
    tool_call_id: Option<String>,
    parent_tool_call_id: Option<String>,
    group_key: Option<String>,
    preview_text: Option<String>,
    truncated: bool,
    oversized: bool,
    body: Option<Value>,
    is_chat_visible: bool,
    estimated_wire_bytes: usize,
    provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    session_name: Option<String>,
    context_tokens: Option<u64>,
}

impl ParsedLineEntry {
    fn into_history_item(
        self,
        oversized_ranges: &mut HashMap<String, (u64, u64)>,
    ) -> Option<HistoryItem> {
        let body_ref = if self.oversized || self.truncated {
            oversized_ranges.insert(self.entry_id.clone(), (self.offset, self.raw_bytes));
            Some(BodyRef {
                entry_id: self.entry_id.clone(),
                block_id: None,
                total_bytes: self.raw_bytes,
                mime_type: Some("application/json".to_string()),
            })
        } else {
            None
        };
        Some(HistoryItem {
            entry_id: self.entry_id,
            parent_id: self.parent_id,
            entry_type: self.entry_type,
            role: self.role,
            timestamp: self.timestamp,
            custom_type: self.custom_type,
            tool_call_id: self.tool_call_id,
            parent_tool_call_id: self.parent_tool_call_id,
            group_key: self.group_key,
            preview_text: self.preview_text,
            truncated: self.truncated,
            oversized: self.oversized,
            raw_bytes: self.raw_bytes,
            body_ref,
            body: self.body,
        })
    }
}

fn update_chrome_from_entry(chrome: &mut ChromeOverlay, entry: &ParsedLineEntry) {
    if chrome.provider.is_none() && entry.provider.is_some() {
        chrome.provider = entry.provider.clone();
    }
    if chrome.model_id.is_none() && entry.model_id.is_some() {
        chrome.model_id = entry.model_id.clone();
    }
    if chrome.thinking_level.is_none() && entry.thinking_level.is_some() {
        chrome.thinking_level = entry.thinking_level.clone();
    }
    if chrome.session_name.is_none() && entry.session_name.is_some() {
        chrome.session_name = entry.session_name.clone();
    }
    if chrome.context_tokens.is_none() && entry.context_tokens.is_some() {
        chrome.context_tokens = entry.context_tokens;
    }
}

fn parse_entry_line(raw: &[u8], offset: u64, raw_len: usize) -> Option<ParsedLineEntry> {
    if raw_len > MAX_INLINE_ENTRY_BYTES {
        return parse_oversized_entry_fast(raw, offset, raw_len);
    }
    let val: Value = serde_json::from_slice(raw).ok()?;
    let entry_type = val.get("type").and_then(Value::as_str)?.to_string();
    let entry_id = val
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let parent_id = val.get("parentId").and_then(Value::as_str).map(String::from);
    let timestamp = val
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let custom_type = val.get("customType").and_then(Value::as_str).map(String::from);
    let msg = val.get("message");
    let role = msg
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(String::from);

    let is_chat_visible = match entry_type.as_str() {
        "message" => role.as_deref() != Some("system"),
        "compaction" | "branch_summary" => true,
        "custom_message" => val.get("display").and_then(Value::as_bool) != Some(false),
        _ => false,
    };

    let (preview_text, tool_call_id, parent_tool_call_id, group_key, truncated) =
        extract_preview_and_tool_ids(&val);

    let (provider, model_id, thinking_level, session_name, context_tokens) = match entry_type.as_str() {
        "model_change" => (
            val.get("provider").and_then(Value::as_str).map(String::from),
            val.get("modelId").and_then(Value::as_str).map(String::from),
            None,
            None,
            None,
        ),
        "thinking_level_change" => (
            None,
            None,
            val.get("thinkingLevel").and_then(Value::as_str).map(String::from),
            None,
            None,
        ),
        "session_info" => (
            None,
            None,
            None,
            val.get("name").and_then(Value::as_str).map(String::from),
            None,
        ),
        "message" if role.as_deref() == Some("assistant") => {
            let prov = msg.and_then(|m| m.get("provider")).and_then(Value::as_str).map(String::from);
            let mid = msg.and_then(|m| m.get("model")).and_then(Value::as_str).map(String::from);
            let ctx_tok = msg
                .and_then(|m| m.get("usage"))
                .and_then(|u| {
                    let total = u.get("totalTokens").and_then(Value::as_u64);
                    total.or_else(|| {
                        let inp = u.get("input").and_then(Value::as_u64).unwrap_or(0);
                        let cr = u.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
                        let cw = u.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
                        let out = u.get("output").and_then(Value::as_u64).unwrap_or(0);
                        let sum = inp + cr + cw + out;
                        (sum > 0).then_some(sum)
                    })
                });
            (prov, mid, None, None, ctx_tok)
        }
        _ => (None, None, None, None, None),
    };

    Some(ParsedLineEntry {
        offset,
        raw_bytes: raw_len as u64,
        entry_id,
        parent_id,
        entry_type,
        role,
        timestamp,
        custom_type,
        tool_call_id,
        parent_tool_call_id,
        group_key,
        preview_text,
        truncated,
        oversized: false,
        body: is_chat_visible.then_some(val),
        is_chat_visible,
        estimated_wire_bytes: raw_len + 256,
        provider,
        model_id,
        thinking_level,
        session_name,
        context_tokens,
    })
}

/// Fast zero-DOM metadata extraction for oversized (>64 KiB) JSONL lines.
/// Inspects only the first 8 KiB prefix so multi-MiB tool outputs parse in microseconds.
fn parse_oversized_entry_fast(raw: &[u8], offset: u64, raw_len: usize) -> Option<ParsedLineEntry> {
    let probe_len = raw.len().min(8192);
    let prefix = String::from_utf8_lossy(trim_incomplete_utf8_tail(&raw[..probe_len], probe_len == raw.len()));
    let entry_type = extract_json_str_field(&prefix, "type")?;
    let entry_id = extract_json_str_field(&prefix, "id").unwrap_or_default();
    let parent_id = extract_json_str_field(&prefix, "parentId");
    let timestamp = extract_json_str_field(&prefix, "timestamp").unwrap_or_default();
    let role = extract_json_str_field(&prefix, "role");
    let custom_type = extract_json_str_field(&prefix, "customType");
    let tool_call_id = extract_json_str_field(&prefix, "toolCallId");
    let parent_tool_call_id = extract_json_str_field(&prefix, "parentToolCallId");
    let group_key = parent_tool_call_id.clone().or_else(|| tool_call_id.clone());

    let is_chat_visible = match entry_type.as_str() {
        "message" => role.as_deref() != Some("system"),
        "compaction" | "branch_summary" | "custom_message" => true,
        _ => false,
    };

    let preview = extract_json_str_field(&prefix, "text")
        .or_else(|| extract_json_str_field(&prefix, "summary"))
        .map(|s| truncate_chars(&s, MAX_PREVIEW_CHARS))
        .unwrap_or_else(|| {
            format!("[oversized entry {entry_id} ({raw_len} bytes) — press Ctrl+O to load]")
        });

    Some(ParsedLineEntry {
        offset,
        raw_bytes: raw_len as u64,
        entry_id,
        parent_id,
        entry_type,
        role,
        timestamp,
        custom_type,
        tool_call_id,
        parent_tool_call_id,
        group_key,
        preview_text: Some(preview),
        truncated: true,
        oversized: true,
        body: None,
        is_chat_visible,
        estimated_wire_bytes: 2560,
        provider: None,
        model_id: None,
        thinking_level: None,
        session_name: None,
        context_tokens: None,
    })
}

fn extract_json_str_field(json_prefix: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let idx = json_prefix.find(&needle)?;
    let rest = json_prefix[idx + needle.len()..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = String::new();
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(out),
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => out.push(' '),
                }
                i += 1;
            }
            _ => {
                let ch = rest[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        if out.len() >= MAX_PREVIEW_CHARS {
            return Some(out);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn extract_preview_and_tool_ids(
    val: &Value,
) -> (Option<String>, Option<String>, Option<String>, Option<String>, bool) {
    let mut raw_text = String::new();
    let mut tool_call_id = None;
    let mut parent_tool_call_id = None;
    let mut group_key = None;

    if let Some(msg) = val.get("message") {
        tool_call_id = msg.get("toolCallId").and_then(Value::as_str).map(String::from);
        parent_tool_call_id = msg
            .get("parentToolCallId")
            .and_then(Value::as_str)
            .map(String::from);
        if tool_call_id.is_some() {
            group_key = parent_tool_call_id.clone().or_else(|| tool_call_id.clone());
        }
        if msg.get("role").and_then(Value::as_str) == Some("bashExecution") {
            let cmd = msg.get("command").and_then(Value::as_str).unwrap_or("");
            let out = msg.get("output").and_then(Value::as_str).unwrap_or("");
            raw_text = if cmd.is_empty() {
                out.to_string()
            } else if out.is_empty() {
                format!("$ {cmd}")
            } else {
                format!("$ {cmd}\n{out}")
            };
        } else if let Some(content) = msg.get("content") {
            if let Some(s) = content.as_str() {
                raw_text = s.to_string();
            } else if let Some(arr) = content.as_array() {
                let mut parts = Vec::new();
                for block in arr {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                parts.push(t.to_string());
                            }
                        }
                        "thinking" => {
                            if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                                parts.push(t.to_string());
                            }
                        }
                        "toolCall" => {
                            if tool_call_id.is_none()
                                && let Some(id) = block.get("id").and_then(Value::as_str)
                            {
                                tool_call_id = Some(id.to_string());
                                if group_key.is_none() {
                                    group_key = Some(id.to_string());
                                }
                            }
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                            parts.push(format!("[tool:{name}]"));
                        }
                        _ => {}
                    }
                }
                raw_text = parts.join("\n");
            }
        }
    } else if let Some(summary) = val.get("summary").and_then(Value::as_str) {
        raw_text = summary.to_string();
    } else if let Some(content) = val.get("content").and_then(Value::as_str) {
        raw_text = content.to_string();
    }

    let char_count = raw_text.chars().count();
    if char_count > MAX_PREVIEW_CHARS {
        (
            Some(truncate_chars(&raw_text, MAX_PREVIEW_CHARS)),
            tool_call_id,
            parent_tool_call_id,
            group_key,
            true,
        )
    } else {
        (
            (!raw_text.is_empty()).then_some(raw_text),
            tool_call_id,
            parent_tool_call_id,
            group_key,
            false,
        )
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn trim_incomplete_utf8_tail(buf: &[u8], raw_eof: bool) -> &[u8] {
    if raw_eof || buf.is_empty() {
        return buf;
    }
    let mut i = buf.len() - 1;
    let mut cont = 0usize;
    while i > 0 && (buf[i] & 0xc0) == 0x80 && cont < 3 {
        i -= 1;
        cont += 1;
    }
    let lead = buf[i];
    let expected = if (lead & 0x80) == 0 {
        1
    } else if (lead & 0xe0) == 0xc0 {
        2
    } else if (lead & 0xf0) == 0xe0 {
        3
    } else if (lead & 0xf8) == 0xf0 {
        4
    } else {
        return &buf[..i];
    };
    if buf.len() - i < expected {
        &buf[..i]
    } else {
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

    struct MapEnv(HashMap<String, String>);
    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn reverse_tail_follows_parent_chain_skips_side_branch_and_handles_oversized() {
        let dir = std::env::temp_dir().join(format!("metis-zero-node-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("sess.jsonl");
        let big_text = "A".repeat(80_000);
        let mut f = File::create(&jsonl).unwrap();
        let hdr = concat!(
            r#"{"type":"session","version":3,"id":"s-test","#,
            r#""timestamp":"2026-12-01T00:00:00Z","cwd":"/tmp/ws"}"#
        );
        writeln!(f, "{hdr}").unwrap();
        let u1 = concat!(
            r#"{"type":"message","id":"u1","parentId":null,"#,
            r#""timestamp":"2026-12-01T00:00:01Z","message":{"role":"user","content":"first"}}"#
        );
        writeln!(f, "{u1}").unwrap();
        let side1 = concat!(
            r#"{"type":"message","id":"side1","parentId":"u1","timestamp":"2026-12-01T00:00:02Z","#,
            r#""message":{"role":"assistant","content":"side branch"}}"#
        );
        writeln!(f, "{side1}").unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"tr-big","parentId":"u1","#,
                r#""timestamp":"2026-12-01T00:00:03Z","message":{{"role":"toolResult","#,
                r#""toolCallId":"tc1","content":[{{"type":"text","text":"{}"}}]}}}}"#
            ),
            big_text
        )
        .unwrap();
        let tl1 = concat!(
            r#"{"type":"thinking_level_change","id":"tl1","parentId":"tr-big","#,
            r#""timestamp":"2026-12-01T00:00:04Z","thinkingLevel":"high"}"#
        );
        writeln!(f, "{tl1}").unwrap();
        let a2 = concat!(
            r#"{"type":"message","id":"a2","parentId":"tl1","timestamp":"2026-12-01T00:00:05Z","#,
            r#""message":{"role":"assistant","provider":"p1","model":"m1","#,
            r#""content":[{"type":"text","text":"FINAL_SENTINEL"}]}}"#
        );
        writeln!(f, "{a2}").unwrap();
        drop(f);

        let env = MapEnv(HashMap::new());
        let boot = LocalSessionReader::open(jsonl.clone(), &env).unwrap();
        assert_eq!(boot.session_id, "s-test");
        assert_eq!(boot.leaf_id.as_deref(), Some("a2"));
        assert_eq!(boot.provider.as_deref(), Some("p1"));
        assert_eq!(boot.model_id.as_deref(), Some("m1"));
        assert_eq!(boot.thinking_level.as_deref(), Some("high"));

        let ids: Vec<&str> = boot
            .initial_page
            .items
            .iter()
            .map(|i| i.entry_id.as_str())
            .collect();
        assert_eq!(ids, vec!["u1", "tr-big", "a2"]);
        assert!(boot.initial_page.items[1].oversized);

        let part = boot
            .reader
            .read_body_part(&BodyPartRequestPayload {
                snapshot: boot.initial_page.snapshot.clone(),
                entry_id: "tr-big".into(),
                block_id: None,
                byte_offset: 0,
                max_bytes: 1024,
            })
            .unwrap();
        assert!(!part.eof);
        assert!(part.text.as_deref().unwrap_or("").contains("\"id\":\"tr-big\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_args_preserve_explicit_session_or_inject_recorded_path() {
        let orig = vec![OsString::from("-c"), OsString::from("--thinking"), OsString::from("high")];
        let wake = build_wake_passthrough_args(&orig, Some(Path::new("/tmp/a.jsonl")));
        assert_eq!(
            wake,
            vec![
                OsString::from("--thinking"),
                OsString::from("high"),
                OsString::from("--session"),
                OsString::from("/tmp/a.jsonl")
            ]
        );

        let explicit = vec![OsString::from("--session"), OsString::from("/tmp/b.jsonl")];
        assert_eq!(
            build_wake_passthrough_args(&explicit, Some(Path::new("/tmp/a.jsonl"))),
            explicit
        );
    }
}
