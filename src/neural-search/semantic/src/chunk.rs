use crate::lexical;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
pub(crate) struct Chunk {
    pub(crate) path: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) content: String,
    #[serde(skip)]
    pub(crate) counts: HashMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scores: Option<Scores>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Scores {
    pub(crate) bm25: f64,
    pub(crate) semantic: f64,
    pub(crate) bm25_relative: f64,
    pub(crate) semantic_relative: f64,
    pub(crate) fused: f64,
    pub(crate) exact_identifier: bool,
}

impl Chunk {
    pub(crate) fn new(path: String, start: usize, end: usize, content: String) -> Self {
        let counts = lexical::term_counts(&path, &content);
        Self {
            path,
            start,
            end,
            content,
            counts,
            scores: None,
        }
    }

    pub(crate) fn encoder_input(&self) -> String {
        format!("{}\n{}", self.path, self.content)
    }
}
