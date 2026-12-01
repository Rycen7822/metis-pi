mod pipeline;

pub(super) use pipeline::{PARALLEL_MIN_FILES, build_code_scope, probe_code_candidate, scan_scope};

use super::{
    corpus::{ChunkReader, Corpus},
    scoring::{MAX_BATCH_DOCUMENTS, Scorer},
};
use crate::{Result, chunk::Chunk, index::ScopeIndexWriter, models::ModelKind};
use std::sync::Arc;

fn score_pending(
    scorer: &mut Scorer,
    writer: &mut Option<ScopeIndexWriter>,
    pending: &mut Vec<Chunk>,
    similarities: &mut Vec<f64>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let chunks = std::mem::take(pending);
    let writer = writer.as_mut().and_then(ScopeIndexWriter::active);
    let chunks: Vec<_> = chunks.into_iter().map(Arc::new).collect();
    let scores = match writer {
        Some(writer) => scorer.score_documents_to(
            &chunks,
            Some(&mut |chunk, vector| writer.append(chunk, vector)),
        )?,
        None => scorer.score_documents_to(&chunks, None)?,
    };
    similarities.extend(scores);
    Ok(())
}

pub(super) fn score(
    corpus: &Corpus,
    scorer: &mut Scorer,
    index_writer: &mut Option<ScopeIndexWriter>,
) -> Result<(Vec<f64>, usize)> {
    let mut similarities = Vec::with_capacity(corpus.len());
    // Text workers need at least two full batches to be reused within this request.
    let batch_text = scorer.kind() == ModelKind::Text && corpus.len() >= 2 * MAX_BATCH_DOCUMENTS;
    let source_batch_size = match scorer.kind() {
        ModelKind::Text if batch_text => MAX_BATCH_DOCUMENTS,
        ModelKind::Text => 1,
        ModelKind::Code => MAX_BATCH_DOCUMENTS,
    };
    let mut pending = Vec::with_capacity(source_batch_size);
    const MAX_TEXT_SOURCE_BYTES: usize = 64 * 1024;
    let mut pending_source_bytes = 0;
    let mut buffered_source_peak = 0;
    let mut reader = ChunkReader::default();
    for id in 0..corpus.len() {
        if let Some((record, range)) = corpus.reused(id).filter(|_| index_writer.is_some()) {
            // Seal new records before a reused record so the scope retains corpus order.
            score_pending(scorer, index_writer, &mut pending, &mut similarities)?;
            pending_source_bytes = 0;
            if let Some(score) = index_writer
                .as_mut()
                .ok_or("missing index writer")?
                .reuse_record(record, range, || reader.chunk(corpus, id))?
            {
                scorer.accept_reused_score()?;
                similarities.push(score);
                continue;
            }
        }
        let chunk = match reader.chunk(corpus, id) {
            Ok(chunk) => chunk,
            Err(error) => {
                if batch_text {
                    // A later pre-read must not mask an earlier encode/record error.
                    score_pending(scorer, index_writer, &mut pending, &mut similarities)?;
                }
                return Err(error);
            }
        };
        let buffered: usize = pending
            .iter()
            .map(|chunk| chunk.path.capacity() + chunk.content.capacity())
            .sum();
        buffered_source_peak = buffered_source_peak.max(
            reader.retained_bytes() + buffered + chunk.path.capacity() + chunk.content.capacity(),
        );
        if batch_text {
            let source_bytes = chunk.path.len() + chunk.content.len();
            if !pending.is_empty() && pending_source_bytes + source_bytes > MAX_TEXT_SOURCE_BYTES {
                score_pending(scorer, index_writer, &mut pending, &mut similarities)?;
                pending_source_bytes = 0;
            }
            pending_source_bytes += source_bytes;
        }
        pending.push(chunk);
        if pending.len() == source_batch_size
            || (batch_text && pending_source_bytes >= MAX_TEXT_SOURCE_BYTES)
        {
            score_pending(scorer, index_writer, &mut pending, &mut similarities)?;
            pending_source_bytes = 0;
        }
    }
    let scoring_source_peak = reader.peak.max(buffered_source_peak);
    drop(reader);
    score_pending(scorer, index_writer, &mut pending, &mut similarities)?;
    Ok((similarities, scoring_source_peak))
}
