//! Occurrence metadata read from the session journal.

use std::sync::Arc;

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::result_hash::hash_tool_result;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryToolCallRef {
    pub short_id: String,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_timestamp: Option<f64>,
}

pub struct RecordMetadata {
    pub key: Arc<str>,
    pub tool_call_id: Arc<str>,
    pub archive_only: Option<bool>,
    pub content_hash: Option<String>,
    pub tool_name: Arc<str>,
    pub parent_tool_call_id: Option<Arc<str>>,
    pub is_error: bool,
    pub metadata_unavailable: Option<bool>,
    pub spill_path: Option<String>,
    pub spill_bytes: Option<u64>,
    pub archive_complete: Option<bool>,
    pub archive_source: Option<Arc<str>>,
    pub argument_path: Option<Box<RawValue>>,
    pub args_preview: Box<RawValue>,
    pub entry_id: Arc<str>,
    pub position: usize,
    pub result_preview: Option<Box<RawValue>>,
    pub dedup_source: bool,
    pub timestamp: f64,
}

#[derive(Debug, Clone)]
pub struct SummaryBodySnapshot {
    pub tool_call_ids: Vec<Arc<str>>,
    pub text: String,
}

pub(crate) struct ParsedIndexEntry {
    pub records: Vec<RecordMetadata>,
    pub refs: Vec<SummaryToolCallRef>,
    pub backfilled: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedSummaryEntry {
    pub refs: Vec<SummaryToolCallRef>,
    pub bodies: Vec<SummaryBodySnapshot>,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedDedupAlias {
    pub new_id: String,
    pub new_key: String,
    pub original_key: String,
}

#[derive(Default)]
pub(crate) struct StringInterner {
    pool: FxHashSet<Arc<str>>,
}

impl StringInterner {
    pub(crate) fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(existing) = self.pool.get(value) {
            return Arc::clone(existing);
        }
        let shared: Arc<str> = Arc::from(value);
        self.pool.insert(Arc::clone(&shared));
        shared
    }
}

pub(crate) fn format_occ_key(tool_call_id: &str, result_timestamp: Option<f64>) -> String {
    match result_timestamp {
        Some(ts) if ts.is_finite() => {
            if ts.fract() == 0.0 && ts.abs() <= (i64::MAX as f64) {
                format!("{tool_call_id}@{}", ts as i64)
            } else {
                format!("{tool_call_id}@{ts}")
            }
        }
        _ => tool_call_id.to_owned(),
    }
}

// The journal is encoded by Pi's JSON.stringify. Keep that key order and its exact
// UTF-16 preview boundary, including a high surrogate at the edge of the preview.
fn argument_preview(args: &str) -> Result<Box<RawValue>> {
    let mut units = 0;
    let mut end = args.len();
    let mut high = None;
    for (start, ch) in args.char_indices() {
        if units + ch.len_utf16() > 256 {
            end = start;
            if units == 255 {
                high = ch.encode_utf16(&mut [0u16; 2]).first().copied();
            }
            break;
        }
        units += ch.len_utf16();
    }
    let mut encoded = serde_json::to_string(&args[..end])?;
    if let Some(high) = high {
        encoded.pop();
        use std::fmt::Write;
        write!(encoded, "\\u{high:04x}\"")?;
    }
    Ok(RawValue::from_string(encoded)?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IndexData<'a> {
    #[serde(borrow, default)]
    pub tool_calls: Vec<&'a RawValue>,
    #[serde(default)]
    backfilled: bool,
    #[serde(borrow)]
    refs: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredRecord<'a> {
    tool_call_id: String,
    result_timestamp: Option<f64>,
    timestamp: Option<f64>,
    archive_only: Option<bool>,
    content_hash: Option<String>,
    #[serde(default)]
    tool_name: String,
    parent_tool_call_id: Option<String>,
    #[serde(default)]
    is_error: bool,
    metadata_unavailable: Option<bool>,
    spill_path: Option<String>,
    spill_bytes: Option<u64>,
    archive_complete: Option<bool>,
    archive_source: Option<String>,
    #[serde(borrow)]
    result_preview: Option<&'a RawValue>,
    #[serde(borrow)]
    args: Option<&'a RawValue>,
    #[serde(borrow)]
    result_text: Option<&'a RawValue>,
}

pub(crate) fn parse_record(
    entry_id: Arc<str>,
    position: usize,
    json: &RawValue,
    dedup_source: bool,
    interner: &mut StringInterner,
) -> Result<RecordMetadata> {
    #[derive(Deserialize)]
    struct Arguments<'a> {
        #[serde(borrow)]
        path: Option<&'a RawValue>,
    }
    let record = serde_json::from_str::<StoredRecord>(json.get())?;
    let key: Arc<str> = Arc::from(format_occ_key(&record.tool_call_id, record.result_timestamp));
    // Never hash the empty inline placeholder in a spilled entry.
    let content_hash = if let Some(hash) = record.content_hash {
        Some(hash)
    } else if record.spill_path.is_none() {
        match record.result_text {
            None => Some(hash_tool_result(&record.tool_name, "")),
            // JSON.stringify can encode an isolated UTF-16 surrogate. Its body
            // remains recoverable verbatim; without a recorded hash, don't dedup it.
            Some(raw) => serde_json::from_str::<String>(raw.get())
                .ok()
                .map(|text| hash_tool_result(&record.tool_name, &text)),
        }
    } else {
        None
    };
    let args = record.args.map_or("", RawValue::get);
    let argument_path = serde_json::from_str::<Arguments>(args)
        .ok()
        .and_then(|args| string_value(args.path));
    let tool_name = interner.intern(&record.tool_name);
    let archive_source = record
        .archive_source
        .as_deref()
        .map(|s| interner.intern(s));
    let parent_tool_call_id = record
        .parent_tool_call_id
        .as_deref()
        .map(|s| interner.intern(s));
    let tool_call_id: Arc<str> = if key.as_ref() == record.tool_call_id.as_str() {
        Arc::clone(&key)
    } else {
        Arc::from(record.tool_call_id)
    };
    Ok(RecordMetadata {
        key,
        tool_call_id,
        archive_only: record.archive_only,
        content_hash,
        tool_name,
        parent_tool_call_id,
        is_error: record.is_error,
        metadata_unavailable: record.metadata_unavailable,
        result_preview: record
            .spill_path
            .as_ref()
            .and(string_value(record.result_preview)),
        spill_path: record.spill_path,
        spill_bytes: record.spill_bytes,
        archive_complete: record.archive_complete,
        archive_source,
        argument_path,
        args_preview: argument_preview(args)?,
        entry_id,
        position,
        dedup_source,
        timestamp: record
            .result_timestamp
            .or(record.timestamp)
            .unwrap_or_default(),
    })
}

fn string_value(value: Option<&RawValue>) -> Option<Box<RawValue>> {
    value
        .filter(|raw| raw.get().starts_with('"'))
        .map(RawValue::to_owned)
}

pub(crate) fn index_data<'a>(entry_id: &str, bytes: &'a [u8]) -> Result<Option<IndexData<'a>>> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        id: &'a str,
        #[serde(borrow)]
        data: Option<IndexData<'a>>,
    }
    let entry = serde_json::from_slice::<Envelope>(bytes)?;
    anyhow::ensure!(entry.id == entry_id, "archive entry changed");
    Ok(entry.data)
}

pub(crate) fn parse_index_entry(
    entry_id: &str,
    bytes: &[u8],
    interner: &mut StringInterner,
) -> Result<Option<ParsedIndexEntry>> {
    let Some(data) = index_data(entry_id, bytes)? else {
        return Ok(None);
    };
    let shared_entry_id: Arc<str> = Arc::from(entry_id);
    let records = data
        .tool_calls
        .into_iter()
        .enumerate()
        .map(|(position, row)| {
            parse_record(
                Arc::clone(&shared_entry_id),
                position,
                row,
                !data.backfilled,
                interner,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let refs = parse_refs_raw(data.refs);
    Ok(Some(ParsedIndexEntry {
        records,
        refs,
        backfilled: data.backfilled,
    }))
}

pub(crate) fn parse_dedup_alias_bytes(entry_id: &str, bytes: &[u8]) -> Result<Option<ParsedDedupAlias>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct AliasData<'a> {
        new_tool_call_id: Option<&'a str>,
        original_tool_call_id: Option<&'a str>,
        new_result_timestamp: Option<f64>,
        original_result_timestamp: Option<f64>,
    }
    #[derive(Deserialize)]
    struct Envelope<'a> {
        id: &'a str,
        #[serde(borrow)]
        data: Option<AliasData<'a>>,
    }
    let entry: Envelope<'_> = serde_json::from_slice(bytes)?;
    anyhow::ensure!(entry.id == entry_id, "archive entry changed");
    let Some(data) = entry.data else {
        return Ok(None);
    };
    let (Some(new_id), Some(orig_id)) = (data.new_tool_call_id, data.original_tool_call_id) else {
        return Ok(None);
    };
    let new_ts = data.new_result_timestamp.filter(|v| v.is_finite());
    let orig_ts = data.original_result_timestamp.filter(|v| v.is_finite());
    Ok(Some(ParsedDedupAlias {
        new_id: new_id.to_owned(),
        new_key: format_occ_key(new_id, new_ts),
        original_key: format_occ_key(orig_id, orig_ts),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRefItem<'a> {
    short_id: Option<&'a str>,
    tool_call_id: Option<&'a str>,
    result_timestamp: Option<f64>,
}

fn parse_refs_raw(raw: Option<&RawValue>) -> Vec<SummaryToolCallRef> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Ok(parsed) = serde_json::from_str::<RawRefItem<'_>>(item.get()) else {
            continue;
        };
        let (Some(short_id), Some(tool_call_id)) = (parsed.short_id, parsed.tool_call_id) else {
            continue;
        };
        out.push(SummaryToolCallRef {
            short_id: short_id.to_owned(),
            tool_call_id: tool_call_id.to_owned(),
            result_timestamp: parsed.result_timestamp.filter(|v| v.is_finite()),
        });
    }
    out
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SummaryMemberRaw<'a> {
    body_start: Option<u64>,
    body_end: Option<u64>,
    #[serde(borrow)]
    tool_call_refs: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SummaryDetailsRaw<'a> {
    #[serde(borrow)]
    tool_call_refs: Option<&'a RawValue>,
    #[serde(borrow)]
    tool_call_ids: Option<&'a RawValue>,
    #[serde(borrow)]
    members: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SummaryContentRaw {
    Str(String),
    Blocks(Vec<SummaryBlockRaw>),
    Other(#[allow(dead_code)] Value),
}

#[derive(Deserialize)]
struct SummaryBlockRaw {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
}

pub(crate) fn parse_summary_entry_bytes(
    entry_id: &str,
    bytes: &[u8],
) -> Result<Option<ParsedSummaryEntry>> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        id: &'a str,
        #[serde(borrow)]
        details: Option<SummaryDetailsRaw<'a>>,
        content: Option<SummaryContentRaw>,
    }
    let entry: Envelope<'_> = serde_json::from_slice(bytes)?;
    anyhow::ensure!(entry.id == entry_id, "archive entry changed");
    let refs = if let Some(ref d) = entry.details {
        if d.tool_call_refs
            .is_some_and(|raw| raw.get().trim_start().starts_with('['))
        {
            parse_refs_raw(d.tool_call_refs)
        } else if let Some(ids_raw) = d.tool_call_ids {
            serde_json::from_str::<Vec<Value>>(ids_raw.get())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .map(|id| SummaryToolCallRef {
                    short_id: id.clone(),
                    tool_call_id: id,
                    result_timestamp: None,
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let content_str = match entry.content {
        Some(SummaryContentRaw::Str(s)) => s,
        Some(SummaryContentRaw::Blocks(blocks)) => blocks
            .into_iter()
            .filter_map(|b| if b.kind.as_deref() == Some("text") { b.text } else { None })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };

    let mut bodies = Vec::new();
    if let Some(member_bodies) =
        parse_summary_group_members(&content_str, entry.details.as_ref().and_then(|d| d.members), &refs)
    {
        bodies = member_bodies;
    } else if !content_str.is_empty() && !refs.is_empty() {
        let keys = refs
            .iter()
            .map(|r| Arc::from(format_occ_key(&r.tool_call_id, r.result_timestamp)))
            .collect();
        bodies.push(SummaryBodySnapshot {
            tool_call_ids: keys,
            text: content_str,
        });
    }

    Ok(Some(ParsedSummaryEntry { refs, bodies }))
}

struct Utf16Index<'a> {
    s: &'a str,
    // Maps UTF-16 code unit offset -> UTF-8 byte offset, or usize::MAX inside a surrogate pair.
    byte_offsets: Vec<usize>,
}

impl<'a> Utf16Index<'a> {
    fn new(s: &'a str) -> Self {
        let mut byte_offsets = Vec::with_capacity(s.len() + 1);
        for (byte_idx, ch) in s.char_indices() {
            byte_offsets.push(byte_idx);
            if ch.len_utf16() == 2 {
                byte_offsets.push(usize::MAX);
            }
        }
        byte_offsets.push(s.len());
        Self { s, byte_offsets }
    }

    fn u16_len(&self) -> usize {
        self.byte_offsets.len() - 1
    }

    fn slice(&self, start_u16: usize, end_u16: usize) -> Option<String> {
        if start_u16 > end_u16 || end_u16 > self.u16_len() {
            return None;
        }
        let b_start = self.byte_offsets[start_u16];
        let b_end = self.byte_offsets[end_u16];
        if b_start != usize::MAX && b_end != usize::MAX {
            return Some(self.s[b_start..b_end].to_owned());
        }
        let units: Vec<u16> = self.s.encode_utf16().collect();
        Some(String::from_utf16_lossy(&units[start_u16..end_u16]))
    }

    fn matches_str(&self, start_u16: usize, end_u16: usize, expected: &str) -> bool {
        if start_u16 > end_u16 || end_u16 > self.u16_len() {
            return false;
        }
        let b_start = self.byte_offsets[start_u16];
        let b_end = self.byte_offsets[end_u16];
        if b_start != usize::MAX && b_end != usize::MAX {
            return &self.s[b_start..b_end] == expected;
        }
        self.slice(start_u16, end_u16).as_deref() == Some(expected)
    }
}

fn parse_summary_group_members(
    content: &str,
    members_raw: Option<&RawValue>,
    refs: &[SummaryToolCallRef],
) -> Option<Vec<SummaryBodySnapshot>> {
    let members_raw = members_raw?;
    let members_arr: Vec<&RawValue> = serde_json::from_str(members_raw.get()).ok()?;
    if members_arr.is_empty() || refs.is_empty() {
        return None;
    }
    let u16_index = Utf16Index::new(content);
    let content_u16_len = u16_index.u16_len();
    let mut declared = FxHashMap::default();
    let mut short_ids = FxHashSet::default();
    for r in refs {
        let key = format_occ_key(&r.tool_call_id, r.result_timestamp);
        if declared.insert(key, r.short_id.as_str()).is_some()
            || !short_ids.insert(r.short_id.as_str())
        {
            return None;
        }
    }
    let mut owned = FxHashSet::default();
    let mut out = Vec::with_capacity(members_arr.len());
    let mut cursor = 0usize;
    for (i, item) in members_arr.iter().enumerate() {
        let m: SummaryMemberRaw<'_> = serde_json::from_str(item.get()).ok()?;
        let body_start = m.body_start? as usize;
        let body_end = m.body_end? as usize;
        if body_start != cursor || body_end <= body_start || body_end > content_u16_len {
            return None;
        }
        let own_refs = parse_refs_raw(m.tool_call_refs);
        if own_refs.is_empty() {
            return None;
        }
        let slice = u16_index.slice(body_start, body_end)?;
        if slice.trim().is_empty() {
            return None;
        }
        let mut keys = Vec::with_capacity(own_refs.len());
        for r in &own_refs {
            let key = format_occ_key(&r.tool_call_id, r.result_timestamp);
            if !owned.insert(key.clone())
                || declared.get(&key).copied() != Some(r.short_id.as_str())
            {
                return None;
            }
            keys.push(Arc::from(key));
        }
        out.push(SummaryBodySnapshot {
            tool_call_ids: keys,
            text: slice,
        });
        cursor = body_end + 2;
        if i + 1 < members_arr.len() && !u16_index.matches_str(body_end, cursor, "\n\n") {
            return None;
        }
    }
    if owned.len() == declared.len() && cursor.saturating_sub(2) == content_u16_len {
        Some(out)
    } else {
        None
    }
}
