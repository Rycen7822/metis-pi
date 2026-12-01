use crate::{
    Result,
    chunk::Chunk,
    index::ScopeScan,
    models::{
        self, Assets, CODE_EMBEDDING_DIMENSION, DocumentVector, ModelKind, ResidentModels,
        TEXT_EMBEDDING_DIMENSION, blink,
    },
    request,
    source::snapshot::LaneBudget,
};
use metis_bekko as bekko;
use std::{ops::ControlFlow, sync::Arc};

pub(super) const MAX_BATCH_DOCUMENTS: usize = 4;
type DocumentSink<'a> = dyn FnMut(&Chunk, DocumentVector<'_>) -> Result<ControlFlow<()>> + 'a;

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct Work {
    pub model: Option<ModelKind>,
    pub query_encoder_calls: usize,
    pub query_encoded_tokens: usize,
    pub query_scored_rows: usize,
    pub semantic_scored_chunks: usize,
    pub actual_encoded_chunks: usize,
    pub actual_encoded_windows: usize,
    pub actual_encoded_batches: usize,
    pub actual_encoded_tokens: usize,
    pub scored_document_tokens: usize,
    pub discarded_cached_chunks: usize,
    pub discarded_cached_document_tokens: usize,
    pub reused_scored_chunks: usize,
    pub reused_scored_document_tokens: usize,
}

impl Work {
    fn query(model: ModelKind, tokens: usize) -> Self {
        Self {
            model: Some(model),
            query_encoder_calls: 1,
            query_encoded_tokens: tokens,
            query_scored_rows: 1,
            ..Self::default()
        }
    }

    fn encoded(&mut self, tokens: usize) {
        self.actual_encoded_chunks += 1;
        self.actual_encoded_windows += 1;
        self.actual_encoded_batches += 1;
        self.actual_encoded_tokens += tokens;
    }

    fn scored(&mut self) {
        self.semantic_scored_chunks += 1;
        self.scored_document_tokens += 1;
    }
}

pub(super) struct Scorer {
    model: QueryModel,
    work: Work,
}

enum QueryModel {
    Text {
        encoder: Arc<bekko::Encoder>,
        pool: super::text_pool::Pool,
        query: [f32; TEXT_EMBEDDING_DIMENSION],
    },
    Code {
        encoder: Arc<blink::Encoder>,
        query: Box<[f32; CODE_EMBEDDING_DIMENSION]>,
    },
}

impl Scorer {
    pub(super) fn open(
        kind: ModelKind,
        query: &str,
        assets: &Assets,
        resident: Option<&ResidentModels>,
    ) -> Result<Self> {
        request::check()?;
        let (model, tokens) = match kind {
            ModelKind::Text => {
                let encoder = models::text(assets, resident)?;
                let (query, tokens) = encoder.encode(query)?;
                (
                    QueryModel::Text {
                        encoder,
                        pool: super::text_pool::Pool::default(),
                        query,
                    },
                    tokens,
                )
            }
            ModelKind::Code => {
                let encoder = models::code(assets, resident)?;
                let (query, tokens) = encoder.encode(query)?;
                (
                    QueryModel::Code {
                        encoder,
                        query: Box::new(query),
                    },
                    tokens,
                )
            }
        };
        Ok(Self {
            model,
            work: Work::query(kind, tokens),
        })
    }

    pub fn kind(&self) -> ModelKind {
        match self.model {
            QueryModel::Text { .. } => ModelKind::Text,
            QueryModel::Code { .. } => ModelKind::Code,
        }
    }

    pub fn work(&self) -> Work {
        self.work
    }

    pub(super) fn code_parts(
        &self,
    ) -> Option<(Arc<blink::Encoder>, [f32; CODE_EMBEDDING_DIMENSION])> {
        match &self.model {
            QueryModel::Code { encoder, query } => Some((Arc::clone(encoder), **query)),
            QueryModel::Text { .. } => None,
        }
    }

    pub(super) fn record_encoded_score(&mut self, tokens: usize) {
        self.work.encoded(tokens);
        self.work.scored();
    }

    #[cfg(test)]
    pub(super) fn from_code_encoder(encoder: Arc<blink::Encoder>, query: &str) -> Result<Self> {
        let (vec, tokens) = encoder.encode(query)?;
        Ok(Self {
            model: QueryModel::Code {
                encoder,
                query: Box::new(vec),
            },
            work: Work::query(ModelKind::Code, tokens),
        })
    }

    pub fn discard_cached_scores(&mut self) {
        self.work.discarded_cached_chunks += self.work.semantic_scored_chunks;
        self.work.discarded_cached_document_tokens += self.work.scored_document_tokens;
        self.work.semantic_scored_chunks = 0;
        self.work.scored_document_tokens = 0;
    }

    pub(crate) fn accept_reused_score(&mut self) -> Result<()> {
        if self.work.discarded_cached_chunks == 0 || self.work.discarded_cached_document_tokens == 0
        {
            return Err("invalid request-local score reuse accounting".into());
        }
        self.work.discarded_cached_chunks -= 1;
        self.work.discarded_cached_document_tokens -= 1;
        self.work.scored();
        self.work.reused_scored_chunks += 1;
        self.work.reused_scored_document_tokens += 1;
        Ok(())
    }

    pub fn score_documents_to(
        &mut self,
        documents: &[Arc<Chunk>],
        mut sink: Option<&mut DocumentSink<'_>>,
    ) -> Result<Vec<f64>> {
        request::check()?;
        if documents.is_empty() || documents.len() > MAX_BATCH_DOCUMENTS {
            return Err("invalid document batch size".into());
        }
        let mut encoded = match &mut self.model {
            QueryModel::Text { encoder, pool, .. } if documents.len() > 1 => {
                Some(pool.encode(encoder, documents)?.into_iter())
            }
            _ => None,
        };
        let mut scores = Vec::with_capacity(documents.len());
        let mut deliver =
            |source: &Chunk, vector: DocumentVector<'_>, score, tokens| -> Result<()> {
                scores.push(score);
                self.work.encoded(tokens);
                self.work.scored();
                if let Some(write) = &mut sink
                    && write(source, vector)?.is_break()
                {
                    sink = None;
                }
                Ok(())
            };
        for source in documents {
            request::check()?;
            match &self.model {
                QueryModel::Text { encoder, query, .. } => {
                    let (vector, tokens) = match &mut encoded {
                        Some(results) => results.next().expect("one result per text document")?,
                        None => encoder.encode(&source.encoder_input())?,
                    };
                    let document = bekko::Document::from_normalized(&vector);
                    let (values, inverse_norm) = document.stored();
                    deliver(
                        source,
                        DocumentVector::Text {
                            values,
                            inverse_norm,
                        },
                        document.score(query),
                        tokens,
                    )?;
                }
                QueryModel::Code { encoder, query } => {
                    let (vector, tokens) = encoder.encode_pair(&source.path, &source.content)?;
                    let rounded = blink::stored(&vector);
                    deliver(
                        source,
                        DocumentVector::Code(&rounded),
                        blink::cached_cosine(&rounded, query),
                        tokens,
                    )?;
                }
            }
        }
        Ok(scores)
    }

    #[cfg(test)]
    pub fn score_scope(
        &mut self,
        source: &mut ScopeScan<'_>,
        budget: &LaneBudget,
    ) -> Result<Vec<f64>> {
        self.score_scope_for_ranking(source, budget, true)
            .map(|(scores, _)| scores)
    }

    pub fn score_scope_for_ranking(
        &mut self,
        source: &mut ScopeScan<'_>,
        budget: &LaneBudget,
        exact_all: bool,
    ) -> Result<(Vec<f64>, bool)> {
        let count = source.remaining();
        match &self.model {
            QueryModel::Text { query, .. } => {
                let mut scan = bekko::TextScan::new(query, count);
                for _ in 0..count {
                    request::check()?;
                    let document = source.next_vector(|vector| match vector {
                        DocumentVector::Text {
                            values,
                            inverse_norm,
                        } => Ok(bekko::Document::from_stored(values, inverse_norm)),
                        _ => Err("index model representation mismatch".into()),
                    })?;
                    scan.push(document)?;
                    self.work.scored();
                }
                Ok((scan.finish()?, false))
            }
            QueryModel::Code { query, .. } => {
                source.code_scores_for_ranking(query, budget, exact_all, || self.work.scored())
            }
        }
    }
}
