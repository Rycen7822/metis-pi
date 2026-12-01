#[cfg(target_arch = "x86_64")]
mod vnni;

use super::wordpiece::AsciiWordPiece;
use crate::Result;
use half::{f16, slice::HalfFloatSliceExt};
use safetensors::{Dtype, SafeTensors};
use std::{fs, path::Path};
use tokenizers::Tokenizer;

pub const DIMENSIONS: usize = 256;
const ROWS: usize = 62_500;
const TABLE_BYTES: usize = ROWS * DIMENSIONS;
type Row = [u8; DIMENSIONS];

pub struct Encoder {
    weights: Vec<u8>,
    tokenizer: Tokenizer,
    unknown: u32,
    ascii: Option<AsciiWordPiece>,
    #[cfg(target_arch = "x86_64")]
    vnni: Option<vnni::Pool>,
}

impl Encoder {
    pub fn open(directory: &Path) -> Result<Self> {
        let weights = fs::read(directory.join("model.safetensors"))?;
        let tensors = SafeTensors::deserialize(&weights)?;
        let table = tensors.tensor("embeddings")?;
        if table.dtype() != Dtype::I8
            || table.shape() != [ROWS, DIMENSIONS]
            || table.data().len() != TABLE_BYTES
            || tensors.len() != 1
        {
            return Err("ARTIFACT_MISMATCH: invalid Blink embedding table".into());
        }
        let mut tokenizer = Tokenizer::from_file(directory.join("tokenizer.json"))?;
        tokenizer.with_padding(None);
        let unknown = tokenizer
            .token_to_id("[UNK]")
            .ok_or("ARTIFACT_MISMATCH: Blink tokenizer is missing [UNK]")?;
        let ascii = AsciiWordPiece::for_tokenizer(&tokenizer);
        Ok(Self {
            weights,
            tokenizer,
            unknown,
            ascii,
            #[cfg(target_arch = "x86_64")]
            vnni: vnni::Pool::detect(),
        })
    }

    pub fn encode(&self, text: &str) -> Result<([f32; DIMENSIONS], usize)> {
        if let Some(ascii) = &self.ascii
            && let Some(ids) = ascii.encode(&self.tokenizer, text)?
        {
            return self.pool(&ids);
        }
        let encoding = self.tokenizer.encode_fast(text, false)?;
        self.pool(encoding.get_ids())
    }

    pub fn encode_pair(&self, path: &str, content: &str) -> Result<([f32; DIMENSIONS], usize)> {
        if let Some(ascii) = &self.ascii
            && let Some(ids) = ascii.encode_pair(&self.tokenizer, path, content)?
        {
            return self.pool(&ids);
        }
        let text = format!("{path}\n{content}");
        let encoding = self.tokenizer.encode_fast(text, false)?;
        self.pool(encoding.get_ids())
    }

    fn pool(&self, ids: &[u32]) -> Result<([f32; DIMENSIONS], usize)> {
        let (mut sum, count) = self.sum_rows(ids)?;
        let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            sum.iter_mut().for_each(|x| *x /= norm);
        }
        Ok((sum, count))
    }

    fn sum_rows(&self, ids: &[u32]) -> Result<([f32; DIMENSIONS], usize)> {
        let payload = &self.weights[self.weights.len() - TABLE_BYTES..];
        let (table, _) = payload.as_chunks::<DIMENSIONS>();
        #[cfg(target_arch = "x86_64")]
        if let Some(vnni) = &self.vnni {
            return vnni.sum(table, ids, self.unknown);
        }
        sum_float(table, ids, self.unknown)
    }
}

fn known_rows<'a>(
    table: &'a [Row],
    ids: &'a [u32],
    unknown: u32,
) -> impl Iterator<Item = Result<&'a Row>> {
    ids.iter()
        .copied()
        .filter(move |&id| id != unknown)
        .map(move |id| {
            table
                .get(id as usize)
                .ok_or_else(|| "ARTIFACT_MISMATCH: Blink token ID outside table".into())
        })
}

fn sum_float(table: &[Row], ids: &[u32], unknown: u32) -> Result<([f32; DIMENSIONS], usize)> {
    let mut sum = [0.0_f32; DIMENSIONS];
    let mut count = 0;
    for row in known_rows(table, ids, unknown) {
        for (value, &weight) in sum.iter_mut().zip(row?) {
            *value += weight as i8 as f32;
        }
        count += 1;
    }
    Ok((sum, count))
}

pub fn stored(vector: &[f32; DIMENSIONS]) -> [f16; DIMENSIONS] {
    let mut rounded = [f16::ZERO; DIMENSIONS];
    rounded.convert_from_f32_slice(vector);
    rounded
}

#[cfg(test)]
pub fn cosine(values: &[f16; DIMENSIONS], query: &[f32; DIMENSIONS]) -> f64 {
    cosine_ordered(values.iter().map(|value| value.to_f32()), query)
}

fn cosine_ordered(values: impl Iterator<Item = f32>, query: &[f32; DIMENSIONS]) -> f64 {
    let mut dot = 0.0f32;
    let mut norm = 0.0f32;
    for (d, &q) in values.zip(query) {
        dot += d * q;
        norm += d * d;
    }
    if norm > 0.0 {
        (dot * norm.sqrt().recip()) as f64
    } else {
        0.0
    }
}

pub(crate) fn cached_cosine(values: &[f16; DIMENSIONS], query: &[f32; DIMENSIONS]) -> f64 {
    let mut decoded = [0.0_f32; DIMENSIONS];
    values.convert_to_f32_slice(&mut decoded);
    cosine_ordered(decoded.into_iter(), query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_cosine_preserves_order_when_terms_cancel() {
        let mut values = [f16::ZERO; DIMENSIONS];
        values[..3].copy_from_slice(&[f16::ONE, f16::from_bits(1), f16::ONE]);
        let mut query = [0.0; DIMENSIONS];
        query[..3].copy_from_slice(&[0.70710677, 0.25, -0.70710677]);

        for (last, expected) in [(f16::ONE, 0.0), (f16::ZERO, 0.70710677_f32 as f64)] {
            values[2] = last;
            let cached = cached_cosine(&values, &query);
            assert_eq!(cached.to_bits(), expected.to_bits());
            assert_eq!(cosine(&values, &query).to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn stored_f16c_matches_scalar_rounding_bit_for_bit() {
        let mut vector = [0.0_f32; DIMENSIONS];
        let special = [
            0.0_f32,
            -0.0,
            1.0,
            -1.0,
            65504.0,
            -65504.0,
            65519.0,
            65520.0,
            5.9604645e-8,
            2.9802322e-8,
            6.1035156e-5,
            1.0 + 0.00048828125,
            1.0009766 + 0.00048828125,
            -1.0009766 - 0.00048828125,
            0.70710677,
            -0.33333334,
        ];
        for (i, slot) in vector.iter_mut().enumerate() {
            *slot = if i < special.len() {
                special[i]
            } else {
                ((i as f32 - 128.0) * 0.0078125) / ((i as f32 % 17.0) + 1.0)
            };
        }
        let fast = stored(&vector);
        let scalar = vector.map(f16::from_f32);
        for (i, (a, b)) in fast.iter().zip(scalar.iter()).enumerate() {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "mismatch at lane {i} ({})",
                vector[i]
            );
        }
        let mut query = [0.0_f32; DIMENSIONS];
        for (i, q) in query.iter_mut().enumerate() {
            *q = ((i as f32 * 0.37).sin()) * 0.0625;
        }
        assert_eq!(
            cached_cosine(&fast, &query).to_bits(),
            cosine(&scalar, &query).to_bits()
        );
    }
}
