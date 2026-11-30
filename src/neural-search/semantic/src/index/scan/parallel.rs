//! Bounded ordered batches for fused Blink warm scans. Workers only decode and
//! score; the caller commits rows, work and page release after the join.
use super::{
    CorruptRecord, Decoder, DocumentVector, Record, Regex, Result, ScopeIndex, ScopeScan, pages,
};
use crate::{index::validation::workers, request};
use std::{mem::size_of, thread};

const MIN_RECORDS: usize = 2048;
const MIN_ROWS: usize = 64;
const MAX_BATCH_ROWS: usize = 512;
type Slot = Option<Result<(f64, bool)>>;

struct Batch<'a, F> {
    index: &'a ScopeIndex,
    words: &'a [String],
    exact: Option<&'a Regex>,
    score: &'a F,
}

impl<F> Batch<'_, F>
where
    F: Fn(DocumentVector<'_>) -> Result<f64> + Sync,
{
    fn part(&self, start: usize, rows: &mut [usize], points: &mut [Slot], decoder: &mut Decoder) {
        for (n, (row, point)) in rows
            .chunks_exact_mut(self.words.len() + 1)
            .zip(points)
            .enumerate()
        {
            let result = (|| {
                request::check()?;
                let range = self.index.record_range(start + n)?;
                let record = Record::open_packed(
                    &self.index.map[range],
                    decoder,
                    self.index.model,
                    |length, tf| {
                        row[0] = length;
                        for (slot, word) in row[1..].iter_mut().zip(self.words) {
                            *slot = tf(word);
                        }
                        Ok(())
                    },
                )
                .map_err(CorruptRecord::wrap)?;
                let exact = self
                    .exact
                    .is_some_and(|re| re.is_match(&record.chunk.content));
                Ok((record.with_vector(self.score)?, exact))
            })();
            let failed = result.is_err();
            *point = Some(result);
            if failed {
                break;
            }
        }
    }

    fn run(
        &self,
        start: usize,
        rows: &mut [usize],
        points: &mut [Slot],
        lanes: usize,
        decoder: &mut Decoder,
    ) -> Result<()> {
        let per_lane = points.len().div_ceil(lanes);
        let width = self.words.len() + 1;
        let mut parts = rows
            .chunks_mut(per_lane * width)
            .zip(points.chunks_mut(per_lane));
        let (first_rows, first_points) = parts.next().ok_or("empty semantic scan batch")?;
        let context = request::current();
        thread::scope(|scope| {
            let mut workers = Vec::with_capacity(lanes - 1);
            let spawned = parts.enumerate().try_for_each(|(n, (rows, points))| {
                let context = context.clone();
                let start = start + (n + 1) * per_lane;
                workers.push(
                    thread::Builder::new()
                        .name("semantic-scan".into())
                        .spawn_scoped(scope, move || {
                            let mut run = || {
                                self.part(start, rows, points, &mut Decoder::new()?);
                                Ok(())
                            };
                            match context {
                                Some(context) => request::enter(context, run),
                                None => run(),
                            }
                        })?,
                );
                Ok::<_, std::io::Error>(())
            });
            self.part(start, first_rows, first_points, decoder);
            // Join every started lane even if another failed to start or decode.
            let mut result: Result<()> = Ok(());
            for worker in workers {
                let done = worker
                    .join()
                    .unwrap_or_else(|_| Err("semantic scan worker panicked".into()));
                result = result.and(done);
            }
            result.and(spawned.map_err(Into::into))
        })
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
                    .then_some((words, width, rows))
            });
        if staged.is_some() {
            self.batches = 0;
        }
        while self.remaining() != 0 {
            request::check()?;
            let start = self.next_id;
            let batch = staged.and_then(|(words, width, rows)| {
                let stop = start + rows.min(self.remaining());
                // Lookahead is only for admission; read in order on failure.
                let (end, bytes) = self.index.batch_end(start, stop).ok()?;
                Some((words, width, end, workers(end - start, bytes, limit)))
            });
            self.batches += usize::from(batch.is_some());
            let end = batch.map_or(self.index.count, |(_, _, end, _)| end);
            let Some((words, width, _, lanes)) = batch.filter(|&(_, _, _, lanes)| lanes > 1) else {
                for _ in start..end {
                    request::check()?;
                    scores.push(self.next_vector(&score)?);
                    accepted();
                }
                continue;
            };
            let count = end - start;
            self.workers = self.workers.max(lanes);
            let mut cells = vec![0; count * width];
            let mut points: Vec<Slot> = (0..count).map(|_| None).collect();
            Batch {
                index: self.index,
                words,
                exact: self.exact_pattern.as_ref(),
                score: &score,
            }
            .run(start, &mut cells, &mut points, lanes, &mut self.decoder)?;

            let statistics = self
                .statistics
                .as_mut()
                .expect("fused scan owns statistics");
            for (row, point) in cells.chunks_exact(width).zip(points) {
                request::check()?;
                statistics
                    .push(row[0], row[1..].iter().copied())
                    .map_err(CorruptRecord::wrap)?;
                let (value, exact) = point.ok_or("incomplete semantic scan batch")??;
                if exact {
                    self.exact.insert(self.next_id);
                }
                scores.push(value);
                self.next_id += 1;
                accepted();
            }
            let boundary = self.index.record_range(end - 1)?.end;
            pages::consumed(&self.index.map, &mut self.released, boundary)?;
        }
        Ok(scores)
    }
}
