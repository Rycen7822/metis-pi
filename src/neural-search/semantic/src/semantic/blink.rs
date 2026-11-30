use super::{DocumentVector, VectorSink};
use crate::Result;
use half::f16;
use safetensors::{Dtype, SafeTensors};
use std::{fs, path::Path};
use tokenizers::Tokenizer;

pub const DIMENSIONS: usize = 256;
const ROWS: usize = 62_500;

pub struct Encoder {
    weights: Vec<u8>,
    table_start: usize,
    tokenizer: Tokenizer,
    unknown: u32,
}

impl Encoder {
    pub fn open(directory: &Path) -> Result<Self> {
        let weights = fs::read(directory.join("model.safetensors"))?;
        let tensors = SafeTensors::deserialize(&weights)?;
        let table = tensors.tensor("embeddings")?;
        if table.dtype() != Dtype::I8
            || table.shape() != [ROWS, DIMENSIONS]
            || table.data().len() != ROWS * DIMENSIONS
            || tensors.len() != 1
        {
            return Err("ARTIFACT_MISMATCH: invalid Blink embedding table".into());
        }
        let table_start = weights.len() - table.data().len();
        let mut tokenizer = Tokenizer::from_file(directory.join("tokenizer.json"))?;
        tokenizer.with_padding(None);
        let unknown = tokenizer
            .token_to_id("[UNK]")
            .ok_or("ARTIFACT_MISMATCH: Blink tokenizer is missing [UNK]")?;
        Ok(Self {
            weights,
            table_start,
            tokenizer,
            unknown,
        })
    }

    pub fn encode(&self, text: &str) -> Result<([f32; DIMENSIONS], usize)> {
        let tokenized = self.tokenizer.encode_fast(text, false)?;
        let weights = &self.weights[self.table_start..];
        let mut sum = [0.0_f32; DIMENSIONS];
        let mut count = 0;
        for &id in tokenized.get_ids().iter().filter(|&&id| id != self.unknown) {
            let start = id as usize * DIMENSIONS;
            let row = weights
                .get(start..start + DIMENSIONS)
                .ok_or("ARTIFACT_MISMATCH: Blink token ID outside table")?;
            for (value, &weight) in sum.iter_mut().zip(row) {
                *value += weight as i8 as f32;
            }
            count += 1;
        }
        let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            sum.iter_mut().for_each(|x| *x /= norm);
        }
        Ok((sum, count))
    }
}

pub fn stored(vector: &[f32; DIMENSIONS]) -> [f16; DIMENSIONS] {
    vector.map(f16::from_f32)
}

pub fn cosine(values: &[f16; DIMENSIONS], query: &[f32; DIMENSIONS]) -> f64 {
    let mut dot = 0.0f32;
    let mut norm = 0.0f32;
    for (stored, &q) in values.iter().zip(query) {
        let d = stored.to_f32();
        dot += d * q;
        norm += d * d;
    }
    if norm > 0.0 {
        (dot * norm.sqrt().recip()) as f64
    } else {
        0.0
    }
}

pub fn score_cached(
    query: &[f32; DIMENSIONS],
    visit: impl FnOnce(&mut VectorSink<'_>) -> Result<()>,
) -> Result<f64> {
    let mut score = None;
    visit(&mut |block| {
        let DocumentVector::Code(values) = block else {
            return Err("index model representation mismatch".into());
        };
        if score.is_some() {
            return Err("duplicate Blink vector".into());
        }
        score = Some(cosine(values, query));
        Ok(())
    })?;
    score.ok_or_else(|| "missing Blink vector".into())
}
