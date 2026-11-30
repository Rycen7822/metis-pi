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
    models::{Assets, ModelKind, ResidentModels},
    ranking,
    source::snapshot::SourceChanged,
};
use corpus::{Corpus, Provided};
use scoring::Scorer;
use std::path::Path;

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
        let target = config.target(&path, args.model);
        match ScopeIndex::open(config, &target, &path, &assets, args.model, &terms) {
            Ok(index) => {
                let (error, previous_scores) = match warm::score(
                    &index,
                    args,
                    &path,
                    &assets,
                    resident,
                    &mut cached_scorer,
                    trace.as_mut(),
                ) {
                    Ok(hit) => {
                        // Scores and trace stay provisional until the complete source snapshot matches.
                        let verify_started = std::time::Instant::now();
                        match index.verify_source(&path, &exclude) {
                            Ok(()) => {
                                let source_verify_us = verify_started.elapsed().as_micros();
                                diagnostics::check_scope(hit.work, index.len(), 0)?;
                                diagnostics::finish(trace, hit.work, index.len(), 0, true, || {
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
                                return Ok(hit.results);
                            }
                            Err(error) => (error, Some(hit.similarities)),
                        }
                    }
                    Err(error) => (error, None),
                };
                if !error.is::<CorruptRecord>() && !error.is::<SourceChanged>() {
                    return Err(error);
                }
                crate::request::diagnostic(format_args!(
                    "sgrep: cache miss during score consumption: {error}"
                ));
                if let Some(scorer) = &mut cached_scorer {
                    scorer.discard_cached_scores();
                }
                if error.is::<SourceChanged>()
                    && let Some(scores) = previous_scores
                {
                    previous_source = RebuildSource::new(index, scores)?;
                }
                trace = diagnostics::RetrievalTrace::from_env(&args.query, args.stdin)?;
            }
            Err(error) if target.exists() => {
                crate::request::diagnostic(format_args!("sgrep: cache miss: {error}"))
            }
            Err(_) => {}
        }
    }
    let provided = if args.stdin {
        Provided::StdinOnly
    } else if let Some(input) = args.rg_json.as_deref() {
        Provided::Extra(input)
    } else {
        Provided::None
    };
    let scan = |previous: &mut Option<RebuildSource>| {
        Corpus::scan(&args.query, provided, &path, &exclude, &terms, previous)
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
        let work = cached_scorer.as_ref().map(Scorer::work).unwrap_or_default();
        diagnostics::finish(
            trace,
            work,
            0,
            0,
            false,
            || serde_json::json!({"chunks": 0, "search_total_us": started.elapsed().as_micros()}),
        )?;
        return Ok(Vec::new());
    }
    let scope_chunks = if args.stdin { 0 } else { corpus.corpus_len };
    let extra_chunks = corpus.len() - scope_chunks;
    let lexical = corpus.lexical(terms.len());
    let source_ready = std::time::Instant::now();
    let kind = args.model.resolve(corpus.prose_only);
    let mut scorer = match cached_scorer {
        Some(scorer) if scorer.kind() == kind => scorer,
        _ => Scorer::open(kind, &args.query, &assets, resident)?,
    };
    let model_ready = std::time::Instant::now();
    let mut index_writer = if let (Some(config), Some(source_snapshot)) = (cache, source_snapshot) {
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
    let (similarities, scoring_source_peak) = cold::score(&corpus, &mut scorer, &mut index_writer)?;
    let documents_ready = std::time::Instant::now();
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
