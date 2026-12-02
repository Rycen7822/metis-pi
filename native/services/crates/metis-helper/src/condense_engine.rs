//! Out-of-process `condense` data plane hosted inside the shared `metis_helper` daemon.
//!
//! Tails session JSONL files incrementally from disk, indexes compact tool-call
//! metadata, summary bodies, chains, and content hashes outside V8's heap, and
//! executes in-place `o200k` BPE rewrite economics planning.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

use anyhow::{Context, Result};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bpe::{BpeService, TokenCompareRequest};

const MAX_CACHED_SESSIONS: usize = 16;
const CUSTOM_TYPE_INDEX: &str = "context-prune-index";
const CUSTOM_TYPE_CHAIN: &str = "context-prune-chain";
const CUSTOM_TYPE_DEDUP_ALIAS: &str = "context-prune-dedup-alias";
const CUSTOM_TYPE_SUMMARY: &str = "context-prune-summary";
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactRecordSnapshot {
    pub key: String,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_timestamp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_unavailable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_path: Option<String>,
    pub args_preview: String,
    pub entry_id: String,
    pub position: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    pub cold_preview: bool,
    pub dedup_source: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryBodySnapshot {
    pub tool_call_ids: Vec<String>,
    pub text: String,
}

#[derive(Debug, Clone)]
struct TreeNode {
    parent_id: Option<String>,
    entry_type: String,
    custom_type: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedIndexEntry {
    records: Vec<CompactRecordSnapshot>,
    refs: Vec<SummaryToolCallRef>,
    backfilled: bool,
}

#[derive(Debug, Clone)]
struct ParsedSummaryEntry {
    refs: Vec<SummaryToolCallRef>,
    bodies: Vec<SummaryBodySnapshot>,
}

#[derive(Debug, Clone)]
struct ParsedDedupAlias {
    new_key: String,
    original_key: String,
}

#[derive(Default)]
struct SessionState {
    jsonl_path: String,
    byte_offset: u64,
    skipped_lines: usize,
    tree: FxHashMap<String, TreeNode>,
    index_entries: FxHashMap<String, ParsedIndexEntry>,
    chain_entries: FxHashMap<String, Value>,
    dedup_aliases: FxHashMap<String, ParsedDedupAlias>,
    summary_entries: FxHashMap<String, ParsedSummaryEntry>,
    // Active branch caches for direct Rust RPC queries
    active_content_hashes: FxHashMap<String, String>,
    active_summaries: Vec<SummaryBodySnapshot>,
    active_summary_indices: FxHashMap<String, Vec<usize>>,
}

impl SessionState {
    fn reset(&mut self, jsonl_path: String) {
        self.jsonl_path = jsonl_path;
        self.byte_offset = 0;
        self.skipped_lines = 0;
        self.tree.clear();
        self.index_entries.clear();
        self.chain_entries.clear();
        self.dedup_aliases.clear();
        self.summary_entries.clear();
        self.active_content_hashes.clear();
        self.active_summaries.clear();
        self.active_summary_indices.clear();
    }

    fn tail_from_disk(&mut self) -> Result<(u64, usize)> {
        let mut file = File::open(&self.jsonl_path)
            .with_context(|| format!("failed to open session JSONL: {}", self.jsonl_path))?;
        let file_len = file.metadata()?.len();
        if file_len < self.byte_offset {
            let path = self.jsonl_path.clone();
            self.reset(path);
        }
        if file_len == self.byte_offset {
            return Ok((0, 0));
        }
        file.seek(SeekFrom::Start(self.byte_offset))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut raw = Vec::new();
        let mut bytes_read = 0u64;
        let mut lines_parsed = 0usize;

        loop {
            raw.clear();
            let n = reader.read_until(b'\n', &mut raw)?;
            if n == 0 {
                break;
            }
            if !raw.ends_with(b"\n") {
                // Incomplete trailing write; wait for next sync once newline flushes.
                break;
            }
            bytes_read += n as u64;
            let trimmed = trim_bytes(&raw);
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_slice::<Value>(trimmed) {
                Ok(val) => {
                    self.ingest_entry(&val);
                    lines_parsed += 1;
                }
                Err(_) => {
                    // Record unparseable lines (e.g. JS unpaired UTF-16 surrogates)
                    // so callers fall back to JS replay instead of accepting a broken branch.
                    self.skipped_lines += 1;
                }
            }
        }
        self.byte_offset += bytes_read;
        Ok((bytes_read, lines_parsed))
    }

    fn ingest_entry(&mut self, val: &Value) {
        let Some(id) = val.get("id").and_then(Value::as_str) else {
            return;
        };
        let entry_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        let parent_id = val
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let custom_type = val
            .get("customType")
            .and_then(Value::as_str)
            .map(str::to_owned);

        self.tree.insert(
            id.to_owned(),
            TreeNode {
                parent_id,
                entry_type: entry_type.to_owned(),
                custom_type: custom_type.clone(),
            },
        );

        match (entry_type, custom_type.as_deref()) {
            ("custom", Some(CUSTOM_TYPE_INDEX)) => {
                if let Some(parsed) = parse_index_entry(id, val.get("data")) {
                    self.index_entries.insert(id.to_owned(), parsed);
                }
            }
            ("custom", Some(CUSTOM_TYPE_CHAIN)) => {
                if let Some(data) = val.get("data") {
                    if is_valid_chain_entry(data) {
                        self.chain_entries.insert(id.to_owned(), data.clone());
                    }
                }
            }
            ("custom", Some(CUSTOM_TYPE_DEDUP_ALIAS)) => {
                if let Some(alias) = parse_dedup_alias(val.get("data")) {
                    self.dedup_aliases.insert(id.to_owned(), alias);
                }
            }
            ("custom_message", Some(CUSTOM_TYPE_SUMMARY)) => {
                if let Some(summary) = parse_summary_entry(val) {
                    self.summary_entries.insert(id.to_owned(), summary);
                }
            }
            _ => {}
        }
    }

    fn collect_branch(&self, leaf_id: &str) -> (Vec<String>, bool) {
        let mut branch = Vec::new();
        let mut seen = FxHashSet::default();
        let mut cur = Some(leaf_id.to_owned());
        let mut complete = true;
        while let Some(id) = cur {
            if !seen.insert(id.clone()) {
                complete = false;
                break;
            }
            let Some(node) = self.tree.get(&id) else {
                complete = false;
                break;
            };
            branch.push(id);
            cur = node.parent_id.clone();
        }
        branch.reverse();
        let complete = complete && !branch.is_empty();
        (branch, complete)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseSyncJsonlRequest {
    pub session_key: String,
    pub jsonl_path: String,
    #[serde(default)]
    pub leaf_id: Option<String>,
    #[serde(default)]
    pub reset: bool,
    #[serde(default)]
    pub include_snapshot: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseSyncJsonlResponse {
    pub bytes_read: u64,
    pub total_offset: u64,
    pub entries_tailed: usize,
    pub skipped_lines: usize,
    pub branch_entries: usize,
    pub branch_complete: bool,
    pub has_unindexed_legacy_aliases: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<CompactRecordSnapshot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refs: Option<Vec<SummaryToolCallRef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chains: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_bodies: Option<Vec<SummaryBodySnapshot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen_summary_entry_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseSummaryLookupRequest {
    pub session_key: String,
    pub mode: String,
    pub tool_call_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseDedupItem {
    pub tool_name: String,
    pub result_text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseDedupLookupRequest {
    pub session_key: String,
    pub items: Vec<CondenseDedupItem>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseDedupMatch {
    pub hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondenseCloseSessionRequest {
    pub session_key: String,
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

pub struct CondenseEngine {
    sessions: HashMap<String, SessionState>,
    lru: VecDeque<String>,
}

impl CondenseEngine {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            lru: VecDeque::new(),
        }
    }

    fn touch_lru(&mut self, key: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.to_owned());
        while self.lru.len() > MAX_CACHED_SESSIONS {
            if let Some(evicted) = self.lru.pop_front() {
                self.sessions.remove(&evicted);
            }
        }
    }

    pub fn sync_jsonl(&mut self, req: CondenseSyncJsonlRequest) -> Result<CondenseSyncJsonlResponse> {
        let key = req.session_key.clone();
        self.touch_lru(&key);
        let state = self.sessions.entry(key).or_default();
        if req.reset || state.jsonl_path != req.jsonl_path {
            state.reset(req.jsonl_path);
        }
        let (bytes_read, entries_tailed) = state.tail_from_disk()?;

        let (branch_ids, branch_complete) = match req.leaf_id.as_deref() {
            Some(leaf) if !leaf.is_empty() => state.collect_branch(leaf),
            _ => (Vec::new(), false),
        };

        let mut records = Vec::new();
        let mut refs = Vec::new();
        let mut chains = Vec::new();
        let mut summary_bodies = Vec::new();
        let mut seen_summary_entry_ids = Vec::new();
        let mut indexed_keys = FxHashSet::default();
        let mut aliases = Vec::new();

        state.active_content_hashes.clear();
        state.active_summaries.clear();
        state.active_summary_indices.clear();

        for entry_id in &branch_ids {
            let Some(node) = state.tree.get(entry_id) else {
                continue;
            };
            match (node.entry_type.as_str(), node.custom_type.as_deref()) {
                ("custom", Some(CUSTOM_TYPE_INDEX)) => {
                    if let Some(parsed) = state.index_entries.get(entry_id) {
                        for rec in &parsed.records {
                            indexed_keys.insert(rec.key.clone());
                            if rec.dedup_source {
                                if let Some(hash) = rec.content_hash.as_ref() {
                                    state
                                        .active_content_hashes
                                        .entry(hash.clone())
                                        .or_insert_with(|| rec.key.clone());
                                }
                            }
                            records.push(rec.clone());
                        }
                        if parsed.backfilled {
                            refs.extend(parsed.refs.iter().cloned());
                        }
                    }
                }
                ("custom", Some(CUSTOM_TYPE_CHAIN)) => {
                    if let Some(chain) = state.chain_entries.get(entry_id) {
                        chains.push(chain.clone());
                    }
                }
                ("custom", Some(CUSTOM_TYPE_DEDUP_ALIAS)) => {
                    if let Some(alias) = state.dedup_aliases.get(entry_id) {
                        aliases.push(alias.clone());
                    }
                }
                ("custom_message", Some(CUSTOM_TYPE_SUMMARY)) => {
                    if let Some(summary) = state.summary_entries.get(entry_id) {
                        refs.extend(summary.refs.iter().cloned());
                        for body in &summary.bodies {
                            let idx = state.active_summaries.len();
                            state.active_summaries.push(body.clone());
                            for tc_key in &body.tool_call_ids {
                                let entry = state
                                    .active_summary_indices
                                    .entry(tc_key.clone())
                                    .or_default();
                                if entry.last().copied() != Some(idx) {
                                    entry.push(idx);
                                }
                            }
                            summary_bodies.push(body.clone());
                        }
                        seen_summary_entry_ids.push(entry_id.clone());
                    }
                }
                _ => {}
            }
        }

        let has_unindexed_legacy_aliases = aliases
            .iter()
            .any(|a| !indexed_keys.contains(&a.new_key) && !a.original_key.is_empty());

        Ok(CondenseSyncJsonlResponse {
            bytes_read,
            total_offset: state.byte_offset,
            entries_tailed,
            skipped_lines: state.skipped_lines,
            branch_entries: branch_ids.len(),
            branch_complete,
            has_unindexed_legacy_aliases,
            records: req.include_snapshot.then_some(records),
            refs: req.include_snapshot.then_some(refs),
            chains: req.include_snapshot.then_some(chains),
            summary_bodies: req.include_snapshot.then_some(summary_bodies),
            seen_summary_entry_ids: req.include_snapshot.then_some(seen_summary_entry_ids),
        })
    }

    pub fn summary_lookup(&self, req: CondenseSummaryLookupRequest) -> Result<Value> {
        let Some(state) = self.sessions.get(&req.session_key) else {
            return Ok(match req.mode.as_str() {
                "has_any" => Value::Bool(false),
                "text" => Value::String(String::new()),
                "owned" => Value::String(String::new()),
                _ => Value::Array(Vec::new()),
            });
        };
        if req.mode == "has_any" {
            let found = req
                .tool_call_ids
                .iter()
                .any(|id| state.active_summary_indices.contains_key(id));
            return Ok(Value::Bool(found));
        }
        let mut indices = Vec::new();
        let mut seen = FxHashSet::default();
        for id in &req.tool_call_ids {
            if let Some(list) = state.active_summary_indices.get(id) {
                for &idx in list {
                    if seen.insert(idx) {
                        indices.push(idx);
                    }
                }
            }
        }
        indices.sort_unstable();
        if req.mode == "owned" {
            let own: HashSet<&str> = req.tool_call_ids.iter().map(String::as_str).collect();
            let mut texts = Vec::new();
            let mut seen_text = HashSet::new();
            for idx in indices {
                if let Some(body) = state.active_summaries.get(idx) {
                    if body.tool_call_ids.iter().any(|id| !own.contains(id.as_str())) {
                        return Ok(Value::Null);
                    }
                    if seen_text.insert(body.text.as_str()) {
                        texts.push(body.text.clone());
                    }
                }
            }
            return Ok(Value::String(texts.join("\n\n")));
        }

        let mut texts = Vec::new();
        let mut seen_text = HashSet::new();
        for idx in indices {
            if let Some(body) = state.active_summaries.get(idx) {
                if seen_text.insert(body.text.as_str()) {
                    texts.push(body.text.clone());
                }
            }
        }
        if req.mode == "text" {
            Ok(Value::String(texts.join("\n\n")))
        } else {
            Ok(Value::Array(texts.into_iter().map(Value::String).collect()))
        }
    }

    pub fn dedup_lookup(&self, req: CondenseDedupLookupRequest) -> Vec<CondenseDedupMatch> {
        let hashes = self
            .sessions
            .get(&req.session_key)
            .map(|s| &s.active_content_hashes);
        req.items
            .into_iter()
            .map(|item| {
                let hash = hash_tool_result(&item.tool_name, &item.result_text);
                let original_key = hashes.and_then(|m| m.get(&hash).cloned());
                CondenseDedupMatch { hash, original_key }
            })
            .collect()
    }

    pub fn close_session(&mut self, req: CondenseCloseSessionRequest) -> bool {
        if let Some(pos) = self.lru.iter().position(|k| k == &req.session_key) {
            self.lru.remove(pos);
        }
        self.sessions.remove(&req.session_key).is_some()
    }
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
        let savings = compute_forecast_savings(
            before,
            gain,
            req.forecast_requests.max(1),
            &req.prices,
        );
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

pub fn hash_tool_result(tool_name: &str, result_text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update([0u8]);
    hasher.update(result_text.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(9 + 64);
    hex.push_str("exact-v1:");
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn format_occ_key(tool_call_id: &str, result_timestamp: Option<f64>) -> String {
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

fn argument_preview_utf16(args: Option<&Value>) -> String {
    let Some(v) = args else {
        return String::new();
    };
    let Ok(json) = serde_json::to_string(v) else {
        return String::new();
    };
    let mut utf16_len = 0usize;
    let mut byte_end = json.len();
    for (idx, ch) in json.char_indices() {
        let units = ch.len_utf16();
        if utf16_len + units > 256 {
            byte_end = idx;
            break;
        }
        utf16_len += units;
    }
    json[..byte_end].to_owned()
}

fn parse_index_entry(entry_id: &str, data: Option<&Value>) -> Option<ParsedIndexEntry> {
    let obj = data?.as_object()?;
    let backfilled = obj
        .get("backfilled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let dedup_source = !backfilled;
    let mut records = Vec::new();
    if let Some(arr) = obj.get("toolCalls").and_then(Value::as_array) {
        for (position, item) in arr.iter().enumerate() {
            let Some(rec) = item.as_object() else {
                continue;
            };
            let Some(tool_call_id) = rec.get("toolCallId").and_then(Value::as_str) else {
                continue;
            };
            let tool_name = rec
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let result_timestamp = rec
                .get("resultTimestamp")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite());
            let key = format_occ_key(tool_call_id, result_timestamp);
            let archive_only = rec.get("archiveOnly").and_then(Value::as_bool);
            let spill_path = rec
                .get("spillPath")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let spill_bytes = rec.get("spillBytes").and_then(Value::as_u64);
            let archive_complete = rec.get("archiveComplete").and_then(Value::as_bool);
            let archive_source = rec
                .get("archiveSource")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let parent_tool_call_id = rec
                .get("parentToolCallId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_error = rec.get("isError").and_then(Value::as_bool).unwrap_or(false);
            let metadata_unavailable = rec.get("metadataUnavailable").and_then(Value::as_bool);
            let existing_hash = rec
                .get("contentHash")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let result_text = rec.get("resultText").and_then(Value::as_str).unwrap_or("");
            let computed_hash = existing_hash.clone().or_else(|| {
                if spill_path.is_none() || dedup_source {
                    Some(hash_tool_result(&tool_name, result_text))
                } else {
                    None
                }
            });
            let stored_hash = if spill_path.is_some() {
                existing_hash
            } else {
                computed_hash
            };
            let argument_path = rec
                .get("args")
                .and_then(Value::as_object)
                .and_then(|a| a.get("path"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let raw_preview = if spill_path.is_some() {
                rec.get("resultPreview")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            };
            let cold_preview = archive_only.unwrap_or(false) && raw_preview.is_some();
            let result_preview = if cold_preview { None } else { raw_preview };

            records.push(CompactRecordSnapshot {
                key,
                tool_call_id: tool_call_id.to_owned(),
                result_timestamp,
                archive_only,
                content_hash: stored_hash,
                tool_name,
                parent_tool_call_id,
                is_error,
                metadata_unavailable,
                spill_path,
                spill_bytes,
                archive_complete,
                archive_source,
                argument_path,
                args_preview: argument_preview_utf16(rec.get("args")),
                entry_id: entry_id.to_owned(),
                position,
                result_preview,
                cold_preview,
                dedup_source,
            });
        }
    }
    let refs = parse_refs_array(obj.get("refs"));
    Some(ParsedIndexEntry {
        records,
        refs,
        backfilled,
    })
}

fn is_valid_chain_entry(data: &Value) -> bool {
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

fn parse_dedup_alias(data: Option<&Value>) -> Option<ParsedDedupAlias> {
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

fn parse_summary_entry(val: &Value) -> Option<ParsedSummaryEntry> {
    let details = val.get("details");
    let refs = if let Some(d_obj) = details.and_then(Value::as_object) {
        if d_obj.get("toolCallRefs").and_then(Value::as_array).is_some() {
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
    let mut declared = HashMap::new();
    let mut short_ids = HashSet::new();
    for r in refs {
        let key = format_occ_key(&r.tool_call_id, r.result_timestamp);
        if declared.insert(key, r.short_id.as_str()).is_some()
            || !short_ids.insert(r.short_id.as_str())
        {
            return None;
        }
    }
    let mut owned = HashSet::new();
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

fn trim_bytes(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn tails_jsonl_incrementally_and_serves_summaries_and_dedup() {
        let dir = std::env::temp_dir().join(format!("metis-condense-eng-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");

        let e1 = json!({
            "id": "e1",
            "parentId": null,
            "type": "custom",
            "customType": CUSTOM_TYPE_INDEX,
            "data": {
                "toolCalls": [{
                    "toolCallId": "tc1",
                    "resultTimestamp": 1000,
                    "toolName": "read",
                    "args": { "path": "/tmp/a.ts" },
                    "resultText": "hello world",
                    "isError": false
                }]
            }
        });
        let e2 = json!({
            "id": "e2",
            "parentId": "e1",
            "type": "custom_message",
            "customType": CUSTOM_TYPE_SUMMARY,
            "content": "Summary of tc1",
            "details": {
                "toolCallRefs": [{ "shortId": "t1", "toolCallId": "tc1", "resultTimestamp": 1000 }]
            }
        });
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{e1}").unwrap();
        writeln!(f, "{e2}").unwrap();
        f.flush().unwrap();

        let mut engine = CondenseEngine::new();
        let first = engine
            .sync_jsonl(CondenseSyncJsonlRequest {
                session_key: "s1".into(),
                jsonl_path: path.to_string_lossy().into_owned(),
                leaf_id: Some("e2".into()),
                reset: false,
                include_snapshot: true,
            })
            .unwrap();
        assert_eq!(first.entries_tailed, 2);
        assert_eq!(first.records.as_ref().unwrap().len(), 1);
        assert_eq!(first.records.as_ref().unwrap()[0].key, "tc1@1000");
        assert_eq!(first.summary_bodies.as_ref().unwrap().len(), 1);

        // Second sync with no new bytes reads 0 bytes from disk!
        let second = engine
            .sync_jsonl(CondenseSyncJsonlRequest {
                session_key: "s1".into(),
                jsonl_path: path.to_string_lossy().into_owned(),
                leaf_id: Some("e2".into()),
                reset: false,
                include_snapshot: false,
            })
            .unwrap();
        assert_eq!(second.bytes_read, 0);
        assert_eq!(second.entries_tailed, 0);

        let lookup = engine
            .summary_lookup(CondenseSummaryLookupRequest {
                session_key: "s1".into(),
                mode: "text".into(),
                tool_call_ids: vec!["tc1@1000".into()],
            })
            .unwrap();
        assert_eq!(lookup, Value::String("Summary of tc1".into()));

        let dedup = engine.dedup_lookup(CondenseDedupLookupRequest {
            session_key: "s1".into(),
            items: vec![CondenseDedupItem {
                tool_name: "read".into(),
                result_text: "hello world".into(),
            }],
        });
        assert_eq!(dedup[0].original_key.as_deref(), Some("tc1@1000"));
        assert!(engine.close_session(CondenseCloseSessionRequest {
            session_key: "s1".into(),
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_skipped_lines_and_incomplete_branch_on_unpaired_surrogate() {
        let dir = std::env::temp_dir().join(format!(
            "metis-condense-surrogate-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("session.jsonl");
        let e1 = json!({
            "id": "e1",
            "parentId": null,
            "type": "custom",
            "customType": CUSTOM_TYPE_INDEX,
            "data": {
                "toolCalls": [{
                    "toolCallId": "tc1",
                    "resultTimestamp": 1000,
                    "toolName": "read",
                    "args": { "path": "a.ts" },
                    "resultText": "hello world",
                    "isError": false
                }]
            }
        });
        // Unpaired UTF-16 high surrogate as JS JSON.stringify emits it.
        let e2_raw = r#"{"id":"e2","parentId":"e1","type":"message","message":{"role":"user","content":"bad \uD800 surrogate"}}"#;
        let e3 = json!({
            "id": "e3",
            "parentId": "e2",
            "type": "message",
            "message": { "role": "assistant", "content": "ok" }
        });
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{e1}").unwrap();
        writeln!(f, "{e2_raw}").unwrap();
        writeln!(f, "{e3}").unwrap();
        f.flush().unwrap();

        let mut engine = CondenseEngine::new();
        let snap = engine
            .sync_jsonl(CondenseSyncJsonlRequest {
                session_key: "s-surrogate".into(),
                jsonl_path: path.to_string_lossy().into_owned(),
                leaf_id: Some("e3".into()),
                reset: false,
                include_snapshot: true,
            })
            .unwrap();
        assert_eq!(snap.skipped_lines, 1);
        assert_eq!(snap.branch_complete, false);
        assert_eq!(snap.branch_entries, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
