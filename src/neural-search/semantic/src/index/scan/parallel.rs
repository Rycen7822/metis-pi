//! Bounded ordered batches for fused Blink warm scans. Persistent scoped workers
//! only decode and score; the caller commits rows, work and page release in order.
use super::{
    CorruptRecord, CountsScratch, Decoder, DocumentVector, ExactIdentifierMatcher, PackedRecord,
    QueryTerms, Result, ScopeIndex, ScopeScan, pages, score_fused_one,
};
use crate::{index::validation::workers, request};
use std::{
    mem::size_of,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, Scope, ScopedJoinHandle},
};

const MIN_RECORDS: usize = 2048;
const MIN_ROWS: usize = 64;
const MAX_BATCH_ROWS: usize = 512;
type Slot = Option<Result<(f64, bool)>>;

fn lane_count(count: usize, per_lane: usize, lane: usize) -> usize {
    count.saturating_sub(lane * per_lane).min(per_lane)
}

#[derive(Default)]
struct LaneBuf {
    cells: Vec<usize>,
    points: Vec<Slot>,
}
impl LaneBuf {
    fn prepare(&mut self, count: usize, width: usize) {
        self.cells.clear();
        self.cells.resize(count * width, 0);
        self.points.clear();
        self.points.resize_with(count, || None);
    }
    fn trim(&mut self, max_rows: usize, width: usize) {
        if self.points.capacity() > max_rows {
            self.points = Vec::with_capacity(max_rows);
        }
        if self.cells.capacity() > max_rows * width {
            self.cells = Vec::with_capacity(max_rows * width);
        }
    }
}

struct Worker<'scope> {
    jobs: Option<SyncSender<(usize, usize, LaneBuf)>>,
    done: Receiver<Result<LaneBuf>>,
    buf: Option<LaneBuf>,
    handle: Option<ScopedJoinHandle<'scope, ()>>,
}

struct Batch<'a, F> {
    index: &'a ScopeIndex,
    query: &'a QueryTerms<'a>,
    width: usize,
    exact: Option<&'a ExactIdentifierMatcher>,
    score: &'a F,
}
impl<F: Fn(DocumentVector<'_>) -> Result<f64> + Sync> Batch<'_, F> {
    fn part(
        &self,
        start: usize,
        rows: &mut [usize],
        points: &mut [Slot],
        decoder: &mut Decoder,
        scratch: &mut CountsScratch,
    ) {
        for (n, (row, point)) in rows.chunks_exact_mut(self.width).zip(points).enumerate() {
            let result = (|| {
                request::check()?;
                let range = self.index.record_range(start + n)?;
                let (record, length) = PackedRecord::open_for_query(
                    &self.index.map[range],
                    decoder,
                    scratch,
                    self.index.model,
                    self.exact,
                    self.query,
                    &mut row[1..],
                )
                .map_err(CorruptRecord::wrap)?;
                row[0] = length;
                Ok((record.with_vector(self.score)?, record.exact_match))
            })();
            let failed = result.is_err();
            *point = Some(result);
            if failed {
                break;
            }
        }
    }
}

struct Pool<'scope, 'env, F> {
    scope: &'scope Scope<'scope, 'env>,
    batch: &'env Batch<'env, F>,
    context: Option<Arc<request::Context>>,
    width: usize,
    max_rows: usize,
    local: LaneBuf,
    workers: Vec<Worker<'scope>>,
}
impl<'scope, 'env, F: Fn(DocumentVector<'_>) -> Result<f64> + Sync> Pool<'scope, 'env, F> {
    fn ensure_workers(&mut self, needed: usize) -> Result<()> {
        while self.workers.len() < needed {
            let (batch, width, context) = (self.batch, self.width, self.context.clone());
            let (jobs_tx, jobs_rx) = mpsc::sync_channel::<(usize, usize, LaneBuf)>(1);
            let (done_tx, done_rx) = mpsc::sync_channel::<Result<LaneBuf>>(1);
            let handle = thread::Builder::new()
                .name("semantic-scan".into())
                .spawn_scoped(self.scope, move || {
                    let run = || {
                        let mut decoder = None;
                        let mut scratch = CountsScratch::new();
                        for (start, count, mut buf) in jobs_rx {
                            let res = (|| {
                                let dec = match &mut decoder {
                                    Some(d) => d,
                                    None => decoder.insert(Decoder::new()?),
                                };
                                buf.prepare(count, width);
                                batch.part(
                                    start,
                                    &mut buf.cells,
                                    &mut buf.points,
                                    dec,
                                    &mut scratch,
                                );
                                Ok(buf)
                            })();
                            let failed = res.is_err();
                            if done_tx.send(res).is_err() || failed {
                                break;
                            }
                        }
                    };
                    match context {
                        Some(ctx) => request::enter(ctx, run),
                        None => run(),
                    }
                })?;
            self.workers.push(Worker {
                jobs: Some(jobs_tx),
                done: done_rx,
                buf: Some(LaneBuf::default()),
                handle: Some(handle),
            });
        }
        Ok(())
    }

    fn run_batch(
        &mut self,
        start: usize,
        count: usize,
        lanes: usize,
        decoder: &mut Decoder,
        scratch: &mut CountsScratch,
    ) -> Result<usize> {
        let per_lane = count.div_ceil(lanes);
        let needed = count.div_ceil(per_lane).saturating_sub(1);
        self.ensure_workers(needed)?;
        let total_rows = self
            .local
            .points
            .capacity()
            .max(lane_count(count, per_lane, 0))
            + self
                .workers
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    w.buf
                        .as_ref()
                        .map_or(0, |b| b.points.capacity())
                        .max(lane_count(count, per_lane, i + 1))
                })
                .sum::<usize>();
        if total_rows > self.max_rows {
            self.local.trim(lane_count(count, per_lane, 0), self.width);
            for (i, w) in self.workers.iter_mut().enumerate() {
                if let Some(buf) = &mut w.buf {
                    buf.trim(lane_count(count, per_lane, i + 1), self.width);
                }
            }
        }
        let mut dispatched = 0usize;
        let mut error: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        for (i, w) in self.workers[..needed].iter_mut().enumerate() {
            let job = (
                start + (i + 1) * per_lane,
                lane_count(count, per_lane, i + 1),
                w.buf.take().unwrap_or_default(),
            );
            if w.jobs.as_ref().expect("live scan worker").send(job).is_ok() {
                dispatched += 1;
            } else {
                error = Some(match w.done.try_recv() {
                    Ok(Err(err)) => err,
                    _ => "semantic scan worker stopped".into(),
                });
                break;
            }
        }
        self.local
            .prepare(lane_count(count, per_lane, 0), self.width);
        self.batch.part(
            start,
            &mut self.local.cells,
            &mut self.local.points,
            decoder,
            scratch,
        );
        for w in &mut self.workers[..dispatched] {
            match w.done.recv() {
                Ok(Ok(buf)) => w.buf = Some(buf),
                Ok(Err(err)) if error.is_none() => error = Some(err),
                Err(_) if error.is_none() => error = Some("semantic scan worker stopped".into()),
                _ => {}
            }
        }
        if let Some(err) = error {
            return Err(err);
        }
        Ok(needed)
    }
}
impl<F> Pool<'_, '_, F> {
    fn shutdown(&mut self) -> Result<()> {
        for w in &mut self.workers {
            w.jobs.take();
        }
        let mut res: Result<()> = Ok(());
        for w in &mut self.workers {
            if let Some(h) = w.handle.take()
                && h.join().is_err()
            {
                res = res.and(Err("semantic scan worker panicked".into()));
            }
        }
        res
    }
}
impl<F> Drop for Pool<'_, '_, F> {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl ScopeScan<'_> {
    pub(crate) fn code_scores(
        &mut self,
        score: impl Fn(DocumentVector<'_>) -> Result<f64> + Sync,
        mut accepted: impl FnMut(),
    ) -> Result<Vec<f64>> {
        let mut scores = Vec::with_capacity(self.remaining());
        let limit = request::computing_threads();
        let staged = self
            .index
            .fused_terms
            .as_ref()
            .and_then(|(words, scratch)| {
                let width = words.len() + 1;
                let per_row = width
                    .checked_mul(size_of::<usize>())?
                    .checked_add(size_of::<Slot>())?;
                let rows = (scratch.spare_bytes / per_row).min(MAX_BATCH_ROWS);
                (self.remaining() >= MIN_RECORDS && limit > 1 && rows >= MIN_ROWS)
                    .then_some((width, rows))
            });
        let Some((width, rows)) = staged else {
            while self.remaining() != 0 {
                request::check()?;
                scores.push(self.next_vector(&score)?);
                accepted();
            }
            return Ok(scores);
        };
        self.batches = 0;
        let index = self.index;
        let query = self
            .query_terms
            .as_ref()
            .expect("fused scan owns query terms");
        let exact_pattern = self.exact_pattern.as_ref();
        let batch = Batch {
            index,
            query,
            width,
            exact: exact_pattern,
            score: &score,
        };
        let (
            decoder,
            counts_scratch,
            statistics,
            query_tfs,
            exact_set,
            released,
            next_id,
            workers_used,
            batches,
        ) = (
            &mut self.decoder,
            &mut self.counts_scratch,
            self.statistics
                .as_mut()
                .expect("fused scan owns statistics"),
            &mut self.query_tfs,
            &mut self.exact,
            &mut self.released,
            &mut self.next_id,
            &mut self.workers,
            &mut self.batches,
        );
        thread::scope(|scope| {
            let mut pool = Pool {
                scope,
                batch: &batch,
                context: request::current(),
                width,
                max_rows: rows,
                local: LaneBuf::default(),
                workers: Vec::with_capacity(limit.saturating_sub(1)),
            };
            let run = (|| -> Result<()> {
                while *next_id < index.count {
                    request::check()?;
                    let start = *next_id;
                    let stop = start + rows.min(index.count - start);
                    // Lookahead is only for admission; read in order on failure.
                    let admitted = index
                        .batch_end(start, stop)
                        .ok()
                        .map(|(end, bytes)| (end, workers(end - start, bytes, limit)));
                    *batches += usize::from(admitted.is_some());
                    let end = admitted.map_or(index.count, |(end, _)| end);
                    let Some((_, lanes)) = admitted.filter(|&(_, lanes)| lanes > 1) else {
                        for id in start..end {
                            request::check()?;
                            let value = score_fused_one(
                                index,
                                id,
                                decoder,
                                counts_scratch,
                                exact_pattern,
                                query,
                                query_tfs,
                                statistics,
                                exact_set,
                                released,
                                &score,
                            )?;
                            scores.push(value);
                            *next_id += 1;
                            accepted();
                        }
                        continue;
                    };
                    *workers_used = (*workers_used).max(lanes);
                    let used =
                        pool.run_batch(start, end - start, lanes, decoder, counts_scratch)?;
                    for lane in 0..=used {
                        let buf = if lane == 0 {
                            &mut pool.local
                        } else {
                            pool.workers[lane - 1].buf.as_mut().expect("completed lane")
                        };
                        for (row, point) in buf.cells.chunks_exact(width).zip(buf.points.drain(..))
                        {
                            request::check()?;
                            statistics
                                .push(row[0], row[1..].iter().copied())
                                .map_err(CorruptRecord::wrap)?;
                            let (value, exact) =
                                point.ok_or("incomplete semantic scan batch")??;
                            if exact {
                                exact_set.insert(*next_id);
                            }
                            scores.push(value);
                            *next_id += 1;
                            accepted();
                        }
                    }
                    pages::consumed(&index.map, released, index.record_range(end - 1)?.end)?;
                }
                Ok(())
            })();
            let joined = pool.shutdown();
            run.and(joined).map(|()| scores)
        })
    }
}
