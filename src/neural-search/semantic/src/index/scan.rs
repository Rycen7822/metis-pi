mod bnb;
mod parallel;

use super::{
    CorruptRecord, IndexFormat, ScopeIndex,
    codec::Decoder,
    format09,
    lexical::Statistics,
    pages,
    record::{self, CountsScratch, PackedCounts, PackedRecord, QueryTerms},
};
use crate::{
    Result,
    chunk::Chunk,
    lexical::{ExactIdentifierMatcher, exact_identifier_pattern},
    models::{CODE_EMBEDDING_DIMENSION, DocumentVector, ModelKind, blink},
    source::snapshot::LaneBudget,
};
use std::collections::HashSet;

pub(crate) struct ScopeScan<'a> {
    index: &'a ScopeIndex,
    decoder: Option<Decoder>,
    counts_scratch: CountsScratch,
    statistics: Option<Statistics<'a>>,
    query_terms: Option<QueryTerms<'a>>,
    query_tfs: Vec<usize>,
    lexical: Vec<f64>,
    exact_pattern: Option<ExactIdentifierMatcher>,
    exact: HashSet<usize>,
    v09_lexical_done: bool,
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
        let exact_pattern = exact_identifier_pattern(query)?;
        let (decoder, statistics, query_terms, query_tfs) = match &self.format {
            IndexFormat::V09(_) => (None, None, None, Vec::new()),
            IndexFormat::Legacy(legacy) => {
                let decoder = Some(Decoder::new()?);
                let statistics = legacy
                    .fused_terms
                    .as_ref()
                    .map(|(words, scratch)| Statistics::new(scratch, words, self.total_length));
                let query_terms = legacy
                    .fused_terms
                    .as_ref()
                    .map(|(words, _)| QueryTerms::new(words));
                let query_tfs = legacy
                    .fused_terms
                    .as_ref()
                    .map_or_else(Vec::new, |(words, _)| vec![0; words.len()]);
                (decoder, statistics, query_terms, query_tfs)
            }
        };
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
            v09_lexical_done: false,
            average_length: (self.total_length as f64 / self.count.max(1) as f64).max(1.0),
            released: 0,
            next_id: 0,
            workers: 1,
            batches: usize::from(self.count > 0),
        })
    }

    fn lexical_score_packed(&self, counts: &PackedCounts<'_>, length: usize, avg: f64) -> f64 {
        let query_idf = &self.legacy().query_idf;
        if query_idf.len() <= counts.len() {
            query_idf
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
                .filter_map(|(word, tf)| query_idf.get(word).map(|&idf| (word, tf, idf)))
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

#[allow(clippy::too_many_arguments)]
fn score_two_pass_one<T>(
    index: &ScopeIndex,
    id: usize,
    decoder: &mut Decoder,
    counts_scratch: &mut CountsScratch,
    exact_pattern: Option<&ExactIdentifierMatcher>,
    average_length: f64,
    lexical: &mut [f64],
    exact: &mut HashSet<usize>,
    released: &mut usize,
    use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
) -> Result<T> {
    let range = index.record_range(id)?;
    let mut score = -0.0;
    let record = PackedRecord::open(
        &index.map[range.clone()],
        decoder,
        counts_scratch,
        index.model,
        exact_pattern,
        |length, counts| {
            score = index.lexical_score_packed(counts, length, average_length);
            Ok(())
        },
    )
    .map_err(CorruptRecord::wrap)?;
    lexical[id] = score;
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

    fn ensure_v09_lexical(&mut self, v09: &format09::Format09, budget: &LaneBudget) -> Result<()> {
        if self.v09_lexical_done {
            return Ok(());
        }
        let count = self.index.count;
        v09.score_lexical(
            &self.index.map,
            count,
            self.average_length,
            &mut self.lexical,
        )?;
        if let Some(matcher) = &self.exact_pattern {
            self.exact = v09.exact_matches(&self.index.map, count, matcher, budget)?;
        }
        self.v09_lexical_done = true;
        Ok(())
    }

    pub fn next_vector<T>(
        &mut self,
        use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
    ) -> Result<T> {
        let id = self.next_id;
        let index = self.index;
        if let IndexFormat::V09(v09) = &index.format {
            if id >= index.count {
                return Err("record ID outside scope".into());
            }
            let result = match index.model {
                ModelKind::Text => {
                    let (values, inverse_norm) = v09.text_vector(&index.map, id)?;
                    use_vector(DocumentVector::Text {
                        values: &values,
                        inverse_norm,
                    })?
                }
                ModelKind::Code => {
                    let values = v09.code_vector(&index.map, id)?;
                    use_vector(DocumentVector::Code(&values))?
                }
            };
            pages::consumed(&index.map, &mut self.released, v09.vector_end_offset(id))?;
            self.next_id += 1;
            return Ok(result);
        }
        let decoder = self.decoder.as_mut().expect("legacy scan owns decoder");
        let result = if let Some(statistics) = &mut self.statistics {
            let query = self
                .query_terms
                .as_ref()
                .expect("fused scan owns query terms");
            score_fused_one(
                index,
                id,
                decoder,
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
            score_two_pass_one(
                index,
                id,
                decoder,
                &mut self.counts_scratch,
                self.exact_pattern.as_ref(),
                self.average_length,
                &mut self.lexical,
                &mut self.exact,
                &mut self.released,
                use_vector,
            )?
        };
        self.next_id += 1;
        Ok(result)
    }

    pub(crate) fn code_scores_for_ranking(
        &mut self,
        query: &[f32; CODE_EMBEDDING_DIMENSION],
        budget: &LaneBudget,
        exact_all: bool,
        mut accepted: impl FnMut(),
    ) -> Result<(Vec<f64>, bool)> {
        if self.index.model != ModelKind::Code {
            return Err("index model representation mismatch".into());
        }
        let use_bnb = matches!(self.index.format, IndexFormat::V09(_))
            && !exact_all
            && self.index.count > bnb::TOP_K
            && blink::has_fast_cosine();
        let eps = use_bnb
            .then(|| blink::approx_error_bound(query))
            .flatten();
        let (IndexFormat::V09(v09), Some(eps)) = (&self.index.format, eps) else {
            let scores = self.code_scores(
                budget,
                |vector| match vector {
                    DocumentVector::Code(values) => Ok(blink::cached_cosine(values, query)),
                    _ => Err("index model representation mismatch".into()),
                },
                accepted,
            )?;
            return Ok((scores, false));
        };
        self.ensure_v09_lexical(v09, budget)?;
        let count = self.index.count;
        let vectors_offset = v09.vector_end_offset(0) - format09::CODE_VECTOR_BYTES;
        let vectors =
            &self.index.map[vectors_offset..vectors_offset + count * format09::CODE_VECTOR_BYTES];
        let mut released = vectors_offset;
        let (scores, pruned, workers, batches) = bnb::branch_and_bound_code_vectors(
            vectors,
            count,
            query,
            eps,
            &self.lexical,
            &self.exact,
            budget,
            |end_id| {
                pages::consumed(
                    &self.index.map,
                    &mut released,
                    vectors_offset + end_id * format09::CODE_VECTOR_BYTES,
                )
            },
        )?;
        for _ in 0..count {
            accepted();
        }
        self.next_id = count;
        self.workers = workers;
        self.batches = batches;
        Ok((scores, pruned))
    }

    pub fn finish(mut self, budget: &LaneBudget) -> Result<ScannedScope<'a>> {
        let index = self.index;
        if self.remaining() != 0 {
            return Err("incomplete index scan".into());
        }
        match &index.format {
            IndexFormat::V09(v09) => self.ensure_v09_lexical(v09, budget)?,
            IndexFormat::Legacy(_) => {
                if let Some(statistics) = self.statistics {
                    statistics
                        .finish(self.average_length, &mut self.lexical)
                        .map_err(CorruptRecord::wrap)?;
                }
            }
        }
        pages::release_if_large(&index.map, 0, index.map.len())?;
        Ok(ScannedScope {
            lexical: self.lexical,
            exact: self.exact,
            workers: self.workers,
            batches: self.batches,
            chunks: ScopeChunks {
                index,
                decoder: self.decoder,
                block_cache: format09::BlockCache::new(),
                touched: 0,
                dirty: None,
            },
        })
    }
}

pub(crate) struct ScopeChunks<'a> {
    index: &'a ScopeIndex,
    decoder: Option<Decoder>,
    block_cache: format09::BlockCache,
    touched: usize,
    dirty: Option<(usize, usize)>,
}

impl ScopeChunks<'_> {
    pub fn read(&mut self, id: usize) -> Result<Chunk> {
        let index = self.index;
        let (chunk, range) = match &index.format {
            IndexFormat::V09(v09) => {
                if id >= index.count {
                    return Err("record ID outside scope".into());
                }
                v09.read_chunk(&index.map, id, &mut self.block_cache)?
            }
            IndexFormat::Legacy(_) => {
                let range = index.record_range(id)?;
                let decoder = self.decoder.as_mut().expect("legacy chunks own decoder");
                let chunk = record::read_chunk(&index.map[range.clone()], decoder)
                    .map_err(CorruptRecord::wrap)?;
                (chunk, range)
            }
        };
        // Coalesce mapped-page releases across ranked reads for large (>KEEP_MAPPED_LIMIT) maps.
        if index.map.len() > pages::KEEP_MAPPED_LIMIT {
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
        }
        Ok(chunk)
    }

    pub fn release(&mut self) -> Result<()> {
        if self.dirty.take().is_some() {
            self.touched = 0;
            pages::release_if_large(&self.index.map, 0, self.index.map.len())?;
        }
        Ok(())
    }
}

impl Drop for ScopeChunks<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
