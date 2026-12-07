//! Pinned local Blink-code-16M-int8 encoder and FP16 document representation.
#[cfg(target_arch = "x86_64")]
mod vnni;

use half::{f16, slice::HalfFloatSliceExt};
use serde::Deserialize;
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};
use tokenizers::Tokenizer;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const DIMENSIONS: usize = 256;
pub const DOCUMENT_BYTES: usize = DIMENSIONS * 2;
pub type Vector = [f32; DIMENSIONS];

const ROWS: usize = 62_500;
const TABLE_BYTES: usize = ROWS * DIMENSIONS;
type Row = [u8; DIMENSIONS];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tensor {
    dtype: String,
    shape: [usize; 2],
    data_offsets: [usize; 2],
}

fn read_bounded(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err("Unsupported Blink-code-16M-int8 artifact".into());
    }
    Ok(bytes)
}

pub struct Encoder {
    weights: Vec<u8>,
    tokenizer: Tokenizer,
    unknown: u32,
    #[cfg(target_arch = "x86_64")]
    vnni: Option<vnni::Pool>,
}

impl Encoder {
    pub fn open(directory: &Path) -> Result<Self> {
        let weights = read_bounded(&directory.join("model.safetensors"), TABLE_BYTES + (1 << 20))?;
        let header_len =
            u64::from_le_bytes(weights.get(..8).ok_or("Missing Blink header")?.try_into()?);
        let split = usize::try_from(header_len)?
            .checked_add(8)
            .filter(|&n| n <= weights.len())
            .ok_or("Invalid Blink tensor header length")?;
        let mut header: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(&weights[8..split])?;
        header.remove("__metadata__");
        let tensor_value = header
            .remove("embeddings")
            .ok_or("Missing Blink embeddings tensor")?;
        if !header.is_empty() {
            return Err("Unexpected extra tensors in Blink artifact".into());
        }
        let tensor: Tensor = serde_json::from_value(tensor_value)?;
        if tensor.dtype != "I8"
            || tensor.shape != [ROWS, DIMENSIONS]
            || tensor.data_offsets != [0, TABLE_BYTES]
            || weights.len() - split != TABLE_BYTES
        {
            return Err("Unsupported Blink tensor representation".into());
        }
        let config = read_bounded(&directory.join("tokenizer.json"), 4 << 20)?;
        let mut tokenizer = Tokenizer::from_bytes(config)?;
        tokenizer.with_padding(None);
        let unknown = tokenizer
            .token_to_id("[UNK]")
            .ok_or("Blink tokenizer lacks [UNK]")?;
        Ok(Self {
            weights,
            tokenizer,
            unknown,
            #[cfg(target_arch = "x86_64")]
            vnni: vnni::Pool::detect(),
        })
    }

    pub fn encode(&self, text: &str) -> Result<Vector> {
        let encoding = self.tokenizer.encode_fast(text, false)?;
        self.pool(encoding.get_ids())
    }

    fn pool(&self, ids: &[u32]) -> Result<Vector> {
        let mut sum = self.sum_rows(ids)?;
        let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            sum.iter_mut().for_each(|x| *x /= norm);
        }
        Ok(sum)
    }

    fn sum_rows(&self, ids: &[u32]) -> Result<Vector> {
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
                .ok_or_else(|| "Token outside Blink vocabulary".into())
        })
}

fn sum_float(table: &[Row], ids: &[u32], unknown: u32) -> Result<Vector> {
    let mut sum = [0.0_f32; DIMENSIONS];
    for row in known_rows(table, ids, unknown) {
        for (value, &weight) in sum.iter_mut().zip(row?) {
            *value += weight as i8 as f32;
        }
    }
    Ok(sum)
}

pub fn document(vector: &Vector) -> [u8; DOCUMENT_BYTES] {
    let mut rounded = [f16::ZERO; DIMENSIONS];
    rounded.convert_from_f32_slice(vector);
    let mut bytes = [0; DOCUMENT_BYTES];
    for (slot, value) in bytes.chunks_exact_mut(2).zip(rounded) {
        slot.copy_from_slice(&value.to_bits().to_le_bytes());
    }
    bytes
}

pub fn similarity(bytes: &[u8; DOCUMENT_BYTES], query: &Vector) -> Result<f64> {
    let mut decoded = [0.0_f32; DIMENSIONS];
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("f16c") {
        // SAFETY: runtime detection guarantees AVX2 and F16C are available.
        unsafe { decode_raw_f16c(bytes, &mut decoded) };
    } else {
        decode_raw_scalar(bytes, &mut decoded);
    }
    #[cfg(not(target_arch = "x86_64"))]
    decode_raw_scalar(bytes, &mut decoded);

    let mut dot = 0.0_f32;
    let mut norm = 0.0_f32;
    for (d, &q) in decoded.into_iter().zip(query) {
        if !d.is_finite() {
            return Err("Invalid Blink vector in Recall cache".into());
        }
        dot += d * q;
        norm += d * d;
    }
    let score = if norm > 0.0 {
        f64::from(dot * norm.sqrt().recip())
    } else {
        0.0
    };
    if !score.is_finite() {
        return Err("Invalid Blink vector in Recall cache".into());
    }
    Ok(score)
}

fn decode_raw_scalar(raw: &[u8; DOCUMENT_BYTES], dst: &mut Vector) {
    for (slot, chunk) in dst.iter_mut().zip(raw.chunks_exact(2)) {
        *slot = f16::from_le_bytes([chunk[0], chunk[1]]).to_f32();
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c")]
unsafe fn decode_raw_f16c(raw: &[u8; DOCUMENT_BYTES], dst: &mut Vector) {
    use std::arch::x86_64::{_mm_loadu_si128, _mm256_cvtph_ps, _mm256_storeu_ps};
    let src = raw.as_ptr();
    let out = dst.as_mut_ptr();
    for i in 0..(DIMENSIONS / 8) {
        // SAFETY: raw has 512 bytes (32 * 16) and dst has 256 f32s (32 * 8).
        let bits = unsafe { _mm_loadu_si128(src.add(i * 16).cast()) };
        let vals = _mm256_cvtph_ps(bits);
        unsafe { _mm256_storeu_ps(out.add(i * 8), vals) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_roundtrip_and_similarity_reject_non_finite() {
        let mut v = [0.0_f32; DIMENSIONS];
        for (i, slot) in v.iter_mut().enumerate() {
            *slot = ((i as f32 * 0.23).sin()) * 0.125;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter_mut().for_each(|x| *x /= norm);
        let bytes = document(&v);
        let score = similarity(&bytes, &v).unwrap();
        assert!((score - 1.0).abs() < 1e-3, "self similarity was {score}");

        let zero = document(&[0.0; DIMENSIONS]);
        assert_eq!(similarity(&zero, &v).unwrap(), 0.0);

        for bad_bits in [0x7c00_u16, 0xfc00_u16, 0x7e01_u16] {
            let mut bad = bytes;
            bad[14..16].copy_from_slice(&bad_bits.to_le_bytes());
            assert!(similarity(&bad, &v).is_err());
        }
    }
}
