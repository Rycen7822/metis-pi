mod cold;
mod corpus;
mod diagnostics;
mod scoring;
mod text_pool;
mod warm;

use crate::{
    Args, Result,
    chunk::Chunk,
    index::{
        CorruptRecord, PolicyContext, ScopeIndex, ScopeIndexWriter, reuse::RebuildSource,
        storage::IndexCache,
    },
    lexical,
    models::{Assets, ModelChoice, ModelKind},
    ranking,
    service::ResidentState,
    source::{
        snapshot::{LaneBudget, SourceChanged, SourceSnapshot},
        watch::{PendingWatch, WatchOutcome},
    },
};
use corpus::{Corpus, Provided};
use scoring::Scorer;
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn ranking_options<'a>(
    args: &'a Args,
    kind: ModelKind,
    scope: &'a Path,
) -> ranking::RankingOptions<'a> {
    let guarded = (kind == ModelKind::Code && !args.stdin && args.rg_json.is_none()).then(|| {
        let root = if scope.is_dir() {
            scope
        } else {
            scope.parent().unwrap_or(scope)
        };
        (args.query.as_str(), root)
    });
    ranking::RankingOptions {
        provided_only: args.stdin,
        result_limit: args.count as usize,
        include_scores: args.explain,
        guarded,
    }
}

pub(crate) fn run(args: &Args, resident: Option<&ResidentState>) -> Result<Vec<Chunk>> {
    match search_once(args, resident) {
        Err(error) if error.is::<SourceChanged>() && !args.stdin => {
            crate::request::diagnostic(format_args!(
                "sgrep: source changed; retrying the complete request once"
            ));
            search_once(args, resident)
        }
        result => result,
    }
}

enum WarmOutcome {
    Hit(Vec<Chunk>),
    Miss {
        previous_source: Option<RebuildSource>,
        reset_trace: bool,
    },
}

fn warm_verify_lanes_from(len: u64, is_v09: bool, limit: usize) -> usize {
    if limit <= 1 {
        return 0;
    }
    if len < 1 << 20 {
        return 1;
    }
    if is_v09 {
        // Format09 scans vectors in a few ms while source verify dominates.
        return (limit - 1).max(1);
    }
    (limit / 2).max(1)
}

fn warm_verify_lanes(target: &Path, limit: usize) -> usize {
    if limit <= 1 {
        return 0;
    }
    let Ok(mut file) = std::fs::File::open(target) else {
        return 0;
    };
    let Ok(meta) = file.metadata() else {
        return 0;
    };
    let mut magic = [0u8; 8];
    let is_v09 = meta.len() >= 1 << 20
        && file.read_exact(&mut magic).is_ok()
        && &magic == b"SGREPS09";
    warm_verify_lanes_from(meta.len(), is_v09, limit)
}

fn warm_verify_lanes_for_index(index: &ScopeIndex, limit: usize) -> usize {
    warm_verify_lanes_from(index.mapped_len() as u64, index.is_v09(), limit)
}

fn finish_warm_hit(
    index: &ScopeIndex,
    hit: warm::CachedSearch,
    source_verify_us: u128,
    trace: &mut Option<diagnostics::RetrievalTrace>,
    started: std::time::Instant,
) -> Result<WarmOutcome> {
    diagnostics::check_scope(hit.work, index.len(), 0)?;
    diagnostics::finish(trace.take(), hit.work, index.len(), 0, true, || {
        serde_json::json!({
            "kind": "development_cli_stages_not_quality_or_cold_page_acceptance",
            "chunks": index.len(),
            "manifest_capture_us": 0,
            "source_snapshot_passes": 1,
            "cache_phases": hit.timings,
            "source_verify_us": source_verify_us,
            "search_total_us": started.elapsed().as_micros()
        })
    })?;
    Ok(WarmOutcome::Hit(hit.results))
}

#[allow(clippy::too_many_arguments)]
fn handle_warm_error(
    error: crate::Error,
    index: ScopeIndex,
    previous_scores: Option<Vec<f64>>,
    cached_scorer: &mut Option<Scorer>,
    resident: Option<&ResidentState>,
    target: &Path,
    path: &Path,
) -> Result<WarmOutcome> {
    if !error.is::<CorruptRecord>() && !error.is::<SourceChanged>() {
        return Err(error);
    }
    if let Some(res) = resident {
        res.watches.invalidate_scope(path);
        res.handles.evict_target(target);
    }
    crate::request::diagnostic(format_args!(
        "sgrep: cache miss during score consumption: {error}"
    ));
    if let Some(scorer) = cached_scorer {
        scorer.discard_cached_scores();
    }
    let previous_source = if error.is::<SourceChanged>()
        && let Some(scores) = previous_scores
    {
        RebuildSource::new(index, scores)?
    } else {
        None
    };
    Ok(WarmOutcome::Miss {
        previous_source,
        reset_trace: true,
    })
}

fn cache_verified_state(
    resident: Option<&ResidentState>,
    config: &IndexCache,
    target: &Path,
    path: &Path,
    choice: ModelChoice,
    index: &ScopeIndex,
    from_handle_cache: bool,
    pending_watch: Option<PendingWatch>,
    captured_dirs: Option<Vec<PathBuf>>,
) {
    let Some(res) = resident else {
        return;
    };
    let Ok(Some(post_ctx)) = PolicyContext::capture(config) else {
        return;
    };
    if !from_handle_cache {
        res.handles.insert(target, path, choice, index, &post_ctx);
    }
    if let (Some(pending), Some(dirs)) = (pending_watch, captured_dirs)
        && let Some(watcher) = pending.finish(
            &dirs,
            post_ctx.exclude_key(),
            Arc::new(index.source_snapshot().clone()),
            index.snapshot_gen(),
        )
    {
        res.watches.insert(watcher);
    }
}

#[allow(clippy::too_many_arguments)]
fn try_watched_warm_hit(
    index: ScopeIndex,
    args: &Args,
    path: &Path,
    target: &Path,
    assets: &Assets,
    res: &ResidentState,
    exclude_key: &crate::source::watch::ExcludeKey,
    exclude: &(impl Fn(&Path) -> bool + Sync),
    cached_scorer: &mut Option<Scorer>,
    trace: &mut Option<diagnostics::RetrievalTrace>,
    limit: usize,
    started: std::time::Instant,
) -> Result<std::result::Result<WarmOutcome, ScopeIndex>> {
    let pre_started = std::time::Instant::now();
    match res
        .watches
        .verify(path, exclude_key, index.source_snapshot(), index.snapshot_gen())?
    {
        WatchOutcome::Verified => {
            let pre_us = pre_started.elapsed().as_micros();
            let budget = LaneBudget::new(limit, 0);
            let outcome = match warm::score(
                &index,
                args,
                path,
                assets,
                Some(&res.models),
                cached_scorer,
                trace.as_mut(),
                &budget,
            ) {
                Ok(hit) => {
                    let post_started = std::time::Instant::now();
                    let verified = match res.watches.verify(
                        path,
                        exclude_key,
                        index.source_snapshot(),
                        index.snapshot_gen(),
                    )? {
                        WatchOutcome::Verified => Ok(()),
                        WatchOutcome::Changed => Err(SourceChanged.into()),
                        WatchOutcome::Fallback => index.verify_source(path, exclude),
                    };
                    match verified {
                        Ok(()) => finish_warm_hit(
                            &index,
                            hit,
                            pre_us + post_started.elapsed().as_micros(),
                            trace,
                            started,
                        ),
                        Err(error) => handle_warm_error(
                            error,
                            index,
                            Some(hit.similarities),
                            cached_scorer,
                            Some(res),
                            target,
                            path,
                        ),
                    }
                }
                Err(error) => handle_warm_error(
                    error,
                    index,
                    None,
                    cached_scorer,
                    Some(res),
                    target,
                    path,
                ),
            }?;
            Ok(Ok(outcome))
        }
        WatchOutcome::Changed => {
            let budget = LaneBudget::new(limit, 0);
            let outcome = match warm::score_for_rebuild(
                &index,
                args,
                assets,
                Some(&res.models),
                cached_scorer,
                &budget,
            ) {
                Ok(similarities) => handle_warm_error(
                    SourceChanged.into(),
                    index,
                    similarities,
                    cached_scorer,
                    Some(res),
                    target,
                    path,
                ),
                Err(error) => handle_warm_error(
                    error,
                    index,
                    None,
                    cached_scorer,
                    Some(res),
                    target,
                    path,
                ),
            }?;
            Ok(Ok(outcome))
        }
        WatchOutcome::Fallback => Ok(Err(index)),
    }
}

#[allow(clippy::too_many_arguments)]
fn try_warm_cache(
    config: &IndexCache,
    args: &Args,
    path: &Path,
    assets: &Assets,
    resident: Option<&ResidentState>,
    policy_ctx: Option<&PolicyContext>,
    terms: &[String],
    exclude: &(impl Fn(&Path) -> bool + Sync),
    cached_scorer: &mut Option<Scorer>,
    trace: &mut Option<diagnostics::RetrievalTrace>,
    started: std::time::Instant,
) -> Result<WarmOutcome> {
    let target = config.target(path, args.model);
    let limit = crate::request::computing_threads();
    let resident_models = resident.map(|r| &r.models);
    let exclude_key = policy_ctx.map(PolicyContext::exclude_key);

    let mut cached_index = match (resident, policy_ctx) {
        (Some(res), Some(ctx)) => match res
            .handles
            .try_open(&target, path, assets, args.model, terms, ctx)
        {
            Ok(index) => index,
            Err(error) => {
                crate::request::check()?;
                res.handles.evict_target(&target);
                crate::request::diagnostic(format_args!("sgrep: cache miss: {error}"));
                None
            }
        },
        _ => None,
    };

    // Fast daemon path: verified handle + armed inotify watcher -> all lanes score immediately.
    if let (Some(res), Some(ek), Some(index)) = (resident, exclude_key.as_ref(), cached_index.take())
    {
        match try_watched_warm_hit(
            index,
            args,
            path,
            &target,
            assets,
            res,
            ek,
            exclude,
            cached_scorer,
            trace,
            limit,
            started,
        )? {
            Ok(outcome) => return Ok(outcome),
            Err(index) => cached_index = Some(index),
        }
    }

    let bg_lanes = match &cached_index {
        Some(index) => warm_verify_lanes_for_index(index, limit),
        None => warm_verify_lanes(&target, limit),
    };
    let budget = LaneBudget::new(limit, bg_lanes);
    let abort = AtomicBool::new(false);
    let context = crate::request::current();
    let arm_watch = resident.is_some();
    std::thread::scope(|scope| {
        let mut bg_verify = if bg_lanes > 0 {
            match std::thread::Builder::new()
                .name("semantic-verify".into())
                .spawn_scoped(scope, || {
                    let run = || {
                        if arm_watch {
                            let pending = PendingWatch::begin(path, exclude, Some(&abort));
                            let captured = SourceSnapshot::capture_budgeted_with_dirs(
                                path,
                                exclude,
                                bg_lanes,
                                Some(&abort),
                            );
                            (pending, captured)
                        } else {
                            let captured = SourceSnapshot::capture_budgeted(
                                path,
                                exclude,
                                bg_lanes,
                                Some(&abort),
                            )
                            .map(|snap| (snap, Vec::new()));
                            (None, captured)
                        }
                    };
                    let result = match context {
                        Some(ctx) => crate::request::enter(ctx, run),
                        None => run(),
                    };
                    budget.release();
                    result
                }) {
                Ok(handle) => Some(handle),
                Err(_) => {
                    budget.release();
                    None
                }
            }
        } else {
            None
        };
        let (index, from_handle_cache) = match cached_index {
            Some(index) => (index, true),
            None => match ScopeIndex::open(
                config, &target, path, assets, args.model, terms, &budget,
            ) {
                Ok(index) => (index, false),
                Err(error) => {
                    if let Some(handle) = bg_verify.take() {
                        abort.store(true, Ordering::Release);
                        let _ = handle.join();
                    }
                    if target.exists() {
                        crate::request::diagnostic(format_args!("sgrep: cache miss: {error}"));
                    }
                    return Ok(WarmOutcome::Miss {
                        previous_source: None,
                        reset_trace: false,
                    });
                }
            },
        };
        let (error, previous_scores) = match warm::score(
            &index,
            args,
            path,
            assets,
            resident_models,
            cached_scorer,
            trace.as_mut(),
            &budget,
        ) {
            Ok(hit) => {
                // Scores and trace stay provisional until the complete source snapshot matches.
                let verify_started = std::time::Instant::now();
                let (pending_watch, dirs_out, verified) = match bg_verify.take() {
                    Some(handle) => match handle.join() {
                        Ok((pending, Ok((snap, dirs)))) => {
                            (pending, Some(dirs), index.verify_captured(Ok(snap)))
                        }
                        Ok((_, Err(err))) => (None, None, index.verify_captured(Err(err))),
                        Err(_) => (None, None, Err("source verify worker panicked".into())),
                    },
                    None if arm_watch => {
                        let pending = PendingWatch::begin(path, exclude, None);
                        match SourceSnapshot::capture_budgeted_with_dirs(path, exclude, 1, None) {
                            Ok((snap, dirs)) => {
                                (pending, Some(dirs), index.verify_captured(Ok(snap)))
                            }
                            Err(err) => (None, None, index.verify_captured(Err(err))),
                        }
                    }
                    None => (None, None, index.verify_source(path, exclude)),
                };
                match verified {
                    Ok(()) => {
                        let source_verify_us = verify_started.elapsed().as_micros();
                        cache_verified_state(
                            resident,
                            config,
                            &target,
                            path,
                            args.model,
                            &index,
                            from_handle_cache,
                            pending_watch,
                            dirs_out,
                        );
                        return finish_warm_hit(&index, hit, source_verify_us, trace, started);
                    }
                    Err(error) => (error, Some(hit.similarities)),
                }
            }
            Err(error) => {
                if let Some(handle) = bg_verify.take() {
                    abort.store(true, Ordering::Release);
                    let _ = handle.join();
                }
                (error, None)
            }
        };
        handle_warm_error(
            error,
            index,
            previous_scores,
            cached_scorer,
            resident,
            &target,
            path,
        )
    })
}

struct ColdPrepared {
    corpus: Corpus,
    lexical: Vec<f64>,
    kind: ModelKind,
    scorer: Scorer,
    index_writer: Option<ScopeIndexWriter>,
    similarities: Vec<f64>,
    scoring_source_peak: usize,
    source_ready: std::time::Instant,
    model_ready: std::time::Instant,
    documents_ready: std::time::Instant,
}

fn finish_empty_scope(
    trace: Option<diagnostics::RetrievalTrace>,
    cached_scorer: Option<&Scorer>,
    started: std::time::Instant,
) -> Result<Vec<Chunk>> {
    let work = cached_scorer.map(Scorer::work).unwrap_or_default();
    diagnostics::finish(trace, work, 0, 0, false, || {
        serde_json::json!({"chunks": 0, "search_total_us": started.elapsed().as_micros()})
    })?;
    Ok(Vec::new())
}

fn search_once(args: &Args, resident: Option<&ResidentState>) -> Result<Vec<Chunk>> {
    let started = std::time::Instant::now();
    let resident_models = resident.map(|r| &r.models);
    let mut terms = lexical::lexical_terms(&args.query);
    terms.sort();
    terms.dedup();
    if terms.is_empty() {
        return Err("query has no searchable words".into());
    }
    let path = args.path.canonicalize()?;
    if !path.is_file() && !path.is_dir() {
        return Err("not a file or directory".into());
    }
    let assets = Assets::new(args.cache_dir.as_deref(), args.fresh_assets)?;
    let mut trace = diagnostics::RetrievalTrace::from_env(&args.query, args.stdin)?;
    let index_cache = IndexCache::new(args.cache_dir.as_deref())?;
    let policy_ctx = match (resident, index_cache.as_ref()) {
        (Some(_), Some(ic)) => PolicyContext::capture(ic)?,
        _ => None,
    };
    if let (Some(res), Some(ctx)) = (resident, policy_ctx.as_ref()) {
        res.handles.check_policy(ctx);
    }
    let filter = index_cache
        .as_ref()
        .map(IndexCache::source_filter)
        .unwrap_or_default();
    let exclude = |path: &Path| filter.excludes(path);
    let cache = index_cache.as_ref().filter(|cache| {
        cache.max_bytes > 0
            && !args.no_cache
            && !args.fresh_assets
            && !args.stdin
            && args.rg_json.is_none()
    });
    if let Some(res) = resident
        && args.refresh_cache
    {
        if let Some(config) = cache {
            res.handles.evict_target(&config.target(&path, args.model));
        }
        res.watches.invalidate_scope(&path);
    }
    let mut cached_scorer = None;
    let mut previous_source = None;
    if let Some(config) = cache
        && !args.refresh_cache
    {
        match try_warm_cache(
            config,
            args,
            &path,
            &assets,
            resident,
            policy_ctx.as_ref(),
            &terms,
            &exclude,
            &mut cached_scorer,
            &mut trace,
            started,
        )? {
            WarmOutcome::Hit(results) => return Ok(results),
            WarmOutcome::Miss {
                previous_source: previous,
                reset_trace,
            } => {
                previous_source = previous;
                if reset_trace {
                    trace = diagnostics::RetrievalTrace::from_env(&args.query, args.stdin)?;
                }
            }
        }
    }
    let provided = if args.stdin {
        Provided::StdinOnly
    } else if let Some(input) = args.rg_json.as_deref() {
        Provided::Extra(input)
    } else {
        Provided::None
    };
    let mut discovered = None;
    let use_single_pass = if matches!(provided, Provided::None) && previous_source.is_none() {
        let (root, names) = crate::source::snapshot::discover_files(&path, &exclude)?;
        if names.is_empty() {
            Corpus::empty_scope(&path)?.verify(&path, &exclude)?;
            return finish_empty_scope(trace, cached_scorer.as_ref(), started);
        }
        let code_ready = cold::probe_code_candidate(root, &names, args.model)?;
        discovered = Some((root, names));
        code_ready
    } else {
        false
    };
    let prepared = if use_single_pass {
        let (root, names) = discovered.take().expect("discovered scope files");
        let source_ready = std::time::Instant::now();
        let kind = ModelKind::Code;
        let mut scorer = match cached_scorer {
            Some(scorer) if scorer.kind() == kind => scorer,
            _ => Scorer::open(kind, &args.query, &assets, resident_models)?,
        };
        let model_ready = std::time::Instant::now();
        let mut index_writer = if let Some(config) = cache {
            if let Some(res) = resident {
                res.handles.clear();
                res.watches.invalidate_scope(&path);
            }
            let empty_snapshot = SourceSnapshot {
                scope: Vec::new(),
                files: Vec::new(),
            };
            Some(ScopeIndexWriter::begin(
                config,
                &config.target(&path, args.model),
                empty_snapshot,
                &assets,
                kind,
                false,
            )?)
        } else {
            None
        };
        let (corpus, similarities, scoring_source_peak) = cold::build_code_scope(
            root,
            &names,
            &args.query,
            &path,
            &terms,
            &mut scorer,
            &mut index_writer,
        )?;
        if corpus.len() == 0 || (args.model == ModelChoice::Auto && corpus.prose_only) {
            return Err(SourceChanged.into());
        }
        if let (Some(writer), Some(snapshot)) =
            (index_writer.as_mut(), corpus.source_snapshot.as_ref())
        {
            writer.set_source_metadata(snapshot.clone(), corpus.prose_only);
        }
        let lexical = corpus.lexical(terms.len());
        let documents_ready = std::time::Instant::now();
        ColdPrepared {
            corpus,
            lexical,
            kind,
            scorer,
            index_writer,
            similarities,
            scoring_source_peak,
            source_ready,
            model_ready,
            documents_ready,
        }
    } else {
        let mut scan = |previous: &mut Option<RebuildSource>| {
            Corpus::scan(
                &args.query,
                provided,
                &path,
                &exclude,
                &terms,
                previous,
                discovered.take(),
            )
        };
        let corpus = match scan(&mut previous_source) {
            Err(error) if error.is::<CorruptRecord>() => {
                crate::request::diagnostic(format_args!("sgrep: record reuse unavailable: {error}"));
                previous_source = None;
                scan(&mut previous_source)?
            }
            result => result?,
        };
        let source_snapshot = corpus.source_snapshot.as_ref();
        if corpus.len() == 0 {
            corpus.verify(&path, &exclude)?;
            return finish_empty_scope(trace, cached_scorer.as_ref(), started);
        }
        let lexical = corpus.lexical(terms.len());
        let source_ready = std::time::Instant::now();
        let kind = args.model.resolve(corpus.prose_only);
        let mut scorer = match cached_scorer {
            Some(scorer) if scorer.kind() == kind => scorer,
            _ => Scorer::open(kind, &args.query, &assets, resident_models)?,
        };
        let model_ready = std::time::Instant::now();
        let mut index_writer =
            if let (Some(config), Some(source_snapshot)) = (cache, source_snapshot) {
                if let Some(res) = resident {
                    res.handles.clear();
                    res.watches.invalidate_scope(&path);
                }
                let mut index_writer = ScopeIndexWriter::begin(
                    config,
                    &config.target(&path, args.model),
                    source_snapshot.clone(),
                    &assets,
                    kind,
                    corpus.prose_only,
                )?;
                index_writer.reuse_records(previous_source);
                Some(index_writer)
            } else {
                None
            };
        let (similarities, scoring_source_peak) =
            cold::score(&corpus, &mut scorer, &mut index_writer)?;
        let documents_ready = std::time::Instant::now();
        ColdPrepared {
            corpus,
            lexical,
            kind,
            scorer,
            index_writer,
            similarities,
            scoring_source_peak,
            source_ready,
            model_ready,
            documents_ready,
        }
    };
    let ColdPrepared {
        corpus,
        lexical,
        kind,
        scorer,
        index_writer,
        similarities,
        scoring_source_peak,
        source_ready,
        model_ready,
        documents_ready,
    } = prepared;
    let scope_chunks = if args.stdin { 0 } else { corpus.corpus_len };
    let extra_chunks = corpus.len() - scope_chunks;
    let work = scorer.work();
    diagnostics::check_scope(work, scope_chunks, extra_chunks)?;
    let exact = corpus.exact();
    let mut reader = corpus::ChunkReader::for_ranking();
    let result = diagnostics::rank(
        ranking_options(args, kind, &path),
        ranking::Candidates {
            corpus_len: corpus.corpus_len,
            lexical: &lexical,
            semantic: &similarities,
            supplied: &corpus.supplied,
            exact: &exact,
        },
        |i| reader.chunk(&corpus, i),
        trace.as_mut(),
    )?;
    drop(reader);
    corpus.verify(&path, &exclude)?;
    if let Some(index_writer) = index_writer {
        if let Err(error) = index_writer.finish(scope_chunks) {
            crate::request::diagnostic(format_args!(
                "sgrep: complete index not published; search result retained: {error}"
            ));
        }
    }
    diagnostics::finish(trace, work, scope_chunks, extra_chunks, false, || {
        serde_json::json!({
            "kind": "development_cli_stages_not_quality_or_cold_page_acceptance",
            "chunks": similarities.len(),
            "streamed_source": true,
            "source_metadata_estimate_bytes": corpus.metadata_bytes,
            "source_retained_buffer_peak_bytes": corpus.source_peak_bytes.max(scoring_source_peak),
            "source_lexical_us": source_ready.duration_since(started).as_micros(),
            "model_query_init_us": model_ready.duration_since(source_ready).as_micros(),
            "documents_us": documents_ready.duration_since(model_ready).as_micros(),
            "exact_rank_us": documents_ready.elapsed().as_micros(),
            "search_total_us": started.elapsed().as_micros()
        })
    })?;
    Ok(result)
}

pub(crate) fn check_runtime() -> Result<()> {
    let assets = Assets::new(None, false)?;
    for model in [ModelKind::Text, ModelKind::Code] {
        let mut scorer = Scorer::open(model, "runtime installation", &assets, None)?;
        let document = std::sync::Arc::new(Chunk::new(
            "runtime.txt".into(),
            1,
            1,
            "Prepared CPU model installation.".into(),
        ));
        let score = scorer
            .score_documents_to(&[document], None)?
            .pop()
            .ok_or("missing runtime check score")?;
        if !score.is_finite() {
            return Err("ARTIFACT_MISMATCH: runtime check produced a non-finite score".into());
        }
    }
    Ok(())
}
