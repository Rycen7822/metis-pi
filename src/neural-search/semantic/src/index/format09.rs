//! Format09 (`SGREPS09`): columnar vectors, binary inverted index, binary
//! SourceSnapshot metadata, and 64 KiB Zstd-compressed cold chunk blocks.
use super::{
    CorruptRecord, Metadata, SCOPE_HEADER_BYTES, model_tag, pages, stored_model,
    storage::BudgetFile, writer::HashedOutput,
};
use crate::{
    Result,
    chunk::Chunk,
    lexical::{
        self, ExactIdentifierMatcher, has_unicode_boundary_hazard, with_borrowed_term_counts,
    },
    models::{CODE_EMBEDDING_DIMENSION, DocumentVector, ModelKind, TEXT_EMBEDDING_DIMENSION},
    request,
    source::snapshot::{LaneBudget, SourceFileDigest, SourceSnapshot},
};
use foldhash::fast::RandomState as FastHash;
use half::f16;
use memmap2::Mmap;
use std::{
    collections::{HashMap, HashSet},
    io::{self, Seek, SeekFrom, Write},
    ops::Range,
    sync::mpsc,
    thread,
};

pub(super) const MAGIC09: &[u8; 8] = b"SGREPS09";
pub(super) const CODE_VECTOR_BYTES: usize = CODE_EMBEDDING_DIMENSION * size_of::<f16>();
pub(super) const TEXT_VECTOR_BYTES: usize = TEXT_EMBEDDING_DIMENSION * size_of::<f16>();
pub(super) const TEXT_PAYLOAD_BYTES: usize = TEXT_VECTOR_BYTES + size_of::<f32>();

const COLD_BLOCK_RAW_TARGET: usize = 64 * 1024;
const MAX_COLD_BLOCK_RAW: usize = 16 * 1024 * 1024;
const MAX_SCOPE_METADATA: usize = 128 * 1024 * 1024;
const MAX_WRITER_SCRATCH: usize = 256 * 1024 * 1024;
const WRITE_POLL_BYTES: usize = 64 * 1024;

const TERM_ENTRY_BYTES: usize = 20;
const BLOCK_ENTRY_BYTES: usize = 16;
const CHUNK_LOC_BYTES: usize = 12;
const CHUNK_FLAG_HAZARD: u32 = 1 << 31;
const CHUNK_LEN_MASK: u32 = !CHUNK_FLAG_HAZARD;

const BLOCK_CACHE_SLOTS: usize = 4;
const BLOCK_CACHE_MAX_BYTES: usize = 512 * 1024;

const PARALLEL_VECTORS_MIN: usize = 2048;
const PARALLEL_VECTORS_BATCH: usize = 2048;
const PARALLEL_EXACT_BLOCKS_MIN: usize = 4;

fn corrupt(message: &str) -> crate::Error {
    CorruptRecord::wrap(io::Error::new(io::ErrorKind::InvalidData, message).into())
}

fn invalid_data(message: &str) -> crate::Error {
    io::Error::new(io::ErrorKind::InvalidData, message).into()
}

fn scratch_limit(message: &str) -> crate::Error {
    io::Error::other(message).into()
}

#[inline]
fn read_u32_le(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data
        .get(at..at.checked_add(4).ok_or_else(|| corrupt("offset overflow"))?)
        .ok_or_else(|| corrupt("truncated u32 field"))?;
    Ok(u32::from_le_bytes(bytes.try_into()?))
}

#[inline]
fn read_u64_le(data: &[u8], at: usize) -> Result<u64> {
    let bytes = data
        .get(at..at.checked_add(8).ok_or_else(|| corrupt("offset overflow"))?)
        .ok_or_else(|| corrupt("truncated u64 field"))?;
    Ok(u64::from_le_bytes(bytes.try_into()?))
}

#[inline]
fn read_usize_le(data: &[u8], at: usize) -> Result<usize> {
    Ok(usize::try_from(read_u64_le(data, at)?)?)
}

fn take_u32(bytes: &[u8], pos: &mut usize) -> Result<usize> {
    let end = pos
        .checked_add(4)
        .ok_or_else(|| invalid_data("metadata offset overflow"))?;
    let slice = bytes
        .get(*pos..end)
        .ok_or_else(|| invalid_data("truncated metadata field"))?;
    *pos = end;
    Ok(u32::from_le_bytes(slice.try_into()?) as usize)
}

fn take_slice<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| invalid_data("metadata slice overflow"))?;
    let slice = bytes
        .get(*pos..end)
        .ok_or_else(|| invalid_data("truncated metadata slice"))?;
    *pos = end;
    Ok(slice)
}

#[inline]
fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[inline]
fn read_varint(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let mut value = 0u32;
    let mut shift = 0u32;
    loop {
        let byte = *bytes
            .get(*cursor)
            .ok_or_else(|| corrupt("truncated posting varint"))?;
        *cursor += 1;
        let low = u32::from(byte & 0x7f);
        if shift >= 28 && (low >> (32 - shift)) != 0 {
            return Err(corrupt("posting varint overflow"));
        }
        value |= low << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 35 {
            return Err(corrupt("posting varint overflow"));
        }
    }
}

#[inline]
fn decode_f16_array<const N: usize>(bytes: &[u8]) -> Result<[f16; N]> {
    let mut values = [f16::ZERO; N];
    let mut non_finite = false;
    for (dst, chunk) in values.iter_mut().zip(bytes.chunks_exact(2)) {
        let bits = u16::from_le_bytes([chunk[0], chunk[1]]);
        non_finite |= (bits & 0x7c00) == 0x7c00;
        *dst = f16::from_bits(bits);
    }
    if non_finite {
        return Err(corrupt("non-finite cached vector"));
    }
    Ok(values)
}

#[inline]
pub(super) fn decode_code_vector(bytes: &[u8]) -> Result<[f16; CODE_EMBEDDING_DIMENSION]> {
    if bytes.len() != CODE_VECTOR_BYTES {
        return Err(corrupt("truncated code vector"));
    }
    decode_f16_array(bytes)
}

#[inline]
pub(super) fn decode_text_vector(bytes: &[u8]) -> Result<([f16; TEXT_EMBEDDING_DIMENSION], f32)> {
    if bytes.len() != TEXT_PAYLOAD_BYTES {
        return Err(corrupt("truncated text vector"));
    }
    let values = decode_f16_array(&bytes[..TEXT_VECTOR_BYTES])?;
    let inverse_norm = f32::from_le_bytes(bytes[TEXT_VECTOR_BYTES..].try_into()?);
    if !inverse_norm.is_finite() || inverse_norm < 0.0 {
        return Err(corrupt("invalid inverse norm"));
    }
    Ok((values, inverse_norm))
}

fn encode_metadata(
    metadata: &Metadata,
    zstd: &mut zstd::bulk::Compressor<'static>,
) -> Result<(bool, usize, Vec<u8>)> {
    let artifact_json = serde_json::to_vec(&metadata.artifact)?;
    let scope = &metadata.source_snapshot.scope;
    let files = &metadata.source_snapshot.files;
    let raw_len = 12usize
        .checked_add(artifact_json.len())
        .and_then(|n| n.checked_add(scope.len()))
        .and_then(|n| {
            files
                .iter()
                .try_fold(n, |acc, f| acc.checked_add(36)?.checked_add(f.path.len()))
        })
        .ok_or_else(|| scratch_limit("scope metadata size overflow"))?;
    if raw_len > MAX_SCOPE_METADATA {
        return Err(scratch_limit("scope metadata scratch admission exhausted"));
    }
    let mut raw = Vec::with_capacity(raw_len);
    raw.extend_from_slice(&u32::try_from(artifact_json.len())?.to_le_bytes());
    raw.extend_from_slice(&artifact_json);
    raw.extend_from_slice(&u32::try_from(scope.len())?.to_le_bytes());
    raw.extend_from_slice(scope);
    raw.extend_from_slice(&u32::try_from(files.len())?.to_le_bytes());
    for file in files {
        raw.extend_from_slice(&u32::try_from(file.path.len())?.to_le_bytes());
        raw.extend_from_slice(&file.path);
        raw.extend_from_slice(&file.digest);
    }
    let bound = zstd::zstd_safe::compress_bound(raw.len());
    let mut compressed = Vec::with_capacity(bound);
    zstd.compress_to_buffer(&raw, &mut compressed)?;
    if compressed.len() < raw.len() {
        Ok((true, raw.len(), compressed))
    } else {
        Ok((false, raw.len(), raw))
    }
}

pub(super) fn decode_metadata(
    stored: &[u8],
    raw_len: usize,
    compressed: bool,
    kind: u8,
    prose_only: bool,
) -> Result<Metadata> {
    if raw_len == 0 || raw_len > MAX_SCOPE_METADATA {
        return Err(invalid_data("scope metadata scratch bound exceeded"));
    }
    let owned;
    let bytes: &[u8] = if compressed {
        if stored.len() >= raw_len {
            return Err(invalid_data("invalid compressed scope metadata length"));
        }
        owned = zstd::bulk::decompress(stored, raw_len)
            .map_err(|_| invalid_data("invalid scope metadata frame"))?;
        if owned.len() != raw_len {
            return Err(invalid_data("partial scope metadata"));
        }
        &owned
    } else {
        if stored.len() != raw_len {
            return Err(invalid_data("invalid raw scope metadata length"));
        }
        stored
    };
    let mut pos = 0usize;
    let artifact_len = take_u32(bytes, &mut pos)?;
    let artifact_bytes = take_slice(bytes, &mut pos, artifact_len)?;
    let artifact: serde_json::Value = serde_json::from_slice(artifact_bytes)?;
    let scope_len = take_u32(bytes, &mut pos)?;
    let scope = take_slice(bytes, &mut pos, scope_len)?.to_vec();
    let file_count = take_u32(bytes, &mut pos)?;
    let min_remaining = file_count
        .checked_mul(36)
        .ok_or_else(|| invalid_data("scope metadata file count overflow"))?;
    if bytes.len().saturating_sub(pos) < min_remaining {
        return Err(invalid_data("truncated scope metadata files"));
    }
    let mut files = Vec::with_capacity(file_count);
    for _ in 0..file_count {
        let path_len = take_u32(bytes, &mut pos)?;
        let path = take_slice(bytes, &mut pos, path_len)?.to_vec();
        let digest: [u8; 32] = take_slice(bytes, &mut pos, 32)?.try_into()?;
        files.push(SourceFileDigest { path, digest });
    }
    if pos != bytes.len() {
        return Err(invalid_data("trailing bytes in scope metadata"));
    }
    Ok(Metadata {
        source_snapshot: SourceSnapshot { scope, files },
        artifact,
        kind,
        prose_only,
    })
}

#[derive(Clone, Copy)]
struct TermEntry {
    term_offset: usize,
    term_len: usize,
    postings_offset: usize,
    postings_len: usize,
    df: usize,
}

#[derive(Clone, Copy)]
struct BlockEntry {
    offset: usize,
    compressed_len: usize,
    raw_len: usize,
}

impl BlockEntry {
    fn decoded_len(self) -> usize {
        if self.raw_len == 0 {
            self.compressed_len
        } else {
            self.raw_len
        }
    }
}

#[derive(Clone, Copy)]
struct ChunkLoc {
    block_id: usize,
    offset_in_block: usize,
    record_len: usize,
    hazard: bool,
}

pub(super) struct ParsedHeader {
    pub(super) kind: ModelKind,
    pub(super) kind_tag: u8,
    pub(super) prose_only: bool,
    pub(super) meta_compressed: bool,
    pub(super) count: usize,
    pub(super) total_length: usize,
    pub(super) metadata_raw_len: usize,
    pub(super) format: Format09,
}

pub(super) struct Format09 {
    model: ModelKind,
    term_count: usize,
    block_count: usize,
    path_count: usize,
    hazard_chunks: usize,
    vectors_offset: usize,
    doc_lens_offset: usize,
    term_blob_offset: usize,
    term_dict_offset: usize,
    postings_offset: usize,
    path_table_offset: usize,
    block_table_offset: usize,
    chunk_dir_offset: usize,
    pub(super) metadata_offset: usize,
    pub(super) payload_end: usize,
    query_words: Vec<String>,
}

impl Format09 {
    pub(super) fn parse_header(map: &[u8], query_words: &[String]) -> Result<ParsedHeader> {
        if map.get(..8) != Some(MAGIC09) || map.len() < SCOPE_HEADER_BYTES + 4 {
            return Err("old/incomplete scope index".into());
        }
        if map[112..SCOPE_HEADER_BYTES].iter().any(|&b| b != 0) {
            return Err("invalid format09 reserved header bytes".into());
        }
        let flags = read_u64_le(map, 8)?;
        if (flags >> 10) != 0 {
            return Err("unsupported format09 flags".into());
        }
        let kind_tag = (flags & 0xff) as u8;
        let kind = stored_model(usize::from(kind_tag)).ok_or("unknown semantic representation")?;
        let prose_only = ((flags >> 8) & 1) != 0;
        let meta_compressed = ((flags >> 9) & 1) != 0;

        let count = read_usize_le(map, 16)?;
        let total_length = read_usize_le(map, 24)?;
        let term_count = read_usize_le(map, 32)?;
        let block_count = read_usize_le(map, 40)?;
        let vectors_offset = read_usize_le(map, 48)?;
        let term_dict_offset = read_usize_le(map, 56)?;
        let path_table_offset = read_usize_le(map, 64)?;
        let block_table_offset = read_usize_le(map, 72)?;
        let payload_end = read_usize_le(map, 80)?;
        let metadata_raw_len = read_usize_le(map, 88)?;
        let path_count = read_usize_le(map, 96)?;
        let hazard_chunks = read_usize_le(map, 104)?;

        if payload_end.checked_add(4) != Some(map.len())
            || vectors_offset < SCOPE_HEADER_BYTES
            || vectors_offset % 64 != 0
            || hazard_chunks > count
            || (count == 0
                && (total_length != 0 || term_count != 0 || block_count != 0 || path_count != 0))
            || (count > 0 && (block_count == 0 || path_count == 0))
        {
            return Err("invalid format09 header bounds".into());
        }
        let section_end = |base: usize, count: usize, stride: usize, msg: &str| -> Result<usize> {
            count
                .checked_mul(stride)
                .and_then(|n| base.checked_add(n))
                .ok_or_else(|| msg.into())
        };
        let doc_lens_offset =
            section_end(vectors_offset, count, vector_stride(kind), "format09 vectors overflow")?;
        let term_blob_offset =
            section_end(doc_lens_offset, count, 4, "format09 doc_lens overflow")?;
        let postings_offset = section_end(
            term_dict_offset,
            term_count,
            TERM_ENTRY_BYTES,
            "format09 term_dict overflow",
        )?;
        let chunk_dir_offset = section_end(
            block_table_offset,
            block_count,
            BLOCK_ENTRY_BYTES,
            "format09 block_table overflow",
        )?;
        let metadata_offset = section_end(
            chunk_dir_offset,
            count,
            CHUNK_LOC_BYTES,
            "format09 chunk_dir overflow",
        )?;

        if term_blob_offset > term_dict_offset
            || postings_offset > path_table_offset
            || path_table_offset > block_table_offset
            || metadata_offset > payload_end
            || (term_count == 0 && (term_blob_offset != term_dict_offset || postings_offset != path_table_offset))
        {
            return Err("invalid format09 section offsets".into());
        }
        let path_offsets_bytes = path_count
            .checked_mul(4)
            .ok_or("format09 path_table overflow")?;
        if block_table_offset - path_table_offset < path_offsets_bytes {
            return Err("truncated format09 path table".into());
        }

        let mut words = query_words.to_vec();
        words.sort();
        words.dedup();

        Ok(ParsedHeader {
            kind,
            kind_tag,
            prose_only,
            meta_compressed,
            count,
            total_length,
            metadata_raw_len,
            format: Self {
                model: kind,
                term_count,
                block_count,
                path_count,
                hazard_chunks,
                vectors_offset,
                doc_lens_offset,
                term_blob_offset,
                term_dict_offset,
                postings_offset,
                path_table_offset,
                block_table_offset,
                chunk_dir_offset,
                metadata_offset,
                payload_end,
                query_words: words,
            },
        })
    }

    pub(super) fn validate_structure(
        &self,
        map: &[u8],
        count: usize,
        total_length: usize,
    ) -> Result<()> {
        let mut cursor = SCOPE_HEADER_BYTES;
        for b in 0..self.block_count {
            if b & 0x3ff == 0 {
                request::check()?;
            }
            let entry = self.block_entry(map, b)?;
            if entry.offset != cursor || entry.compressed_len == 0 {
                return Err("non-contiguous format09 cold blocks".into());
            }
            let end = entry
                .offset
                .checked_add(entry.compressed_len)
                .filter(|&e| e <= self.vectors_offset)
                .ok_or("format09 cold block out of bounds")?;
            if entry.raw_len == 0 {
                if entry.compressed_len > MAX_COLD_BLOCK_RAW {
                    return Err("format09 raw cold block exceeds bound".into());
                }
            } else if entry.raw_len <= entry.compressed_len || entry.raw_len > MAX_COLD_BLOCK_RAW {
                return Err("invalid format09 compressed block length".into());
            }
            cursor = end;
        }
        let pad = self.vectors_offset - cursor;
        if pad >= 64 || map[cursor..self.vectors_offset].iter().any(|&b| b != 0) {
            return Err("invalid format09 vector alignment padding".into());
        }

        let mut sum_length = 0usize;
        for (i, bytes) in map[self.doc_lens_offset..self.term_blob_offset]
            .chunks_exact(4)
            .enumerate()
        {
            if i & 0x3fff == 0 {
                request::check()?;
            }
            let len = u32::from_le_bytes(bytes.try_into()?) as usize;
            sum_length = sum_length
                .checked_add(len)
                .ok_or("format09 corpus length overflow")?;
        }
        if sum_length != total_length {
            return Err("inconsistent corpus length".into());
        }

        let path_blob_len = (self.block_table_offset - self.path_table_offset) - self.path_count * 4;
        let mut prev_path_end = 0usize;
        for p in 0..self.path_count {
            if p & 0xfff == 0 {
                request::check()?;
            }
            let end = read_u32_le(map, self.path_table_offset + p * 4)? as usize;
            if end < prev_path_end || end > path_blob_len {
                return Err("invalid format09 path table offsets".into());
            }
            prev_path_end = end;
        }
        if prev_path_end != path_blob_len {
            return Err("trailing bytes in format09 path table".into());
        }

        let mut observed_hazards = 0usize;
        for id in 0..count {
            if id & 0x3fff == 0 {
                request::check()?;
            }
            let loc = self.chunk_loc(map, id)?;
            if loc.block_id >= self.block_count || loc.record_len < 16 {
                return Err("invalid format09 chunk directory entry".into());
            }
            let block = self.block_entry(map, loc.block_id)?;
            let end = loc
                .offset_in_block
                .checked_add(loc.record_len)
                .ok_or("format09 chunk offset overflow")?;
            if end > block.decoded_len() {
                return Err("format09 chunk outside cold block".into());
            }
            observed_hazards += usize::from(loc.hazard);
        }
        if observed_hazards != self.hazard_chunks {
            return Err("inconsistent format09 boundary hazard count".into());
        }
        Ok(())
    }

    #[inline]
    fn block_entry(&self, map: &[u8], block_id: usize) -> Result<BlockEntry> {
        let at = self.block_table_offset + block_id * BLOCK_ENTRY_BYTES;
        Ok(BlockEntry {
            offset: read_usize_le(map, at)?,
            compressed_len: read_u32_le(map, at + 8)? as usize,
            raw_len: read_u32_le(map, at + 12)? as usize,
        })
    }

    #[inline]
    fn chunk_loc(&self, map: &[u8], id: usize) -> Result<ChunkLoc> {
        let at = self.chunk_dir_offset + id * CHUNK_LOC_BYTES;
        let block_id = read_u32_le(map, at)? as usize;
        let offset_in_block = read_u32_le(map, at + 4)? as usize;
        let raw_len_flags = read_u32_le(map, at + 8)?;
        Ok(ChunkLoc {
            block_id,
            offset_in_block,
            record_len: (raw_len_flags & CHUNK_LEN_MASK) as usize,
            hazard: (raw_len_flags & CHUNK_FLAG_HAZARD) != 0,
        })
    }

    #[inline]
    fn doc_len(&self, map: &[u8], id: usize) -> usize {
        let at = self.doc_lens_offset + id * 4;
        u32::from_le_bytes(map[at..at + 4].try_into().expect("validated doc_lens")) as usize
    }

    #[inline]
    fn term_entry(&self, map: &[u8], idx: usize) -> Result<TermEntry> {
        let at = self.term_dict_offset + idx * TERM_ENTRY_BYTES;
        let term_offset = read_u32_le(map, at)? as usize;
        let term_len = read_u32_le(map, at + 4)? as usize;
        let postings_offset = read_u32_le(map, at + 8)? as usize;
        let postings_len = read_u32_le(map, at + 12)? as usize;
        let df = read_u32_le(map, at + 16)? as usize;
        let blob_len = self.term_dict_offset - self.term_blob_offset;
        let postings_total = self.path_table_offset - self.postings_offset;
        if term_len == 0
            || postings_len == 0
            || df == 0
            || term_offset
                .checked_add(term_len)
                .is_none_or(|e| e > blob_len)
            || postings_offset
                .checked_add(postings_len)
                .is_none_or(|e| e > postings_total)
        {
            return Err(corrupt("invalid format09 term dictionary entry"));
        }
        Ok(TermEntry {
            term_offset,
            term_len,
            postings_offset,
            postings_len,
            df,
        })
    }

    fn find_term(&self, map: &[u8], target: &str) -> Result<Option<TermEntry>> {
        let target = target.as_bytes();
        let blob = &map[self.term_blob_offset..self.term_dict_offset];
        let mut lo = 0usize;
        let mut hi = self.term_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let entry = self.term_entry(map, mid)?;
            let word = &blob[entry.term_offset..entry.term_offset + entry.term_len];
            match word.cmp(target) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(entry)),
            }
        }
        Ok(None)
    }

    fn decode_postings(
        &self,
        map: &[u8],
        entry: TermEntry,
        count: usize,
        mut on_posting: impl FnMut(usize, usize) -> Result<()>,
    ) -> Result<()> {
        if entry.df > count {
            return Err(corrupt("posting df exceeds corpus size"));
        }
        let slice = &map[self.postings_offset + entry.postings_offset
            ..self.postings_offset + entry.postings_offset + entry.postings_len];
        let mut cursor = 0usize;
        let mut doc_id = 0usize;
        for i in 0..entry.df {
            if i & 0xfff == 0 {
                request::check()?;
            }
            let delta = read_varint(slice, &mut cursor)? as usize;
            let tf = read_varint(slice, &mut cursor)? as usize;
            doc_id = if i == 0 {
                delta
            } else {
                doc_id
                    .checked_add(1)
                    .and_then(|n| n.checked_add(delta))
                    .ok_or_else(|| corrupt("posting doc_id overflow"))?
            };
            if doc_id >= count || tf == 0 || tf > self.doc_len(map, doc_id) {
                return Err(corrupt("invalid format09 lexical posting"));
            }
            on_posting(doc_id, tf)?;
        }
        if cursor != slice.len() {
            return Err(corrupt("trailing bytes in format09 posting list"));
        }
        Ok(())
    }

    pub(super) fn score_lexical(
        &self,
        map: &[u8],
        count: usize,
        average_length: f64,
        lexical: &mut [f64],
    ) -> Result<()> {
        // query_words is strictly ascending, so every document accumulates its
        // matching terms in the exact same FP64 order as Format08 and cold scans.
        for word in &self.query_words {
            request::check()?;
            let Some(entry) = self.find_term(map, word)? else {
                continue;
            };
            let idf = lexical::inverse_document_frequency(count, entry.df);
            self.decode_postings(map, entry, count, |doc_id, tf| {
                let len = self.doc_len(map, doc_id);
                lexical[doc_id] += lexical::bm25_term_score(idf, tf, len, average_length);
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn code_vector(
        &self,
        map: &[u8],
        id: usize,
    ) -> Result<[f16; CODE_EMBEDDING_DIMENSION]> {
        let start = self.vectors_offset + id * CODE_VECTOR_BYTES;
        decode_code_vector(&map[start..start + CODE_VECTOR_BYTES])
    }

    pub(super) fn text_vector(
        &self,
        map: &[u8],
        id: usize,
    ) -> Result<([f16; TEXT_EMBEDDING_DIMENSION], f32)> {
        let start = self.vectors_offset + id * TEXT_PAYLOAD_BYTES;
        decode_text_vector(&map[start..start + TEXT_PAYLOAD_BYTES])
    }

    pub(super) fn vector_end_offset(&self, id: usize) -> usize {
        self.vectors_offset + (id + 1) * vector_stride(self.model)
    }

    pub(super) fn score_code_vectors(
        &self,
        map: &Mmap,
        count: usize,
        budget: &LaneBudget,
        score: &(impl Fn(DocumentVector<'_>) -> Result<f64> + Sync),
        accepted: &mut impl FnMut(),
    ) -> Result<(Vec<f64>, usize, usize)> {
        let mut scores = Vec::with_capacity(count);
        let limit = budget.limit();
        if count < PARALLEL_VECTORS_MIN || limit <= 1 {
            let mut released = self.vectors_offset;
            for id in 0..count {
                request::check()?;
                let vector = self.code_vector(map, id)?;
                scores.push(score(DocumentVector::Code(&vector))?);
                accepted();
                pages::consumed(map, &mut released, self.vector_end_offset(id))?;
            }
            return Ok((scores, 1, usize::from(count > 0)));
        }

        let context = request::current();
        let vectors_offset = self.vectors_offset;
        let vectors = &map[vectors_offset..vectors_offset + count * CODE_VECTOR_BYTES];
        let mut released = vectors_offset;
        let mut batches = 0usize;
        let mut max_lanes = 1usize;

        type LaneRes = (Vec<f64>, Option<(usize, crate::Error)>);

        let run_lane = |start: usize, len: usize, mut out: Vec<f64>| -> LaneRes {
            out.clear();
            let raw = &vectors[start * CODE_VECTOR_BYTES..(start + len) * CODE_VECTOR_BYTES];
            for (local, chunk) in raw.chunks_exact(CODE_VECTOR_BYTES).enumerate() {
                if local & 0xff == 0
                    && let Err(err) = request::check()
                {
                    return (out, Some((local, err)));
                }
                match decode_code_vector(chunk) {
                    Ok(vec) => match score(DocumentVector::Code(&vec)) {
                        Ok(val) => out.push(val),
                        Err(err) => return (out, Some((local, err))),
                    },
                    Err(err) => return (out, Some((local, err))),
                }
            }
            (out, None)
        };

        thread::scope(|scope| {
            let mut workers = Vec::with_capacity(limit - 1);
            let mut local_buf = Vec::with_capacity(PARALLEL_VECTORS_BATCH);
            let mut start = 0usize;
            let mut run_err: Option<crate::Error> = None;

            while start < count {
                if let Err(err) = request::check() {
                    run_err = Some(err);
                    break;
                }
                let batch_len = (count - start).min(PARALLEL_VECTORS_BATCH);
                let avail = budget.available().min(limit).max(1);
                let per_lane = batch_len.div_ceil(avail);
                let lanes = batch_len.div_ceil(per_lane);
                let remote = lanes.saturating_sub(1);
                max_lanes = max_lanes.max(lanes);
                batches += 1;

                while workers.len() < remote {
                    let (job_tx, job_rx) = mpsc::sync_channel::<(usize, usize, Vec<f64>)>(1);
                    let (done_tx, done_rx) = mpsc::sync_channel::<LaneRes>(1);
                    let ctx = context.clone();
                    match thread::Builder::new()
                        .name("semantic-v09-vec".into())
                        .spawn_scoped(scope, move || {
                            let work = || {
                                for (start, len, buf) in job_rx {
                                    let res = run_lane(start, len, buf);
                                    if done_tx.send(res).is_err() {
                                        break;
                                    }
                                }
                            };
                            match ctx {
                                Some(ctx) => request::enter(ctx, work),
                                None => work(),
                            }
                        }) {
                        Ok(handle) => workers.push((
                            Some(job_tx),
                            done_rx,
                            Some(Vec::with_capacity(PARALLEL_VECTORS_BATCH.div_ceil(limit))),
                            Some(handle),
                        )),
                        Err(err) => {
                            run_err = Some(err.into());
                            break;
                        }
                    }
                }
                if run_err.is_some() {
                    break;
                }

                let mut dispatched = 0usize;
                for (i, w) in workers[..remote].iter_mut().enumerate() {
                    let lane_start = start + (i + 1) * per_lane;
                    let lane_len = (start + batch_len - lane_start).min(per_lane);
                    let buf = w.2.take().unwrap_or_default();
                    if w.0.as_ref().expect("live vec worker").send((lane_start, lane_len, buf)).is_ok() {
                        dispatched += 1;
                    } else {
                        run_err = Some("semantic vector worker stopped".into());
                        break;
                    }
                }
                let local_len = batch_len.min(per_lane);
                let (buf0, err0) = run_lane(start, local_len, std::mem::take(&mut local_buf));
                let mut lane_errs = Vec::with_capacity(lanes);
                local_buf = buf0;
                lane_errs.push(err0);

                for w in &mut workers[..dispatched] {
                    match w.1.recv() {
                        Ok((buf, err)) => {
                            w.2 = Some(buf);
                            lane_errs.push(err);
                        }
                        Err(_) => {
                            lane_errs.push(Some((0, "semantic vector worker stopped".into())));
                        }
                    }
                }
                if run_err.is_some() {
                    break;
                }
                for (lane, err) in lane_errs.into_iter().enumerate() {
                    let buf = if lane == 0 {
                        &local_buf
                    } else {
                        workers[lane - 1].2.as_ref().expect("completed vec lane")
                    };
                    for &val in buf {
                        scores.push(val);
                        accepted();
                    }
                    if let Some((_, err)) = err {
                        run_err = Some(err);
                        break;
                    }
                }
                if run_err.is_some() {
                    break;
                }
                start += batch_len;
                if let Err(err) =
                    pages::consumed(map, &mut released, vectors_offset + start * CODE_VECTOR_BYTES)
                {
                    run_err = Some(err);
                    break;
                }
            }

            for w in &mut workers {
                w.0.take();
            }
            for w in &mut workers {
                if let Some(handle) = w.3.take()
                    && handle.join().is_err()
                    && run_err.is_none()
                {
                    run_err = Some("semantic vector worker panicked".into());
                }
            }
            match run_err {
                Some(err) => Err(err),
                None => Ok((scores, max_lanes, batches)),
            }
        })
    }

    fn read_path<'a>(&self, map: &'a [u8], path_id: usize) -> Result<&'a str> {
        if path_id >= self.path_count {
            return Err(corrupt("format09 path_id out of bounds"));
        }
        let blob_start = self.path_table_offset + self.path_count * 4;
        let start = if path_id == 0 {
            0
        } else {
            read_u32_le(map, self.path_table_offset + (path_id - 1) * 4)? as usize
        };
        let end = read_u32_le(map, self.path_table_offset + path_id * 4)? as usize;
        let bytes = map
            .get(blob_start + start..blob_start + end)
            .ok_or_else(|| corrupt("format09 path slice out of bounds"))?;
        simdutf8::basic::from_utf8(bytes).map_err(|_| corrupt("invalid utf-8 in format09 path"))
    }

    fn decode_block_into(
        &self,
        map: &[u8],
        block_id: usize,
        zstd: &mut zstd::bulk::Decompressor<'static>,
        out: &mut Vec<u8>,
    ) -> Result<Range<usize>> {
        let entry = self.block_entry(map, block_id)?;
        let range = entry.offset..entry.offset + entry.compressed_len;
        let stored = &map[range.clone()];
        out.clear();
        if entry.raw_len == 0 {
            out.extend_from_slice(stored);
        } else {
            out.reserve(entry.raw_len);
            let written = zstd
                .decompress_to_buffer(stored, out)
                .map_err(|_| corrupt("invalid compressed format09 cold block"))?;
            if written != entry.raw_len || out.len() != entry.raw_len {
                return Err(corrupt("partial format09 cold block"));
            }
        }
        Ok(range)
    }

    fn parse_record_in_block<'a>(
        block: &'a [u8],
        offset: usize,
        record_len: usize,
    ) -> Result<(usize, usize, usize, &'a str)> {
        let rec = block
            .get(offset..offset + record_len)
            .ok_or_else(|| corrupt("format09 record outside cold block"))?;
        let path_id = read_u32_le(rec, 0)? as usize;
        let start = read_u32_le(rec, 4)? as usize;
        let end = read_u32_le(rec, 8)? as usize;
        let content_len = read_u32_le(rec, 12)? as usize;
        if start == 0 || end < start || 16usize.checked_add(content_len) != Some(record_len) {
            return Err(corrupt("invalid format09 chunk record header"));
        }
        let content = simdutf8::basic::from_utf8(&rec[16..])
            .map_err(|_| corrupt("invalid utf-8 in format09 chunk content"))?;
        Ok((path_id, start, end, content))
    }

    pub(super) fn read_chunk(
        &self,
        map: &[u8],
        id: usize,
        cache: &mut BlockCache,
    ) -> Result<(Chunk, Range<usize>)> {
        let loc = self.chunk_loc(map, id)?;
        let (block, range) = cache.get(self, map, loc.block_id)?;
        let (path_id, start, end, content) =
            Self::parse_record_in_block(block, loc.offset_in_block, loc.record_len)?;
        let path = self.read_path(map, path_id)?.to_owned();
        Ok((
            Chunk {
                path,
                start,
                end,
                content: content.to_owned(),
                counts: HashMap::new(),
                scores: None,
            },
            range,
        ))
    }

    pub(super) fn read_chunk_for_reuse(
        &self,
        map: &[u8],
        id: usize,
        cache: &mut BlockCache,
    ) -> Result<(Chunk, usize)> {
        let (mut chunk, _) = self.read_chunk(map, id, cache)?;
        let counts = lexical::term_counts(&chunk.path, &chunk.content);
        let words: usize = counts.values().sum();
        if words != self.doc_len(map, id) {
            return Err(corrupt("format09 chunk word count mismatch"));
        }
        chunk.counts = counts;
        Ok((chunk, words))
    }

    pub(super) fn exact_matches(
        &self,
        map: &[u8],
        count: usize,
        matcher: &ExactIdentifierMatcher,
        budget: &LaneBudget,
    ) -> Result<HashSet<usize>> {
        if count == 0 {
            return Ok(HashSet::new());
        }
        let literals = matcher.literals();
        let can_prefilter = !literals.is_empty()
            && literals
                .iter()
                .all(|lit| lit.is_ascii() && !lexical::lexical_terms(lit).is_empty());

        let block_groups: Vec<(usize, Vec<usize>)> = if can_prefilter {
            let mut candidates: Vec<usize> = Vec::new();
            for lit in literals {
                request::check()?;
                let mut terms = lexical::lexical_terms(lit);
                terms.sort();
                terms.dedup();
                let mut entries = Vec::with_capacity(terms.len());
                let mut missing = false;
                for term in &terms {
                    match self.find_term(map, term)? {
                        Some(entry) => entries.push(entry),
                        None => {
                            missing = true;
                            break;
                        }
                    }
                }
                if missing || entries.is_empty() {
                    continue;
                }
                entries.sort_unstable_by_key(|e| e.df);
                let mut current = Vec::with_capacity(entries[0].df);
                self.decode_postings(map, entries[0], count, |doc_id, _| {
                    current.push(doc_id);
                    Ok(())
                })?;
                let mut next = Vec::new();
                for &entry in &entries[1..] {
                    if current.is_empty() {
                        break;
                    }
                    next.clear();
                    let mut idx = 0usize;
                    self.decode_postings(map, entry, count, |doc_id, _| {
                        while idx < current.len() && current[idx] < doc_id {
                            idx += 1;
                        }
                        if idx < current.len() && current[idx] == doc_id {
                            next.push(doc_id);
                            idx += 1;
                        }
                        Ok(())
                    })?;
                    std::mem::swap(&mut current, &mut next);
                }
                candidates.extend(current);
            }
            if self.hazard_chunks > 0 {
                for id in 0..count {
                    if id & 0x3fff == 0 {
                        request::check()?;
                    }
                    if self.chunk_loc(map, id)?.hazard {
                        candidates.push(id);
                    }
                }
            }
            if candidates.is_empty() {
                return Ok(HashSet::new());
            }
            candidates.sort_unstable();
            candidates.dedup();
            self.group_by_block(map, &candidates)?
        } else {
            self.group_all_by_block(map, count)?
        };

        let limit = budget.available();
        if block_groups.len() < PARALLEL_EXACT_BLOCKS_MIN || limit <= 1 {
            return self.check_exact_groups(map, &block_groups, matcher);
        }
        let workers = limit.min(block_groups.len());
        let per_worker = block_groups.len().div_ceil(workers);
        let parts: Vec<&[(usize, Vec<usize>)]> = block_groups.chunks(per_worker).collect();
        let context = request::current();
        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(parts.len().saturating_sub(1));
            for &part in &parts[1..] {
                let ctx = context.clone();
                handles.push(
                    thread::Builder::new()
                        .name("semantic-v09-exact".into())
                        .spawn_scoped(scope, move || match ctx {
                            Some(ctx) => request::enter(ctx, || {
                                self.check_exact_groups(map, part, matcher)
                            }),
                            None => self.check_exact_groups(map, part, matcher),
                        })?,
                );
            }
            let mut result = self.check_exact_groups(map, parts[0], matcher);
            for handle in handles {
                let part = handle
                    .join()
                    .unwrap_or_else(|_| Err("semantic exact worker panicked".into()));
                result = match (result, part) {
                    (Ok(mut all), Ok(more)) => {
                        all.extend(more);
                        Ok(all)
                    }
                    (Err(err), _) => Err(err),
                    (_, Err(err)) => Err(err),
                };
            }
            result
        })
    }

    fn group_by_block(&self, map: &[u8], ids: &[usize]) -> Result<Vec<(usize, Vec<usize>)>> {
        let mut by_block: HashMap<usize, Vec<usize>, FastHash> = HashMap::default();
        for &id in ids {
            let loc = self.chunk_loc(map, id)?;
            by_block.entry(loc.block_id).or_default().push(id);
        }
        let mut groups: Vec<(usize, Vec<usize>)> = by_block.into_iter().collect();
        groups.sort_unstable_by_key(|&(block_id, _)| block_id);
        Ok(groups)
    }

    fn group_all_by_block(&self, map: &[u8], count: usize) -> Result<Vec<(usize, Vec<usize>)>> {
        let mut groups: Vec<Vec<usize>> = vec![Vec::new(); self.block_count];
        for id in 0..count {
            if id & 0x3fff == 0 {
                request::check()?;
            }
            let loc = self.chunk_loc(map, id)?;
            groups[loc.block_id].push(id);
        }
        Ok(groups
            .into_iter()
            .enumerate()
            .filter(|(_, ids)| !ids.is_empty())
            .collect())
    }

    fn check_exact_groups(
        &self,
        map: &[u8],
        groups: &[(usize, Vec<usize>)],
        matcher: &ExactIdentifierMatcher,
    ) -> Result<HashSet<usize>> {
        let mut zstd = zstd::bulk::Decompressor::new()?;
        let mut block_buf = Vec::new();
        let mut matched = HashSet::new();
        for (block_id, ids) in groups {
            request::check()?;
            self.decode_block_into(map, *block_id, &mut zstd, &mut block_buf)?;
            for &id in ids {
                let loc = self.chunk_loc(map, id)?;
                let (_, _, _, content) =
                    Self::parse_record_in_block(&block_buf, loc.offset_in_block, loc.record_len)?;
                if matcher.is_match(content) {
                    matched.insert(id);
                }
            }
        }
        Ok(matched)
    }
}

fn vector_stride(kind: ModelKind) -> usize {
    match kind {
        ModelKind::Code => CODE_VECTOR_BYTES,
        ModelKind::Text => TEXT_PAYLOAD_BYTES,
    }
}

struct CachedBlock {
    block_id: usize,
    range: Range<usize>,
    data: Vec<u8>,
}

pub(super) struct BlockCache {
    zstd: Option<zstd::bulk::Decompressor<'static>>,
    slots: Vec<CachedBlock>,
    bytes: usize,
}

impl BlockCache {
    pub(super) fn new() -> Self {
        Self {
            zstd: None,
            slots: Vec::new(),
            bytes: 0,
        }
    }

    fn get(
        &mut self,
        format: &Format09,
        map: &[u8],
        block_id: usize,
    ) -> Result<(&[u8], Range<usize>)> {
        if let Some(pos) = self.slots.iter().position(|s| s.block_id == block_id) {
            if pos + 1 != self.slots.len() {
                let item = self.slots.remove(pos);
                self.slots.push(item);
            }
            let last = self.slots.last().expect("present slot");
            return Ok((&last.data, last.range.clone()));
        }
        let zstd = match &mut self.zstd {
            Some(d) => d,
            None => self.zstd.insert(zstd::bulk::Decompressor::new()?),
        };
        let mut data = Vec::new();
        let range = format.decode_block_into(map, block_id, zstd, &mut data)?;
        let len = data.len();
        while !self.slots.is_empty()
            && (self.slots.len() >= BLOCK_CACHE_SLOTS || self.bytes + len > BLOCK_CACHE_MAX_BYTES)
        {
            let evicted = self.slots.remove(0);
            self.bytes = self.bytes.saturating_sub(evicted.data.len());
        }
        self.bytes += len;
        self.slots.push(CachedBlock {
            block_id,
            range: range.clone(),
            data,
        });
        let last = self.slots.last().expect("inserted slot");
        Ok((&last.data, range))
    }
}

trait ReserveOutput {
    fn reserve_exact(&mut self, _total_bytes: u64) -> io::Result<()> {
        Ok(())
    }
}

impl ReserveOutput for BudgetFile {
    fn reserve_exact(&mut self, total_bytes: u64) -> io::Result<()> {
        BudgetFile::reserve_exact(self, total_bytes)
    }
}

#[cfg(test)]
impl ReserveOutput for std::io::Cursor<Vec<u8>> {}

struct TermBuilder {
    term: String,
    last_doc: u32,
    df: u32,
    postings: Vec<u8>,
}

pub(super) struct Writer09 {
    kind: ModelKind,
    zstd: zstd::bulk::Compressor<'static>,
    text_scratch: String,
    block_raw: Vec<u8>,
    block_comp: Vec<u8>,
    blocks: Vec<BlockEntry>,
    chunk_locs: Vec<ChunkLoc>,
    path_ids: HashMap<String, u32, FastHash>,
    paths: Vec<String>,
    vectors: Vec<u8>,
    doc_lens: Vec<u32>,
    term_ids: HashMap<String, u32, FastHash>,
    terms: Vec<TermBuilder>,
    hazard_chunks: usize,
    total_length: usize,
    scratch_bytes: usize,
}

impl Writer09 {
    pub(super) fn new(kind: ModelKind) -> Result<Self> {
        Ok(Self {
            kind,
            zstd: zstd::bulk::Compressor::new(1)?,
            text_scratch: String::new(),
            block_raw: Vec::with_capacity(COLD_BLOCK_RAW_TARGET),
            block_comp: Vec::new(),
            blocks: Vec::new(),
            chunk_locs: Vec::new(),
            path_ids: HashMap::default(),
            paths: Vec::new(),
            vectors: Vec::new(),
            doc_lens: Vec::new(),
            term_ids: HashMap::default(),
            terms: Vec::new(),
            hazard_chunks: 0,
            total_length: 0,
            scratch_bytes: 0,
        })
    }

    fn charge_scratch(&mut self, added: usize) -> Result<()> {
        self.scratch_bytes = self
            .scratch_bytes
            .checked_add(added)
            .ok_or_else(|| scratch_limit("format09 writer scratch overflow"))?;
        if self.scratch_bytes > MAX_WRITER_SCRATCH {
            return Err(scratch_limit("format09 writer scratch bound exceeded"));
        }
        Ok(())
    }

    fn flush_block<W: Write>(&mut self, output: &mut HashedOutput<W>) -> Result<()> {
        if self.block_raw.is_empty() {
            return Ok(());
        }
        request::check()?;
        let raw_len = self.block_raw.len();
        let bound = zstd::zstd_safe::compress_bound(raw_len);
        self.block_comp.clear();
        self.block_comp.reserve(bound);
        self.zstd
            .compress_to_buffer(&self.block_raw, &mut self.block_comp)?;
        let offset = output.stream_position()? as usize;
        let (stored, stored_raw_len) = if self.block_comp.len() < raw_len {
            (self.block_comp.as_slice(), raw_len)
        } else {
            (self.block_raw.as_slice(), 0)
        };
        write_chunked(output, stored)?;
        self.blocks.push(BlockEntry {
            offset,
            compressed_len: stored.len(),
            raw_len: stored_raw_len,
        });
        self.charge_scratch(BLOCK_ENTRY_BYTES)?;
        self.block_raw.clear();
        if self.block_raw.capacity() > COLD_BLOCK_RAW_TARGET * 2 {
            self.block_raw = Vec::with_capacity(COLD_BLOCK_RAW_TARGET);
        }
        if self.block_comp.capacity() > COLD_BLOCK_RAW_TARGET * 2 {
            self.block_comp = Vec::new();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn push_chunk_and_vector<W: Write>(
        &mut self,
        output: &mut HashedOutput<W>,
        path: &str,
        start: usize,
        end: usize,
        content: &str,
        vector: DocumentVector<'_>,
        hazard: bool,
    ) -> Result<u32> {
        request::check()?;
        if start == 0 || end < start {
            return Err(invalid_data("invalid chunk line range"));
        }
        let start_u32 =
            u32::try_from(start).map_err(|_| invalid_data("chunk start line exceeds u32"))?;
        let end_u32 =
            u32::try_from(end).map_err(|_| invalid_data("chunk end line exceeds u32"))?;
        let content_len = content.len();
        let record_len = 16usize
            .checked_add(content_len)
            .ok_or_else(|| scratch_limit("chunk record length overflow"))?;
        if record_len > MAX_COLD_BLOCK_RAW {
            return Err(scratch_limit("cold chunk exceeds block scratch bound"));
        }
        let vector_bytes = match (self.kind, &vector) {
            (ModelKind::Code, DocumentVector::Code(values)) => {
                if values.iter().any(|v| !v.is_finite()) {
                    return Err(invalid_data("non-finite document vector"));
                }
                CODE_VECTOR_BYTES
            }
            (
                ModelKind::Text,
                DocumentVector::Text {
                    values,
                    inverse_norm,
                },
            ) => {
                if !inverse_norm.is_finite() || *inverse_norm < 0.0 {
                    return Err(invalid_data("invalid inverse norm"));
                }
                if values.iter().any(|v| !v.is_finite()) {
                    return Err(invalid_data("non-finite document vector"));
                }
                TEXT_PAYLOAD_BYTES
            }
            _ => return Err(invalid_data("vector model kind mismatch")),
        };

        let doc_id = u32::try_from(self.doc_lens.len())
            .map_err(|_| scratch_limit("chunk count exceeds u32"))?;
        if !self.block_raw.is_empty() && self.block_raw.len() + record_len > COLD_BLOCK_RAW_TARGET {
            self.flush_block(output)?;
        }

        let path_id = if let Some(&id) = self.path_ids.get(path) {
            id
        } else {
            let id = u32::try_from(self.paths.len())
                .map_err(|_| scratch_limit("path count exceeds u32"))?;
            self.charge_scratch(path.len() * 2 + 64)?;
            self.path_ids.insert(path.to_owned(), id);
            self.paths.push(path.to_owned());
            id
        };

        let block_id = self.blocks.len();
        let offset_in_block = self.block_raw.len();
        self.block_raw.extend_from_slice(&path_id.to_le_bytes());
        self.block_raw.extend_from_slice(&start_u32.to_le_bytes());
        self.block_raw.extend_from_slice(&end_u32.to_le_bytes());
        self.block_raw
            .extend_from_slice(&(content_len as u32).to_le_bytes());
        self.block_raw.extend_from_slice(content.as_bytes());
        if hazard {
            self.hazard_chunks += 1;
        }
        self.chunk_locs.push(ChunkLoc {
            block_id,
            offset_in_block,
            record_len,
            hazard,
        });
        self.charge_scratch(CHUNK_LOC_BYTES + vector_bytes + 4)?;

        match vector {
            DocumentVector::Code(values) => {
                for v in values {
                    self.vectors.extend_from_slice(&v.to_le_bytes());
                }
            }
            DocumentVector::Text {
                values,
                inverse_norm,
            } => {
                for v in values {
                    self.vectors.extend_from_slice(&v.to_le_bytes());
                }
                self.vectors.extend_from_slice(&inverse_norm.to_le_bytes());
            }
        }
        Ok(doc_id)
    }

    fn push_counts<'a>(
        &mut self,
        doc_id: u32,
        words: usize,
        counts: impl Iterator<Item = (&'a str, usize)>,
    ) -> Result<()> {
        let doc_len =
            u32::try_from(words).map_err(|_| scratch_limit("document word count exceeds u32"))?;
        self.doc_lens.push(doc_len);
        let mut added_term_bytes = 0usize;
        for (term, tf) in counts {
            let tf_u32 =
                u32::try_from(tf).map_err(|_| scratch_limit("term frequency exceeds u32"))?;
            let tid = if let Some(&id) = self.term_ids.get(term) {
                id as usize
            } else {
                let id = u32::try_from(self.terms.len())
                    .map_err(|_| scratch_limit("term vocabulary exceeds u32"))?;
                added_term_bytes += term.len() * 2 + size_of::<TermBuilder>() + 32;
                self.term_ids.insert(term.to_owned(), id);
                self.terms.push(TermBuilder {
                    term: term.to_owned(),
                    last_doc: 0,
                    df: 0,
                    postings: Vec::new(),
                });
                id as usize
            };
            let tb = &mut self.terms[tid];
            let before = tb.postings.len();
            let delta = if tb.df == 0 {
                doc_id
            } else {
                doc_id - tb.last_doc - 1
            };
            tb.last_doc = doc_id;
            tb.df += 1;
            write_varint(&mut tb.postings, delta);
            write_varint(&mut tb.postings, tf_u32);
            added_term_bytes += tb.postings.len() - before;
        }
        self.charge_scratch(added_term_bytes)?;
        self.total_length = self
            .total_length
            .checked_add(words)
            .ok_or("corpus length overflow")?;
        Ok(())
    }

    pub(super) fn append<W: Write>(
        &mut self,
        output: &mut HashedOutput<W>,
        chunk: &Chunk,
        vector: DocumentVector<'_>,
    ) -> Result<usize> {
        let hazard = has_unicode_boundary_hazard(&chunk.content);
        let doc_id = self.push_chunk_and_vector(
            output,
            &chunk.path,
            chunk.start,
            chunk.end,
            &chunk.content,
            vector,
            hazard,
        )?;
        let mut scratch = std::mem::take(&mut self.text_scratch);
        let res = with_borrowed_term_counts(&chunk.path, &chunk.content, &mut scratch, |counts, words| {
            self.push_counts(doc_id, words, counts.iter().map(|(&t, &tf)| (t, tf)))?;
            Ok(words)
        });
        self.text_scratch = scratch;
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_code_precounted<'a, W: Write>(
        &mut self,
        output: &mut HashedOutput<W>,
        path: &str,
        start: usize,
        end: usize,
        content: &str,
        vector: &[f16; CODE_EMBEDDING_DIMENSION],
        words: usize,
        counts: impl Iterator<Item = (&'a str, usize)>,
        hazard: bool,
    ) -> Result<()> {
        let doc_id = self.push_chunk_and_vector(
            output,
            path,
            start,
            end,
            content,
            DocumentVector::Code(vector),
            hazard,
        )?;
        self.push_counts(doc_id, words, counts)
    }

    fn exact_total_bytes(&self, pos: u64, pad: usize, meta_len: usize) -> Result<u64> {
        let add = |acc: u64, n: u64| -> Result<u64> {
            acc.checked_add(n)
                .ok_or_else(|| scratch_limit("format09 output size overflow"))
        };
        let mul = |count: usize, stride: usize| -> Result<u64> {
            (count as u64)
                .checked_mul(stride as u64)
                .ok_or_else(|| scratch_limit("format09 output size overflow"))
        };
        let mut total = add(pos, pad as u64)?;
        total = add(total, self.vectors.len() as u64)?;
        total = add(total, mul(self.doc_lens.len(), 4)?)?;
        for tb in &self.terms {
            total = add(total, tb.term.len() as u64)?;
            total = add(total, tb.postings.len() as u64)?;
        }
        total = add(total, mul(self.terms.len(), TERM_ENTRY_BYTES)?)?;
        total = add(total, mul(self.paths.len(), 4)?)?;
        for path in &self.paths {
            total = add(total, path.len() as u64)?;
        }
        total = add(total, mul(self.blocks.len(), BLOCK_ENTRY_BYTES)?)?;
        total = add(total, mul(self.chunk_locs.len(), CHUNK_LOC_BYTES)?)?;
        total = add(total, meta_len as u64)?;
        add(total, 4)
    }

    fn write_body<W: Write + ReserveOutput>(
        &mut self,
        hashed: &mut HashedOutput<W>,
        metadata: &Metadata,
    ) -> Result<[u64; 13]> {
        self.flush_block(hashed)?;
        let (meta_compressed, meta_raw_len, meta_bytes) =
            encode_metadata(metadata, &mut self.zstd)?;
        let pos = hashed.stream_position()?;
        let pad = ((64 - (pos % 64)) % 64) as usize;
        let total_bytes = self.exact_total_bytes(pos, pad, meta_bytes.len())?;
        hashed.inner.reserve_exact(total_bytes)?;
        if pad > 0 {
            hashed.write_all(&[0u8; 64][..pad])?;
        }
        let vectors_offset = hashed.stream_position()?;
        write_chunked(hashed, &self.vectors)?;

        for &len in &self.doc_lens {
            hashed.write_all(&len.to_le_bytes())?;
        }

        let mut order: Vec<usize> = (0..self.terms.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            self.terms[a].term.as_bytes().cmp(self.terms[b].term.as_bytes())
        });

        let mut term_offset = 0u32;
        let mut postings_offset = 0u32;
        let mut dict_entries = Vec::with_capacity(order.len());
        for (i, &tid) in order.iter().enumerate() {
            if i & 0x3fff == 0 {
                request::check()?;
            }
            let tb = &self.terms[tid];
            let term_bytes = tb.term.as_bytes();
            let term_len = u32::try_from(term_bytes.len())?;
            let postings_len = u32::try_from(tb.postings.len())?;
            hashed.write_all(term_bytes)?;
            dict_entries.push((term_offset, term_len, postings_offset, postings_len, tb.df));
            term_offset = term_offset
                .checked_add(term_len)
                .ok_or_else(|| scratch_limit("term blob exceeds 4GiB"))?;
            postings_offset = postings_offset
                .checked_add(postings_len)
                .ok_or_else(|| scratch_limit("postings section exceeds 4GiB"))?;
        }

        let term_dict_offset = hashed.stream_position()?;
        for (i, &(to, tl, po, pl, df)) in dict_entries.iter().enumerate() {
            if i & 0x3fff == 0 {
                request::check()?;
            }
            let mut entry = [0u8; TERM_ENTRY_BYTES];
            entry[0..4].copy_from_slice(&to.to_le_bytes());
            entry[4..8].copy_from_slice(&tl.to_le_bytes());
            entry[8..12].copy_from_slice(&po.to_le_bytes());
            entry[12..16].copy_from_slice(&pl.to_le_bytes());
            entry[16..20].copy_from_slice(&df.to_le_bytes());
            hashed.write_all(&entry)?;
        }

        for (i, &tid) in order.iter().enumerate() {
            if i & 0x3fff == 0 {
                request::check()?;
            }
            hashed.write_all(&self.terms[tid].postings)?;
        }

        let path_table_offset = hashed.stream_position()?;
        let mut path_end = 0u32;
        for path in &self.paths {
            path_end = path_end
                .checked_add(u32::try_from(path.len())?)
                .ok_or_else(|| scratch_limit("path table exceeds 4GiB"))?;
            hashed.write_all(&path_end.to_le_bytes())?;
        }
        for path in &self.paths {
            hashed.write_all(path.as_bytes())?;
        }

        let block_table_offset = hashed.stream_position()?;
        for block in &self.blocks {
            let mut entry = [0u8; BLOCK_ENTRY_BYTES];
            entry[0..8].copy_from_slice(&(block.offset as u64).to_le_bytes());
            entry[8..12].copy_from_slice(&(block.compressed_len as u32).to_le_bytes());
            entry[12..16].copy_from_slice(&(block.raw_len as u32).to_le_bytes());
            hashed.write_all(&entry)?;
        }

        for loc in &self.chunk_locs {
            let mut entry = [0u8; CHUNK_LOC_BYTES];
            let len_flags =
                (loc.record_len as u32) | if loc.hazard { CHUNK_FLAG_HAZARD } else { 0 };
            entry[0..4].copy_from_slice(&(loc.block_id as u32).to_le_bytes());
            entry[4..8].copy_from_slice(&(loc.offset_in_block as u32).to_le_bytes());
            entry[8..12].copy_from_slice(&len_flags.to_le_bytes());
            hashed.write_all(&entry)?;
        }

        write_chunked(hashed, &meta_bytes)?;
        hashed.flush_buffer()?;
        let payload_end = hashed.stream_position()?;
        debug_assert_eq!(payload_end + 4, total_bytes);

        let flags = u64::from(model_tag(self.kind))
            | (u64::from(metadata.prose_only) << 8)
            | (u64::from(meta_compressed) << 9);
        Ok([
            flags,
            self.doc_lens.len() as u64,
            self.total_length as u64,
            self.terms.len() as u64,
            self.blocks.len() as u64,
            vectors_offset,
            term_dict_offset,
            path_table_offset,
            block_table_offset,
            payload_end,
            meta_raw_len as u64,
            self.paths.len() as u64,
            self.hazard_chunks as u64,
        ])
    }

    pub(super) fn finish(
        mut self,
        mut hashed: HashedOutput<BudgetFile>,
        metadata: &Metadata,
        expected_chunks: usize,
    ) -> Result<()> {
        if self.doc_lens.len() != expected_chunks {
            let err: crate::Error = "incomplete index transaction".into();
            hashed.inner.failure(&err);
            return Err(err);
        }
        let fields = match self.write_body(&mut hashed, metadata) {
            Ok(fields) => fields,
            Err(error) => {
                hashed.inner.failure(&error);
                return Err(error);
            }
        };
        let (mut output, body_crc, end) = (hashed.inner, hashed.crc, hashed.position);
        let result = (|| -> Result<()> {
            if output.stream_position()? != end {
                return Err("truncated index transaction".into());
            }
            let mut header = [0u8; SCOPE_HEADER_BYTES];
            header[..8].copy_from_slice(MAGIC09);
            for (slot, value) in header[8..112].chunks_exact_mut(8).zip(fields) {
                slot.copy_from_slice(&value.to_le_bytes());
            }
            output.seek(SeekFrom::Start(0))?;
            output.write_all(&header)?;
            let mut crc = crc32fast::Hasher::new();
            crc.update(&header);
            crc.combine(&body_crc);
            output.seek(SeekFrom::Start(end))?;
            output.write_all(&crc.finalize().to_le_bytes())?;
            output.truncate(end + 4)?;
            Ok(())
        })();
        if let Err(error) = result {
            output.failure(&error);
            return Err(error);
        }
        output.publish()
    }
}

fn write_chunked<W: Write>(output: &mut HashedOutput<W>, bytes: &[u8]) -> Result<()> {
    for chunk in bytes.chunks(WRITE_POLL_BYTES) {
        request::check()?;
        output.write_all(chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_in_memory(
        kind: ModelKind,
        chunks: &[Chunk],
        code_vecs: &[[f16; CODE_EMBEDDING_DIMENSION]],
        text_vecs: &[([f16; TEXT_EMBEDDING_DIMENSION], f32)],
    ) -> Result<Vec<u8>> {
        let mut backing = Cursor::new(vec![0u8; SCOPE_HEADER_BYTES]);
        backing.seek(SeekFrom::Start(SCOPE_HEADER_BYTES as u64))?;
        let mut hashed = HashedOutput::new(backing, SCOPE_HEADER_BYTES as u64);
        let mut writer = Writer09::new(kind)?;
        for (i, chunk) in chunks.iter().enumerate() {
            match kind {
                ModelKind::Code => {
                    writer.append(&mut hashed, chunk, DocumentVector::Code(&code_vecs[i]))?;
                }
                ModelKind::Text => {
                    let (ref v, inv) = text_vecs[i];
                    writer.append(
                        &mut hashed,
                        chunk,
                        DocumentVector::Text {
                            values: v,
                            inverse_norm: inv,
                        },
                    )?;
                }
            }
        }
        let metadata = Metadata {
            source_snapshot: SourceSnapshot {
                scope: b"/tmp/test-scope".to_vec(),
                files: vec![SourceFileDigest {
                    path: b"src/a.rs".to_vec(),
                    digest: [0x22; 32],
                }],
            },
            artifact: serde_json::json!({"contract": "test"}),
            kind: model_tag(kind),
            prose_only: kind == ModelKind::Text,
        };
        let fields = writer.write_body(&mut hashed, &metadata)?;
        let (mut backing, body_crc, end) = (hashed.inner, hashed.crc, hashed.position);
        let mut header = [0u8; SCOPE_HEADER_BYTES];
        header[..8].copy_from_slice(MAGIC09);
        for (slot, value) in header[8..112].chunks_exact_mut(8).zip(fields) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
        backing.seek(SeekFrom::Start(0))?;
        backing.write_all(&header)?;
        let mut crc = crc32fast::Hasher::new();
        crc.update(&header);
        crc.combine(&body_crc);
        backing.seek(SeekFrom::Start(end))?;
        backing.write_all(&crc.finalize().to_le_bytes())?;
        Ok(backing.into_inner())
    }

    #[test]
    fn varint_roundtrip_and_overflow_bounds() -> Result<()> {
        for value in [0u32, 1, 127, 128, 16_383, 16_384, (1 << 28) - 1, 1 << 28, u32::MAX] {
            let mut buf = Vec::new();
            write_varint(&mut buf, value);
            let mut cursor = 0;
            assert_eq!(read_varint(&buf, &mut cursor)?, value);
            assert_eq!(cursor, buf.len());
        }
        let mut cursor = 0;
        assert!(read_varint(&[0xff, 0xff, 0xff, 0xff, 0x10], &mut cursor).is_err());
        let mut cursor = 0;
        assert!(read_varint(&[0x80, 0x80, 0x80, 0x80, 0x80], &mut cursor).is_err());
        let mut cursor = 0;
        assert!(read_varint(&[0x80], &mut cursor).is_err());
        Ok(())
    }

    #[test]
    fn branchless_f16_finite_check_matches_half_for_all_bit_patterns() {
        for bits in 0u16..=u16::MAX {
            let expected = f16::from_bits(bits).is_finite();
            let fast = (bits & 0x7c00) != 0x7c00;
            assert_eq!(fast, expected, "bits=0x{bits:04x}");
        }
    }

    #[test]
    fn binary_metadata_roundtrip_preserves_raw_bytes_and_artifact() -> Result<()> {
        let mut zstd = zstd::bulk::Compressor::new(1)?;
        let metadata = Metadata {
            source_snapshot: SourceSnapshot {
                scope: b"/tmp/scope-\xff-raw".to_vec(),
                files: vec![
                    SourceFileDigest {
                        path: b"src/a.rs".to_vec(),
                        digest: [0x11; 32],
                    },
                    SourceFileDigest {
                        path: b"src/non-utf8-\xfe.py".to_vec(),
                        digest: [0xab; 32],
                    },
                ],
            },
            artifact: serde_json::json!({"contract": "v3", "n": 42}),
            kind: 3,
            prose_only: false,
        };
        let (compressed, raw_len, stored) = encode_metadata(&metadata, &mut zstd)?;
        let decoded = decode_metadata(&stored, raw_len, compressed, 3, false)?;
        assert!(decoded.source_snapshot == metadata.source_snapshot);
        assert_eq!(decoded.artifact, metadata.artifact);
        assert_eq!(decoded.kind, metadata.kind);
        assert_eq!(decoded.prose_only, metadata.prose_only);
        Ok(())
    }

    #[test]
    fn format09_bm25_vectors_blocks_and_text_model_roundtrip_bit_exact() -> Result<()> {
        let mut chunks = Vec::new();
        let pad = "alpha beta gamma delta epsilon ".repeat(350);
        chunks.push(Chunk::new("src/empty.txt".into(), 1, 1, "the and of".into()));
        chunks.push(Chunk::new(
            "src/sheet.java".into(),
            10,
            25,
            "public void setActiveCell(CellAddress a) { getActiveCell(); }".into(),
        ));
        for i in 0..30 {
            chunks.push(Chunk::new(
                format!("src/block_{}.rs", i % 5),
                1 + i * 10,
                10 + i * 10,
                format!("fn item_{i}() {{ /* {pad} */ setActiveCell(); }}"),
            ));
        }
        let code_vecs: Vec<[f16; CODE_EMBEDDING_DIMENSION]> = (0..chunks.len())
            .map(|i| [f16::from_f32((i as f32 + 1.0) * 0.01); CODE_EMBEDDING_DIMENSION])
            .collect();
        let data = build_in_memory(ModelKind::Code, &chunks, &code_vecs, &[])?;
        let query = "setActiveCell alpha gamma nonexistent";
        let mut words = lexical::lexical_terms(query);
        words.sort();
        words.dedup();
        let parsed = Format09::parse_header(&data, &words)?;
        assert!(parsed.format.block_count >= 5, "expected multiple 64KiB blocks");
        let crc_actual = crc32fast::hash(&data[..parsed.format.payload_end]);
        let crc_stored = u32::from_le_bytes(data[parsed.format.payload_end..].try_into()?);
        assert_eq!(crc_actual, crc_stored);
        parsed
            .format
            .validate_structure(&data, parsed.count, parsed.total_length)?;

        let avg = (parsed.total_length as f64 / parsed.count.max(1) as f64).max(1.0);
        let mut scores = vec![-0.0; parsed.count];
        parsed
            .format
            .score_lexical(&data, parsed.count, avg, &mut scores)?;

        // Compute exact reference BM25 matching corpus.rs & Format08.
        let mut df = vec![0usize; words.len()];
        for c in &chunks {
            for (wi, w) in words.iter().enumerate() {
                if c.counts.contains_key(w) {
                    df[wi] += 1;
                }
            }
        }
        let idf: Vec<f64> = df
            .iter()
            .map(|&d| lexical::inverse_document_frequency(chunks.len(), d))
            .collect();
        for (id, c) in chunks.iter().enumerate() {
            let doc_len: usize = c.counts.values().sum();
            let expected: f64 = words
                .iter()
                .enumerate()
                .filter_map(|(wi, w)| {
                    c.counts
                        .get(w)
                        .map(|&tf| lexical::bm25_term_score(idf[wi], tf, doc_len, avg))
                })
                .sum();
            assert_eq!(scores[id].to_bits(), expected.to_bits(), "doc {id}");
            assert_eq!(parsed.format.code_vector(&data, id)?, code_vecs[id]);
        }
        // Verify zero-hit doc keeps -0.0.
        assert_eq!(scores[0].to_bits(), (-0.0f64).to_bits());

        // Verify LRU BlockCache reads all chunks accurately across evictions.
        let mut cache = BlockCache::new();
        for id in (0..chunks.len()).rev().chain(0..chunks.len()) {
            let (restored, _) = parsed.format.read_chunk(&data, id, &mut cache)?;
            assert_eq!(
                (&restored.path, restored.start, restored.end, &restored.content),
                (&chunks[id].path, chunks[id].start, chunks[id].end, &chunks[id].content)
            );
        }

        // Verify Text (Bekko) model vectors + inverse_norm roundtrip.
        let text_vecs: Vec<([f16; TEXT_EMBEDDING_DIMENSION], f32)> = (0..4)
            .map(|i| {
                (
                    [f16::from_f32((i as f32 + 1.0) * 0.05); TEXT_EMBEDDING_DIMENSION],
                    1.25 + i as f32 * 0.5,
                )
            })
            .collect();
        let text_data = build_in_memory(ModelKind::Text, &chunks[..4], &[], &text_vecs)?;
        let text_parsed = Format09::parse_header(&text_data, &words)?;
        text_parsed
            .format
            .validate_structure(&text_data, text_parsed.count, text_parsed.total_length)?;
        for (id, &(expected_v, expected_inv)) in text_vecs.iter().enumerate() {
            let (v, inv) = text_parsed.format.text_vector(&text_data, id)?;
            assert_eq!(v, expected_v);
            assert_eq!(inv.to_bits(), expected_inv.to_bits());
        }
        Ok(())
    }

    #[test]
    fn adversarial_exact_identifier_prefilter_has_zero_false_negatives_or_positives() -> Result<()> {
        let chunks = vec![
            Chunk::new("a.rs".into(), 1, 1, "fn a_a() { is_the(); }".into()),
            Chunk::new("b.rs".into(), 1, 1, "a_a_a is_the_other".into()),
            Chunk::new("c.java".into(), 1, 1, "sheet.setActiveCell(addr);".into()),
            Chunk::new("d.java".into(), 1, 1, "sheet.getActiveCell();".into()),
            Chunk::new("e.java".into(), 1, 1, "presetActiveCell getActiveCellEx".into()),
            Chunk::new("f.py".into(), 1, 1, "def café_1(): return v2 + x1$y + _init".into()),
            Chunk::new("g.py".into(), 1, 1, "foo_bar_baz foo_bar".into()),
            Chunk::new("h.py".into(), 1, 1, "foo_bar_baz".into()),
            Chunk::new("i.py".into(), 1, 1, "꟒Blueprint".into()),
            Chunk::new("j.py".into(), 1, 1, "—Blueprint— （Blueprint）".into()),
            Chunk::new("k.py".into(), 1, 1, "日本語 Blueprint\u{0301}".into()),
            Chunk::new("l.py".into(), 1, 1, "日本語 Blueprint!".into()),
            Chunk::new("m.py".into(), 1, 1, "the and of".into()),
        ];
        let vecs = vec![[f16::ZERO; CODE_EMBEDDING_DIMENSION]; chunks.len()];
        let data = build_in_memory(ModelKind::Code, &chunks, &vecs, &[])?;
        let parsed = Format09::parse_header(&data, &[])?;
        parsed
            .format
            .validate_structure(&data, parsed.count, parsed.total_length)?;
        assert_eq!(parsed.format.hazard_chunks, 1, "expected U+A7D2 chunk flagged");

        let queries = [
            "a_a",
            "is_the",
            "Where do Sheet.setActiveCell() and getActiveCell() delegate?",
            "café_1",
            "café_1 and getActiveCell",
            "v2",
            "x1$y",
            "_init",
            "foo_bar",
            "foo_bar_baz",
            "foo_bar and foo_bar_baz",
            "Blueprint",
            "nonexistent_symbol_99",
        ];
        for query in queries {
            let matcher = lexical::exact_identifier_pattern(query)?.expect("identifier query");
            let got = parsed.format.exact_matches(
                &data,
                parsed.count,
                &matcher,
                &LaneBudget::new(4, 0),
            )?;
            let expected: HashSet<usize> = chunks
                .iter()
                .enumerate()
                .filter_map(|(id, c)| matcher.is_match(&c.content).then_some(id))
                .collect();
            assert_eq!(got, expected, "mismatch for query {query:?}");
        }
        Ok(())
    }

    #[test]
    fn format09_corruption_surfaces_corrupt_record_or_open_error() -> Result<()> {
        let chunks = vec![
            Chunk::new("a.rs".into(), 1, 2, "alpha beta setActiveCell()".into()),
            Chunk::new("b.rs".into(), 1, 2, "gamma delta".into()),
        ];
        let vecs = vec![[f16::from_f32(0.5); CODE_EMBEDDING_DIMENSION]; chunks.len()];
        let data = build_in_memory(ModelKind::Code, &chunks, &vecs, &[])?;
        let parsed = Format09::parse_header(&data, &["alpha".to_owned()])?;

        // 1. Corrupt vector element with +inf -> CorruptRecord("non-finite cached vector")
        let mut bad_vec = data.clone();
        let off = parsed.format.vectors_offset + CODE_VECTOR_BYTES;
        bad_vec[off..off + 2].copy_from_slice(&0x7c00u16.to_le_bytes());
        let err = parsed.format.code_vector(&bad_vec, 1).unwrap_err();
        assert!(err.is::<CorruptRecord>(), "got {err}");
        assert!(err.to_string().contains("non-finite cached vector"), "got {err}");

        // 2. Corrupt doc_lens so sum != total_length -> validate_structure rejects
        let mut bad_len = data.clone();
        let dl_off = parsed.format.doc_lens_offset;
        bad_len[dl_off..dl_off + 4].copy_from_slice(&999u32.to_le_bytes());
        assert!(
            parsed
                .format
                .validate_structure(&bad_len, parsed.count, parsed.total_length)
                .is_err()
        );

        // 3. Corrupt compressed cold block payload -> CorruptRecord
        let mut bad_blk = data.clone();
        bad_blk[SCOPE_HEADER_BYTES] ^= 0xff;
        bad_blk[SCOPE_HEADER_BYTES + 1] ^= 0xff;
        let mut cache = BlockCache::new();
        let err = parsed
            .format
            .read_chunk(&bad_blk, 0, &mut cache)
            .err()
            .expect("corrupt cold block");
        assert!(err.is::<CorruptRecord>(), "got {err}");

        // 4. Corrupt reserved header byte -> parse_header rejects
        let mut bad_hdr = data.clone();
        bad_hdr[120] = 1;
        assert!(Format09::parse_header(&bad_hdr, &[]).is_err());

        Ok(())
    }

    struct RecordingReserveCursor {
        inner: Cursor<Vec<u8>>,
        reserved: Vec<u64>,
    }

    impl Write for RecordingReserveCursor {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl ReserveOutput for RecordingReserveCursor {
        fn reserve_exact(&mut self, total_bytes: u64) -> io::Result<()> {
            self.reserved.push(total_bytes);
            Ok(())
        }
    }

    #[test]
    fn write_body_prereserves_exact_final_file_size_once() -> Result<()> {
        let chunks = vec![
            Chunk::new("src/a.rs".into(), 1, 5, "fn alpha_beta() { gamma(); }".into()),
            Chunk::new("src/b.rs".into(), 6, 12, "fn gamma_delta() { alpha(); }".into()),
        ];
        let code_vecs = vec![[f16::from_f32(0.25); CODE_EMBEDDING_DIMENSION]; chunks.len()];
        let text_vecs = vec![([f16::from_f32(0.5); TEXT_EMBEDDING_DIMENSION], 1.5); chunks.len()];

        for (kind, count) in [
            (ModelKind::Code, 0usize),
            (ModelKind::Code, chunks.len()),
            (ModelKind::Text, chunks.len()),
        ] {
            let mut backing = RecordingReserveCursor {
                inner: Cursor::new(vec![0u8; SCOPE_HEADER_BYTES]),
                reserved: Vec::new(),
            };
            backing.inner.seek(SeekFrom::Start(SCOPE_HEADER_BYTES as u64))?;
            let mut hashed = HashedOutput::new(backing, SCOPE_HEADER_BYTES as u64);
            let mut writer = Writer09::new(kind)?;
            for i in 0..count {
                match kind {
                    ModelKind::Code => {
                        writer.append(&mut hashed, &chunks[i], DocumentVector::Code(&code_vecs[i]))?;
                    }
                    ModelKind::Text => {
                        let (ref v, inv) = text_vecs[i];
                        writer.append(
                            &mut hashed,
                            &chunks[i],
                            DocumentVector::Text {
                                values: v,
                                inverse_norm: inv,
                            },
                        )?;
                    }
                }
            }
            let metadata = Metadata {
                source_snapshot: SourceSnapshot {
                    scope: b"/tmp/exact-reserve".to_vec(),
                    files: vec![SourceFileDigest {
                        path: b"src/a.rs".to_vec(),
                        digest: [0x33; 32],
                    }],
                },
                artifact: serde_json::json!({"contract": "test"}),
                kind: model_tag(kind),
                prose_only: kind == ModelKind::Text,
            };
            let fields = writer.write_body(&mut hashed, &metadata)?;
            let expected_final = fields[9] + 4;
            assert_eq!(hashed.inner.reserved, vec![expected_final]);
            assert_eq!(hashed.position + 4, expected_final);
        }
        Ok(())
    }
}
