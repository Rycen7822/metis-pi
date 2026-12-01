use super::{
    diagnostics::{self, RetrievalTrace},
    ranking_options,
    scoring::{Scorer, Work},
};
use crate::{
    Args, Result,
    chunk::Chunk,
    index::{OpenTimings, ScopeIndex},
    models::{Assets, ResidentModels},
    ranking,
    source::snapshot::LaneBudget,
};
use serde::Serialize;
use std::{path::Path, time::Instant};

#[derive(Serialize)]
pub(super) struct HitTimings {
    #[serde(flatten)]
    open: OpenTimings,
    model_query_init_us: u128,
    semantic_lexical_us: u128,
    rank_us: u128,
    scan_worker_limit: usize,
    scan_batches: usize,
}

pub(super) struct CachedSearch {
    pub results: Vec<Chunk>,
    pub work: Work,
    pub timings: HitTimings,
    pub similarities: Vec<f64>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn score(
    index: &ScopeIndex,
    args: &Args,
    scope: &Path,
    assets: &Assets,
    resident: Option<&ResidentModels>,
    request_scorer: &mut Option<Scorer>,
    trace: Option<&mut RetrievalTrace>,
    budget: &LaneBudget,
) -> Result<CachedSearch> {
    let query_started = Instant::now();
    let kind = index.model();
    let scorer = request_scorer.insert(Scorer::open(kind, &args.query, assets, resident)?);
    let scan_started = Instant::now();
    let mut scan = index.scan(&args.query)?;
    let exact_all = trace.is_some() || args.stdin || args.rg_json.is_some();
    let (similarities, pruned) = scorer.score_scope_for_ranking(&mut scan, budget, exact_all)?;
    let mut scanned = scan.finish(budget)?;
    let rank_started = Instant::now();
    let results = diagnostics::rank(
        ranking_options(args, kind, scope),
        ranking::Candidates {
            corpus_len: index.len(),
            lexical: &scanned.lexical,
            semantic: &similarities,
            supplied: &[],
            exact: &scanned.exact,
        },
        |id| scanned.chunks.read(id),
        trace,
    )?;
    scanned.chunks.release()?;
    // Pruned scans omit non-candidate exact scores; clear similarities so SourceChanged
    // rebuilds never consume unverified scores in RebuildSource.
    let reusable_similarities = if pruned { Vec::new() } else { similarities };
    Ok(CachedSearch {
        results,
        work: scorer.work(),
        similarities: reusable_similarities,
        timings: HitTimings {
            open: index.open_timings(),
            model_query_init_us: scan_started.duration_since(query_started).as_micros(),
            semantic_lexical_us: rank_started.duration_since(scan_started).as_micros(),
            rank_us: rank_started.elapsed().as_micros(),
            scan_worker_limit: scanned.workers,
            scan_batches: scanned.batches,
        },
    })
}

pub(super) fn score_for_rebuild(
    index: &ScopeIndex,
    args: &Args,
    assets: &Assets,
    resident: Option<&ResidentModels>,
    request_scorer: &mut Option<Scorer>,
    budget: &LaneBudget,
) -> Result<Option<Vec<f64>>> {
    if !crate::index::reuse::RebuildSource::supports(index) {
        return Ok(None);
    }
    let scorer = request_scorer.insert(Scorer::open(index.model(), &args.query, assets, resident)?);
    let mut scan = index.scan(&args.query)?;
    let (similarities, _) = scorer.score_scope_for_ranking(&mut scan, budget, true)?;
    Ok(Some(similarities))
}
