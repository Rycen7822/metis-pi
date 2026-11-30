mod guarded;

use crate::{
    Result,
    chunk::{Chunk, Scores},
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

// Each retrieval lane supplies its best 200; exact/provided matches join later.
const LANE_CANDIDATE_LIMIT: usize = 200;
// Keep the upstream 25% lexical / 75% semantic fusion and operation order.
const LEXICAL_FUSION_WEIGHT: f64 = 0.25;
const SEMANTIC_FUSION_WEIGHT: f64 = 0.75;
// Retained text, paths and Chunk structs; not a process-wide RSS ceiling.
const MAX_RETAINED_RESULT_BYTES: usize = 128 * 1024 * 1024;

pub(crate) struct RankingOptions<'a> {
    pub provided_only: bool,
    pub result_limit: usize,
    pub include_scores: bool,
    pub guarded: Option<(&'a str, &'a Path)>,
}

pub(crate) struct Candidates<'a> {
    pub corpus_len: usize,
    pub lexical: &'a [f64],
    pub semantic: &'a [f64],
    pub supplied: &'a [usize],
    pub exact: &'a HashSet<usize>,
}

#[derive(Default)]
pub(crate) struct RankOrder {
    pub lexical: Vec<usize>,
    pub semantic: Vec<usize>,
    pub supplied: Vec<usize>,
    pub exact: Vec<usize>,
    pub union: Vec<usize>,
    pub final_ids: Vec<usize>,
}

fn relative_scores(scores: &[f64]) -> Vec<f64> {
    let min = scores.iter().copied().fold(f64::INFINITY, f64::min);
    let max = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    scores
        .iter()
        .map(|s| {
            if max > min {
                (s - min) / (max - min)
            } else {
                0.0
            }
        })
        .collect()
}

fn top_lane_candidates(scores: &[f64], mut order: Vec<usize>) -> Vec<usize> {
    // Both input lanes have ascending IDs: preserve stable ties explicitly.
    let compare = |&a: &usize, &b: &usize| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b));
    if order.len() > LANE_CANDIDATE_LIMIT {
        order.select_nth_unstable_by(LANE_CANDIDATE_LIMIT, compare);
        order.truncate(LANE_CANDIDATE_LIMIT);
    }
    order.sort_unstable_by(compare);
    order
}

pub(crate) fn rank(
    options: RankingOptions<'_>,
    candidates: &Candidates<'_>,
    mut get_chunk: impl FnMut(usize) -> Result<Chunk>,
    mut trace: Option<&mut RankOrder>,
) -> Result<Vec<Chunk>> {
    let &Candidates {
        corpus_len,
        lexical,
        semantic: similarities,
        supplied,
        exact,
    } = candidates;
    if let Some(trace) = trace.as_deref_mut() {
        trace.supplied = supplied.to_vec();
    }
    let mut order: Vec<_> = if options.provided_only {
        (0..lexical.len()).collect()
    } else {
        let mut lexical_order = top_lane_candidates(
            lexical,
            (0..corpus_len).filter(|&i| lexical[i] > 0.0).collect(),
        );
        let semantic_order = top_lane_candidates(similarities, (0..corpus_len).collect());
        if let Some(trace) = trace.as_deref_mut() {
            trace.lexical = lexical_order.clone();
            trace.semantic = semantic_order.clone();
        }
        lexical_order.extend(semantic_order);
        lexical_order.extend_from_slice(supplied);
        let mut exact_order: Vec<_> = exact.iter().copied().collect();
        exact_order.sort_unstable();
        if let Some(trace) = trace.as_deref_mut() {
            trace.exact = exact_order.clone();
        }
        lexical_order.extend(exact_order);
        lexical_order
    };
    let mut selected = HashSet::new();
    order.retain(|&i| selected.insert(i));
    let semantic: Vec<_> = order.iter().map(|&i| similarities[i]).collect();
    let bm25_scores: Vec<_> = order.iter().map(|&i| lexical[i]).collect();
    let bm25_relative = relative_scores(&bm25_scores);
    let semantic_relative = relative_scores(&semantic);
    let score = |i: usize| {
        LEXICAL_FUSION_WEIGHT * bm25_relative[i] + SEMANTIC_FUSION_WEIGHT * semantic_relative[i]
    };
    let mut fused: Vec<_> = (0..order.len()).collect();
    fused.sort_by(|&a, &b| {
        exact
            .contains(&order[b])
            .cmp(&exact.contains(&order[a]))
            .then_with(|| score(b).total_cmp(&score(a)))
            .then_with(|| bm25_scores[b].total_cmp(&bm25_scores[a]))
    });
    let candidates = if options.guarded.is_some() {
        options.result_limit.max(guarded::POOL)
    } else {
        options.result_limit
    };
    let mut results: Vec<Chunk> = Vec::new();
    let mut final_ids = Vec::new();
    let mut retained_bytes = 0usize;
    let mut pool_exceeds_budget = false;
    for i in fused {
        let mut chunk = get_chunk(order[i])?;
        if options.include_scores {
            chunk.scores = Some(Scores {
                bm25: bm25_scores[i],
                semantic: semantic[i],
                bm25_relative: bm25_relative[i],
                semantic_relative: semantic_relative[i],
                fused: score(i),
                exact_identifier: exact.contains(&order[i]),
            });
        }
        if results
            .iter()
            .any(|c| c.path == chunk.path && c.start <= chunk.start && chunk.end <= c.end)
        {
            continue;
        }
        retained_bytes = retained_bytes
            .checked_add(
                chunk.content.capacity() + chunk.path.capacity() + std::mem::size_of::<Chunk>(),
            )
            .ok_or("RAM_BUDGET: result size overflow")?;
        if retained_bytes > MAX_RETAINED_RESULT_BYTES {
            if results.len() >= options.result_limit {
                pool_exceeds_budget = true;
                break;
            }
            return Err(
                "RAM_BUDGET: result text exceeds 128MiB; no partial output returned".into(),
            );
        }
        chunk.counts = HashMap::new();
        if trace.is_some() {
            final_ids.push(order[i]);
        }
        results.push(chunk);
        if results.len() == candidates {
            break;
        }
    }
    if let Some((query, root)) = options.guarded.filter(|_| !pool_exceeds_budget) {
        let preferences = guarded::order(&results, query, root)?;
        let mut pool: Vec<_> = results.into_iter().map(Some).collect();
        results = preferences
            .iter()
            .take(options.result_limit)
            .map(|&i| pool[i].take().expect("Guarded A returns a permutation"))
            .collect();
        if trace.is_some() {
            final_ids = preferences
                .into_iter()
                .take(options.result_limit)
                .map(|i| final_ids[i])
                .collect();
        }
    } else {
        results.truncate(options.result_limit);
        final_ids.truncate(options.result_limit);
    }
    if let Some(trace) = trace {
        trace.union = order;
        trace.final_ids = final_ids;
    }
    Ok(results)
}
