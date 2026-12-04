mod bnb;

use super::{ScopeIndex, format09, pages};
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
    lexical: Vec<f64>,
    exact_pattern: Option<ExactIdentifierMatcher>,
    exact: HashSet<usize>,
    lexical_done: bool,
    average_length: f64,
    released: usize,
    next_id: usize,
    workers: usize,
    batches: usize,
}

impl ScopeIndex {
    pub(crate) fn scan(&self, query: &str) -> Result<ScopeScan<'_>> {
        Ok(ScopeScan {
            index: self,
            // Preserve the floating-point sum identity used by the streaming path.
            lexical: vec![-0.0; self.count],
            exact_pattern: exact_identifier_pattern(query)?,
            exact: HashSet::new(),
            lexical_done: false,
            average_length: (self.total_length as f64 / self.count.max(1) as f64).max(1.0),
            released: 0,
            next_id: 0,
            workers: 1,
            batches: usize::from(self.count > 0),
        })
    }
}

pub(crate) struct ScannedScope<'a> {
    pub lexical: Vec<f64>,
    pub exact: HashSet<usize>,
    pub chunks: ScopeChunks<'a>,
    pub workers: usize,
    pub batches: usize,
}

impl<'a> ScopeScan<'a> {
    pub fn remaining(&self) -> usize {
        self.index.count - self.next_id
    }

    fn ensure_lexical(&mut self, budget: &LaneBudget) -> Result<()> {
        if self.lexical_done {
            return Ok(());
        }
        let index = self.index;
        index.format.score_lexical(&index.map, index.count, self.average_length, &mut self.lexical)?;
        if let Some(matcher) = &self.exact_pattern {
            self.exact = index.format.exact_matches(&index.map, index.count, matcher, budget)?;
        }
        self.lexical_done = true;
        Ok(())
    }

    pub fn next_vector<T>(
        &mut self,
        use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
    ) -> Result<T> {
        let id = self.next_id;
        let index = self.index;
        if id >= index.count {
            return Err("record ID outside scope".into());
        }
        let result = match index.model {
            ModelKind::Text => {
                let (values, inverse_norm) = index.format.text_vector(&index.map, id)?;
                use_vector(DocumentVector::Text {
                    values: &values,
                    inverse_norm,
                })?
            }
            ModelKind::Code => {
                let values = index.format.code_vector(&index.map, id)?;
                use_vector(DocumentVector::Code(&values))?
            }
        };
        pages::consumed(&index.map, &mut self.released, index.format.vector_end_offset(id))?;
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
        let index = self.index;
        let format = &index.format;
        let eps = (!exact_all && index.count > bnb::TOP_K && blink::has_fast_cosine())
            .then(|| blink::approx_error_bound(query))
            .flatten();
        let Some(eps) = eps else {
            let (scores, workers, batches) = format.score_code_vectors(
                &index.map,
                index.count,
                budget,
                &|vector| match vector {
                    DocumentVector::Code(values) => Ok(blink::cached_cosine(values, query)),
                    _ => Err("index model representation mismatch".into()),
                },
                &mut accepted,
            )?;
            self.next_id = index.count;
            self.workers = workers;
            self.batches = batches;
            return Ok((scores, false));
        };
        self.ensure_lexical(budget)?;
        let count = index.count;
        let vectors_offset = format.vector_end_offset(0) - format09::CODE_VECTOR_BYTES;
        let vectors = &index.map[vectors_offset..vectors_offset + count * format09::CODE_VECTOR_BYTES];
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
        self.ensure_lexical(budget)?;
        pages::release_if_large(&index.map, 0, index.map.len())?;
        Ok(ScannedScope {
            lexical: self.lexical,
            exact: self.exact,
            workers: self.workers,
            batches: self.batches,
            chunks: ScopeChunks {
                index,
                block_cache: format09::BlockCache::new(),
                touched: 0,
                dirty: None,
            },
        })
    }
}

pub(crate) struct ScopeChunks<'a> {
    index: &'a ScopeIndex,
    block_cache: format09::BlockCache,
    touched: usize,
    dirty: Option<(usize, usize)>,
}

impl ScopeChunks<'_> {
    pub fn read(&mut self, id: usize) -> Result<Chunk> {
        let index = self.index;
        if id >= index.count {
            return Err("record ID outside scope".into());
        }
        let (chunk, range) = index.format.read_chunk(&index.map, id, &mut self.block_cache)?;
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
