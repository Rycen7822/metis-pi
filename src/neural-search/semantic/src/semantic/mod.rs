use crate::{
    Chunk, ModelChoice, Result,
    cache::{Cache, PreparedModel},
    request,
};
use half::f16;
use metis_bekko as bekko;
use std::sync::Arc;

mod blink;
pub(crate) mod shared;
mod text_pool;

pub(crate) use bekko::EMBEDDING_DIMENSION as TEXT_EMBEDDING_DIMENSION;
pub(crate) use blink::DIMENSIONS as CODE_EMBEDDING_DIMENSION;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    Text,
    Code,
}
impl ModelKind {
    // Stable on-disk tags shared by record/scope headers, not enum ordinals.
    pub(crate) fn stored_tag(self) -> u8 {
        match self {
            Self::Text => 1,
            Self::Code => 3,
        }
    }
    pub(crate) fn from_stored_tag(tag: usize) -> Option<Self> {
        match tag {
            1 => Some(Self::Text),
            3 => Some(Self::Code),
            _ => None,
        }
    }
    pub fn for_scope(choice: ModelChoice, prose_only: bool) -> Self {
        if choice == ModelChoice::Text || (choice == ModelChoice::Auto && prose_only) {
            Self::Text
        } else {
            Self::Code
        }
    }
}

pub enum DocumentVector<'a> {
    Text {
        values: &'a [f16; TEXT_EMBEDDING_DIMENSION],
        inverse_norm: f32,
    },
    Code(&'a [f16; CODE_EMBEDDING_DIMENSION]),
}

pub type VectorSink<'a> = dyn FnMut(DocumentVector<'_>) -> Result<()> + 'a;
pub type EncodeSink<'a> = dyn FnMut(usize, DocumentVector<'_>) -> Result<Delivery> + 'a;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Stored,
    ScoreOnly,
}

pub(crate) const MAX_TEXT_BATCH_DOCUMENTS: usize = 4;

pub(crate) fn computing_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
}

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

pub struct Scorer {
    model: QueryModel,
    work: Work,
}

enum QueryModel {
    Text {
        encoder: Arc<bekko::Encoder>,
        pool: text_pool::Pool,
        query: [f32; TEXT_EMBEDDING_DIMENSION],
    },
    Code {
        encoder: Arc<blink::Encoder>,
        query: Box<[f32; CODE_EMBEDDING_DIMENSION]>,
    },
}

impl Scorer {
    pub fn open(
        choice: ModelChoice,
        prose_only: bool,
        query: &str,
        assets: &Cache,
    ) -> Result<Self> {
        request::check()?;
        let kind = ModelKind::for_scope(choice, prose_only);
        let (model, tokens) = match kind {
            ModelKind::Text => {
                let encoder = match request::current() {
                    Some(context) => context.models.text(assets)?,
                    None => Arc::new(bekko::Encoder::open(
                        assets.model_directory(PreparedModel::Bekko)?,
                    )?),
                };
                let (query, tokens) = encoder.encode(query)?;
                (
                    QueryModel::Text {
                        encoder,
                        pool: text_pool::Pool::default(),
                        query,
                    },
                    tokens,
                )
            }
            ModelKind::Code => {
                let encoder = match request::current() {
                    Some(context) => context.models.blink(assets)?,
                    None => Arc::new(blink::Encoder::open(
                        assets.model_directory(PreparedModel::Blink)?,
                    )?),
                };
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
        mut sink: Option<&mut EncodeSink<'_>>,
    ) -> Result<Vec<f64>> {
        request::check()?;
        if documents.is_empty() || documents.len() > MAX_TEXT_BATCH_DOCUMENTS {
            return Err("invalid document batch size".into());
        }
        let mut scores = Vec::with_capacity(documents.len());
        match &mut self.model {
            QueryModel::Text {
                encoder,
                pool,
                query,
            } => {
                let mut encoded = if documents.len() > 1 {
                    Some(pool.encode(encoder, documents)?.into_iter())
                } else {
                    None
                };
                for (index, source) in documents.iter().enumerate() {
                    request::check()?;
                    let (vector, tokens) = match &mut encoded {
                        Some(results) => results.next().expect("one result per text document")?,
                        None => encoder.encode(&format!("{}\n{}", source.path, source.content))?,
                    };
                    let document = bekko::Document::from_normalized(&vector);
                    let (values, inverse_norm) = document.stored();
                    scores.push(document.score(query));
                    self.work.encoded(tokens);
                    self.work.scored();
                    if let Some(deliver) = sink.as_mut()
                        && deliver(
                            index,
                            DocumentVector::Text {
                                values,
                                inverse_norm,
                            },
                        )? == Delivery::ScoreOnly
                    {
                        sink = None;
                    }
                }
            }
            QueryModel::Code { encoder, query } => {
                for (index, source) in documents.iter().enumerate() {
                    request::check()?;
                    let (vector, tokens) =
                        encoder.encode(&format!("{}\n{}", source.path, source.content))?;
                    let rounded = blink::stored(&vector);
                    scores.push(blink::cosine(&rounded, query));
                    self.work.encoded(tokens);
                    self.work.scored();
                    if let Some(deliver) = sink.as_mut()
                        && deliver(index, DocumentVector::Code(&rounded))? == Delivery::ScoreOnly
                    {
                        sink = None;
                    }
                }
            }
        }
        Ok(scores)
    }

    pub fn score_scope(
        &mut self,
        count: usize,
        mut visit: impl FnMut(usize, &mut VectorSink<'_>) -> Result<()>,
    ) -> Result<Vec<f64>> {
        match &self.model {
            QueryModel::Text { query, .. } => {
                let mut scan = bekko::TextScan::new(query, count);
                for index in 0..count {
                    request::check()?;
                    scan.push(text_document(|sink| visit(index, sink))?)?;
                    self.work.scored();
                }
                scan.finish()
            }
            QueryModel::Code { query, .. } => (0..count)
                .map(|index| {
                    request::check()?;
                    let score = blink::score_cached(query, |sink| visit(index, sink))?;
                    self.work.scored();
                    Ok(score)
                })
                .collect(),
        }
    }
}

fn text_document(visit: impl FnOnce(&mut VectorSink<'_>) -> Result<()>) -> Result<bekko::Document> {
    let mut document = None;
    visit(&mut |block| {
        let DocumentVector::Text {
            values,
            inverse_norm,
        } = block
        else {
            return Err("index model representation mismatch".into());
        };
        if document.is_some() {
            return Err("duplicate text vector".into());
        }
        document = Some(bekko::Document::from_stored(values, inverse_norm));
        Ok(())
    })?;
    document.ok_or_else(|| "missing text vector".into())
}
