use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use indexmap::IndexMap;
use rustc_hash::{FxHashMap, FxHashSet};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};

use crate::condense_legacy::AliasSources;
use crate::mtsx_reader;

use crate::condense_engine::{
    ParsedDedupAlias, RecordMetadata, StringInterner, SummaryBodySnapshot, SummaryToolCallRef,
    format_occ_key, index_data, parse_dedup_alias_bytes, parse_index_entry, parse_record,
    parse_summary_entry_bytes,
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Index,
    Summary,
    Chain,
    LegacyAlias,
    Message,
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Header {
    pub(crate) id: Option<String>,
    pub(crate) parent_id: Option<String>,
    #[serde(rename = "type")]
    pub(crate) ty: String,
    pub(crate) custom_type: Option<String>,
}

impl Header {
    fn kind(&self) -> Kind {
        match (self.ty.as_str(), self.custom_type.as_deref()) {
            ("custom", Some("context-prune-index")) => Kind::Index,
            ("custom_message", Some("context-prune-summary")) => Kind::Summary,
            ("custom", Some("context-prune-chain")) => Kind::Chain,
            ("custom", Some("context-prune-dedup-alias")) => Kind::LegacyAlias,
            ("message", _) => Kind::Message,
            _ => Kind::Other,
        }
    }
}

pub(crate) fn parse_header(line: &[u8]) -> Result<Header> {
    Ok(serde_json::from_slice::<Header>(line)?)
}

#[inline]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn scan_json_str(b: &[u8], open: usize) -> Option<(String, usize)> {
    if b.get(open) != Some(&b'"') {
        return None;
    }
    let mut i = open + 1;
    let mut has_escape = false;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let raw = &b[open + 1..i];
                let text = if !has_escape {
                    std::str::from_utf8(raw).ok()?.to_owned()
                } else {
                    serde_json::from_slice::<String>(&b[open..=i]).ok()?
                };
                return Some((text, i + 1));
            }
            b'\\' => {
                has_escape = true;
                i = i.checked_add(2)?;
            }
            0..=0x1f => return None,
            _ => i += 1,
        }
    }
    None
}

fn skip_json_val(b: &[u8], start: usize) -> Option<usize> {
    let first = *b.get(start)?;
    match first {
        b'"' => {
            let mut i = start + 1;
            while i < b.len() {
                match b[i] {
                    b'"' => return Some(i + 1),
                    b'\\' => i = i.checked_add(2)?,
                    _ => i += 1,
                }
            }
            None
        }
        b'{' | b'[' => {
            let close = if first == b'{' { b'}' } else { b']' };
            let mut depth = 1usize;
            let mut i = start + 1;
            while i < b.len() && depth > 0 {
                match b[i] {
                    b'"' => {
                        i += 1;
                        while i < b.len() {
                            match b[i] {
                                b'"' => {
                                    i += 1;
                                    break;
                                }
                                b'\\' => i = i.checked_add(2)?,
                                _ => i += 1,
                            }
                        }
                    }
                    c if c == first => {
                        depth += 1;
                        i += 1;
                    }
                    c if c == close => {
                        depth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            (depth == 0).then_some(i)
        }
        _ => {
            let mut i = start + 1;
            while i < b.len() && !matches!(b[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            Some(i)
        }
    }
}

pub(crate) fn parse_header_fast(line: &[u8], prefix_only: bool) -> Option<Header> {
    let mut trimmed = line;
    while trimmed.last().is_some_and(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let start = skip_ws(trimmed, 0);
    let body = trimmed.get(start..)?;
    if body.first() != Some(&b'{') || (!prefix_only && body.last() != Some(&b'}')) {
        return None;
    }

    let mut i = skip_ws(body, 1);
    let mut ty: Option<String> = None;
    let mut id: Option<String> = None;
    let mut parent_id: Option<String> = None;
    let mut saw_parent = false;
    let mut custom_type: Option<String> = None;

    while i < body.len() && body[i] != b'}' {
        let (key, next) = scan_json_str(body, i)?;
        i = skip_ws(body, next);
        if body.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(body, i + 1);
        match key.as_str() {
            "type" => {
                let (val, next) = scan_json_str(body, i)?;
                ty = Some(val);
                i = next;
            }
            "id" => {
                if body.get(i) == Some(&b'"') {
                    let (val, next) = scan_json_str(body, i)?;
                    id = Some(val);
                    i = next;
                } else if body[i..].starts_with(b"null") {
                    i += 4;
                } else {
                    return None;
                }
            }
            "parentId" => {
                saw_parent = true;
                if body.get(i) == Some(&b'"') {
                    let (val, next) = scan_json_str(body, i)?;
                    parent_id = Some(val);
                    i = next;
                } else if body[i..].starts_with(b"null") {
                    parent_id = None;
                    i += 4;
                } else {
                    return None;
                }
            }
            "customType" => {
                if body.get(i) == Some(&b'"') {
                    let (val, next) = scan_json_str(body, i)?;
                    custom_type = Some(val);
                    i = next;
                } else if body[i..].starts_with(b"null") {
                    i += 4;
                } else {
                    return None;
                }
            }
            _ => {
                if let Some(ref t) = ty {
                    let needs_custom = t == "custom" || t == "custom_message";
                    if id.is_some() && saw_parent && (!needs_custom || custom_type.is_some()) {
                        return Some(Header {
                            id,
                            parent_id,
                            ty: t.clone(),
                            custom_type,
                        });
                    }
                }
                i = skip_json_val(body, i)?;
            }
        }
        i = skip_ws(body, i);
        match body.get(i) {
            Some(b',') => i = skip_ws(body, i + 1),
            Some(b'}') => break,
            _ => return None,
        }
    }
    Some(Header {
        id,
        parent_id,
        ty: ty?,
        custom_type,
    })
}

fn parse_line_header(line: &[u8]) -> Result<Header> {
    if line.len() > 4096
        && let Some(header) = parse_header_fast(line, false)
    {
        return Ok(header);
    }
    parse_header(line)
}

#[derive(Clone, Copy)]
pub(crate) enum Location {
    File { offset: u64, bytes: usize },
    Memory,
}

pub(crate) struct Node {
    pub(crate) parent: Option<String>,
    pub(crate) kind: Kind,
    pub(crate) location: Location,
}

struct Journal {
    path: PathBuf,
    file: Handle,
    offset: u64,
    end_marker: Vec<u8>,
}

impl Journal {
    fn open(path: &Path) -> Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => Handle::from_file(file)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(Self {
            path: path.to_owned(),
            file,
            offset: 0,
            end_marker: Vec::new(),
        }))
    }

    fn same_prefix(&self, other: &Self, len: u64) -> Result<bool> {
        if self.path != other.path || self.file != other.file || len < self.offset {
            return Ok(false);
        }
        let mut marker = vec![0; self.end_marker.len()];
        let mut file = other.file.as_file();
        file.seek(SeekFrom::Start(self.offset - marker.len() as u64))?;
        file.read_exact(&mut marker)?;
        Ok(marker == self.end_marker)
    }

    fn tail(&mut self, nodes: &mut FxHashMap<String, Node>) -> Result<()> {
        let file = self.file.as_file_mut();
        let remaining = file.metadata()?.len().saturating_sub(self.offset);
        file.seek(SeekFrom::Start(self.offset))?;
        let mut input = BufReader::with_capacity(256 * 1024, file.take(remaining));
        let mut line = Vec::new();
        loop {
            line.clear();
            if input.read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\n") {
                break;
            }
            // Pi skips torn rows, including one made newline-terminated on
            // reopen. Selection still requires every parent of the requested leaf.
            if let Ok(header) = parse_line_header(&line) {
                let kind = header.kind();
                if let Some(id) = header.id {
                    nodes.insert(
                        id,
                        Node {
                            kind,
                            parent: header.parent_id,
                            location: Location::File {
                                offset: self.offset,
                                bytes: line.len(),
                            },
                        },
                    );
                }
            }
            self.offset += line.len() as u64;
            self.end_marker.clear();
            self.end_marker
                .extend_from_slice(&line[line.len().saturating_sub(128)..]);
        }
        Ok(())
    }

    fn read(&mut self, offset: u64, bytes: usize) -> Result<Vec<u8>> {
        let file = self.file.as_file_mut();
        file.seek(SeekFrom::Start(offset))?;
        let mut line = vec![0; bytes];
        file.read_exact(&mut line)?;
        Ok(line)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sync {
    path: Option<PathBuf>,
    leaf_id: Option<String>,
    #[serde(default)]
    entries: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRef {
    tool_call_id: String,
    result_timestamp: Option<f64>,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Query {
    Membership {
        keys: Vec<String>,
        summarized: bool,
    },
    Projection {
        calls: Vec<CallRef>,
        #[serde(default)]
        candidates: bool,
        #[serde(default)]
        exact: bool,
    },
    Resolve {
        ids: Vec<String>,
        #[serde(default)]
        multi: bool,
    },
    Parent {
        parent: String,
        start: usize,
        limit: usize,
    },
    Record {
        key: String,
        #[serde(default)]
        offset: usize,
    },
    Dedup {
        hashes: Vec<String>,
    },
    AllocateRefs {
        calls: Vec<CallRef>,
        #[serde(default)]
        reuse: bool,
    },
    Summary {
        groups: Vec<Vec<String>>,
        mode: SummaryMode,
    },
    Chains {
        stamps: Vec<f64>,
        start: usize,
        limit: usize,
    },
    Chain {
        block_id: String,
    },
    ChainIds,
    ChainStarts,
    HasSharedChains,
    Directory {
        offset: usize,
        bytes: usize,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryMode {
    HasAny,
    List,
    Owned,
    Refs,
    Fingerprint,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChainRange {
    start_user_timestamp: Option<f64>,
    dropped_occurrence_keys: Option<Vec<String>>,
    #[serde(default)]
    dropped_tool_call_ids: Vec<String>,
}

struct IndexedChain {
    entry_id: Arc<str>,
    ranges: Vec<ChainRange>,
    shared: bool,
}

impl IndexedChain {
    fn from_row(id: &str, row: &[u8]) -> Result<Option<(String, Self)>> {
        #[derive(Deserialize)]
        struct Envelope<'a> {
            id: &'a str,
            #[serde(borrow)]
            data: Option<&'a RawValue>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields<'a> {
            block_id: Option<String>,
            kind: Option<String>,
            #[serde(borrow)]
            members: Option<&'a RawValue>,
        }
        let entry: Envelope<'_> = serde_json::from_slice(row)?;
        ensure!(entry.id == id, "archive entry changed");
        let Some(payload) = entry.data else {
            return Ok(None);
        };
        // Index only the anchors and references. Older JS excerpts can contain
        // lone UTF-16 surrogates, which must travel back to Pi unchanged.
        let Ok(fields) = serde_json::from_str::<Fields>(payload.get()) else {
            return Ok(None);
        };
        let Some(block) = fields.block_id.filter(|key| !key.is_empty()) else {
            return Ok(None);
        };
        let shared = fields.kind.as_deref() == Some("shared-v1");
        let ranges = if shared {
            let Some(members) = fields.members else {
                return Ok(None);
            };
            let Ok(ranges) = serde_json::from_str(members.get()) else {
                return Ok(None);
            };
            ranges
        } else {
            let Ok(range) = serde_json::from_str::<ChainRange>(payload.get()) else {
                return Ok(None);
            };
            if range.start_user_timestamp.is_none() {
                return Ok(None);
            }
            vec![range]
        };
        Ok(Some((
            block,
            Self {
                entry_id: Arc::from(id),
                ranges,
                shared,
            },
        )))
    }

    fn extract_payload(id: &str, row: &[u8]) -> Result<Box<RawValue>> {
        #[derive(Deserialize)]
        struct Envelope<'a> {
            id: &'a str,
            #[serde(borrow)]
            data: Option<&'a RawValue>,
        }
        let entry: Envelope<'_> = serde_json::from_slice(row)?;
        ensure!(entry.id == id, "archive entry changed");
        Ok(entry.data.context("chain payload missing")?.to_owned())
    }

    fn starts(&self) -> impl Iterator<Item = f64> + '_ {
        self.ranges
            .iter()
            .filter_map(|range| range.start_user_timestamp)
    }

    fn dropped(&self) -> impl Iterator<Item = &str> + '_ {
        self.ranges
            .iter()
            .flat_map(|range| {
                range
                    .dropped_occurrence_keys
                    .as_ref()
                    .unwrap_or(&range.dropped_tool_call_ids)
            })
            .map(String::as_str)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionEvidence<'a> {
    key: &'a str,
    #[serde(rename = "ref")]
    reference: &'a str,
    tool_name: &'a str,
    archive_only: bool,
    metadata_unavailable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    argument_path: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spill_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spill_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_source: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result_preview: Option<&'a RawValue>,
}

struct Record {
    meta: RecordMetadata,
    activated: bool,
    legacy_body: Option<Box<RawValue>>,
}

const LAYOUT_CHECKPOINT_STRIDE: usize = 256;
const MAX_CHAIN_CACHE_BYTES: usize = 2 * 1024 * 1024;

struct DirectoryLayout {
    ends: Vec<usize>,
    checkpoints: Vec<Sha256>,
    dirty_from: usize,
    version: String,
}

struct Directory {
    records: IndexMap<Arc<str>, Record>,
    layout: Option<DirectoryLayout>,
    by_id: FxHashMap<Arc<str>, Vec<usize>>,
    by_parent: FxHashMap<Arc<str>, Vec<usize>>,
    by_hash: FxHashMap<String, Arc<str>>,
    aliases: FxHashMap<Arc<str>, Arc<str>>,
    refs: FxHashMap<Arc<str>, Arc<str>>,
    next_ref: u64,
    summaries: Vec<SummaryBodySnapshot>,
    summary_ids: FxHashMap<Arc<str>, Vec<usize>>,
    chains: IndexMap<String, IndexedChain>,
    legacy: Vec<ParsedDedupAlias>,
    interner: StringInterner,
}

impl Default for Directory {
    fn default() -> Self {
        Self {
            records: IndexMap::new(),
            layout: None,
            by_id: FxHashMap::default(),
            by_parent: FxHashMap::default(),
            by_hash: FxHashMap::default(),
            aliases: FxHashMap::default(),
            refs: FxHashMap::default(),
            next_ref: 1,
            summaries: Vec::new(),
            summary_ids: FxHashMap::default(),
            chains: IndexMap::new(),
            legacy: Vec::new(),
            interner: StringInterner::default(),
        }
    }
}

impl Directory {
    fn mark_layout_dirty(&mut self, index: usize) {
        if let Some(layout) = &mut self.layout {
            layout.dirty_from = layout.dirty_from.min(index);
        }
    }

    fn add_record(&mut self, mut record: Record) {
        let key = Arc::clone(&record.meta.key);
        let existing_idx = self.records.get_index_of(key.as_ref());
        let idx = existing_idx.unwrap_or(self.records.len());
        self.mark_layout_dirty(idx);
        if existing_idx.is_none() {
            self.by_id
                .entry(Arc::clone(&record.meta.tool_call_id))
                .or_default()
                .push(idx);
            if let Some(parent) = &record.meta.parent_tool_call_id {
                self.by_parent
                    .entry(Arc::clone(parent))
                    .or_default()
                    .push(idx);
            }
        } else if let Some((_, old)) = self.records.get_index(idx)
            && old.meta.parent_tool_call_id != record.meta.parent_tool_call_id
        {
            if let Some(old_parent) = &old.meta.parent_tool_call_id
                && let Some(list) = self.by_parent.get_mut(old_parent.as_ref())
            {
                list.retain(|&i| i != idx);
            }
            if let Some(new_parent) = &record.meta.parent_tool_call_id {
                let list = self.by_parent.entry(Arc::clone(new_parent)).or_default();
                if let Err(pos) = list.binary_search(&idx) {
                    list.insert(pos, idx);
                }
            }
        }
        if self.summary_ids.contains_key(key.as_ref()) && record.meta.archive_only == Some(true) {
            record.activated = true;
        }
        self.remember_original(&record);
        self.records.insert(key, record);
    }

    fn remember_original(&mut self, record: &Record) {
        if (record.meta.dedup_source || record.activated)
            && let Some(hash) = &record.meta.content_hash
        {
            self.by_hash
                .entry(hash.clone())
                .or_insert_with(|| Arc::clone(&record.meta.key));
        }
    }

    fn add_refs(&mut self, refs: Vec<SummaryToolCallRef>) {
        for item in refs {
            if item.short_id.is_empty() || item.tool_call_id.is_empty() {
                continue;
            }
            let key_str = format_occ_key(&item.tool_call_id, item.result_timestamp);
            if let Some(n) = item
                .short_id
                .strip_prefix('t')
                .and_then(|id| id.parse::<u64>().ok())
            {
                self.next_ref = self.next_ref.max(n.saturating_add(1));
            }
            if item.short_id != key_str {
                let key = if let Some((idx, existing_key, _)) = self.records.get_full(key_str.as_str()) {
                    let shared = Arc::clone(existing_key);
                    self.mark_layout_dirty(idx);
                    shared
                } else {
                    Arc::from(key_str)
                };
                let short_id: Arc<str> = Arc::from(item.short_id);
                self.aliases.insert(Arc::clone(&short_id), Arc::clone(&key));
                self.refs.insert(key, short_id);
            }
        }
    }

    fn add_summary(&mut self, body: SummaryBodySnapshot) {
        if body.text.is_empty() || body.tool_call_ids.is_empty() {
            return;
        }
        let index = self.summaries.len();
        for key in &body.tool_call_ids {
            let shared_key = self
                .records
                .get_key_value(key.as_ref())
                .map(|(k, _)| Arc::clone(k))
                .unwrap_or_else(|| Arc::clone(key));
            let indices = self.summary_ids.entry(Arc::clone(&shared_key)).or_default();
            if indices.last() != Some(&index) {
                indices.push(index);
            }
            if let Some(record) = self.records.get_mut(shared_key.as_ref())
                && record.meta.archive_only == Some(true)
                && !record.activated
            {
                record.activated = true;
                if let Some(hash) = &record.meta.content_hash {
                    self.by_hash
                        .entry(hash.clone())
                        .or_insert_with(|| Arc::clone(&shared_key));
                }
            }
        }
        self.summaries.push(body);
    }

    fn summarized(&self, key: &str) -> bool {
        self.records
            .get(key)
            .is_some_and(|r| r.activated || r.meta.archive_only != Some(true))
    }

    fn resolve(&self, input: &str) -> Option<&str> {
        if let Some((key, _)) = self.records.get_key_value(input) {
            return Some(key.as_ref());
        }
        if let Some(alias) = self.aliases.get(input) {
            return self
                .records
                .contains_key(alias.as_ref())
                .then_some(alias.as_ref());
        }
        let [key] = self.by_id.get(input)?.as_slice() else {
            return None;
        };
        self.records.get_index(*key).map(|(key, _)| key.as_ref())
    }

    fn resolve_multi(&self, input: &str) -> Vec<&str> {
        if let Some(chain) = self.chains.get(input) {
            return chain
                .dropped()
                .filter_map(|key| self.resolve(key))
                .collect();
        }
        if let Some(keys) = self.by_id.get(input) {
            let mut sorted = keys
                .iter()
                .filter_map(|i| self.records.get_index(*i))
                .collect::<Vec<_>>();
            sorted.sort_by(|(_, a), (_, b)| a.meta.timestamp.total_cmp(&b.meta.timestamp));
            return sorted.into_iter().map(|(key, _)| key.as_ref()).collect();
        }
        self.resolve(input).into_iter().collect()
    }

    fn projection(
        &self,
        call: CallRef,
        candidate: bool,
        exact: bool,
    ) -> Option<ProjectionEvidence<'_>> {
        let key = format_occ_key(&call.tool_call_id, call.result_timestamp);
        let chosen = if exact || self.summarized(&key) {
            key.as_str()
        } else if self.summarized(&call.tool_call_id)
            && self
                .by_id
                .get(call.tool_call_id.as_str())
                .is_some_and(|keys| keys.len() == 1)
        {
            &call.tool_call_id
        } else {
            return None;
        };
        let (chosen, record) = self.records.get_key_value(chosen)?;
        let meta = &record.meta;
        if candidate
            && (meta.metadata_unavailable == Some(true) || meta.archive_complete == Some(false))
        {
            return None;
        }
        let active = record.activated || meta.archive_only != Some(true);
        Some(ProjectionEvidence {
            key: chosen.as_ref(),
            reference: self.refs.get(chosen.as_ref()).map_or(chosen.as_ref(), Arc::as_ref),
            tool_name: meta.tool_name.as_ref(),
            archive_only: !active,
            metadata_unavailable: meta.metadata_unavailable.unwrap_or(false),
            argument_path: meta.argument_path.as_deref(),
            spill_path: meta.spill_path.as_deref(),
            spill_bytes: meta.spill_bytes,
            archive_complete: meta.archive_complete,
            archive_source: meta.archive_source.as_deref(),
            result_preview: if active || candidate {
                meta.result_preview.as_deref()
            } else {
                None
            },
        })
    }

    fn summaries(&self, keys: Vec<String>, mode: SummaryMode) -> Result<Value> {
        if matches!(mode, SummaryMode::HasAny) {
            return Ok(json!(
                keys.iter()
                    .any(|key| self.summary_ids.contains_key(key.as_str()))
            ));
        }
        if matches!(mode, SummaryMode::Refs) {
            return Ok(json!(
                keys.iter()
                    .filter_map(|key| self.refs.get(key.as_str()).map(Arc::as_ref))
                    .collect::<Vec<_>>()
            ));
        }
        let mut indices = keys
            .iter()
            .filter_map(|key| self.summary_ids.get(key.as_str()))
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        indices.sort_unstable();
        indices.dedup();
        let own = matches!(mode, SummaryMode::Owned)
            .then(|| keys.iter().map(String::as_str).collect::<FxHashSet<_>>());
        let mut texts = Vec::new();
        let mut seen = FxHashSet::default();
        for i in indices {
            let body = &self.summaries[i];
            if let Some(own) = &own
                && body
                    .tool_call_ids
                    .iter()
                    .any(|key| !own.contains(key.as_ref()))
            {
                return Ok(Value::Null);
            }
            if seen.insert(body.text.as_str()) {
                texts.push(body.text.as_str());
            }
        }
        Ok(match mode {
            SummaryMode::Owned => json!(texts.join("\n\n")),
            SummaryMode::Fingerprint => {
                // Same witness persisted by projectionFingerprint([summaries]).
                let mut hash = Sha256::new();
                hash.update(serde_json::to_vec(&texts)?);
                hash.update(b"\n");
                json!(format!("{:x}", hash.finalize()))
            }
            _ => json!(texts),
        })
    }

    fn directory_line(&self, index: usize, out: &mut Vec<u8>) -> Result<()> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Line<'a> {
            #[serde(rename = "ref")]
            reference: &'a str,
            occurrence: &'a str,
            tool: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            parent_tool_call_id: Option<&'a str>,
            status: &'a str,
            args_preview: &'a RawValue,
            #[serde(skip_serializing_if = "Option::is_none")]
            archive: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            archive_complete: Option<bool>,
            source: &'a str,
        }
        let (key, record) = self
            .records
            .get_index(index)
            .context("invalid directory row")?;
        let r = &record.meta;
        let status = if r.metadata_unavailable == Some(true) {
            "UNKNOWN"
        } else if r.is_error {
            "ERROR"
        } else {
            "OK"
        };
        let row = Line {
            reference: self.refs.get(key.as_ref()).map_or(key.as_ref(), Arc::as_ref),
            occurrence: key.as_ref(),
            tool: r.tool_name.as_ref(),
            parent_tool_call_id: r.parent_tool_call_id.as_deref(),
            status,
            args_preview: &r.args_preview,
            archive: r.spill_path.as_deref(),
            archive_complete: r.archive_complete,
            source: r.archive_source.as_deref().unwrap_or("tool-result"),
        };
        out.clear();
        if index > 0 {
            out.push(b'\n');
        }
        serde_json::to_writer(out, &row)?;
        Ok(())
    }

    fn ensure_layout(&mut self) -> Result<&DirectoryLayout> {
        let len = self.records.len();
        let needs_rebuild = match &self.layout {
            Some(layout) => layout.dirty_from < len || layout.ends.len() != len,
            None => true,
        };
        if needs_rebuild {
            let mut layout = self.layout.take().unwrap_or_else(|| DirectoryLayout {
                ends: Vec::with_capacity(len),
                checkpoints: vec![Sha256::new()],
                dirty_from: 0,
                version: String::new(),
            });
            let dirty = layout.dirty_from.min(layout.ends.len()).min(len);
            let cp_idx = (dirty / LAYOUT_CHECKPOINT_STRIDE).min(layout.checkpoints.len().saturating_sub(1));
            let start_row = cp_idx * LAYOUT_CHECKPOINT_STRIDE;
            layout.ends.truncate(start_row);
            layout.checkpoints.truncate(cp_idx + 1);
            let mut hash = layout.checkpoints[cp_idx].clone();
            let mut total = start_row.checked_sub(1).map_or(0, |p| layout.ends[p]);
            let mut row = Vec::new();
            for i in start_row..len {
                self.directory_line(i, &mut row)?;
                hash.update(&row);
                total += row.len();
                layout.ends.push(total);
                if (i + 1) % LAYOUT_CHECKPOINT_STRIDE == 0 {
                    layout.checkpoints.push(hash.clone());
                }
            }
            layout.version = format!("{:x}", hash.finalize());
            layout.dirty_from = len;
            self.layout = Some(layout);
        }
        self.layout.as_ref().context("missing directory layout")
    }

    fn byte_page(&mut self, offset: usize, bytes: usize) -> Result<Value> {
        ensure!(bytes <= 64 * 1024, "directory page too large");
        let (total_bytes, version, start_idx, end_idx, start_byte) = {
            let layout = self.ensure_layout()?;
            let i = layout.ends.partition_point(|end| *end <= offset);
            let end = offset
                .checked_add(bytes)
                .context("directory slice overflow")?;
            let start = i.checked_sub(1).map_or(0, |prev| layout.ends[prev]);
            let mut j = i;
            let mut cur = start;
            while j < layout.ends.len() && cur < end {
                cur = layout.ends[j];
                j += 1;
            }
            (
                layout.ends.last().copied().unwrap_or(0),
                layout.version.clone(),
                i,
                j,
                start,
            )
        };
        let end = offset.checked_add(bytes).context("directory slice overflow")?;
        let mut window = Vec::with_capacity(bytes);
        let mut row = Vec::new();
        let mut start = start_byte;
        for j in start_idx..end_idx {
            let row_end = self.layout.as_ref().unwrap().ends[j];
            self.directory_line(j, &mut row)?;
            let from = offset.saturating_sub(start);
            let to = end.min(row_end) - start;
            window.extend_from_slice(&row[from..to]);
            start = row_end;
        }
        Ok(json!({ "data": STANDARD.encode(window), "total": total_bytes, "version": version }))
    }
}

struct ChunkedRecordCache {
    leaf: Option<String>,
    key: String,
    bytes: Vec<u8>,
    version: String,
}

#[derive(Default)]
pub struct CondenseIndex {
    journal: Option<Journal>,
    nodes: FxHashMap<String, Node>,
    memory: FxHashMap<String, Box<RawValue>>,
    leaf: Option<String>,
    ready: bool,
    directory: Directory,
    active_chunked_record: Option<ChunkedRecordCache>,
    chain_payload_cache: FxHashMap<Arc<str>, Box<RawValue>>,
    chain_payload_bytes: usize,
}

impl CondenseIndex {
    pub fn sync(&mut self, req: Sync) -> Result<Value> {
        let result = self.sync_inner(req);
        if result.is_err() {
            // A partial parse or replay cannot advance a live index.
            *self = Self::default();
        }
        result
    }

    fn sync_inner(&mut self, req: Sync) -> Result<Value> {
        if let Some(path) = &req.path
            && let Some(mut next) = Journal::open(path)?
        {
            let len = next.file.as_file().metadata()?.len();
            if let Some(old) = &self.journal
                && old.same_prefix(&next, len)?
            {
                next.offset = old.offset;
                next.end_marker.clone_from(&old.end_marker);
            } else {
                self.nodes.clear();
                self.nodes.shrink_to_fit();
                self.memory.clear();
                self.memory.shrink_to_fit();
                self.leaf = None;
                self.directory = Directory::default();
                self.active_chunked_record = None;
                self.chain_payload_cache.clear();
                self.chain_payload_bytes = 0;
                if let Some(seed) = mtsx_reader::try_seed_journal(
                    &next.path,
                    next.file.as_file_mut(),
                    len,
                    &mut self.nodes,
                ) {
                    next.offset = seed.offset;
                    next.end_marker = seed.end_marker;
                }
            }
            next.tail(&mut self.nodes)?;
            self.journal = Some(next);
        } else if self.journal.is_some() {
            ensure!(req.path.is_none(), "persisted session journal unavailable");
            *self = Self::default();
        }
        for line in req.entries {
            let header = serde_json::from_str::<Header>(line.get())?;
            let kind = header.kind();
            if let Some(id) = header.id {
                if let Some(existing) = self.nodes.get(&id)
                    && matches!(existing.location, Location::File { .. })
                {
                    continue;
                }
                self.nodes.insert(
                    id.clone(),
                    Node {
                        parent: header.parent_id,
                        kind,
                        location: Location::Memory,
                    },
                );
                if kind != Kind::Other {
                    self.memory.insert(id, line);
                }
            }
        }
        self.ready = self.select(req.leaf_id)?;
        Ok(
            json!({ "missing": !self.ready, "indexed": self.leaf, "disk": self.journal.is_some(),
            "records": if self.ready { self.directory.records.len() } else { 0 } }),
        )
    }

    fn select(&mut self, target: Option<String>) -> Result<bool> {
        if target == self.leaf {
            return Ok(true);
        }
        let mut suffix = Vec::new();
        let mut seen = FxHashSet::default();
        let mut cursor = target.as_deref();
        while cursor.is_some() && cursor != self.leaf.as_deref() {
            let id = cursor.unwrap();
            ensure!(seen.insert(id), "cycle in session branch");
            let Some(node) = self.nodes.get(id) else {
                return Ok(false);
            };
            suffix.push(id.to_owned());
            cursor = node.parent.as_deref();
        }
        if cursor != self.leaf.as_deref() {
            let next_ref = self.directory.next_ref;
            self.directory = Directory {
                next_ref,
                ..Directory::default()
            };
            self.chain_payload_cache.clear();
            self.chain_payload_bytes = 0;
        }
        self.active_chunked_record = None;
        let mut actionable: Vec<(&str, Kind, Location)> = Vec::new();
        for id in suffix.iter().rev() {
            let node = &self.nodes[id];
            if !matches!(node.kind, Kind::Other | Kind::Message) {
                actionable.push((id.as_str(), node.kind, node.location));
            }
        }
        let file_count = actionable
            .iter()
            .filter(|(_, _, loc)| matches!(loc, Location::File { .. }))
            .count();
        if file_count > 1 {
            let mut file_reads: Vec<(usize, u64, usize)> = actionable
                .iter()
                .enumerate()
                .filter_map(|(idx, (_, _, loc))| match *loc {
                    Location::File { offset, bytes } => Some((idx, offset, bytes)),
                    Location::Memory => None,
                })
                .collect();
            file_reads.sort_unstable_by_key(|&(_, offset, _)| offset);
            let mut prefetched: Vec<Option<Vec<u8>>> = vec![None; actionable.len()];
            let journal = self.journal.as_mut().context("missing archive file")?;
            for (idx, offset, bytes) in file_reads {
                prefetched[idx] = Some(journal.read(offset, bytes)?);
            }
            for (idx, (id, kind, _)) in actionable.into_iter().enumerate() {
                if let Some(buf) = prefetched[idx].take() {
                    self.apply_bytes(id, kind, &buf)?;
                } else {
                    self.apply(id, kind)?;
                }
            }
        } else {
            for (id, kind, _) in actionable {
                self.apply(id, kind)?;
            }
        }
        self.fill_legacy_aliases(target.as_deref())?;
        self.leaf = target;
        Ok(true)
    }

    fn row(&mut self, id: &str) -> Result<Cow<'_, [u8]>> {
        let node = self
            .nodes
            .get(id)
            .context("archive entry missing from session")?;
        match node.location {
            Location::File { offset, bytes } => Ok(Cow::Owned(
                self.journal
                    .as_mut()
                    .context("missing archive file")?
                    .read(offset, bytes)?,
            )),
            Location::Memory => Ok(Cow::Borrowed(
                self.memory
                    .get(id)
                    .context("missing in-memory archive entry")?
                    .get()
                    .as_bytes(),
            )),
        }
    }

    fn apply(&mut self, id: &str, kind: Kind) -> Result<()> {
        let raw = self.row(id)?.into_owned();
        self.apply_bytes(id, kind, &raw)
    }

    fn apply_bytes(&mut self, id: &str, kind: Kind, raw: &[u8]) -> Result<()> {
        match kind {
            Kind::Index => {
                if let Some(parsed) = parse_index_entry(id, raw, &mut self.directory.interner)? {
                    for meta in parsed.records {
                        self.directory.add_record(Record {
                            meta,
                            activated: false,
                            legacy_body: None,
                        });
                    }
                    if parsed.backfilled {
                        self.directory.add_refs(parsed.refs);
                    }
                }
            }
            Kind::Summary => {
                if let Some(summary) = parse_summary_entry_bytes(id, raw)? {
                    self.directory.add_refs(summary.refs);
                    for body in summary.bodies {
                        self.directory.add_summary(body);
                    }
                }
            }
            Kind::LegacyAlias => {
                if let Some(alias) = parse_dedup_alias_bytes(id, raw)? {
                    self.directory.legacy.push(alias);
                }
            }
            Kind::Chain => {
                if let Some((block, chain)) = IndexedChain::from_row(id, raw)? {
                    self.directory.chains.insert(block, chain);
                }
            }
            Kind::Other | Kind::Message => {}
        }
        Ok(())
    }

    fn chain_payload(&mut self, entry_id: &Arc<str>) -> Result<Box<RawValue>> {
        if let Some(cached) = self.chain_payload_cache.get(entry_id.as_ref()) {
            return Ok(cached.clone());
        }
        let raw = self.row(entry_id.as_ref())?;
        let payload = IndexedChain::extract_payload(entry_id.as_ref(), &raw)?;
        let size = payload.get().len();
        if size <= MAX_CHAIN_CACHE_BYTES {
            if self.chain_payload_bytes + size > MAX_CHAIN_CACHE_BYTES {
                self.chain_payload_cache.clear();
                self.chain_payload_bytes = 0;
            }
            self.chain_payload_bytes += size;
            self.chain_payload_cache
                .insert(Arc::clone(entry_id), payload.clone());
        }
        Ok(payload)
    }

    fn fill_legacy_aliases(&mut self, leaf: Option<&str>) -> Result<()> {
        let mut aliases = std::mem::take(&mut self.directory.legacy);
        aliases.retain(|alias| !self.directory.records.contains_key(alias.new_key.as_str()));
        if aliases.is_empty() {
            return Ok(());
        }

        let mut messages = Vec::new();
        let mut cursor = leaf;
        while let Some(id) = cursor {
            let node = &self.nodes[id]; // select() verified this ancestry.
            if node.kind == Kind::Message {
                messages.push(id.to_owned());
            }
            cursor = node.parent.as_deref();
        }
        let mut sources = AliasSources::new(&aliases);
        for id in messages.iter().rev() {
            sources.read(&self.row(id)?)?;
        }
        let mut records = sources.records;

        for alias in aliases {
            if let Some(value) = records.remove(&alias.new_key) {
                self.insert_legacy_body(value)?;
                continue;
            }
            let Some(original) = self.read_record(&alias.original_key)? else {
                self.directory.legacy.push(alias);
                continue;
            };
            let (id, timestamp) = match alias.new_key.rsplit_once('@') {
                Some((id, suffix)) if suffix.bytes().all(|b| b.is_ascii_digit()) => {
                    (id, suffix.parse::<u64>().ok())
                }
                _ => (alias.new_key.as_str(), None),
            };
            let mut fields: IndexMap<String, Box<RawValue>> = serde_json::from_str(original.get())?;
            fields.insert("toolCallId".into(), serde_json::value::to_raw_value(&id)?);
            if let Some(timestamp) = timestamp {
                fields.insert(
                    "resultTimestamp".into(),
                    serde_json::value::to_raw_value(&timestamp)?,
                );
            } else {
                fields.shift_remove("resultTimestamp");
            }
            fields.insert("args".into(), serde_json::value::to_raw_value(&json!({}))?);
            fields.insert("turnIndex".into(), serde_json::value::to_raw_value(&-1)?);
            fields.insert(
                "timestamp".into(),
                serde_json::value::to_raw_value(&timestamp.unwrap_or(0))?,
            );
            fields.insert(
                "metadataUnavailable".into(),
                serde_json::value::to_raw_value(&true)?,
            );
            fields.insert(
                "archiveComplete".into(),
                serde_json::value::to_raw_value(&false)?,
            );
            self.insert_legacy_body(serde_json::value::to_raw_value(&fields)?)?;
        }
        Ok(())
    }

    fn insert_legacy_body(&mut self, value: Box<RawValue>) -> Result<()> {
        let empty_id = self.directory.interner.intern("");
        let meta = parse_record(empty_id, 0, &value, false, &mut self.directory.interner)?;
        self.directory.add_record(Record {
            meta,
            activated: false,
            legacy_body: Some(value),
        });
        Ok(())
    }

    fn read_record(&mut self, key: &str) -> Result<Option<Box<RawValue>>> {
        let Some(record) = self.directory.records.get(key) else {
            return Ok(None);
        };
        if let Some(value) = &record.legacy_body {
            return Ok(Some(value.clone()));
        }
        let pos = record.meta.position;
        let id = Arc::clone(&record.meta.entry_id);
        let activated = record.activated;
        let raw = self.row(id.as_ref())?;
        let data = index_data(id.as_ref(), &raw)?.context("archive occurrence missing")?;
        let result = data
            .tool_calls
            .get(pos)
            .context("archive occurrence missing")?;
        let call: CallRef = serde_json::from_str(result.get())?;
        ensure!(
            format_occ_key(&call.tool_call_id, call.result_timestamp) == key,
            "archive occurrence changed"
        );
        if activated {
            let mut fields: IndexMap<String, &RawValue> = serde_json::from_str(result.get())?;
            let flag = serde_json::value::to_raw_value(&false)?;
            fields.insert("archiveOnly".into(), &flag);
            return Ok(Some(serde_json::value::to_raw_value(&fields)?));
        }
        Ok(Some((*result).to_owned()))
    }

    fn query(&mut self, query: Query) -> Result<Box<RawValue>> {
        ensure!(self.ready, "session branch has not been verified");
        let d = &mut self.directory;
        let result = match query {
            Query::Membership { keys, summarized } => json!(
                keys.into_iter()
                    .filter(|key| if summarized {
                        d.summarized(key)
                    } else {
                        d.records.contains_key(key.as_str())
                    })
                    .collect::<Vec<_>>()
            ),
            Query::Projection {
                calls,
                candidates,
                exact,
            } => {
                let rows = calls
                    .into_iter()
                    .map(|call| d.projection(call, candidates, exact))
                    .collect::<Vec<_>>();
                return Ok(serde_json::value::to_raw_value(&rows)?);
            }
            Query::Resolve { ids, multi } => json!(
                ids.iter()
                    .map(|input| if multi {
                        d.resolve_multi(input)
                    } else {
                        d.resolve(input).into_iter().collect()
                    })
                    .collect::<Vec<_>>()
            ),
            Query::Parent {
                parent,
                start,
                limit,
            } => {
                let keys = d
                    .by_parent
                    .get(parent.as_str())
                    .map(|indices| {
                        indices
                            .iter()
                            .skip(start)
                            .take(limit)
                            .filter_map(|&idx| d.records.get_index(idx).map(|(k, _)| k.as_ref()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                json!(keys)
            }
            Query::Record { key, offset } => {
                // Only very large *selected* records need chunked transport.
                // Release the single-slot chunk buffer immediately once the last chunk is served.
                const WINDOW: usize = 4 * 1024 * 1024;
                let encode_chunk = |bytes: &[u8], offset: usize, version: &str| -> Result<(Value, bool)> {
                    ensure!(offset < bytes.len(), "invalid archive record offset");
                    let end = offset.saturating_add(WINDOW).min(bytes.len());
                    Ok((
                        json!({
                            "chunk": STANDARD.encode(&bytes[offset..end]),
                            "total": bytes.len(),
                            "version": version
                        }),
                        end == bytes.len(),
                    ))
                };
                if offset > 0
                    && self
                        .active_chunked_record
                        .as_ref()
                        .is_some_and(|c| c.leaf == self.leaf && c.key == key)
                {
                    let (resp, done) = {
                        let cached = self.active_chunked_record.as_ref().unwrap();
                        encode_chunk(&cached.bytes, offset, &cached.version)?
                    };
                    if done {
                        self.active_chunked_record = None;
                    }
                    return Ok(serde_json::value::to_raw_value(&resp)?);
                }
                self.active_chunked_record = None;
                let Some(record) = self.read_record(&key)? else {
                    return Ok(serde_json::value::to_raw_value(&json!({ "record": null }))?);
                };
                let bytes = record.get().as_bytes();
                if offset == 0 && bytes.len() <= WINDOW {
                    #[derive(Serialize)]
                    struct WholeRecord {
                        record: Box<RawValue>,
                    }
                    return Ok(serde_json::value::to_raw_value(&WholeRecord { record })?);
                }
                let version = format!("{:x}", Sha256::digest(bytes));
                let (resp, done) = encode_chunk(bytes, offset, &version)?;
                if !done {
                    self.active_chunked_record = Some(ChunkedRecordCache {
                        leaf: self.leaf.clone(),
                        key,
                        bytes: bytes.to_vec(),
                        version,
                    });
                }
                resp
            }
            Query::Dedup { hashes } => json!(
                hashes
                    .iter()
                    .map(|hash| d.by_hash.get(hash).map(Arc::as_ref))
                    .collect::<Vec<_>>()
            ),
            Query::AllocateRefs { calls, reuse } => {
                let mut refs = Vec::new();
                for call in calls {
                    let key = format_occ_key(&call.tool_call_id, call.result_timestamp);
                    let existing = if reuse {
                        d.refs.get(key.as_str()).map(|s| s.to_string())
                    } else {
                        None
                    };
                    let short_id = if let Some(id) = existing {
                        id
                    } else {
                        let n = d.next_ref;
                        d.next_ref = n
                            .checked_add(1)
                            .context("summary reference range exhausted")?;
                        format!("t{n}")
                    };
                    refs.push(SummaryToolCallRef {
                        short_id,
                        tool_call_id: call.tool_call_id,
                        result_timestamp: call.result_timestamp,
                    });
                }
                json!(refs)
            }
            Query::Summary { groups, mode } => {
                let rows = groups
                    .into_iter()
                    .map(|keys| d.summaries(keys, mode))
                    .collect::<Result<Vec<_>>>()?;
                json!(rows)
            }
            Query::Chains {
                stamps,
                start,
                limit,
            } => {
                let stamps: FxHashSet<u64> = stamps.into_iter().map(f64::to_bits).collect();
                let entry_ids: Vec<Arc<str>> = d
                    .chains
                    .values()
                    .filter(|chain| {
                        chain
                            .starts()
                            .any(|stamp| stamps.contains(&stamp.to_bits()))
                    })
                    .skip(start)
                    .take(limit)
                    .map(|chain| Arc::clone(&chain.entry_id))
                    .collect();
                let mut chains = Vec::with_capacity(entry_ids.len());
                for entry_id in entry_ids {
                    chains.push(self.chain_payload(&entry_id)?);
                }
                return Ok(serde_json::value::to_raw_value(&chains)?);
            }
            Query::Chain { block_id } => {
                let entry_id = d
                    .chains
                    .get(&block_id)
                    .map(|chain| Arc::clone(&chain.entry_id));
                let payload = match entry_id {
                    Some(id) => Some(self.chain_payload(&id)?),
                    None => None,
                };
                return Ok(serde_json::value::to_raw_value(&payload)?);
            }
            Query::ChainIds => json!(d.chains.keys().collect::<Vec<_>>()),
            Query::ChainStarts => json!(
                d.chains
                    .values()
                    .flat_map(IndexedChain::starts)
                    .collect::<Vec<_>>()
            ),
            Query::HasSharedChains => json!(d.chains.values().any(|entry| entry.shared)),
            Query::Directory { offset, bytes } => d.byte_page(offset, bytes)?,
        };
        Ok(serde_json::value::to_raw_value(&result)?)
    }

    pub fn dispatch(&mut self, op: &str, raw: &str) -> Result<Box<RawValue>> {
        match op {
            "condense_index_sync" => Ok(serde_json::value::to_raw_value(
                &self.sync(serde_json::from_str(raw)?)?,
            )?),
            "condense_index_query" => self.query(serde_json::from_str(raw)?),
            _ => bail!("unsupported index operation"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rec(dir: &mut Directory, id: &str, ts: f64, parent: Option<&str>) {
        let key: Arc<str> = Arc::from(format_occ_key(id, Some(ts)));
        let meta = RecordMetadata {
            key: Arc::clone(&key),
            tool_call_id: Arc::from(id),
            archive_only: Some(false),
            content_hash: None,
            tool_name: dir.interner.intern("bash"),
            parent_tool_call_id: parent.map(|p| dir.interner.intern(p)),
            is_error: false,
            metadata_unavailable: None,
            spill_path: None,
            spill_bytes: None,
            archive_complete: Some(true),
            archive_source: Some(dir.interner.intern("tool-result")),
            argument_path: None,
            args_preview: RawValue::from_string("\"{}\"".into()).unwrap(),
            entry_id: dir.interner.intern("e1"),
            position: 0,
            result_preview: None,
            dedup_source: true,
            timestamp: ts,
        };
        dir.add_record(Record {
            meta,
            activated: false,
            legacy_body: None,
        });
    }

    #[test]
    fn incremental_directory_layout_matches_fresh_sha256_across_checkpoints_and_ref_updates() {
        let mut dir = Directory::default();
        for i in 0..300 {
            make_rec(&mut dir, &format!("c{i}"), i as f64, (i % 10 == 0).then_some("p0"));
        }
        let _ = dir.ensure_layout().unwrap();
        for i in 300..550 {
            make_rec(&mut dir, &format!("c{i}"), i as f64, (i % 10 == 0).then_some("p0"));
        }
        let inc_after_append = dir.ensure_layout().unwrap().version.clone();
        let inc_ends_append = dir.ensure_layout().unwrap().ends.clone();
        dir.layout = None;
        let fresh_after_append = dir.ensure_layout().unwrap().version.clone();
        let fresh_ends_append = dir.ensure_layout().unwrap().ends.clone();
        assert_eq!(inc_after_append, fresh_after_append);
        assert_eq!(inc_ends_append, fresh_ends_append);

        // Mutate a ref in the middle (row 260) and verify bit-identical hash
        dir.add_refs(vec![SummaryToolCallRef {
            short_id: "t99".into(),
            tool_call_id: "c260".into(),
            result_timestamp: Some(260.0),
        }]);
        let inc_after_ref = dir.ensure_layout().unwrap().version.clone();
        dir.layout = None;
        let fresh_after_ref = dir.ensure_layout().unwrap().version.clone();
        assert_eq!(inc_after_ref, fresh_after_ref);
        assert_eq!(dir.by_parent.get("p0").map(Vec::len), Some(55));
    }
}
