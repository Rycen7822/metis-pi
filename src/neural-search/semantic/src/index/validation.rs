//! Layout validation and bounded metadata/DF fallback for legacy or wide scopes.
use super::{
    CorruptRecord, SCOPE_HEADER_BYTES, ScopeIndex,
    codec::Decoder,
    pages,
    record::{self, CountsScratch},
};
use crate::{Result, request, source::snapshot::LaneBudget};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, Scope, ScopedJoinHandle},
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

struct BatchWork {
    next: AtomicUsize,
    end: usize,
    stop: AtomicBool,
}

struct ValidationWorker<'scope> {
    jobs: Option<SyncSender<Arc<BatchWork>>>,
    done: Receiver<Result<()>>,
    handle: Option<ScopedJoinHandle<'scope, Result<Summary>>>,
}

fn keep_higher_error(
    slot: &mut Option<Box<dyn std::error::Error + Send + Sync>>,
    next: Box<dyn std::error::Error + Send + Sync>,
) {
    if slot.as_ref().is_none_or(|old| old.is::<CorruptRecord>()) {
        *slot = Some(next);
    }
}

struct ValidationPool<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    index: &'env ScopeIndex,
    keys: &'env [&'env str],
    context: Option<Arc<request::Context>>,
    workers: Vec<ValidationWorker<'scope>>,
}

impl<'scope, 'env> ValidationPool<'scope, 'env> {
    fn ensure_workers(&mut self, needed: usize) -> Result<()> {
        while self.workers.len() < needed {
            let (index, keys, context) = (self.index, self.keys, self.context.clone());
            let (jobs_tx, jobs_rx) = mpsc::sync_channel::<Arc<BatchWork>>(1);
            let (done_tx, done_rx) = mpsc::sync_channel::<Result<()>>(1);
            let handle = thread::Builder::new()
                .name("semantic-metadata".into())
                .spawn_scoped(self.scope, move || {
                    let run = || -> Result<Summary> {
                        let mut decoder = None;
                        let mut scratch = CountsScratch::new();
                        let mut summary = Summary {
                            length: 0,
                            df: vec![0; keys.len()],
                        };
                        for work in jobs_rx {
                            let res = (|| -> Result<()> {
                                let dec = match &mut decoder {
                                    Some(d) => d,
                                    None => decoder.insert(Decoder::new()?),
                                };
                                index.validation_part(
                                    keys,
                                    &work,
                                    dec,
                                    &mut scratch,
                                    &mut summary,
                                )
                            })();
                            let failed = res.is_err();
                            if failed {
                                work.stop.store(true, Ordering::Release);
                            }
                            if done_tx.send(res).is_err() || failed {
                                break;
                            }
                        }
                        Ok(summary)
                    };
                    match context {
                        Some(ctx) => request::enter(ctx, run),
                        None => run(),
                    }
                })?;
            self.workers.push(ValidationWorker {
                jobs: Some(jobs_tx),
                done: done_rx,
                handle: Some(handle),
            });
        }
        Ok(())
    }

    fn run_batch(
        &mut self,
        start: usize,
        end: usize,
        lanes: usize,
        decoder: &mut Decoder,
        scratch: &mut CountsScratch,
        local: &mut Summary,
    ) -> Result<()> {
        let needed = lanes.saturating_sub(1);
        let work = Arc::new(BatchWork {
            next: AtomicUsize::new(start),
            end,
            stop: AtomicBool::new(false),
        });
        let mut error: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        if let Err(err) = self.ensure_workers(needed) {
            work.stop.store(true, Ordering::Release);
            return Err(err);
        }
        let mut dispatched = 0usize;
        for worker in &self.workers[..needed] {
            if worker
                .jobs
                .as_ref()
                .expect("live validation worker")
                .send(work.clone())
                .is_ok()
            {
                dispatched += 1;
            } else {
                work.stop.store(true, Ordering::Release);
                let err = match worker.done.try_recv() {
                    Ok(Err(err)) => err,
                    _ => "UNVERIFIED_BACKEND: metadata worker stopped".into(),
                };
                keep_higher_error(&mut error, err);
                break;
            }
        }
        if error.is_none()
            && let Err(err) = self
                .index
                .validation_part(self.keys, &work, decoder, scratch, local)
        {
            work.stop.store(true, Ordering::Release);
            keep_higher_error(&mut error, err);
        }
        for worker in &self.workers[..dispatched] {
            match worker.done.recv() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    work.stop.store(true, Ordering::Release);
                    keep_higher_error(&mut error, err);
                }
                Err(_) => {
                    work.stop.store(true, Ordering::Release);
                    keep_higher_error(
                        &mut error,
                        "UNVERIFIED_BACKEND: metadata worker stopped".into(),
                    );
                }
            }
        }
        match error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn finish(mut self) -> Result<Vec<Summary>> {
        for worker in &mut self.workers {
            worker.jobs.take();
        }
        let mut summaries = Vec::with_capacity(self.workers.len());
        let mut error = None;
        for worker in &mut self.workers {
            if let Some(handle) = worker.handle.take() {
                match handle.join() {
                    Ok(Ok(summary)) => summaries.push(summary),
                    Ok(Err(err)) => keep_higher_error(&mut error, err),
                    Err(_) => keep_higher_error(
                        &mut error,
                        "UNVERIFIED_BACKEND: metadata worker panicked".into(),
                    ),
                }
            }
        }
        match error {
            Some(err) => Err(err),
            None => Ok(summaries),
        }
    }
}

impl Drop for ValidationPool<'_, '_> {
    fn drop(&mut self) {
        for worker in &mut self.workers {
            worker.jobs.take();
        }
        for worker in &mut self.workers {
            if let Some(handle) = worker.handle.take() {
                let _ = handle.join();
            }
        }
    }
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
            if id & 255 == 0 {
                crate::request::check()?;
            }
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
        if boundary != self.legacy().record_table {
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
        work: &BatchWork,
        decoder: &mut Decoder,
        scratch: &mut CountsScratch,
        part: &mut Summary,
    ) -> Result<()> {
        while !work.stop.load(Ordering::Acquire) {
            crate::request::check()?;
            let id = work.next.fetch_add(1, Ordering::Relaxed);
            if id >= work.end {
                break;
            }
            let rec_length =
                self.accumulate_record_df(id, keys, decoder, scratch, &mut part.df)?;
            part.length = part
                .length
                .checked_add(rec_length)
                .ok_or("corpus length overflow")?;
        }
        Ok(())
    }

    pub(super) fn validate_records(
        &mut self,
        query_df: &mut BTreeMap<String, usize>,
        budget: &LaneBudget,
        keep_mapped: bool,
    ) -> Result<usize> {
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
        let mut local = Summary {
            length: 0,
            df: vec![0; keys.len()],
        };
        let mut worker_limit = 0usize;
        let mut batches = 0usize;
        let summaries = {
            let index = &*self;
            thread::scope(|scope| {
                let mut pool = ValidationPool {
                    scope,
                    index,
                    keys: &keys,
                    context: request::current(),
                    workers: Vec::with_capacity(budget.limit().saturating_sub(1)),
                };
                let mut start = 0usize;
                let mut boundary = SCOPE_HEADER_BYTES;
                while start < index.count {
                    request::check()?;
                    let (end, raw_metadata) = index.batch_end(start, index.count)?;
                    let next_boundary = if end == index.count {
                        index.legacy().record_table
                    } else {
                        index.record_range(end)?.start
                    };
                    let count =
                        workers(end - start, raw_metadata, budget.available()).min(df_workers);
                    worker_limit = worker_limit.max(count);
                    batches += 1;
                    if count == 1 {
                        for id in start..end {
                            request::check()?;
                            let rec_length = index.accumulate_record_df(
                                id,
                                &keys,
                                &mut decoder,
                                &mut scratch,
                                &mut local.df,
                            )?;
                            local.length = local
                                .length
                                .checked_add(rec_length)
                                .ok_or("corpus length overflow")?;
                        }
                    } else {
                        pool.run_batch(
                            start,
                            end,
                            count,
                            &mut decoder,
                            &mut scratch,
                            &mut local,
                        )?;
                    }
                    if !keep_mapped {
                        // No decoded record or worker borrows remain; only the owner releases.
                        pages::release(&index.map, boundary, next_boundary)?;
                    }
                    boundary = next_boundary;
                    start = end;
                }
                pool.finish()
            })?
        };
        self.timings.validation_worker_limit =
            self.timings.validation_worker_limit.max(worker_limit);
        self.timings.validation_batches += batches;
        let mut length = local.length;
        let mut totals = local.df;
        for part in summaries {
            length = length
                .checked_add(part.length)
                .ok_or("corpus length overflow")?;
            for (dst, n) in totals.iter_mut().zip(part.df) {
                *dst = dst.checked_add(n).ok_or("DF overflow")?;
            }
        }
        for ((_, dst), n) in query_df.iter_mut().zip(totals) {
            *dst = dst.checked_add(n).ok_or("DF overflow")?;
        }
        Ok(length)
    }
}
