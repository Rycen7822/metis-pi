//! Exact Top-200 branch-and-bound Format09 Code scan using AVX2/F16C/FMA upper bounds
//! and ordered FP32 exact verification for every candidate in the ranking union.
use crate::{
    Result,
    index::{CorruptRecord, format09},
    models::{CODE_EMBEDDING_DIMENSION, blink},
    request,
    source::snapshot::LaneBudget,
};
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashSet},
    io, thread,
};

pub(super) const TOP_K: usize = 200;
const APPROX_CHUNK: usize = 256;
const PARALLEL_PRUNE_MIN: usize = 8192;
const PARALLEL_PRUNE_WINDOW: usize = 16_384;

#[derive(Clone, Copy, Debug)]
struct TopEntry {
    score: f64,
    id: usize,
}

impl PartialEq for TopEntry {
    fn eq(&self, other: &Self) -> bool {
        self.score.to_bits() == other.score.to_bits() && self.id == other.id
    }
}

impl Eq for TopEntry {}

impl Ord for TopEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap keeps the worst Top-K entry at peek(): lower score or larger ID is greater.
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for TopEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn push_top(heap: &mut BinaryHeap<TopEntry>, entry: TopEntry) {
    if heap.len() < TOP_K {
        heap.push(entry);
    } else if let Some(&worst) = heap.peek()
        && entry < worst
    {
        heap.pop();
        heap.push(entry);
    }
}

#[inline]
fn pruned_value(approx: f64, eps: f64, worst: f64) -> Option<f64> {
    if !approx.is_finite() || (approx + eps).total_cmp(&worst) != Ordering::Less {
        return None;
    }
    let val = approx - 2.0 * eps;
    (val.is_finite() && val.total_cmp(&worst) == Ordering::Less).then_some(val)
}

fn corrupt_non_finite() -> crate::Error {
    CorruptRecord::wrap(
        io::Error::new(io::ErrorKind::InvalidData, "non-finite cached vector").into(),
    )
}

#[inline]
fn bit_is_set(bits: &[u64], id: usize) -> bool {
    (bits[id >> 6] & (1u64 << (id & 63))) != 0
}

#[inline]
fn set_bit(bits: &mut [u64], id: usize) {
    bits[id >> 6] |= 1u64 << (id & 63);
}

#[inline]
fn exact_raw_at(
    raw: &[u8],
    local: usize,
    query: &[f32; CODE_EMBEDDING_DIMENSION],
) -> f64 {
    let v_off = local * format09::CODE_VECTOR_BYTES;
    let fixed: &[u8; blink::RAW_VECTOR_BYTES] = raw[v_off..v_off + blink::RAW_VECTOR_BYTES]
        .try_into()
        .expect("fixed code vector width");
    blink::cached_cosine_raw(fixed, query)
}

fn seed_exact_id(
    vectors: &[u8],
    id: usize,
    query: &[f32; CODE_EMBEDDING_DIMENSION],
    scores: &mut [f64],
    exact_done: &mut [u64],
    heap: &mut BinaryHeap<TopEntry>,
) -> Result<()> {
    request::check()?;
    let start = id * format09::CODE_VECTOR_BYTES;
    let vec =
        format09::decode_code_vector(&vectors[start..start + format09::CODE_VECTOR_BYTES])?;
    let score = blink::cached_cosine(&vec, query);
    scores[id] = score;
    set_bit(exact_done, id);
    push_top(heap, TopEntry { score, id });
    Ok(())
}

fn score_lane_pruned(
    vectors: &[u8],
    lane_start: usize,
    lane_scores: &mut [f64],
    exact_done: &[u64],
    query: &[f32; CODE_EMBEDDING_DIMENSION],
    eps: f64,
    threshold: f64,
) -> Result<(Vec<TopEntry>, bool)> {
    let mut exact_entries = Vec::new();
    let mut any_pruned = false;
    let mut approx_buf = [0.0_f64; APPROX_CHUNK];
    let lane_len = lane_scores.len();
    let mut offset = 0usize;
    while offset < lane_len {
        request::check()?;
        let len = (lane_len - offset).min(APPROX_CHUNK);
        let chunk_start = lane_start + offset;
        let raw = &vectors[chunk_start * format09::CODE_VECTOR_BYTES
            ..(chunk_start + len) * format09::CODE_VECTOR_BYTES];
        if !blink::approx_cosines_raw(raw, query, &mut approx_buf[..len]) {
            return Err(corrupt_non_finite());
        }
        for local in 0..len {
            let id = chunk_start + local;
            if bit_is_set(exact_done, id) {
                continue;
            }
            if let Some(pruned) = pruned_value(approx_buf[local], eps, threshold) {
                lane_scores[offset + local] = pruned;
                any_pruned = true;
            } else {
                let exact = exact_raw_at(raw, local, query);
                lane_scores[offset + local] = exact;
                exact_entries.push(TopEntry { score: exact, id });
            }
        }
        offset += len;
    }
    Ok((exact_entries, any_pruned))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn branch_and_bound_code_vectors(
    vectors: &[u8],
    count: usize,
    query: &[f32; CODE_EMBEDDING_DIMENSION],
    eps: f64,
    lexical: &[f64],
    exact: &HashSet<usize>,
    budget: &LaneBudget,
    mut on_window_end: impl FnMut(usize) -> Result<()>,
) -> Result<(Vec<f64>, bool, usize, usize)> {
    let mut must_exact_ids: Vec<usize> = (0..count).filter(|&i| lexical[i] > 0.0).collect();
    let cmp_lex = |&a: &usize, &b: &usize| {
        lexical[b]
            .total_cmp(&lexical[a])
            .then_with(|| a.cmp(&b))
    };
    if must_exact_ids.len() > TOP_K {
        must_exact_ids.select_nth_unstable_by(TOP_K, cmp_lex);
        must_exact_ids.truncate(TOP_K);
    }
    must_exact_ids.extend(exact.iter().copied());
    must_exact_ids.sort_unstable();
    must_exact_ids.dedup();

    let mut scores = vec![0.0_f64; count];
    let mut exact_done = vec![0u64; count.div_ceil(64)];
    let mut heap = BinaryHeap::<TopEntry>::with_capacity(TOP_K + 1);

    for &id in &must_exact_ids {
        seed_exact_id(vectors, id, query, &mut scores, &mut exact_done, &mut heap)?;
    }
    // Ensure Top-K heap is seeded before main scan so pruning is active from vector 0.
    let mut seed_id = 0usize;
    while heap.len() < TOP_K && seed_id < count {
        if !bit_is_set(&exact_done, seed_id) {
            seed_exact_id(
                vectors,
                seed_id,
                query,
                &mut scores,
                &mut exact_done,
                &mut heap,
            )?;
        }
        seed_id += 1;
    }

    let limit = budget.limit().max(1);
    let context = request::current();
    let mut any_pruned = false;
    let mut max_lanes = 1usize;
    let mut batches = 0usize;
    let mut start = 0usize;
    let mut approx_buf = [0.0_f64; APPROX_CHUNK];

    while start < count {
        request::check()?;
        let remaining = count - start;
        let window = remaining.min(PARALLEL_PRUNE_WINDOW);
        let avail = budget.available().min(limit).max(1);
        let lanes = if avail > 1 && window >= PARALLEL_PRUNE_MIN {
            avail.min(window.div_ceil(1024))
        } else {
            1
        };
        batches += 1;

        if lanes > 1 {
            max_lanes = max_lanes.max(lanes);
            let threshold = heap.peek().expect("seeded top-k heap").score;
            let per_lane = window.div_ceil(lanes);
            let window_scores = &mut scores[start..start + window];
            let exact_ref = &exact_done;
            let lane_results: Vec<Result<(Vec<TopEntry>, bool)>> = thread::scope(|scope| {
                let mut chunks: Vec<(usize, &mut [f64])> = window_scores
                    .chunks_mut(per_lane)
                    .enumerate()
                    .map(|(i, slice)| (start + i * per_lane, slice))
                    .collect();
                let first = chunks.remove(0);
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|(lane_start, lane_slice)| {
                        let ctx = context.clone();
                        thread::Builder::new()
                            .name("semantic-v09-bnb".into())
                            .spawn_scoped(scope, move || {
                                let mut run = move || {
                                    score_lane_pruned(
                                        vectors,
                                        lane_start,
                                        lane_slice,
                                        exact_ref,
                                        query,
                                        eps,
                                        threshold,
                                    )
                                };
                                match ctx {
                                    Some(ctx) => request::enter(ctx, run),
                                    None => run(),
                                }
                            })
                    })
                    .collect();
                let mut results = Vec::with_capacity(handles.len() + 1);
                results.push(score_lane_pruned(
                    vectors,
                    first.0,
                    first.1,
                    exact_ref,
                    query,
                    eps,
                    threshold,
                ));
                for handle in handles {
                    let res = match handle {
                        Ok(h) => h
                            .join()
                            .unwrap_or_else(|_| Err("semantic scan worker panicked".into())),
                        Err(err) => Err(err.into()),
                    };
                    results.push(res);
                }
                results
            });
            for res in lane_results {
                let (entries, lane_pruned) = res?;
                any_pruned |= lane_pruned;
                for entry in entries {
                    push_top(&mut heap, entry);
                }
            }
        } else {
            let mut offset = 0usize;
            while offset < window {
                request::check()?;
                let len = (window - offset).min(APPROX_CHUNK);
                let chunk_start = start + offset;
                let raw = &vectors[chunk_start * format09::CODE_VECTOR_BYTES
                    ..(chunk_start + len) * format09::CODE_VECTOR_BYTES];
                if !blink::approx_cosines_raw(raw, query, &mut approx_buf[..len]) {
                    return Err(corrupt_non_finite());
                }
                let mut worst = heap.peek().expect("seeded top-k heap").score;
                for local in 0..len {
                    let id = chunk_start + local;
                    if bit_is_set(&exact_done, id) {
                        continue;
                    }
                    if let Some(pruned) = pruned_value(approx_buf[local], eps, worst) {
                        scores[id] = pruned;
                        any_pruned = true;
                    } else {
                        let exact = exact_raw_at(raw, local, query);
                        scores[id] = exact;
                        push_top(&mut heap, TopEntry { score: exact, id });
                        worst = heap.peek().expect("seeded top-k heap").score;
                    }
                }
                offset += len;
            }
        }
        start += window;
        on_window_end(start)?;
    }

    Ok((scores, any_pruned, max_lanes, batches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::Chunk,
        ranking::{self, Candidates, RankOrder, RankingOptions},
    };
    use half::f16;

    fn pack_vector(vals: &[f16; CODE_EMBEDDING_DIMENSION]) -> [u8; format09::CODE_VECTOR_BYTES] {
        let mut raw = [0u8; format09::CODE_VECTOR_BYTES];
        for (i, v) in vals.iter().enumerate() {
            raw[i * 2..i * 2 + 2].copy_from_slice(&v.to_bits().to_le_bytes());
        }
        raw
    }

    #[test]
    fn pruned_value_respects_boundaries_and_specials() {
        assert!(pruned_value(0.5, 1e-4, 0.5).is_none());
        assert!(pruned_value(0.5 - 1e-4, 1e-4, 0.5).is_none());
        assert!(pruned_value(-0.0, 1e-12, 0.0).is_none());
        assert!(pruned_value(f64::NAN, 1e-4, 0.5).is_none());
        assert!(pruned_value(f64::INFINITY, 1e-4, 0.5).is_none());
        assert!(pruned_value(f64::NEG_INFINITY, 1e-4, 0.5).is_none());
        let val = pruned_value(0.4, 1e-4, 0.5).expect("strictly below threshold");
        assert!(val.total_cmp(&0.5) == Ordering::Less);
        let neg = pruned_value(-2e-4, 1e-4, -0.0).expect("strictly below -0.0");
        assert!(neg.total_cmp(&-0.0) == Ordering::Less);
    }

    #[test]
    fn branch_and_bound_matches_exact_ranking_bit_for_bit() -> Result<()> {
        let mut state = 0x1234_5678_9abc_def0_u64;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut query = [0.0_f32; CODE_EMBEDDING_DIMENSION];
        let mut q_sq = 0.0_f32;
        for q in &mut query {
            let v = ((next_u64() as i32) as f32) / (i32::MAX as f32);
            *q = v;
            q_sq += v * v;
        }
        let q_norm = q_sq.sqrt();
        for q in &mut query {
            *q /= q_norm;
        }
        let eps = blink::approx_error_bound(&query).expect("finite query");

        for &count in &[201usize, 600, 9000] {
            let mut vectors = Vec::with_capacity(count * format09::CODE_VECTOR_BYTES);
            let mut exact_scores = Vec::with_capacity(count);
            let mut tie_vec = [f16::ZERO; CODE_EMBEDDING_DIMENSION];
            for i in 0..CODE_EMBEDDING_DIMENSION {
                tie_vec[i] = f16::from_f32(query[i] * 0.25);
            }
            let mut cancel_vec = [f16::ZERO; CODE_EMBEDDING_DIMENSION];
            cancel_vec[0] = f16::ONE;
            cancel_vec[1] = f16::from_bits(1);
            cancel_vec[2] = f16::ONE;

            for id in 0..count {
                let vec = if id == 0 {
                    [f16::ZERO; CODE_EMBEDDING_DIMENSION]
                } else if id == 1 {
                    [f16::NEG_ZERO; CODE_EMBEDDING_DIMENSION]
                } else if id == 2 {
                    cancel_vec
                } else if id % 13 == 0 && id < 520 {
                    tie_vec
                } else {
                    let mut v = [f16::ZERO; CODE_EMBEDDING_DIMENSION];
                    for slot in &mut v {
                        let f = ((next_u64() as i32) as f32) / (i32::MAX as f32);
                        *slot = f16::from_f32(f);
                    }
                    v
                };
                exact_scores.push(blink::cached_cosine(&vec, &query));
                vectors.extend_from_slice(&pack_vector(&vec));
            }

            let mut lexical = vec![-0.0_f64; count];
            for i in (0..count).step_by(7).take(260) {
                lexical[i] = ((i % 37) as f64) * 0.5 + 0.1;
            }
            let mut exact_set = HashSet::new();
            exact_set.insert(count - 1);
            exact_set.insert(count / 2);

            for lanes in [1usize, 4] {
                let budget = LaneBudget::new(lanes, 0);
                let (bnb_scores, pruned, _, _) = branch_and_bound_code_vectors(
                    &vectors,
                    count,
                    &query,
                    eps,
                    &lexical,
                    &exact_set,
                    &budget,
                    |_| Ok(()),
                )?;
                if count >= 600 {
                    assert!(pruned, "expected pruning for count={count} lanes={lanes}");
                }
                let mk_chunk = |id: usize| {
                    Ok(Chunk::new(
                        format!("file_{id}.rs"),
                        1,
                        2,
                        format!("fn f_{id}() {{}}"),
                    ))
                };
                let opts = RankingOptions {
                    provided_only: false,
                    result_limit: 50,
                    include_scores: true,
                    guarded: None,
                };
                let mut ref_trace = RankOrder::default();
                let ref_chunks = ranking::rank(
                    RankingOptions {
                        provided_only: opts.provided_only,
                        result_limit: opts.result_limit,
                        include_scores: opts.include_scores,
                        guarded: None,
                    },
                    &Candidates {
                        corpus_len: count,
                        lexical: &lexical,
                        semantic: &exact_scores,
                        supplied: &[],
                        exact: &exact_set,
                    },
                    mk_chunk,
                    Some(&mut ref_trace),
                )?;
                let mut bnb_trace = RankOrder::default();
                let bnb_chunks = ranking::rank(
                    opts,
                    &Candidates {
                        corpus_len: count,
                        lexical: &lexical,
                        semantic: &bnb_scores,
                        supplied: &[],
                        exact: &exact_set,
                    },
                    mk_chunk,
                    Some(&mut bnb_trace),
                )?;

                assert_eq!(bnb_trace.lexical, ref_trace.lexical);
                assert_eq!(bnb_trace.semantic, ref_trace.semantic);
                assert_eq!(bnb_trace.exact, ref_trace.exact);
                assert_eq!(bnb_trace.union, ref_trace.union);
                assert_eq!(bnb_trace.final_ids, ref_trace.final_ids);
                for &id in &ref_trace.union {
                    assert_eq!(
                        bnb_scores[id].to_bits(),
                        exact_scores[id].to_bits(),
                        "union score mismatch at id={id} count={count} lanes={lanes}"
                    );
                }
                assert_eq!(bnb_chunks.len(), ref_chunks.len());
                for (a, b) in bnb_chunks.iter().zip(&ref_chunks) {
                    assert_eq!(a.path, b.path);
                    let sa = a.scores.as_ref().expect("explain scores");
                    let sb = b.scores.as_ref().expect("explain scores");
                    assert_eq!(sa.bm25.to_bits(), sb.bm25.to_bits());
                    assert_eq!(sa.semantic.to_bits(), sb.semantic.to_bits());
                    assert_eq!(sa.bm25_relative.to_bits(), sb.bm25_relative.to_bits());
                    assert_eq!(sa.semantic_relative.to_bits(), sb.semantic_relative.to_bits());
                    assert_eq!(sa.fused.to_bits(), sb.fused.to_bits());
                    assert_eq!(sa.exact_identifier, sb.exact_identifier);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn branch_and_bound_rejects_non_finite_vectors() {
        let count = 9000usize;
        let query = [0.0625_f32; CODE_EMBEDDING_DIMENSION];
        let eps = blink::approx_error_bound(&query).expect("finite query");
        let lexical = vec![-0.0_f64; count];
        let exact = HashSet::new();
        for &bad_id in &[5usize, count - 1] {
            for &lanes in &[1usize, 4] {
                let mut vectors = vec![0u8; count * format09::CODE_VECTOR_BYTES];
                let off = bad_id * format09::CODE_VECTOR_BYTES + 254 * 2;
                vectors[off..off + 2].copy_from_slice(&0x7e01_u16.to_le_bytes());
                let budget = LaneBudget::new(lanes, 0);
                let err = branch_and_bound_code_vectors(
                    &vectors,
                    count,
                    &query,
                    eps,
                    &lexical,
                    &exact,
                    &budget,
                    |_| Ok(()),
                )
                .unwrap_err();
                assert!(
                    err.is::<CorruptRecord>(),
                    "expected CorruptRecord for bad_id={bad_id} lanes={lanes}: {err}"
                );
            }
        }
    }
}
