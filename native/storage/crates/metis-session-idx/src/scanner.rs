use std::fs::File;
use std::io;

use memchr::{memchr, memchr3};

use crate::format::{
    ETYPE_BRANCH_SUMMARY, ETYPE_COMPACTION, ETYPE_CONTEXT_EDIT, ETYPE_CUSTOM, ETYPE_CUSTOM_MESSAGE,
    ETYPE_LABEL, ETYPE_MESSAGE, ETYPE_MODEL_CHANGE, ETYPE_SESSION_INFO, ETYPE_THINKING_LEVEL_CHANGE,
    ETYPE_UNKNOWN, ETYPE_USAGE, OVERSIZED_LINE_BYTES, RFLAG_DISPLAY_FALSE, RFLAG_FROM_HOOK,
    RFLAG_HAS_USAGE, RFLAG_OVERSIZED, RFLAG_STOP_REASON_SHIFT, RFLAG_THINKING_SHIFT,
    ROLE_ASSISTANT, ROLE_NONE, STOP_NONE, THINK_OFF, entry_type_from_bytes, parse_iso8601_ms,
    role_from_bytes, stop_reason_from_bytes, thinking_from_bytes,
};
use crate::io_ext::read_at;

#[derive(Debug, Default)]
pub struct ScannedUsage {
    pub present: bool,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_total: f64,
}

#[derive(Debug)]
pub struct ScannedEntry {
    pub file_offset: u64,
    pub line_len: u32,
    pub is_header: bool,
    pub entry_type: u8,
    pub role: u8,
    pub flags: u16,
    pub timestamp_ms: i64,
    pub id: Vec<u8>,
    pub parent_id: Option<Vec<u8>>,
    pub aux_target_id: Option<Vec<u8>>,
    pub text_aux: Option<Vec<u8>>,
    pub intern_key: Option<Vec<u8>>,
    pub tokens_before: u32,
    pub tool_call_count: u16,
    pub usage: ScannedUsage,
    pub raw_header: Option<Vec<u8>>,
}

#[inline]
pub(crate) fn skip_ws(buf: &[u8], mut i: usize) -> usize {
    while i < buf.len() {
        match buf[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            _ => break,
        }
    }
    i
}

#[inline]
fn skip_json_string(buf: &[u8], open_quote: usize) -> Option<usize> {
    let start = open_quote + 1;
    let mut pos = start;
    while pos < buf.len() {
        let rel = memchr(b'"', &buf[pos..])?;
        let q = pos + rel;
        if q == start || buf[q - 1] != b'\\' {
            return Some(q + 1);
        }
        let mut bs = 1usize;
        let mut k = q - 1;
        while k > start && buf[k - 1] == b'\\' {
            bs += 1;
            k -= 1;
        }
        if (bs & 1) == 0 {
            return Some(q + 1);
        }
        pos = q + 1;
    }
    None
}

#[inline]
pub(crate) fn scan_json_string_raw(buf: &[u8], open_quote: usize) -> Option<(&[u8], bool, usize)> {
    let end = skip_json_string(buf, open_quote)?;
    let inner = &buf[open_quote + 1..end - 1];
    let has_esc = memchr(b'\\', inner).is_some();
    Some((inner, has_esc, end))
}

fn unescape_json_string(raw: &[u8]) -> Vec<u8> {
    let mut wrapped = Vec::with_capacity(raw.len() + 2);
    wrapped.push(b'"');
    wrapped.extend_from_slice(raw);
    wrapped.push(b'"');
    if let Ok(s) = serde_json::from_slice::<String>(&wrapped) {
        s.into_bytes()
    } else {
        raw.to_vec()
    }
}

#[inline]
fn decode_string_owned(raw: &[u8], has_esc: bool) -> Vec<u8> {
    if !has_esc {
        raw.to_vec()
    } else {
        unescape_json_string(raw)
    }
}

pub(crate) fn skip_json_value(buf: &[u8], pos: usize) -> Option<usize> {
    let b = *buf.get(pos)?;
    match b {
        b'"' => skip_json_string(buf, pos),
        b'{' | b'[' => {
            let mut depth = 1u32;
            let mut i = pos + 1;
            while i < buf.len() && depth > 0 {
                let rel = if b == b'{' {
                    memchr3(b'"', b'{', b'}', &buf[i..])?
                } else {
                    memchr3(b'"', b'[', b']', &buf[i..])?
                };
                i += rel;
                match buf[i] {
                    b'"' => i = skip_json_string(buf, i)?,
                    c if c == b => {
                        depth += 1;
                        i += 1;
                    }
                    _ => {
                        depth -= 1;
                        i += 1;
                    }
                }
            }
            if depth == 0 { Some(i) } else { None }
        }
        _ => {
            let mut i = pos + 1;
            while i < buf.len() {
                match buf[i] {
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n' => break,
                    _ => i += 1,
                }
            }
            Some(i)
        }
    }
}

#[inline]
fn parse_u64_val(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut i = pos;
    let mut val: u64 = 0;
    let mut any = false;
    while i < buf.len() {
        let d = buf[i].wrapping_sub(b'0');
        if d <= 9 {
            val = val.saturating_mul(10).saturating_add(d as u64);
            any = true;
            i += 1;
        } else {
            break;
        }
    }
    if !any {
        return None;
    }
    if i < buf.len() && (buf[i] == b'.' || buf[i] == b'e' || buf[i] == b'E') {
        let end = skip_json_value(buf, pos)?;
        if let Ok(s) = std::str::from_utf8(&buf[pos..end])
            && let Ok(f) = s.parse::<f64>()
        {
            return Some((f.max(0.0) as u64, end));
        }
        return Some((val, end));
    }
    Some((val, i))
}

#[inline]
fn parse_f64_val(buf: &[u8], pos: usize) -> Option<(f64, usize)> {
    let end = skip_json_value(buf, pos)?;
    let s = std::str::from_utf8(&buf[pos..end]).ok()?;
    let v = s.parse::<f64>().ok()?;
    Some((v, end))
}

fn scan_cost_object(buf: &[u8], pos: usize) -> Option<(f64, usize)> {
    if *buf.get(pos)? != b'{' {
        let end = skip_json_value(buf, pos)?;
        return Some((0.0, end));
    }
    let mut i = skip_ws(buf, pos + 1);
    let mut total = 0.0f64;
    if i < buf.len() && buf[i] == b'}' {
        return Some((0.0, i + 1));
    }
    while i < buf.len() {
        if buf[i] != b'"' {
            return None;
        }
        let (key, _, after_key) = scan_json_string_raw(buf, i)?;
        i = skip_ws(buf, after_key);
        if *buf.get(i)? != b':' {
            return None;
        }
        i = skip_ws(buf, i + 1);
        if key == b"total" {
            if let Some((v, next)) = parse_f64_val(buf, i) {
                total = v;
                i = next;
            } else {
                i = skip_json_value(buf, i)?;
            }
        } else {
            i = skip_json_value(buf, i)?;
        }
        i = skip_ws(buf, i);
        match *buf.get(i)? {
            b',' => i = skip_ws(buf, i + 1),
            b'}' => return Some((total, i + 1)),
            _ => return None,
        }
    }
    None
}

fn scan_usage_object(buf: &[u8], pos: usize) -> Option<(ScannedUsage, usize)> {
    let mut u = ScannedUsage::default();
    if *buf.get(pos)? != b'{' {
        let end = skip_json_value(buf, pos)?;
        return Some((u, end));
    }
    u.present = true;
    let mut i = skip_ws(buf, pos + 1);
    if i < buf.len() && buf[i] == b'}' {
        return Some((u, i + 1));
    }
    while i < buf.len() {
        if buf[i] != b'"' {
            return None;
        }
        let (key, _, after_key) = scan_json_string_raw(buf, i)?;
        i = skip_ws(buf, after_key);
        if *buf.get(i)? != b':' {
            return None;
        }
        i = skip_ws(buf, i + 1);
        match key {
            b"input" => {
                if let Some((v, next)) = parse_u64_val(buf, i) {
                    u.input = v;
                    i = next;
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            b"output" => {
                if let Some((v, next)) = parse_u64_val(buf, i) {
                    u.output = v;
                    i = next;
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            b"cacheRead" => {
                if let Some((v, next)) = parse_u64_val(buf, i) {
                    u.cache_read = v;
                    i = next;
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            b"cacheWrite" => {
                if let Some((v, next)) = parse_u64_val(buf, i) {
                    u.cache_write = v;
                    i = next;
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            b"cost" => {
                let (cost_total, next) = scan_cost_object(buf, i)?;
                u.cost_total = cost_total;
                i = next;
            }
            _ => i = skip_json_value(buf, i)?,
        }
        i = skip_ws(buf, i);
        match *buf.get(i)? {
            b',' => i = skip_ws(buf, i + 1),
            b'}' => return Some((u, i + 1)),
            _ => return None,
        }
    }
    None
}

fn scan_content_for_tool_calls(buf: &[u8], pos: usize) -> Option<(u16, usize)> {
    if *buf.get(pos)? != b'[' {
        let end = skip_json_value(buf, pos)?;
        return Some((0, end));
    }
    let mut count: u16 = 0;
    let mut i = skip_ws(buf, pos + 1);
    if i < buf.len() && buf[i] == b']' {
        return Some((0, i + 1));
    }
    while i < buf.len() {
        if buf[i] == b'{' {
            let mut j = skip_ws(buf, i + 1);
            if j < buf.len() && buf[j] == b'}' {
                i = j + 1;
            } else {
                while j < buf.len() {
                    if buf[j] != b'"' {
                        return None;
                    }
                    let (key, _, after_key) = scan_json_string_raw(buf, j)?;
                    j = skip_ws(buf, after_key);
                    if *buf.get(j)? != b':' {
                        return None;
                    }
                    j = skip_ws(buf, j + 1);
                    if key == b"type" && *buf.get(j)? == b'"' {
                        let (val, _, after_val) = scan_json_string_raw(buf, j)?;
                        if val == b"toolCall" {
                            count = count.saturating_add(1);
                        }
                        j = after_val;
                    } else {
                        j = skip_json_value(buf, j)?;
                    }
                    j = skip_ws(buf, j);
                    match *buf.get(j)? {
                        b',' => j = skip_ws(buf, j + 1),
                        b'}' => {
                            i = j + 1;
                            break;
                        }
                        _ => return None,
                    }
                }
            }
        } else {
            i = skip_json_value(buf, i)?;
        }
        i = skip_ws(buf, i);
        match *buf.get(i)? {
            b',' => i = skip_ws(buf, i + 1),
            b']' => return Some((count, i + 1)),
            _ => return None,
        }
    }
    None
}

struct MessageFields {
    role: u8,
    provider: Option<Vec<u8>>,
    model: Option<Vec<u8>>,
    stop_reason: u8,
    tool_call_count: u16,
    usage: ScannedUsage,
}

fn scan_message_object(buf: &[u8], pos: usize) -> Option<(MessageFields, usize)> {
    if *buf.get(pos)? != b'{' {
        let end = skip_json_value(buf, pos)?;
        return Some((
            MessageFields {
                role: ROLE_NONE,
                provider: None,
                model: None,
                stop_reason: STOP_NONE,
                tool_call_count: 0,
                usage: ScannedUsage::default(),
            },
            end,
        ));
    }
    let mut mf = MessageFields {
        role: ROLE_NONE,
        provider: None,
        model: None,
        stop_reason: STOP_NONE,
        tool_call_count: 0,
        usage: ScannedUsage::default(),
    };
    let mut content_pos: Option<usize> = None;
    let mut i = skip_ws(buf, pos + 1);
    if i < buf.len() && buf[i] == b'}' {
        return Some((mf, i + 1));
    }
    while i < buf.len() {
        if buf[i] != b'"' {
            return None;
        }
        let (key, _, after_key) = scan_json_string_raw(buf, i)?;
        i = skip_ws(buf, after_key);
        if *buf.get(i)? != b':' {
            return None;
        }
        i = skip_ws(buf, i + 1);
        match key {
            b"role" if *buf.get(i)? == b'"' => {
                let (val, _, next) = scan_json_string_raw(buf, i)?;
                mf.role = role_from_bytes(val);
                i = next;
            }
            b"content" => {
                if mf.role == ROLE_ASSISTANT && *buf.get(i)? == b'[' {
                    let (tc, next) = scan_content_for_tool_calls(buf, i)?;
                    mf.tool_call_count = tc;
                    i = next;
                } else {
                    if mf.role == ROLE_NONE && *buf.get(i)? == b'[' {
                        content_pos = Some(i);
                    }
                    i = skip_json_value(buf, i)?;
                }
            }
            b"provider" if *buf.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(buf, i)?;
                mf.provider = Some(decode_string_owned(val, esc));
                i = next;
            }
            b"model" if *buf.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(buf, i)?;
                mf.model = Some(decode_string_owned(val, esc));
                i = next;
            }
            b"stopReason" if *buf.get(i)? == b'"' => {
                let (val, _, next) = scan_json_string_raw(buf, i)?;
                mf.stop_reason = stop_reason_from_bytes(val);
                i = next;
            }
            b"usage" if *buf.get(i)? == b'{' => {
                let (u, next) = scan_usage_object(buf, i)?;
                mf.usage = u;
                i = next;
            }
            _ => {
                i = skip_json_value(buf, i)?;
            }
        }
        i = skip_ws(buf, i);
        match *buf.get(i)? {
            b',' => i = skip_ws(buf, i + 1),
            b'}' => {
                if mf.role == ROLE_ASSISTANT
                    && mf.tool_call_count == 0
                    && let Some(cpos) = content_pos
                    && let Some((tc, _)) = scan_content_for_tool_calls(buf, cpos)
                {
                    mf.tool_call_count = tc;
                }
                return Some((mf, i + 1));
            }
            _ => return None,
        }
    }
    None
}

pub fn scan_jsonl_line(line: &[u8], file_offset: u64) -> Option<ScannedEntry> {
    let mut i = skip_ws(line, 0);
    if i >= line.len() || line[i] != b'{' {
        return None;
    }
    let line_len = line.len() as u32;
    i = skip_ws(line, i + 1);
    if i >= line.len() || line[i] == b'}' {
        return None;
    }

    let mut entry_type: u8 = ETYPE_UNKNOWN;
    let mut raw_type: Option<Vec<u8>> = None;
    let mut id: Option<Vec<u8>> = None;
    let mut parent_id: Option<Vec<u8>> = None;
    let mut timestamp_ms: i64 = i64::MIN;
    let mut role: u8 = ROLE_NONE;
    let mut flags: u16 = if line_len > OVERSIZED_LINE_BYTES {
        RFLAG_OVERSIZED
    } else {
        0
    };
    let mut thinking_level: u8 = THINK_OFF;
    let mut stop_reason: u8 = STOP_NONE;
    let mut provider: Option<Vec<u8>> = None;
    let mut model: Option<Vec<u8>> = None;
    let mut custom_type: Option<Vec<u8>> = None;
    let mut aux_target_id: Option<Vec<u8>> = None;
    let mut text_aux: Option<Vec<u8>> = None;
    let mut tokens_before: u32 = 0;
    let mut tool_call_count: u16 = 0;
    let mut usage = ScannedUsage::default();

    while i < line.len() {
        if line[i] != b'"' {
            return None;
        }
        let (key, _, after_key) = scan_json_string_raw(line, i)?;
        i = skip_ws(line, after_key);
        if *line.get(i)? != b':' {
            return None;
        }
        i = skip_ws(line, i + 1);
        match key {
            b"type" if *line.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(line, i)?;
                if val == b"session" {
                    return Some(ScannedEntry {
                        file_offset,
                        line_len,
                        is_header: true,
                        entry_type: ETYPE_UNKNOWN,
                        role: ROLE_NONE,
                        flags: 0,
                        timestamp_ms: i64::MIN,
                        id: Vec::new(),
                        parent_id: None,
                        aux_target_id: None,
                        text_aux: None,
                        intern_key: None,
                        tokens_before: 0,
                        tool_call_count: 0,
                        usage: ScannedUsage::default(),
                        raw_header: Some(line.to_vec()),
                    });
                }
                entry_type = entry_type_from_bytes(val);
                if entry_type == ETYPE_UNKNOWN {
                    raw_type = Some(decode_string_owned(val, esc));
                }
                i = next;
            }
            b"id" if *line.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(line, i)?;
                id = Some(decode_string_owned(val, esc));
                i = next;
            }
            b"parentId" => {
                if *line.get(i)? == b'"' {
                    let (val, esc, next) = scan_json_string_raw(line, i)?;
                    if !val.is_empty() {
                        parent_id = Some(decode_string_owned(val, esc));
                    }
                    i = next;
                } else {
                    i = skip_json_value(line, i)?;
                }
            }
            b"timestamp" if *line.get(i)? == b'"' => {
                let (val, _, next) = scan_json_string_raw(line, i)?;
                if let Some(ms) = parse_iso8601_ms(val) {
                    timestamp_ms = ms;
                }
                i = next;
            }
            b"message" if *line.get(i)? == b'{' => {
                let (mf, next) = scan_message_object(line, i)?;
                role = mf.role;
                if mf.provider.is_some() {
                    provider = mf.provider;
                }
                if mf.model.is_some() {
                    model = mf.model;
                }
                stop_reason = mf.stop_reason;
                tool_call_count = mf.tool_call_count;
                if mf.usage.present {
                    usage = mf.usage;
                }
                i = next;
            }
            b"thinkingLevel" if *line.get(i)? == b'"' => {
                let (val, _, next) = scan_json_string_raw(line, i)?;
                thinking_level = thinking_from_bytes(val);
                i = next;
            }
            b"provider" if *line.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(line, i)?;
                provider = Some(decode_string_owned(val, esc));
                i = next;
            }
            b"modelId" | b"model" if *line.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(line, i)?;
                model = Some(decode_string_owned(val, esc));
                i = next;
            }
            b"firstKeptEntryId" | b"targetId" | b"fromId" => {
                if *line.get(i)? == b'"' {
                    let (val, esc, next) = scan_json_string_raw(line, i)?;
                    aux_target_id = Some(decode_string_owned(val, esc));
                    i = next;
                } else {
                    i = skip_json_value(line, i)?;
                }
            }
            b"tokensBefore" => {
                if let Some((v, next)) = parse_u64_val(line, i) {
                    tokens_before = v.min(u32::MAX as u64) as u32;
                    i = next;
                } else {
                    i = skip_json_value(line, i)?;
                }
            }
            b"customType" if *line.get(i)? == b'"' => {
                let (val, esc, next) = scan_json_string_raw(line, i)?;
                custom_type = Some(decode_string_owned(val, esc));
                i = next;
            }
            b"display" => {
                if line[i..].starts_with(b"false") {
                    flags |= RFLAG_DISPLAY_FALSE;
                }
                i = skip_json_value(line, i)?;
            }
            b"fromHook" => {
                if line[i..].starts_with(b"true") {
                    flags |= RFLAG_FROM_HOOK;
                }
                i = skip_json_value(line, i)?;
            }
            b"label" | b"name" => {
                if *line.get(i)? == b'"' {
                    let (val, esc, next) = scan_json_string_raw(line, i)?;
                    text_aux = Some(decode_string_owned(val, esc));
                    i = next;
                } else {
                    i = skip_json_value(line, i)?;
                }
            }
            b"usage" if *line.get(i)? == b'{' => {
                let (u, next) = scan_usage_object(line, i)?;
                usage = u;
                i = next;
            }
            _ => {
                i = skip_json_value(line, i)?;
            }
        }
        i = skip_ws(line, i);
        match *line.get(i)? {
            b',' => i = skip_ws(line, i + 1),
            b'}' => break,
            _ => return None,
        }
    }

    let id = id?;
    if usage.present {
        flags |= RFLAG_HAS_USAGE;
    }
    if entry_type == ETYPE_THINKING_LEVEL_CHANGE {
        flags |= ((thinking_level as u16) & 0x7) << RFLAG_THINKING_SHIFT;
    }
    if stop_reason != STOP_NONE {
        flags |= ((stop_reason as u16) & 0x7) << RFLAG_STOP_REASON_SHIFT;
    }

    let intern_key = match entry_type {
        ETYPE_MESSAGE if role == ROLE_ASSISTANT => combine_provider_model(provider, model),
        ETYPE_MODEL_CHANGE | ETYPE_USAGE => combine_provider_model(provider, model),
        ETYPE_CUSTOM | ETYPE_CUSTOM_MESSAGE => custom_type,
        ETYPE_UNKNOWN => raw_type,
        _ => None,
    };

    let _ = (
        ETYPE_COMPACTION,
        ETYPE_BRANCH_SUMMARY,
        ETYPE_CONTEXT_EDIT,
        ETYPE_LABEL,
        ETYPE_SESSION_INFO,
    );

    Some(ScannedEntry {
        file_offset,
        line_len,
        is_header: false,
        entry_type,
        role,
        flags,
        timestamp_ms,
        id,
        parent_id,
        aux_target_id,
        text_aux,
        intern_key,
        tokens_before,
        tool_call_count,
        usage,
        raw_header: None,
    })
}

fn combine_provider_model(provider: Option<Vec<u8>>, model: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (provider, model) {
        (Some(mut p), Some(m)) => {
            p.push(0);
            p.extend_from_slice(&m);
            Some(p)
        }
        (Some(p), None) => Some(p),
        (None, Some(m)) => {
            let mut v = Vec::with_capacity(m.len() + 1);
            v.push(0);
            v.extend_from_slice(&m);
            Some(v)
        }
        (None, None) => None,
    }
}

pub fn scan_byte_range<F>(
    file: &File,
    start_off: u64,
    end_off: u64,
    mut on_entry: F,
) -> io::Result<()>
where
    F: FnMut(ScannedEntry),
{
    const READ_CHUNK: usize = 4 * 1024 * 1024;
    let mut read_buf = vec![0u8; READ_CHUNK];
    let mut carry: Vec<u8> = Vec::new();
    let mut pos = start_off;
    let mut carry_start_off = start_off;

    while pos < end_off {
        let to_read = ((end_off - pos) as usize).min(READ_CHUNK);
        let n = read_at(file, &mut read_buf[..to_read], pos)?;
        if n == 0 {
            break;
        }
        let chunk = &read_buf[..n];
        let mut cur = 0usize;
        while cur < n {
            if let Some(nl_rel) = memchr(b'\n', &chunk[cur..]) {
                let nl = cur + nl_rel;
                if carry.is_empty() {
                    let mut raw = &chunk[cur..nl];
                    if raw.last() == Some(&b'\r') {
                        raw = &raw[..raw.len() - 1];
                    }
                    if let Some(e) = scan_jsonl_line(raw, pos + cur as u64) {
                        on_entry(e);
                    }
                } else {
                    carry.extend_from_slice(&chunk[cur..nl]);
                    if carry.last() == Some(&b'\r') {
                        carry.pop();
                    }
                    if let Some(e) = scan_jsonl_line(&carry, carry_start_off) {
                        on_entry(e);
                    }
                    carry.clear();
                }
                cur = nl + 1;
            } else {
                if carry.is_empty() {
                    carry_start_off = pos + cur as u64;
                }
                carry.extend_from_slice(&chunk[cur..]);
                break;
            }
        }
        pos += n as u64;
    }

    if !carry.is_empty() {
        if carry.last() == Some(&b'\r') {
            carry.pop();
        }
        if let Some(e) = scan_jsonl_line(&carry, carry_start_off) {
            on_entry(e);
        }
    }
    Ok(())
}

pub fn find_next_newline(file: &File, from_off: u64, end_off: u64) -> io::Result<u64> {
    let mut buf = [0u8; 64 * 1024];
    let mut pos = from_off;
    while pos < end_off {
        let to_read = ((end_off - pos) as usize).min(buf.len());
        let n = read_at(file, &mut buf[..to_read], pos)?;
        if n == 0 {
            break;
        }
        if let Some(rel) = memchr(b'\n', &buf[..n]) {
            return Ok(pos + rel as u64 + 1);
        }
        pos += n as u64;
    }
    Ok(end_off)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{ETYPE_COMPACTION, ETYPE_MESSAGE, ROLE_ASSISTANT, ROLE_TOOL_RESULT};

    #[test]
    fn skips_escaped_quotes_and_backslashes_in_content() {
        let line = concat!(
            r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-11-01T00:00:01.000Z","#,
            r#""message":{"role":"assistant","content":["#,
            r#"{"type":"text","text":"a\"b\\c\\\"d\n\"type\":\"toolCall\""},"#,
            r#"{"type":"toolCall","id":"c1","name":"bash","arguments":{"cmd":"echo \\\"hi\\\""}}"#,
            r#"],"provider":"prov","model":"mod","stopReason":"toolUse","#,
            r#""usage":{"input":100,"output":25,"cacheRead":5,"cacheWrite":2,"cost":{"total":0.0125}}}}"#
        )
        .as_bytes();
        let scanned = scan_jsonl_line(line, 42).expect("scan failed");
        assert_eq!(scanned.entry_type, ETYPE_MESSAGE);
        assert_eq!(scanned.role, ROLE_ASSISTANT);
        assert_eq!(scanned.id, b"a1");
        assert_eq!(scanned.parent_id.as_deref(), Some(b"u1".as_slice()));
        assert_eq!(scanned.tool_call_count, 1);
        assert_eq!(scanned.intern_key.as_deref(), Some(b"prov\0mod".as_slice()));
        assert!(scanned.usage.present);
        assert_eq!(scanned.usage.input, 100);
        assert_eq!(scanned.usage.output, 25);
        assert_eq!(scanned.usage.cache_read, 5);
        assert_eq!(scanned.usage.cache_write, 2);
        assert!((scanned.usage.cost_total - 0.0125).abs() < 1e-9);
    }

    #[test]
    fn handles_content_before_role_and_compaction() {
        let line = concat!(
            r#"{"type":"message","id":"a2","parentId":null,"timestamp":"2026-11-01T00:00:02.000Z","#,
            r#""message":{"content":[{"type":"toolCall","id":"c1","name":"read"},"#,
            r#"{"type":"toolCall","id":"c2","name":"edit"}],"role":"assistant"}}"#
        )
        .as_bytes();
        let scanned = scan_jsonl_line(line, 0).expect("scan failed");
        assert_eq!(scanned.role, ROLE_ASSISTANT);
        assert_eq!(scanned.tool_call_count, 2);

        let tr = concat!(
            r#"{"type":"message","id":"tr1","parentId":"a2","timestamp":"2026-11-01T00:00:03.000Z","#,
            r#""message":{"role":"toolResult","content":[{"type":"text","text":"line1\nline2\\"}],"isError":false}}"#
        )
        .as_bytes();
        let str_res = scan_jsonl_line(tr, 10).expect("tr scan failed");
        assert_eq!(str_res.role, ROLE_TOOL_RESULT);

        let cmp = concat!(
            r#"{"type":"compaction","id":"cmp1","parentId":"tr1","timestamp":"2026-11-01T00:00:04.000Z","#,
            r#""summary":"s","firstKeptEntryId":"a2","tokensBefore":99999}"#
        )
        .as_bytes();
        let cmp_res = scan_jsonl_line(cmp, 20).expect("cmp scan failed");
        assert_eq!(cmp_res.entry_type, ETYPE_COMPACTION);
        assert_eq!(cmp_res.aux_target_id.as_deref(), Some(b"a2".as_slice()));
        assert_eq!(cmp_res.tokens_before, 99999);
    }

    #[test]
    fn tolerates_null_cost_total_without_dropping_entry() {
        let line = concat!(
            r#"{"type":"message","id":"m1","parentId":"u0","timestamp":"2026-11-01T00:00:05.000Z","#,
            r#""message":{"role":"assistant","content":[{"type":"text","text":"ok"}],"#,
            r#""usage":{"input":10,"output":5,"cost":{"total":null}}}}"#
        )
        .as_bytes();
        let scanned = scan_jsonl_line(line, 0).expect("null cost.total must not drop entry");
        assert_eq!(scanned.id, b"m1");
        assert_eq!(scanned.parent_id.as_deref(), Some(b"u0".as_slice()));
        assert_eq!(scanned.usage.input, 10);
        assert_eq!(scanned.usage.output, 5);
        assert_eq!(scanned.usage.cost_total, 0.0);
    }
}
