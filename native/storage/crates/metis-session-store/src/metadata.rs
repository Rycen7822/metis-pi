use std::borrow::Cow;
use std::fmt;

use memchr::memmem;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
pub const FLAG_HAS_META_EXTRA: i64 = 1 << 4;

pub const MAX_META_EXTRA_BYTES: usize = 4096;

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
    pub meta_extra: String,
}

macro_rules! ignore_non_str_visitors {
    ($val:expr) => {
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok($val)
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($val)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($val)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($val)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($val)
        }
    };
}

macro_rules! ignore_seq_visitor {
    ($val:expr) => {
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok($val)
        }
    };
}

macro_rules! ignore_map_visitor {
    ($val:expr) => {
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok($val)
        }
    };
}

fn deserialize_tool_call_count<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    struct IsToolCallStr(bool);
    struct IsToolCallStrVisitor;
    impl<'de> Visitor<'de> for IsToolCallStrVisitor {
        type Value = IsToolCallStr;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a block type value")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(IsToolCallStr(v == "toolCall"))
        }
        ignore_non_str_visitors!(IsToolCallStr(false));
        ignore_seq_visitor!(IsToolCallStr(false));
        ignore_map_visitor!(IsToolCallStr(false));
    }
    impl<'de> Deserialize<'de> for IsToolCallStr {
        fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
            d.deserialize_any(IsToolCallStrVisitor)
        }
    }

    struct BlockIsToolCall(bool);
    struct BlockVisitor;
    impl<'de> Visitor<'de> for BlockVisitor {
        type Value = BlockIsToolCall;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a content block")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut is_tc = false;
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key == "type" {
                    is_tc |= map.next_value::<IsToolCallStr>()?.0;
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(BlockIsToolCall(is_tc))
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(BlockIsToolCall(false))
        }
        ignore_non_str_visitors!(BlockIsToolCall(false));
        ignore_seq_visitor!(BlockIsToolCall(false));
    }
    impl<'de> Deserialize<'de> for BlockIsToolCall {
        fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
            d.deserialize_any(BlockVisitor)
        }
    }

    struct ContentVisitor;
    impl<'de> Visitor<'de> for ContentVisitor {
        type Value = u32;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("message content")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<u32, A::Error> {
            let mut count = 0u32;
            while let Some(block) = seq.next_element::<BlockIsToolCall>()? {
                if block.0 {
                    count = count.saturating_add(1);
                }
            }
            Ok(count)
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<u32, E> {
            Ok(0)
        }
        ignore_non_str_visitors!(0);
        ignore_map_visitor!(0);
    }

    deserializer.deserialize_any(ContentVisitor)
}

#[derive(Deserialize)]
struct MessageHead<'a> {
    #[serde(borrow, default)]
    role: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    api: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    provider: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    model: Option<Cow<'a, str>>,
    #[serde(rename = "responseModel", borrow, default)]
    response_model: Option<Cow<'a, str>>,
    #[serde(rename = "responseId", borrow, default)]
    response_id: Option<Cow<'a, str>>,
    #[serde(rename = "stopReason", borrow, default)]
    stop_reason: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_tool_call_count")]
    content: u32,
}

#[derive(Deserialize)]
struct EntryHead<'a> {
    #[serde(rename = "type", borrow, default)]
    entry_type: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    id: Option<Cow<'a, str>>,
    #[serde(rename = "parentId", borrow, default)]
    parent_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(default)]
    display: Option<bool>,
    #[serde(rename = "firstKeptEntryId", borrow, default)]
    first_kept_entry_id: Option<Cow<'a, str>>,
    #[serde(rename = "tokensBefore", default)]
    tokens_before: Option<Value>,
    #[serde(rename = "fromHook", default)]
    from_hook: Option<bool>,
    #[serde(rename = "fromId", borrow, default)]
    from_id: Option<Cow<'a, str>>,
    #[serde(rename = "thinkingLevel", borrow, default)]
    thinking_level: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    provider: Option<Cow<'a, str>>,
    #[serde(rename = "modelId", borrow, default)]
    model_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    kind: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(rename = "customType", borrow, default)]
    custom_type: Option<Cow<'a, str>>,
    #[serde(rename = "targetId", borrow, default)]
    target_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    label: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    message: Option<MessageHead<'a>>,
}

#[derive(Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct MetaExtraPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_timestamp: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_kept_entry_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens_before: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_hook: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_type: Option<&'a str>,
}

fn build_meta_extra(
    head: &EntryHead<'_>,
    entry_type: &str,
    type_code: i64,
    role_code: i64,
    ts_parsed_ok: bool,
) -> Option<String> {
    let mut extra = MetaExtraPayload::default();
    if !ts_parsed_ok && let Some(ts) = head.timestamp.as_deref() {
        extra.raw_timestamp = Some(ts);
    }
    match type_code {
        ETYPE_MESSAGE => {
            let msg = head.message.as_ref()?;
            if role_code == ROLE_ASSISTANT {
                extra.api = msg.api.as_deref();
                extra.provider = msg.provider.as_deref();
                extra.model = msg.model.as_deref();
                extra.response_model = msg.response_model.as_deref();
                extra.response_id = msg.response_id.as_deref();
                if msg.content > 0 {
                    extra.tool_call_count = Some(msg.content);
                }
                extra.usage = msg.usage.as_ref();
                extra.stop_reason = msg.stop_reason.as_deref();
                extra.timestamp = msg.timestamp.as_ref();
            } else if role_code == ROLE_TOOL_RESULT {
                extra.usage = msg.usage.as_ref();
            } else if role_code == ROLE_OTHER || role_code == ROLE_NONE {
                extra.role = msg.role.as_deref();
            }
        }
        ETYPE_THINKING_LEVEL_CHANGE => {
            extra.thinking_level = head.thinking_level.as_deref();
        }
        ETYPE_MODEL_CHANGE => {
            extra.provider = head.provider.as_deref();
            extra.model_id = head.model_id.as_deref();
        }
        ETYPE_USAGE => {
            extra.kind = head.kind.as_deref();
            extra.provider = head.provider.as_deref();
            extra.model = head.model.as_deref();
            extra.usage = head.usage.as_ref();
        }
        ETYPE_COMPACTION => {
            extra.first_kept_entry_id = head.first_kept_entry_id.as_deref();
            extra.tokens_before = head.tokens_before.as_ref();
            extra.usage = head.usage.as_ref();
            extra.from_hook = head.from_hook;
        }
        ETYPE_BRANCH_SUMMARY => {
            extra.from_id = head.from_id.as_deref();
            extra.usage = head.usage.as_ref();
            extra.from_hook = head.from_hook;
        }
        ETYPE_CUSTOM => {
            extra.custom_type = head.custom_type.as_deref();
        }
        ETYPE_CUSTOM_MESSAGE => {
            extra.custom_type = head.custom_type.as_deref();
            extra.display = head.display;
        }
        ETYPE_CONTEXT_EDIT => {
            extra.target_id = head.target_id.as_deref();
        }
        ETYPE_LABEL => {
            extra.target_id = head.target_id.as_deref();
            extra.label = head.label.as_deref();
        }
        ETYPE_SESSION_INFO => {
            extra.name = head.name.as_deref();
        }
        _ => {
            extra.source_type = Some(entry_type);
        }
    }

    if extra == MetaExtraPayload::default() {
        return Some(String::new());
    }
    let json = serde_json::to_string(&extra).ok()?;
    if json.len() > MAX_META_EXTRA_BYTES {
        return None;
    }
    Some(json)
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
    metis_sys::parse_iso8601_ms_str(s).unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn build_meta(
    entry_type: &str,
    id: &str,
    parent_id: Option<&str>,
    ts_ms: i64,
    role: Option<&str>,
    display: Option<bool>,
    first_kept_entry_id: Option<&str>,
    seq_index: usize,
    meta_extra: Option<String>,
) -> EntryMeta {
    if entry_type == "session" {
        return EntryMeta {
            is_header: true,
            id: id.to_string(),
            parent_id: None,
            type_code: ETYPE_UNKNOWN,
            role_code: ROLE_NONE,
            flags: 0,
            ts_ms,
            first_kept_entry_id: None,
            meta_extra: String::new(),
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
    let meta_extra_str = match meta_extra {
        Some(extra) => {
            flags |= FLAG_HAS_META_EXTRA;
            extra
        }
        None => String::new(),
    };

    EntryMeta {
        is_header: false,
        id: id.to_string(),
        parent_id: parent_id.map(str::to_string),
        type_code,
        role_code,
        flags,
        ts_ms,
        first_kept_entry_id: first_kept_entry_id.map(str::to_string),
        meta_extra: meta_extra_str,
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

fn parse_head_meta_extra(
    head: &EntryHead<'_>,
    entry_type: &str,
    role: Option<&str>,
    ts_parsed_ok: bool,
) -> Option<String> {
    if entry_type == "session" {
        return None;
    }
    let type_code = map_type(entry_type);
    let role_code = role.map(map_role).unwrap_or(ROLE_NONE);
    build_meta_extra(head, entry_type, type_code, role_code, ts_parsed_ok)
}

pub fn extract_meta_extra(raw_line: &[u8]) -> Option<String> {
    let head = serde_json::from_slice::<EntryHead<'_>>(raw_line).ok()?;
    let entry_type = head.entry_type.as_deref()?;
    let role = head.message.as_ref().and_then(|m| m.role.as_deref());
    let ts_parsed_ok = head
        .timestamp
        .as_deref()
        .and_then(metis_sys::parse_iso8601_ms_str)
        .is_some();
    parse_head_meta_extra(&head, entry_type, role, ts_parsed_ok)
}

pub fn parse_entry_meta(raw_line: &[u8], seq_index: usize) -> Option<EntryMeta> {
    if let Ok(head) = serde_json::from_slice::<EntryHead<'_>>(raw_line) {
        let entry_type = head.entry_type.as_deref()?;
        let role = head.message.as_ref().and_then(|m| m.role.as_deref());
        let parsed_ts = head
            .timestamp
            .as_deref()
            .and_then(metis_sys::parse_iso8601_ms_str);
        let meta_extra = parse_head_meta_extra(&head, entry_type, role, parsed_ts.is_some());
        return Some(build_meta(
            entry_type,
            head.id.as_deref().unwrap_or(""),
            head.parent_id.as_deref(),
            parsed_ts.unwrap_or(0),
            role,
            head.display,
            head.first_kept_entry_id.as_deref(),
            seq_index,
            meta_extra,
        ));
    }

    let prefix = &raw_line[..raw_line.len().min(4096)];
    let tail = if raw_line.len() > 4096 {
        Some(&raw_line[raw_line.len() - 4096..])
    } else {
        None
    };
    let find_str = |key: &[u8]| {
        extract_json_string_field(prefix, key)
            .or_else(|| tail.and_then(|t| extract_json_string_field(t, key)))
    };
    let entry_type = find_str(b"\"type\":")?;
    let id = find_str(b"\"id\":").unwrap_or("");
    let parent_id = find_str(b"\"parentId\":");
    let ts_ms = find_str(b"\"timestamp\":")
        .map(parse_iso8601_ms)
        .unwrap_or(0);
    let role = find_str(b"\"role\":");
    let first_kept = find_str(b"\"firstKeptEntryId\":");
    let display = if memmem::find(prefix, b"\"display\":false").is_some()
        || tail.is_some_and(|t| memmem::find(t, b"\"display\":false").is_some())
    {
        Some(false)
    } else {
        None
    };

    Some(build_meta(
        entry_type,
        id,
        parent_id,
        ts_ms,
        role,
        display,
        first_kept,
        seq_index,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_extra_extracts_all_types_and_counts_tool_calls() {
        let user = concat!(
            r#"{"type":"message","id":"u1","parentId":null,"#,
            r#""timestamp":"2026-10-12T14:23:55.279Z","message":{"role":"user","content":"hello"}}"#
        );
        let m_user = parse_entry_meta(user.as_bytes(), 0).unwrap();
        assert_ne!(m_user.flags & FLAG_HAS_META_EXTRA, 0);
        assert_eq!(m_user.meta_extra, "");

        let asst = concat!(
            r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-10-12T14:23:56.000Z","#,
            r#""message":{"role":"assistant","api":"anthropic-messages","provider":"anthropic","#,
            r#""model":"claude-sonnet-4","responseModel":"claude-sonnet-4-2025","responseId":"msg_1","#,
            r#""stopReason":"toolUse","timestamp":1760279036000,"#,
            r#""usage":{"input":100,"output":25,"totalTokens":125},"#,
            r#""content":[{"type":"thinking","thinking":"long text"},"#,
            r#"{"type":"toolCall","id":"tc1","name":"read","arguments":{"path":"a.ts"}},"#,
            r#"{"type":"text","text":"done"},"#,
            r#"{"type":"toolCall","id":"tc2","name":"bash","arguments":{"cmd":"ls"}}]}}"#
        );
        let m_asst = parse_entry_meta(asst.as_bytes(), 1).unwrap();
        assert_ne!(m_asst.flags & FLAG_HAS_META_EXTRA, 0);
        let parsed: Value = serde_json::from_str(&m_asst.meta_extra).unwrap();
        assert_eq!(parsed["provider"], "anthropic");
        assert_eq!(parsed["model"], "claude-sonnet-4");
        assert_eq!(parsed["toolCallCount"], 2);
        assert_eq!(parsed["usage"]["input"], 100);
        assert_eq!(parsed["stopReason"], "toolUse");
        assert_eq!(parsed["timestamp"], 1760279036000i64);

        let custom = concat!(
            r#"{"type":"custom","id":"c1","parentId":"a1","timestamp":"2026-10-12T14:23:57.000Z","#,
            r#""customType":"context-prune-index","data":{"huge":[1,2,3]}}"#
        );
        let m_custom = parse_entry_meta(custom.as_bytes(), 2).unwrap();
        assert_ne!(m_custom.flags & FLAG_HAS_META_EXTRA, 0);
        assert_eq!(m_custom.meta_extra, r#"{"customType":"context-prune-index"}"#);

        let label = concat!(
            r#"{"type":"label","id":"l1","parentId":"c1","timestamp":"2026-10-12T14:23:58.000Z","#,
            r#""targetId":"u1","label":"say \"hi\"\nnow"}"#
        );
        let m_label = parse_entry_meta(label.as_bytes(), 3).unwrap();
        assert_ne!(m_label.flags & FLAG_HAS_META_EXTRA, 0);
        let parsed_label: Value = serde_json::from_str(&m_label.meta_extra).unwrap();
        assert_eq!(parsed_label["targetId"], "u1");
        assert_eq!(parsed_label["label"], "say \"hi\"\nnow");

        let comp = concat!(
            r#"{"type":"compaction","id":"k1","parentId":"l1","timestamp":"2026-10-12T14:23:59.000Z","#,
            r#""firstKeptEntryId":"u1","tokensBefore":180000,"fromHook":true,"#,
            r#""summary":"massive summary omitted","usage":{"input":10,"output":5}}"#
        );
        let m_comp = parse_entry_meta(comp.as_bytes(), 4).unwrap();
        assert_ne!(m_comp.flags & FLAG_HAS_META_EXTRA, 0);
        let parsed_comp: Value = serde_json::from_str(&m_comp.meta_extra).unwrap();
        assert_eq!(parsed_comp["firstKeptEntryId"], "u1");
        assert_eq!(parsed_comp["tokensBefore"], 180000);
        assert_eq!(parsed_comp["fromHook"], true);
        assert!(parsed_comp.get("summary").is_none());

        let huge_label = format!(
            concat!(
                r#"{{"type":"label","id":"l2","parentId":"k1","timestamp":"2026-10-12T14:24:00.000Z","#,
                r#""targetId":"u1","label":"{}"}}"#
            ),
            "x".repeat(MAX_META_EXTRA_BYTES + 64)
        );
        let m_huge = parse_entry_meta(huge_label.as_bytes(), 5).unwrap();
        assert_eq!(m_huge.flags & FLAG_HAS_META_EXTRA, 0);
        assert_eq!(m_huge.meta_extra, "");
    }
}
