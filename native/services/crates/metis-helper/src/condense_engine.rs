//! Condense record decoding and in-place BPE rewrite economics.

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::bpe::{BpeService, TokenCompareRequest};
use crate::condense_blob::hash_tool_result;

const FORECAST_CACHE_HIT: f64 = 0.98;
const FORECAST_GROWTH_TOKENS: f64 = 2000.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryToolCallRef {
    pub short_id: String,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_timestamp: Option<f64>,
}

pub struct RecordMetadata {
    pub key: String,
    pub tool_call_id: String,
    pub archive_only: Option<bool>,
    pub content_hash: Option<String>,
    pub tool_name: String,
    pub parent_tool_call_id: Option<String>,
    pub is_error: bool,
    pub metadata_unavailable: Option<bool>,
    pub spill_path: Option<String>,
    pub spill_bytes: Option<u64>,
    pub archive_complete: Option<bool>,
    pub archive_source: Option<String>,
    pub argument_path: Option<Box<RawValue>>,
    pub args_preview: Box<RawValue>,
    pub entry_id: String,
    pub position: usize,
    pub result_preview: Option<Box<RawValue>>,
    pub dedup_source: bool,
    pub timestamp: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryBodySnapshot {
    pub tool_call_ids: Vec<String>,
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
    pub new_key: String,
    pub original_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewritePriceSpec {
    pub input: f64,
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteCandidateInput {
    pub id: String,
    pub before_texts: Vec<String>,
    pub after_texts: Vec<String>,
    pub pi_before: f64,
    pub pi_after: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondensePlanRewriteRequest {
    pub encoder_path: String,
    pub candidates: Vec<RewriteCandidateInput>,
    pub current_tokens: f64,
    pub prefix_tokens: f64,
    pub prices: RewritePriceSpec,
    #[serde(default = "default_forecast_requests")]
    pub forecast_requests: u32,
    #[serde(default)]
    pub min_gain_tokens: f64,
    #[serde(default)]
    pub min_gain_fraction: f64,
}

fn default_forecast_requests() -> u32 {
    3
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteCandidatePlan {
    pub id: String,
    pub pi_delta: f64,
    pub proxy_before: usize,
    pub proxy_after: usize,
    pub proxy_delta: i64,
    pub cold_cost: f64,
    pub forecast_savings: f64,
    pub net_savings: f64,
    pub admitted: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CondensePlanRewriteResponse {
    pub plans: Vec<RewriteCandidatePlan>,
}

pub fn plan_rewrite(
    bpe: &mut BpeService,
    req: CondensePlanRewriteRequest,
) -> Result<CondensePlanRewriteResponse> {
    let mut plans = Vec::with_capacity(req.candidates.len());
    for cand in req.candidates {
        let cmp = bpe.token_compare(TokenCompareRequest {
            encoder_path: req.encoder_path.clone(),
            before: cand.before_texts,
            after: cand.after_texts,
            absolute: true,
        })?;
        let proxy_before = cmp.before.unwrap_or(0);
        let proxy_after = cmp.after.unwrap_or(0);
        let proxy_delta = cmp.delta;
        let gain = (proxy_before as f64 - proxy_after as f64).max(0.0);
        let before = req.current_tokens.max(cand.pi_before).max(gain);
        let cold = compute_cold_cost(before, gain, req.prefix_tokens, &req.prices);
        let savings =
            compute_forecast_savings(before, gain, req.forecast_requests.max(1), &req.prices);
        let net_savings = savings - cold;
        let min_required = req
            .min_gain_tokens
            .max(before * req.min_gain_fraction.max(0.0));
        let admitted = gain >= min_required && net_savings > 0.0;
        plans.push(RewriteCandidatePlan {
            id: cand.id,
            pi_delta: cand.pi_before - cand.pi_after,
            proxy_before,
            proxy_after,
            proxy_delta,
            cold_cost: cold,
            forecast_savings: savings,
            net_savings,
            admitted,
        });
    }
    Ok(CondensePlanRewriteResponse { plans })
}

fn request_cost(tokens: f64, available: f64, price: &RewritePriceSpec, miss_price: f64) -> f64 {
    let cached = (tokens * FORECAST_CACHE_HIT).min(available).max(0.0);
    cached * price.cache_read + (tokens - cached).max(0.0) * miss_price
}

fn compute_cold_cost(before: f64, gain: f64, prefix: f64, price: &RewritePriceSpec) -> f64 {
    let write = price.cache_write.unwrap_or(price.input);
    let miss = price.input.max(write);
    request_cost((before - gain).max(0.0), prefix, price, miss)
        - request_cost(before, before, price, price.input)
}

fn compute_forecast_savings(
    before: f64,
    gain: f64,
    requests: u32,
    price: &RewritePriceSpec,
) -> f64 {
    let after = (before - gain).max(0.0);
    let mut savings = 0.0;
    for r in 1..=requests {
        let rf = r as f64;
        let curr_after = after + rf * FORECAST_GROWTH_TOKENS;
        let prev_after = after + (rf - 1.0) * FORECAST_GROWTH_TOKENS;
        savings += request_cost(curr_after + gain, prev_after + gain, price, price.input)
            - request_cost(curr_after, prev_after, price, price.input);
    }
    savings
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
    refs: Option<Value>,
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
    entry_id: &str,
    position: usize,
    json: &RawValue,
    dedup_source: bool,
) -> Result<RecordMetadata> {
    #[derive(Deserialize)]
    struct Arguments<'a> {
        #[serde(borrow)]
        path: Option<&'a RawValue>,
    }
    let record = serde_json::from_str::<StoredRecord>(json.get())?;
    let key = format_occ_key(&record.tool_call_id, record.result_timestamp);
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
    Ok(RecordMetadata {
        key,
        tool_call_id: record.tool_call_id,
        archive_only: record.archive_only,
        content_hash,
        tool_name: record.tool_name,
        parent_tool_call_id: record.parent_tool_call_id,
        is_error: record.is_error,
        metadata_unavailable: record.metadata_unavailable,
        result_preview: record
            .spill_path
            .as_ref()
            .and(string_value(record.result_preview)),
        spill_path: record.spill_path,
        spill_bytes: record.spill_bytes,
        archive_complete: record.archive_complete,
        archive_source: record.archive_source,
        argument_path,
        args_preview: argument_preview(args)?,
        entry_id: entry_id.to_owned(),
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

pub(crate) fn parse_index_entry(entry_id: &str, bytes: &[u8]) -> Result<Option<ParsedIndexEntry>> {
    let Some(data) = index_data(entry_id, bytes)? else {
        return Ok(None);
    };
    let records = data
        .tool_calls
        .into_iter()
        .enumerate()
        .map(|(position, row)| parse_record(entry_id, position, row, !data.backfilled))
        .collect::<Result<Vec<_>>>()?;
    let refs = parse_refs_array(data.refs.as_ref());
    Ok(Some(ParsedIndexEntry {
        records,
        refs,
        backfilled: data.backfilled,
    }))
}

pub(crate) fn is_valid_chain_entry(data: &Value) -> bool {
    let Some(obj) = data.as_object() else {
        return false;
    };
    let Some(block_id) = obj.get("blockId").and_then(Value::as_str) else {
        return false;
    };
    if block_id.is_empty() {
        return false;
    }
    if obj.get("kind").and_then(Value::as_str) == Some("shared-v1") {
        obj.get("members").and_then(Value::as_array).is_some()
    } else {
        obj.get("startUserTimestamp")
            .and_then(Value::as_f64)
            .is_some()
    }
}

pub(crate) fn parse_dedup_alias(data: Option<&Value>) -> Option<ParsedDedupAlias> {
    let obj = data?.as_object()?;
    let new_id = obj.get("newToolCallId").and_then(Value::as_str)?;
    let orig_id = obj.get("originalToolCallId").and_then(Value::as_str)?;
    let new_ts = obj
        .get("newResultTimestamp")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());
    let orig_ts = obj
        .get("originalResultTimestamp")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());
    Some(ParsedDedupAlias {
        new_key: format_occ_key(new_id, new_ts),
        original_key: format_occ_key(orig_id, orig_ts),
    })
}

fn parse_refs_array(val: Option<&Value>) -> Vec<SummaryToolCallRef> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let (Some(short_id), Some(tool_call_id)) = (
            obj.get("shortId").and_then(Value::as_str),
            obj.get("toolCallId").and_then(Value::as_str),
        ) else {
            continue;
        };
        let result_timestamp = obj
            .get("resultTimestamp")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        out.push(SummaryToolCallRef {
            short_id: short_id.to_owned(),
            tool_call_id: tool_call_id.to_owned(),
            result_timestamp,
        });
    }
    out
}

pub(crate) fn parse_summary_entry(val: &Value) -> Option<ParsedSummaryEntry> {
    let details = val.get("details");
    let refs = if let Some(d_obj) = details.and_then(Value::as_object) {
        if d_obj
            .get("toolCallRefs")
            .and_then(Value::as_array)
            .is_some()
        {
            parse_refs_array(d_obj.get("toolCallRefs"))
        } else if let Some(ids) = d_obj.get("toolCallIds").and_then(Value::as_array) {
            ids.iter()
                .filter_map(Value::as_str)
                .map(|id| SummaryToolCallRef {
                    short_id: id.to_owned(),
                    tool_call_id: id.to_owned(),
                    result_timestamp: None,
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let content_str = match val.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                let o = b.as_object()?;
                if o.get("type").and_then(Value::as_str) == Some("text") {
                    o.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };

    let mut bodies = Vec::new();
    if let Some(member_bodies) = parse_summary_group_members(&content_str, details, &refs) {
        bodies = member_bodies;
    } else if !content_str.is_empty() && !refs.is_empty() {
        let keys = refs
            .iter()
            .map(|r| format_occ_key(&r.tool_call_id, r.result_timestamp))
            .collect();
        bodies.push(SummaryBodySnapshot {
            tool_call_ids: keys,
            text: content_str,
        });
    }

    Some(ParsedSummaryEntry { refs, bodies })
}

fn utf16_slice(s: &str, start_u16: usize, end_u16: usize) -> Option<String> {
    if start_u16 > end_u16 {
        return None;
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    if end_u16 > units.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&units[start_u16..end_u16]))
}

fn parse_summary_group_members(
    content: &str,
    details: Option<&Value>,
    refs: &[SummaryToolCallRef],
) -> Option<Vec<SummaryBodySnapshot>> {
    let d_obj = details?.as_object()?;
    let members_arr = d_obj.get("members")?.as_array()?;
    if members_arr.is_empty() || refs.is_empty() {
        return None;
    }
    let content_u16_len = content.encode_utf16().count();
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
        let m = item.as_object()?;
        let body_start = m.get("bodyStart")?.as_u64()? as usize;
        let body_end = m.get("bodyEnd")?.as_u64()? as usize;
        if body_start != cursor || body_end <= body_start || body_end > content_u16_len {
            return None;
        }
        let own_refs = parse_refs_array(m.get("toolCallRefs"));
        if own_refs.is_empty() {
            return None;
        }
        let slice = utf16_slice(content, body_start, body_end)?;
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
            keys.push(key);
        }
        out.push(SummaryBodySnapshot {
            tool_call_ids: keys,
            text: slice,
        });
        cursor = body_end + 2;
        if i + 1 < members_arr.len() {
            if utf16_slice(content, body_end, cursor).as_deref() != Some("\n\n") {
                return None;
            }
        }
    }
    if owned.len() == declared.len() && cursor.saturating_sub(2) == content_u16_len {
        Some(out)
    } else {
        None
    }
}
