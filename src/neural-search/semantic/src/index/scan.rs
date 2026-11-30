mod parallel;

use super::{
    CorruptRecord, ScopeIndex,
    codec::Decoder,
    lexical::Statistics,
    pages,
    record::{self, Record},
};
use crate::{Result, chunk::Chunk, lexical::exact_identifier_pattern, models::DocumentVector};
use regex::Regex;
use std::collections::HashSet;

pub(crate) struct ScopeScan<'a> {
    index: &'a ScopeIndex,
    decoder: Decoder,
    statistics: Option<Statistics<'a>>,
    lexical: Vec<f64>,
    exact_pattern: Option<Regex>,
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
        let exact_pattern = exact_identifier_pattern(query)?;
        Ok(ScopeScan {
            index: self,
            decoder,
            statistics,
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

    fn lexical_score(&self, record: &Record<'_>, avg: f64) -> f64 {
        let chunk = &record.chunk;
        let length = record.length;
        if self.query_idf.len() <= chunk.counts.len() {
            self.query_idf
                .iter()
                .filter_map(|(word, &idf)| {
                    chunk
                        .counts
                        .get(word)
                        .map(|&tf| crate::lexical::bm25_term_score(idf, tf, length, avg))
                })
                .sum()
        } else {
            // A very wide Bekko query must not turn every document into a
            // full-query scan. Sort only present terms to preserve FP64 order.
            let mut present: Vec<_> = chunk
                .counts
                .iter()
                .filter_map(|(word, &tf)| self.query_idf.get(word).map(|&idf| (word, tf, idf)))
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
        let (record, range) = if let Some(statistics) = &mut self.statistics {
            let range = index.record_range(id)?;
            let record = Record::open_packed(
                &index.map[range.clone()],
                &mut self.decoder,
                index.model,
                |length, tf| statistics.push_counts(length, tf),
            )
            .map_err(CorruptRecord::wrap)?;
            (record, range)
        } else {
            let (record, range) = index.record(id, &mut self.decoder)?;
            self.lexical[id] = index.lexical_score(&record, self.average_length);
            (record, range)
        };
        if self
            .exact_pattern
            .as_ref()
            .is_some_and(|re| re.is_match(&record.chunk.content))
        {
            self.exact.insert(id);
        }
        let result = record.with_vector(use_vector)?;
        drop(record);
        pages::consumed(&index.map, &mut self.released, range.end)?;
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
            },
        })
    }
}

pub(crate) struct ScopeChunks<'a> {
    index: &'a ScopeIndex,
    decoder: Decoder,
}

impl ScopeChunks<'_> {
    pub fn read(&mut self, id: usize) -> Result<Chunk> {
        let index = self.index;
        let range = index.record_range(id)?;
        let chunk = record::read_chunk(&index.map[range.clone()], &mut self.decoder)
            .map_err(CorruptRecord::wrap)?;
        // Ranking retains the decoded chunk, not its mapped pages.
        pages::release(&index.map, range.start, range.end)?;
        Ok(chunk)
    }
}
