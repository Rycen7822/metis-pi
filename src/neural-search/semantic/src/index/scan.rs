mod parallel;

use super::{
    CorruptRecord, ScopeIndex,
    codec::Decoder,
    lexical::Statistics,
    pages,
    record::{self, CountsScratch, PackedCounts, PackedRecord, QueryTerms},
};
use crate::{
    Result,
    chunk::Chunk,
    lexical::{ExactIdentifierMatcher, exact_identifier_pattern},
    models::DocumentVector,
};
use std::collections::HashSet;

pub(crate) struct ScopeScan<'a> {
    index: &'a ScopeIndex,
    decoder: Decoder,
    counts_scratch: CountsScratch,
    statistics: Option<Statistics<'a>>,
    query_terms: Option<QueryTerms<'a>>,
    query_tfs: Vec<usize>,
    lexical: Vec<f64>,
    exact_pattern: Option<ExactIdentifierMatcher>,
    exact: HashSet<usize>,
    average_length: f64,
    released: usize,
    next_id: usize,
    workers: usize,
    batches: usize,
}

impl ScopeIndex {
    pub(crate) fn scan(&self, query: &str) -> Result<ScopeScan<'_>> {
        // Match the streaming lexical path's Sum<f64> identity, including signed zero.
        let lexical = vec![-0.0; self.count];
        let decoder = Decoder::new()?;
        let statistics = self
            .fused_terms
            .as_ref()
            .map(|(words, scratch)| Statistics::new(scratch, words, self.total_length));
        let query_terms = self
            .fused_terms
            .as_ref()
            .map(|(words, _)| QueryTerms::new(words));
        let query_tfs = self
            .fused_terms
            .as_ref()
            .map_or_else(Vec::new, |(words, _)| vec![0; words.len()]);
        let exact_pattern = exact_identifier_pattern(query)?;
        Ok(ScopeScan {
            index: self,
            decoder,
            counts_scratch: CountsScratch::new(),
            statistics,
            query_terms,
            query_tfs,
            lexical,
            exact_pattern,
            exact: HashSet::new(),
            average_length: (self.total_length as f64 / self.count.max(1) as f64).max(1.0),
            released: 0,
            next_id: 0,
            workers: 1,
            batches: usize::from(self.count > 0),
        })
    }

    fn lexical_score_packed(&self, counts: &PackedCounts<'_>, length: usize, avg: f64) -> f64 {
        if self.query_idf.len() <= counts.len() {
            self.query_idf
                .iter()
                .filter_map(|(word, &idf)| {
                    counts
                        .get(word)
                        .map(|tf| crate::lexical::bm25_term_score(idf, tf, length, avg))
                })
                .sum()
        } else {
            // A very wide Bekko query must not turn every document into a
            // full-query scan. Sort only present terms to preserve FP64 order.
            let mut present: Vec<_> = counts
                .iter()
                .filter_map(|(word, tf)| self.query_idf.get(word).map(|&idf| (word, tf, idf)))
                .collect();
            present.sort_unstable_by(|a, b| a.0.cmp(b.0));
            present
                .into_iter()
                .map(|(_, tf, idf)| crate::lexical::bm25_term_score(idf, tf, length, avg))
                .sum()
        }
    }
}

pub(crate) struct ScannedScope<'a> {
    pub lexical: Vec<f64>,
    pub exact: HashSet<usize>,
    pub chunks: ScopeChunks<'a>,
    pub workers: usize,
    pub batches: usize,
}

#[allow(clippy::too_many_arguments)]
fn score_fused_one<T>(
    index: &ScopeIndex,
    id: usize,
    decoder: &mut Decoder,
    counts_scratch: &mut CountsScratch,
    exact_pattern: Option<&ExactIdentifierMatcher>,
    query: &QueryTerms<'_>,
    query_tfs: &mut [usize],
    statistics: &mut Statistics<'_>,
    exact: &mut HashSet<usize>,
    released: &mut usize,
    use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
) -> Result<T> {
    let range = index.record_range(id)?;
    let (record, length) = PackedRecord::open_for_query(
        &index.map[range.clone()],
        decoder,
        counts_scratch,
        index.model,
        exact_pattern,
        query,
        query_tfs,
    )
    .map_err(CorruptRecord::wrap)?;
    statistics
        .push(length, query_tfs.iter().copied())
        .map_err(CorruptRecord::wrap)?;
    if record.exact_match {
        exact.insert(id);
    }
    let result = record.with_vector(use_vector)?;
    pages::consumed(&index.map, released, range.end)?;
    Ok(result)
}

impl<'a> ScopeScan<'a> {
    pub fn remaining(&self) -> usize {
        self.index.count - self.next_id
    }

    pub fn next_vector<T>(
        &mut self,
        use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
    ) -> Result<T> {
        let id = self.next_id;
        let index = self.index;
        let result = if let Some(statistics) = &mut self.statistics {
            let query = self
                .query_terms
                .as_ref()
                .expect("fused scan owns query terms");
            score_fused_one(
                index,
                id,
                &mut self.decoder,
                &mut self.counts_scratch,
                self.exact_pattern.as_ref(),
                query,
                &mut self.query_tfs,
                statistics,
                &mut self.exact,
                &mut self.released,
                use_vector,
            )?
        } else {
            let range = index.record_range(id)?;
            let mut score = -0.0;
            let record = PackedRecord::open(
                &index.map[range.clone()],
                &mut self.decoder,
                &mut self.counts_scratch,
                index.model,
                self.exact_pattern.as_ref(),
                |length, counts| {
                    score = index.lexical_score_packed(counts, length, self.average_length);
                    Ok(())
                },
            )
            .map_err(CorruptRecord::wrap)?;
            self.lexical[id] = score;
            if record.exact_match {
                self.exact.insert(id);
            }
            let result = record.with_vector(use_vector)?;
            pages::consumed(&index.map, &mut self.released, range.end)?;
            result
        };
        self.next_id += 1;
        Ok(result)
    }

    pub fn finish(mut self) -> Result<ScannedScope<'a>> {
        let index = self.index;
        if self.remaining() != 0 {
            return Err("incomplete index scan".into());
        }
        if let Some(statistics) = self.statistics {
            statistics
                .finish(self.average_length, &mut self.lexical)
                .map_err(CorruptRecord::wrap)?;
        }
        pages::release(&index.map, 0, index.map.len())?;
        Ok(ScannedScope {
            lexical: self.lexical,
            exact: self.exact,
            workers: self.workers,
            batches: self.batches,
            chunks: ScopeChunks {
                index,
                decoder: self.decoder,
                touched: 0,
                dirty: None,
            },
        })
    }
}

pub(crate) struct ScopeChunks<'a> {
    index: &'a ScopeIndex,
    decoder: Decoder,
    touched: usize,
    dirty: Option<(usize, usize)>,
}

impl ScopeChunks<'_> {
    pub fn read(&mut self, id: usize) -> Result<Chunk> {
        let index = self.index;
        let range = index.record_range(id)?;
        let chunk = record::read_chunk(&index.map[range.clone()], &mut self.decoder)
            .map_err(CorruptRecord::wrap)?;
        // Coalesce mapped-page releases across ranked reads while bounding resident views.
        let dirty = match self.dirty {
            Some((start, end)) => (start.min(range.start), end.max(range.end)),
            None => (range.start, range.end),
        };
        self.touched = self.touched.saturating_add(range.len());
        if self.touched >= pages::WINDOW {
            pages::release(&index.map, dirty.0, dirty.1)?;
            self.dirty = None;
            self.touched = 0;
        } else {
            self.dirty = Some(dirty);
        }
        Ok(chunk)
    }

    pub fn release(&mut self) -> Result<()> {
        if self.dirty.take().is_some() {
            self.touched = 0;
            pages::release(&self.index.map, 0, self.index.map.len())?;
        }
        Ok(())
    }
}

impl Drop for ScopeChunks<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
