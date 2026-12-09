use memchr::memmem;
use serde::Deserialize;

pub const ETYPE_UNKNOWN: i64 = 0;
pub const ETYPE_MESSAGE: i64 = 1;
pub const ETYPE_THINKING_LEVEL_CHANGE: i64 = 2;
pub const ETYPE_MODEL_CHANGE: i64 = 3;
pub const ETYPE_USAGE: i64 = 4;
pub const ETYPE_COMPACTION: i64 = 5;
pub const ETYPE_BRANCH_SUMMARY: i64 = 6;
pub const ETYPE_CUSTOM: i64 = 7;
pub const ETYPE_CUSTOM_MESSAGE: i64 = 8;
pub const ETYPE_CONTEXT_EDIT: i64 = 9;
pub const ETYPE_LABEL: i64 = 10;
pub const ETYPE_SESSION_INFO: i64 = 11;

pub const ROLE_NONE: i64 = 0;
pub const ROLE_USER: i64 = 1;
pub const ROLE_ASSISTANT: i64 = 2;
pub const ROLE_TOOL_RESULT: i64 = 3;
pub const ROLE_SYSTEM: i64 = 4;
pub const ROLE_BASH_EXECUTION: i64 = 5;
pub const ROLE_CUSTOM: i64 = 6;
pub const ROLE_OTHER: i64 = 7;

pub const FLAG_CHAT_VISIBLE: i64 = 1 << 0;
pub const FLAG_IS_COMPACTION: i64 = 1 << 1;
pub const FLAG_DISPLAY_FALSE: i64 = 1 << 2;
pub const FLAG_HAS_ATTACHMENT: i64 = 1 << 3;

#[derive(Debug, Clone)]
pub struct EntryMeta {
    pub is_header: bool,
    pub id: String,
    pub parent_id: Option<String>,
    pub type_code: i64,
    pub role_code: i64,
    pub flags: i64,
    pub ts_ms: i64,
    pub first_kept_entry_id: Option<String>,
}

#[derive(Deserialize)]
struct MessageHead<'a> {
    #[serde(borrow)]
    role: Option<&'a str>,
}

#[derive(Deserialize)]
struct EntryHead<'a> {
    #[serde(rename = "type", borrow)]
    entry_type: Option<&'a str>,
    #[serde(borrow)]
    id: Option<&'a str>,
    #[serde(rename = "parentId", borrow)]
    parent_id: Option<&'a str>,
    #[serde(borrow)]
    timestamp: Option<&'a str>,
    display: Option<bool>,
    #[serde(rename = "firstKeptEntryId", borrow)]
    first_kept_entry_id: Option<&'a str>,
    #[serde(borrow)]
    message: Option<MessageHead<'a>>,
}

pub fn entry_type_str(code: i64) -> &'static str {
    match code {
        ETYPE_MESSAGE => "message",
        ETYPE_THINKING_LEVEL_CHANGE => "thinking_level_change",
        ETYPE_MODEL_CHANGE => "model_change",
        ETYPE_USAGE => "usage",
        ETYPE_COMPACTION => "compaction",
        ETYPE_BRANCH_SUMMARY => "branch_summary",
        ETYPE_CUSTOM => "custom",
        ETYPE_CUSTOM_MESSAGE => "custom_message",
        ETYPE_CONTEXT_EDIT => "context_edit",
        ETYPE_LABEL => "label",
        ETYPE_SESSION_INFO => "session_info",
        _ => "unknown",
    }
}

pub fn role_str(code: i64) -> Option<&'static str> {
    match code {
        ROLE_USER => Some("user"),
        ROLE_ASSISTANT => Some("assistant"),
        ROLE_TOOL_RESULT => Some("toolResult"),
        ROLE_SYSTEM => Some("system"),
        ROLE_BASH_EXECUTION => Some("bashExecution"),
        ROLE_CUSTOM => Some("custom"),
        _ => None,
    }
}

fn map_type(s: &str) -> i64 {
    match s {
        "message" => ETYPE_MESSAGE,
        "thinking_level_change" => ETYPE_THINKING_LEVEL_CHANGE,
        "model_change" => ETYPE_MODEL_CHANGE,
        "usage" => ETYPE_USAGE,
        "compaction" => ETYPE_COMPACTION,
        "branch_summary" => ETYPE_BRANCH_SUMMARY,
        "custom" => ETYPE_CUSTOM,
        "custom_message" => ETYPE_CUSTOM_MESSAGE,
        "context_edit" => ETYPE_CONTEXT_EDIT,
        "label" => ETYPE_LABEL,
        "session_info" => ETYPE_SESSION_INFO,
        _ => ETYPE_UNKNOWN,
    }
}

fn map_role(s: &str) -> i64 {
    match s {
        "user" => ROLE_USER,
        "assistant" => ROLE_ASSISTANT,
        "toolResult" => ROLE_TOOL_RESULT,
        "system" => ROLE_SYSTEM,
        "bashExecution" => ROLE_BASH_EXECUTION,
        "custom" => ROLE_CUSTOM,
        _ => ROLE_OTHER,
    }
}

pub fn parse_iso8601_ms(s: &str) -> i64 {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return 0;
    }
    let d = |i: usize, n: usize| -> Option<i64> {
        let mut v = 0i64;
        for &c in b.get(i..i + n)? {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as i64;
        }
        Some(v)
    };
    let (Some(y), Some(mo), Some(day), Some(h), Some(mi), Some(se)) = (
        d(0, 4),
        d(5, 2),
        d(8, 2),
        d(11, 2),
        d(14, 2),
        d(17, 2),
    ) else {
        return 0;
    };
    let ms = if b.len() >= 23 && b[19] == b'.' {
        d(20, 3).unwrap_or(0)
    } else {
        0
    };
    let y_adj = y - if mo <= 2 { 1 } else { 0 };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    ((days * 86400 + h * 3600 + mi * 60 + se) * 1000) + ms
}

#[allow(clippy::too_many_arguments)]
fn build_meta(
    entry_type: &str,
    id: &str,
    parent_id: Option<&str>,
    timestamp: Option<&str>,
    role: Option<&str>,
    display: Option<bool>,
    first_kept_entry_id: Option<&str>,
    seq_index: usize,
) -> EntryMeta {
    if entry_type == "session" {
        return EntryMeta {
            is_header: true,
            id: id.to_string(),
            parent_id: None,
            type_code: ETYPE_UNKNOWN,
            role_code: ROLE_NONE,
            flags: 0,
            ts_ms: timestamp.map(parse_iso8601_ms).unwrap_or(0),
            first_kept_entry_id: None,
        };
    }
    let type_code = map_type(entry_type);
    let role_code = role.map(map_role).unwrap_or(ROLE_NONE);
    let mut flags = 0i64;
    match type_code {
        ETYPE_MESSAGE => {
            if role_code != ROLE_SYSTEM {
                flags |= FLAG_CHAT_VISIBLE;
            }
        }
        ETYPE_COMPACTION => {
            flags |= FLAG_IS_COMPACTION;
            if seq_index == 0 {
                flags |= FLAG_CHAT_VISIBLE;
            }
        }
        ETYPE_BRANCH_SUMMARY => {
            flags |= FLAG_CHAT_VISIBLE;
        }
        ETYPE_CUSTOM_MESSAGE => {
            if display == Some(false) {
                flags |= FLAG_DISPLAY_FALSE;
            } else {
                flags |= FLAG_CHAT_VISIBLE;
            }
        }
        _ => {}
    }

    EntryMeta {
        is_header: false,
        id: id.to_string(),
        parent_id: parent_id.map(str::to_string),
        type_code,
        role_code,
        flags,
        ts_ms: timestamp.map(parse_iso8601_ms).unwrap_or(0),
        first_kept_entry_id: first_kept_entry_id.map(str::to_string),
    }
}

fn extract_json_string_field<'a>(line: &'a [u8], needle: &[u8]) -> Option<&'a str> {
    let pos = memmem::find(line, needle)?;
    let mut i = pos + needle.len();
    while i < line.len() && line[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= line.len() || line[i] != b'"' {
        return None;
    }
    i += 1;
    let start = i;
    while i < line.len() {
        if line[i] == b'\\' {
            i += 2;
            continue;
        }
        if line[i] == b'"' {
            return std::str::from_utf8(&line[start..i]).ok();
        }
        i += 1;
    }
    None
}

pub fn parse_entry_meta(raw_line: &[u8], seq_index: usize) -> Option<EntryMeta> {
    if let Ok(head) = serde_json::from_slice::<EntryHead<'_>>(raw_line) {
        let entry_type = head.entry_type?;
        return Some(build_meta(
            entry_type,
            head.id.unwrap_or(""),
            head.parent_id,
            head.timestamp,
            head.message.as_ref().and_then(|m| m.role),
            head.display,
            head.first_kept_entry_id,
            seq_index,
        ));
    }

    let prefix = &raw_line[..raw_line.len().min(4096)];
    let entry_type = extract_json_string_field(prefix, b"\"type\":")?;
    let id = extract_json_string_field(prefix, b"\"id\":").unwrap_or("");
    let parent_id = extract_json_string_field(prefix, b"\"parentId\":");
    let timestamp = extract_json_string_field(prefix, b"\"timestamp\":");
    let role = extract_json_string_field(prefix, b"\"role\":");
    let first_kept = extract_json_string_field(prefix, b"\"firstKeptEntryId\":");
    let display = if memmem::find(prefix, b"\"display\":false").is_some() {
        Some(false)
    } else {
        None
    };

    Some(build_meta(
        entry_type,
        id,
        parent_id,
        timestamp,
        role,
        display,
        first_kept,
        seq_index,
    ))
}
