//! Complete, versioned scope indexes. Only this module interprets the on-disk format.
mod codec;
mod lexical;
mod pages;
mod record;
pub(crate) mod reuse;
mod scan;
pub(crate) mod storage;
mod validation;
mod writer;

pub(crate) use record::CorruptRecord;
pub(crate) use scan::ScopeScan;
pub(crate) use writer::ScopeIndexWriter;

use crate::{
    Result,
    models::{Assets, ModelChoice, ModelKind},
    source::snapshot::SourceSnapshot,
};
use memmap2::Mmap;
use record::Record;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::Range, os::unix::ffi::OsStrExt, path::Path};
use storage::{IndexCache, IndexLease, MAX_BYTES};

// Format07/08 header: 8-byte magic followed by little-endian u64 fields.
// Offsets: records@8, metadata(offset,len)@16/24, record/term tables@32/40,
// term count@48, corpus term count@56, payload end@64, required flags@72/80 (both 1),
// uncompressed metadata bytes@88; remaining bytes are reserved.
const SCOPE_HEADER_BYTES: usize = 128;
// Each record-table entry is (byte offset, byte length), both u64.
const RECORD_LOCATION_BYTES: usize = 2 * size_of::<u64>();
const MAGIC: &[u8; 8] = b"SGREPS08";
const LEGACY_MAGIC: &[u8; 8] = b"SGREPS07";
const CONTRACT: &str = "cpu-semantic-scope-v3-counts-v1-query-policy-v1";
const LEGACY_CONTRACT: &str = "cpu-semantic-record-v2-lossless-v1-query-policy-v1";

fn artifact(assets: &Assets, kind: ModelKind) -> Result<serde_json::Value> {
    let model_manifest = assets.model_manifest(kind)?;
    Ok(serde_json::json!({
        "contract": CONTRACT, "source_policy": "lf-crlf-cr-v1", "scope_codec": "zstd-v1", "manifest": model_manifest
    }))
}
#[derive(Serialize, Deserialize)]
struct Metadata {
    #[serde(rename = "manifest")]
    source_snapshot: SourceSnapshot,
    artifact: serde_json::Value,
    kind: u8,
    prose_only: bool,
}
fn read_usize(data: &[u8], at: usize) -> Result<usize> {
    let bytes = data
        .get(at..at.checked_add(8).ok_or("index offset overflow")?)
        .ok_or("truncated scope header")?;
    Ok(usize::try_from(u64::from_le_bytes(bytes.try_into()?))?)
}

// These are storage tags, not model ordinals. Tag 2 belonged to retired LateOn records.
fn model_tag(kind: ModelKind) -> u8 {
    match kind {
        ModelKind::Text => 1,
        ModelKind::Code => 3,
    }
}

fn stored_model(tag: usize) -> Option<ModelKind> {
    match tag {
        1 => Some(ModelKind::Text),
        3 => Some(ModelKind::Code),
        _ => None,
    }
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct OpenTimings {
    read_crc_us: u128,
    metadata_us: u128,
    record_validation_us: u128,
    metadata_passes: usize,
    validation_worker_limit: usize,
    validation_batches: usize,
}

pub struct ScopeIndex {
    timings: OpenTimings,
    map: Mmap,
    _lease: IndexLease,
    metadata: Metadata,
    model: ModelKind,
    count: usize,
    record_table: usize,
    term_table: usize,
    terms: usize,
    total_length: usize,
    query_idf: BTreeMap<String, f64>,
    fused_terms: Option<(Vec<String>, lexical::Scratch)>,
}
impl ScopeIndex {
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn model(&self) -> ModelKind {
        self.model
    }

    pub fn open_timings(&self) -> OpenTimings {
        self.timings
    }

    pub fn verify_source(&self, scope: &Path, exclude: &impl Fn(&Path) -> bool) -> Result<()> {
        self.metadata.source_snapshot.verify(scope, exclude)
    }
    pub fn open(
        cache: &IndexCache,
        target: &Path,
        scope: &Path,
        assets: &Assets,
        choice: ModelChoice,
        query_words: &[String],
    ) -> Result<Self> {
        let started = std::time::Instant::now();
        let file = cache.read(target)?;
        let size = file.metadata()?.len();
        if size < (SCOPE_HEADER_BYTES + 4) as u64 || size > MAX_BYTES {
            return Err("invalid scope index length".into());
        }
        let map = unsafe { Mmap::map(&*file)? };
        let legacy = map.get(..8) == Some(LEGACY_MAGIC);
        if (!legacy && map.get(..8) != Some(MAGIC))
            || read_usize(&map, 72)? != 1
            || read_usize(&map, 80)? != 1
        {
            return Err("old/incomplete scope index".into());
        }
        let count = read_usize(&map, 8)?;
        let metadata_start = read_usize(&map, 16)?;
        let metadata_len = read_usize(&map, 24)?;
        let record_table = read_usize(&map, 32)?;
        let term_table = read_usize(&map, 40)?;
        let terms = read_usize(&map, 48)?;
        let total_length = read_usize(&map, 56)?;
        let end = read_usize(&map, 64)?;
        if end.checked_add(4) != Some(map.len())
            || metadata_start.checked_add(metadata_len) != Some(end)
            || record_table < SCOPE_HEADER_BYTES
            || record_table
                .checked_add(count.checked_mul(16).ok_or("record count overflow")?)
                .is_none_or(|n| n > term_table)
            || term_table.checked_add(terms.checked_mul(8).ok_or("term count overflow")?)
                != Some(metadata_start)
            || (!legacy
                && (terms != 0 || record_table + count * RECORD_LOCATION_BYTES != term_table))
        {
            return Err("invalid scope index sections".into());
        }
        let read_ready = std::time::Instant::now();
        let decoded_metadata =
            codec::scope_metadata(&map[metadata_start..end], read_usize(&map, 88)?)?;
        let metadata: Metadata = serde_json::from_slice(&decoded_metadata)?;
        drop(decoded_metadata);
        pages::release(&map, metadata_start, end)?;
        let kind =
            stored_model(usize::from(metadata.kind)).ok_or("unknown semantic representation")?;
        let selected = choice.resolve(metadata.prose_only);
        let mut expected_artifact = artifact(assets, kind)?;
        if legacy {
            expected_artifact["contract"] = LEGACY_CONTRACT.into();
        }
        if metadata.source_snapshot.scope != scope.as_os_str().as_bytes()
            || kind != selected
            || metadata.artifact != expected_artifact
        {
            return Err("stale scope/model/preprocessing manifest".into());
        }
        let metadata_ready = std::time::Instant::now();
        let expected = u32::from_le_bytes(map[end..].try_into()?);
        if pages::checksum(&map, end)? != expected {
            return Err("scope index CRC mismatch".into());
        }
        let crc_ready = std::time::Instant::now();
        let mut index = Self {
            timings: OpenTimings {
                read_crc_us: read_ready.duration_since(started).as_micros()
                    + crc_ready.duration_since(metadata_ready).as_micros(),
                metadata_us: metadata_ready.duration_since(read_ready).as_micros(),
                ..OpenTimings::default()
            },
            map,
            _lease: file,
            metadata,
            model: kind,
            count,
            record_table,
            term_table,
            terms,
            total_length,
            query_idf: BTreeMap::new(),
            fused_terms: None,
        };
        let mut query_df: BTreeMap<_, usize> =
            query_words.iter().cloned().map(|word| (word, 0)).collect();
        index.validate_layout()?;
        let scratch = if legacy {
            None
        } else {
            lexical::Scratch::admit(count, total_length, &query_df)
        };
        if scratch.is_none() {
            let lexical_length = index.validate_records(&mut query_df)?;
            if lexical_length != total_length {
                return Err("inconsistent corpus length".into());
            }
        }
        if terms > 0 {
            let mut decoder = codec::Decoder::new()?;
            let mut previous = None;
            let mut released = record_table + count * RECORD_LOCATION_BYTES;
            for i in 0..terms {
                crate::request::check()?;
                let (term, postings) = index.legacy_term(i, &mut decoder)?;
                if previous.as_ref().is_some_and(|p: &String| p >= &term) {
                    return Err("unsorted lexical dictionary".into());
                }
                let mut last = None;
                for [id, count, length] in postings {
                    if id >= index.count
                        || count == 0
                        || count > length
                        || last.is_some_and(|p| p >= id)
                    {
                        return Err("invalid lexical posting".into());
                    }
                    last = Some(id);
                }
                previous = Some(term);
                let consumed = if i + 1 == terms {
                    term_table
                } else {
                    read_usize(&index.map, term_table + (i + 1) * 8)?
                };
                pages::consumed(&index.map, &mut released, consumed)?;
            }
        }
        pages::release(&index.map, 0, index.map.len())?;
        if let Some(scratch) = scratch {
            index.fused_terms = Some((query_df.into_keys().collect(), scratch));
            index.timings.metadata_passes = 1;
        } else {
            index.query_idf = query_df
                .into_iter()
                .filter(|(_, df)| *df > 0)
                .map(|(word, df)| (word, crate::lexical::inverse_document_frequency(count, df)))
                .collect();
            index.timings.metadata_passes = 2;
        }
        index.timings.record_validation_us = crc_ready.elapsed().as_micros();
        Ok(index)
    }
    fn record_range(&self, id: usize) -> Result<Range<usize>> {
        if id >= self.count {
            return Err("record ID outside scope".into());
        }
        let entry = self.record_table + id * RECORD_LOCATION_BYTES;
        let start = read_usize(&self.map, entry)?;
        let end = start
            .checked_add(read_usize(&self.map, entry + 8)?)
            .filter(|&end| end <= self.record_table)
            .ok_or("invalid record boundary table")?;
        Ok(start..end)
    }

    fn record(
        &self,
        id: usize,
        decoder: &mut codec::Decoder,
    ) -> Result<(Record<'_>, Range<usize>)> {
        let range = self.record_range(id)?;
        let record =
            Record::open(&self.map[range.clone()], 0, decoder).map_err(CorruptRecord::wrap)?;
        if record.kind() != self.model {
            return Err(CorruptRecord::wrap("record/scope model mismatch".into()));
        }
        Ok((record, range))
    }
    // Retained for format07 validation; new indexes have no postings section.
    fn legacy_term(
        &self,
        id: usize,
        decoder: &mut codec::Decoder,
    ) -> Result<(String, Vec<[usize; 3]>)> {
        let start = read_usize(&self.map, self.term_table + id * 8)?;
        let end = if id + 1 < self.terms {
            read_usize(&self.map, self.term_table + (id + 1) * 8)?
        } else {
            self.term_table
        };
        let minimum = self.record_table + self.count * RECORD_LOCATION_BYTES;
        if start < minimum || start >= end || end > self.term_table {
            return Err("invalid lexical boundary table".into());
        }
        let raw_length = read_usize(&self.map[..end], start)?;
        let encoded = self
            .map
            .get(start + 8..end)
            .ok_or("truncated lexical frame")?;
        let decoded = codec::metadata(encoded, raw_length, decoder)?;
        Ok(serde_json::from_slice(&decoded)?)
    }
}
