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
        CorruptRecord, ScopeIndex, ScopeIndexWriter, reuse::RebuildSource, storage::IndexCache,
    },
    lexical,
    models::{Assets, ModelChoice, ModelKind, ResidentModels},
    ranking,
    source::snapshot::{LaneBudget, SourceChanged, SourceSnapshot},
};
use corpus::{Corpus, Provided};
use scoring::Scorer;
use std::{
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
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

pub(crate) fn run(args: &Args, resident: Option<&ResidentModels>) -> Result<Vec<Chunk>> {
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
    if meta.len() < 1 << 20 {
        return 1;
    }
    let mut magic = [0u8; 8];
    if file.read_exact(&mut magic).is_ok() && &magic == b"SGREPS09" {
        // Format09 scans vectors in a few ms while source verify dominates.
        return (limit - 1).max(1);
    }
    (limit / 2).max(1)
}

#[allow(clippy::too_many_arguments)]
fn try_warm_cache(
    config: &IndexCache,
    args: &Args,
    path: &Path,
    assets: &Assets,
    resident: Option<&ResidentModels>,
    terms: &[String],
    exclude: &(impl Fn(&Path) -> bool + Sync),
    cached_scorer: &mut Option<Scorer>,
    trace: &mut Option<diagnostics::RetrievalTrace>,
    started: std::time::Instant,
) -> Result<WarmOutcome> {
    let target = config.target(path, args.model);
    let limit = crate::request::computing_threads();
    let bg_lanes = warm_verify_lanes(&target, limit);
    let budget = LaneBudget::new(limit, bg_lanes);
    let abort = AtomicBool::new(false);
    let context = crate::request::current();
    std::thread::scope(|scope| {
        let mut bg_verify = if bg_lanes > 0 {
            match std::thread::Builder::new()
                .name("semantic-verify".into())
                .spawn_scoped(scope, || {
                    let run = || {
                        SourceSnapshot::capture_budgeted(path, exclude, bg_lanes, Some(&abort))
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
        let index = match ScopeIndex::open(
            config, &target, path, assets, args.model, terms, &budget,
        ) {
            Ok(index) => index,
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
        };
        let (error, previous_scores) = match warm::score(
            &index,
            args,
            path,
            assets,
            resident,
            cached_scorer,
            trace.as_mut(),
            &budget,
        ) {
            Ok(hit) => {
                // Scores and trace stay provisional until the complete source snapshot matches.
                let verify_started = std::time::Instant::now();
                let verified = match bg_verify.take() {
                    Some(handle) => match handle.join() {
                        Ok(captured) => index.verify_captured(captured),
                        Err(_) => Err("source verify worker panicked".into()),
                    },
                    None => index.verify_source(path, exclude),
                };
                match verified {
                    Ok(()) => {
                        let source_verify_us = verify_started.elapsed().as_micros();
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
                        return Ok(WarmOutcome::Hit(hit.results));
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
        if !error.is::<CorruptRecord>() && !error.is::<SourceChanged>() {
            return Err(error);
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

fn search_once(args: &Args, resident: Option<&ResidentModels>) -> Result<Vec<Chunk>> {
    let started = std::time::Instant::now();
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
            _ => Scorer::open(kind, &args.query, &assets, resident)?,
        };
        let model_ready = std::time::Instant::now();
        let mut index_writer = if let Some(config) = cache {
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
            _ => Scorer::open(kind, &args.query, &assets, resident)?,
        };
        let model_ready = std::time::Instant::now();
        let mut index_writer =
            if let (Some(config), Some(source_snapshot)) = (cache, source_snapshot) {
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
