//! Complete scope indexes and their source and model identity.
mod format09;
mod pages;
mod resident;
pub(crate) mod reuse;
mod scan;
pub(crate) mod storage;
mod writer;

pub(crate) use resident::{PolicyContext, VerifiedHandleCache};
pub(crate) use scan::ScopeScan;
pub(crate) use writer::ScopeIndexWriter;

use crate::{
    Result,
    models::{Assets, ModelChoice, ModelKind},
    source::{
        snapshot::{LaneBudget, SourceSnapshot},
        watch::FileStamp,
    },
};
use memmap2::Mmap;
use resident::MappedLease;
use serde::Serialize;
use std::{
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use storage::{IndexCache, MAX_BYTES};

const SCOPE_HEADER_BYTES: usize = 128;
const CONTRACT: &str = "cpu-semantic-scope-v3-counts-v1-query-policy-v1";

/// Errors originating in stored bytes, never errors returned by a score sink.
#[derive(Debug)]
pub(crate) struct CorruptRecord(&'static str);
impl std::fmt::Display for CorruptRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid cached record: {}", self.0)
    }
}
impl std::error::Error for CorruptRecord {}

fn corrupt(message: &'static str) -> crate::Error {
    Box::new(CorruptRecord(message))
}

fn artifact(assets: &Assets, kind: ModelKind) -> Result<serde_json::Value> {
    let model_manifest = assets.model_manifest(kind)?;
    Ok(serde_json::json!({
        "contract": CONTRACT, "source_policy": "lf-crlf-cr-v1", "scope_codec": "zstd-v1", "manifest": model_manifest
    }))
}

struct Metadata {
    source_snapshot: SourceSnapshot,
    artifact: serde_json::Value,
    kind: u8,
    prose_only: bool,
}
// Stable on-disk representation tags.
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
}

static NEXT_SNAPSHOT_GEN: AtomicU64 = AtomicU64::new(1);

pub struct ScopeIndex {
    timings: OpenTimings,
    map: MappedLease,
    metadata: Arc<Metadata>,
    snapshot_gen: u64,
    file_stamp: FileStamp,
    model: ModelKind,
    count: usize,
    total_length: usize,
    format: format09::Format09,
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

    pub(crate) fn mapped_len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn source_snapshot(&self) -> &SourceSnapshot {
        &self.metadata.source_snapshot
    }

    pub(crate) fn snapshot_gen(&self) -> u64 {
        self.snapshot_gen
    }

    pub fn verify_source(
        &self,
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
    ) -> Result<()> {
        self.metadata.source_snapshot.verify(scope, exclude)
    }

    pub(crate) fn verify_captured(&self, captured: Result<SourceSnapshot>) -> Result<()> {
        self.metadata.source_snapshot.verify_captured(captured)
    }

    pub(crate) fn open(
        cache: &IndexCache,
        target: &Path,
        scope: &Path,
        assets: &Assets,
        choice: ModelChoice,
        query_words: &[String],
        budget: &LaneBudget,
    ) -> Result<Self> {
        let started = std::time::Instant::now();
        let file = cache.read(target)?;
        let meta = file.metadata()?;
        let size = meta.len();
        let file_stamp = FileStamp::from_metadata(&meta);
        if size < (SCOPE_HEADER_BYTES + 4) as u64 || size > MAX_BYTES {
            return Err("invalid scope index length".into());
        }
        let map = unsafe { Mmap::map(&*file)? };
        let map = MappedLease::new(map, file);
        let parsed = format09::Format09::parse_header(&map, query_words)?;
        let keep_mapped = map.len() <= pages::KEEP_MAPPED_LIMIT;
        let read_ready = std::time::Instant::now();
        let metadata = format09::decode_metadata(
            &map[parsed.format.metadata_offset..parsed.format.payload_end],
            parsed.metadata_raw_len,
            parsed.meta_compressed,
            parsed.kind_tag,
            parsed.prose_only,
        )?;
        if !keep_mapped {
            pages::release(&map, parsed.format.metadata_offset, parsed.format.payload_end)?;
        }
        let selected = choice.resolve(metadata.prose_only);
        let expected_artifact = artifact(assets, parsed.kind)?;
        if metadata.source_snapshot.scope != scope.as_os_str().as_bytes()
            || parsed.kind != selected
            || metadata.artifact != expected_artifact
        {
            return Err("stale scope/model/preprocessing manifest".into());
        }
        let metadata_ready = std::time::Instant::now();
        let expected = u32::from_le_bytes(map[parsed.format.payload_end..].try_into()?);
        if pages::checksum_with_budget(
            &map,
            parsed.format.payload_end,
            || budget.available(),
            !keep_mapped,
        )? != expected
        {
            return Err("scope index CRC mismatch".into());
        }
        if keep_mapped {
            pages::release(&map, parsed.format.metadata_offset, parsed.format.payload_end)?;
        }
        let crc_ready = std::time::Instant::now();
        parsed
            .format
            .validate_structure(&map, parsed.count, parsed.total_length)?;
        if !keep_mapped {
            pages::release(&map, 0, map.len())?;
        }
        Ok(Self {
            timings: OpenTimings {
                read_crc_us: read_ready.duration_since(started).as_micros()
                    + crc_ready.duration_since(metadata_ready).as_micros(),
                metadata_us: metadata_ready.duration_since(read_ready).as_micros(),
                record_validation_us: crc_ready.elapsed().as_micros(),
            },
            map,
            metadata: Arc::new(metadata),
            snapshot_gen: NEXT_SNAPSHOT_GEN.fetch_add(1, Ordering::Relaxed),
            file_stamp,
            model: parsed.kind,
            count: parsed.count,
            total_length: parsed.total_length,
            format: parsed.format,
        })
    }
}
