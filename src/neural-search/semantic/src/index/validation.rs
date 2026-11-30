//! Layout validation and bounded metadata/DF fallback for legacy or wide scopes.
use super::{
    CorruptRecord, SCOPE_HEADER_BYTES, ScopeIndex,
    codec::Decoder,
    pages,
    record::{self, CountsScratch},
};
use crate::{Result, request};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

// Includes borrowed key slots and all concurrent integer DF arrays, not N×Q
// postings or retained Chunk values. Wide queries keep the serial path.
const DF_SCRATCH: usize = 1 << 20;
struct Summary {
    length: usize,
    df: Vec<usize>,
}
const MAPPED_BATCH: usize = 8 << 20;
const METADATA_BATCH: usize = 1 << 20;
const BYTES_PER_WORKER: usize = 64 << 10;

pub(super) fn workers(records: usize, bytes: usize, limit: usize) -> usize {
    records.min(bytes / BYTES_PER_WORKER).min(limit).max(1)
}
impl ScopeIndex {
    pub(super) fn batch_end(&self, start: usize, limit: usize) -> Result<(usize, usize)> {
        let mut end = start;
        let mut stored = 0usize;
        let mut metadata = 0usize;
        while end < limit {
            let range = self.record_range(end)?;
            let bytes = range.len();
            if bytes < record::HEADER_BYTES {
                return Err("invalid record boundary table".into());
            }
            let raw = record::decoded_metadata_length(&self.map[range])?;
            let next_stored = stored
                .checked_add(bytes)
                .ok_or("record batch size overflow")?;
            let next_metadata = metadata
                .checked_add(raw)
                .ok_or("metadata batch size overflow")?;
            if end > start && (next_stored > MAPPED_BATCH || next_metadata > METADATA_BATCH) {
                break;
            }
            stored = next_stored;
            metadata = next_metadata;
            end += 1;
        }
        Ok((end, metadata))
    }

    pub(super) fn validate_layout(&self) -> Result<()> {
        let mut boundary = SCOPE_HEADER_BYTES;
        for id in 0..self.count {
            crate::request::check()?;
            let range = self.record_range(id)?;
            if range.start != boundary {
                return Err("invalid record boundary table".into());
            }
            boundary = range.end;
            let bytes = range.len();
            if record::stored_length(&self.map[range])? != bytes {
                return Err("record length disagrees with scope table".into());
            }
        }
        if boundary != self.record_table {
            return Err("non-contiguous records".into());
        }
        Ok(())
    }

    fn accumulate_record_df(
        &self,
        id: usize,
        keys: &[&str],
        decoder: &mut Decoder,
        scratch: &mut CountsScratch,
        df: &mut [usize],
    ) -> Result<usize> {
        let range = self.record_range(id)?;
        let mut rec_length = 0usize;
        record::PackedRecord::open(
            &self.map[range],
            decoder,
            scratch,
            self.model,
            None,
            |record_length, counts| {
                rec_length = record_length;
                if keys.len() <= counts.len() {
                    for (slot, key) in df.iter_mut().zip(keys) {
                        if counts.contains_key(key) {
                            *slot += 1;
                        }
                    }
                } else {
                    for (key, _) in counts.iter() {
                        if let Ok(i) = keys.binary_search(&key) {
                            df[i] += 1;
                        }
                    }
                }
                Ok(())
            },
        )
        .map_err(CorruptRecord::wrap)?;
        Ok(rec_length)
    }

    fn validation_part(
        &self,
        keys: &[&str],
        next: &AtomicUsize,
        end: usize,
        stop: &AtomicBool,
    ) -> Result<Summary> {
        let mut decoder = Decoder::new()?;
        let mut scratch = CountsScratch::new();
        let mut part = Summary {
            length: 0,
            df: vec![0; keys.len()],
        };
        while !stop.load(Ordering::Acquire) {
            crate::request::check()?;
            let id = next.fetch_add(1, Ordering::Relaxed);
            if id >= end {
                break;
            }
            let rec_length =
                self.accumulate_record_df(id, keys, &mut decoder, &mut scratch, &mut part.df)?;
            part.length = part
                .length
                .checked_add(rec_length)
                .ok_or("corpus length overflow")?;
        }
        Ok(part)
    }

    pub(super) fn validate_records(
        &mut self,
        query_df: &mut BTreeMap<String, usize>,
    ) -> Result<usize> {
        let mut length = 0usize;
        let mut start = 0;
        let mut boundary = SCOPE_HEADER_BYTES;
        let mut decoder = Decoder::new()?;
        let mut scratch = CountsScratch::new();
        // Two usize slots per &str key, plus one usize per worker/term.
        let term_bytes = query_df
            .len()
            .checked_mul(std::mem::size_of::<usize>())
            .ok_or("DF size overflow")?;
        let df_workers = if term_bytes == 0 {
            4
        } else {
            (DF_SCRATCH / term_bytes).saturating_sub(2).max(1)
        };
        let keys: Vec<&str> = query_df.keys().map(String::as_str).collect();
        let mut totals = vec![0usize; keys.len()];
        while start < self.count {
            crate::request::check()?;
            let (end, raw_metadata) = self.batch_end(start, self.count)?;
            let next_boundary = if end == self.count {
                self.record_table
            } else {
                self.record_range(end)?.start
            };
            let count =
                workers(end - start, raw_metadata, request::computing_threads()).min(df_workers);
            self.timings.validation_worker_limit = self.timings.validation_worker_limit.max(count);
            self.timings.validation_batches += 1;
            if count == 1 {
                for id in start..end {
                    crate::request::check()?;
                    let rec_length = self.accumulate_record_df(
                        id,
                        &keys,
                        &mut decoder,
                        &mut scratch,
                        &mut totals,
                    )?;
                    length = length
                        .checked_add(rec_length)
                        .ok_or("corpus length overflow")?;
                }
            } else {
                let stop = AtomicBool::new(false);
                let next = AtomicUsize::new(start);
                let context = crate::request::current();
                let run = || {
                    let result = match &context {
                        Some(ctx) => crate::request::enter(ctx.clone(), || {
                            self.validation_part(&keys, &next, end, &stop)
                        }),
                        None => self.validation_part(&keys, &next, end, &stop),
                    };
                    if result.is_err() {
                        stop.store(true, Ordering::Release);
                    }
                    result
                };
                let parts = thread::scope(|scope| {
                    let mut handles = Vec::new();
                    let mut parts = Vec::new();
                    for _ in 1..count {
                        let run = &run;
                        match thread::Builder::new()
                            .name("semantic-metadata".into())
                            .spawn_scoped(scope, run)
                        {
                            Ok(handle) => handles.push(handle),
                            Err(e) => {
                                stop.store(true, Ordering::Release);
                                parts.push(Err(e.into()));
                                break;
                            }
                        }
                    }
                    if parts.is_empty() {
                        parts.push(run());
                    }
                    for handle in handles {
                        parts.push(handle.join().unwrap_or_else(|_| {
                            stop.store(true, Ordering::Release);
                            Err("UNVERIFIED_BACKEND: metadata worker panicked".into())
                        }));
                    }
                    parts
                });
                let mut error: Option<Box<dyn std::error::Error + Send + Sync>> = None;
                for part in parts {
                    match part {
                        Ok(part) => {
                            length = length
                                .checked_add(part.length)
                                .ok_or("corpus length overflow")?;
                            for (dst, n) in totals.iter_mut().zip(part.df) {
                                *dst = dst.checked_add(n).ok_or("DF overflow")?;
                            }
                        }
                        Err(next) => {
                            if error.as_ref().is_none_or(|old| old.is::<CorruptRecord>()) {
                                error = Some(next);
                            }
                        }
                    }
                }
                if let Some(error) = error {
                    return Err(error);
                }
            }
            // No decoded record or worker borrows remain; only the owner releases.
            pages::release(&self.map, boundary, next_boundary)?;
            boundary = next_boundary;
            start = end;
        }
        for ((_, dst), n) in query_df.iter_mut().zip(totals) {
            *dst = dst.checked_add(n).ok_or("DF overflow")?;
        }
        Ok(length)
    }
}
