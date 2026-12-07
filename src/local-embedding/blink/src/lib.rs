//! Pinned local Blink-code-16M-int8 encoder and FP16 document scoring shared across binaries.
#[cfg(target_arch = "x86_64")]
mod vnni;

use half::{f16, slice::HalfFloatSliceExt};
use memmap2::Mmap;
use metis_embedding_common::{Result, fp16, mmap::map_bounded, wordpiece::WordPieceTokenizer};
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path};

pub const DIMENSIONS: usize = 256;
pub const DOCUMENT_BYTES: usize = DIMENSIONS * 2;
pub const RAW_VECTOR_BYTES: usize = DOCUMENT_BYTES;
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

pub struct Encoder {
    weights: Mmap,
    tokenizer: WordPieceTokenizer,
    unknown: u32,
    #[cfg(target_arch = "x86_64")]
    vnni: Option<vnni::Pool>,
}

impl Encoder {
    pub fn open(directory: &Path) -> Result<Self> {
        let weights = map_bounded(
            &directory.join("model.safetensors"),
            8 + TABLE_BYTES,
            TABLE_BYTES + (1 << 20),
            "ARTIFACT_MISMATCH: invalid Blink embedding table",
        )?;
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
            return Err("ARTIFACT_MISMATCH: invalid Blink embedding table".into());
        }
        let tokenizer = WordPieceTokenizer::open(&directory.join("tokenizer.json"), 4 << 20, false)?;
        let unknown = tokenizer
            .token_to_id("[UNK]")
            .ok_or("ARTIFACT_MISMATCH: Blink tokenizer is missing [UNK]")?;
        Ok(Self {
            weights,
            tokenizer,
            unknown,
            #[cfg(target_arch = "x86_64")]
            vnni: vnni::Pool::detect(),
        })
    }

    pub fn encode(&self, text: &str) -> Result<(Vector, usize)> {
        let ids = self.tokenizer.encode(text)?;
        self.pool(&ids)
    }

    pub fn encode_pair(&self, path: &str, content: &str) -> Result<(Vector, usize)> {
        let ids = self.tokenizer.encode_pair(path, content)?;
        self.pool(&ids)
    }

    fn pool(&self, ids: &[u32]) -> Result<(Vector, usize)> {
        let (mut sum, count) = self.sum_rows(ids)?;
        let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            sum.iter_mut().for_each(|x| *x /= norm);
        }
        Ok((sum, count))
    }

    fn sum_rows(&self, ids: &[u32]) -> Result<(Vector, usize)> {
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

fn sum_float(table: &[Row], ids: &[u32], unknown: u32) -> Result<(Vector, usize)> {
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

pub fn stored(vector: &Vector) -> [f16; DIMENSIONS] {
    let mut rounded = [f16::ZERO; DIMENSIONS];
    rounded.convert_from_f32_slice(vector);
    rounded
}

pub fn document(vector: &Vector) -> [u8; DOCUMENT_BYTES] {
    let rounded = stored(vector);
    let mut bytes = [0; DOCUMENT_BYTES];
    for (slot, value) in bytes.chunks_exact_mut(2).zip(rounded) {
        slot.copy_from_slice(&value.to_bits().to_le_bytes());
    }
    bytes
}

pub fn similarity(bytes: &[u8; DOCUMENT_BYTES], query: &Vector) -> Result<f64> {
    fp16::cosine_f16_bytes(bytes, query).ok_or_else(|| "Invalid Blink vector in Recall cache".into())
}

fn cosine_ordered(values: impl Iterator<Item = f32>, query: &Vector) -> f64 {
    let mut dot = 0.0_f32;
    let mut norm = 0.0_f32;
    for (d, &q) in values.zip(query) {
        dot += d * q;
        norm += d * d;
    }
    if norm > 0.0 {
        f64::from(dot * norm.sqrt().recip())
    } else {
        0.0
    }
}

pub fn cached_cosine(values: &[f16; DIMENSIONS], query: &Vector) -> f64 {
    let mut decoded = [0.0_f32; DIMENSIONS];
    values.convert_to_f32_slice(&mut decoded);
    cosine_ordered(decoded.into_iter(), query)
}

pub fn cached_cosine_raw(raw: &[u8; RAW_VECTOR_BYTES], query: &Vector) -> f64 {
    let mut decoded = [0.0_f32; DIMENSIONS];
    fp16::decode_f16_bytes(raw, &mut decoded);
    cosine_ordered(decoded.into_iter(), query)
}

pub fn has_fast_cosine() -> bool {
    fp16::has_avx2_f16c_fma()
}

pub fn approx_error_bound(query: &Vector) -> Option<f64> {
    let mut sum_sq = 0.0_f64;
    for &q in query {
        if !q.is_finite() || q.abs() > 1e20 {
            return None;
        }
        let q64 = f64::from(q);
        sum_sq += q64 * q64;
    }
    let q_norm = sum_sq.sqrt();
    q_norm.is_finite().then_some((1e-4_f64 * q_norm).max(1e-12_f64))
}

pub fn approx_cosines_raw(raw: &[u8], query: &Vector, out: &mut [f64]) -> bool {
    fp16::cosine_f16_batch(raw, query, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cosine_scalar_ref(values: &[f16; DIMENSIONS], query: &Vector) -> f64 {
        cosine_ordered(values.iter().map(|v| v.to_f32()), query)
    }

    #[test]
    fn document_roundtrip_matches_exact_and_rejects_non_finite() {
        let mut v = [0.0_f32; DIMENSIONS];
        let mut q = [0.0_f32; DIMENSIONS];
        for i in 0..DIMENSIONS {
            v[i] = ((i as f32 * 0.37).sin()) * 0.0625;
            q[i] = ((i as f32 * 0.19).cos()) * 0.125;
        }
        let raw = document(&v);
        let fast = similarity(&raw, &q).unwrap();
        let exact = cached_cosine_raw(&raw, &q);
        assert!((fast - exact).abs() < 1e-5, "fast={fast} exact={exact}");
        assert_eq!(similarity(&[0u8; DOCUMENT_BYTES], &q).unwrap(), 0.0);

        for lane in [0usize, 15, 128, 255] {
            for bad_bits in [0x7c00_u16, 0xfc00_u16, 0x7e01_u16, 0xffff_u16] {
                let mut bad = raw;
                bad[lane * 2..lane * 2 + 2].copy_from_slice(&bad_bits.to_le_bytes());
                assert!(similarity(&bad, &q).is_err());
            }
        }
    }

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
            assert_eq!(cosine_scalar_ref(&values, &query).to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn stored_f16c_matches_scalar_rounding_bit_for_bit() {
        let mut vector = [0.0_f32; DIMENSIONS];
        let special = [
            0.0_f32, -0.0, 1.0, -1.0, 65504.0, -65504.0, 65519.0, 65520.0,
            5.9604645e-8, 2.9802322e-8, 6.1035156e-5, 1.0 + 0.00048828125,
            1.0009766 + 0.00048828125, -1.0009766 - 0.00048828125, 0.70710677, -0.33333334,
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
            assert_eq!(a.to_bits(), b.to_bits(), "mismatch at lane {i}");
        }
        let mut query = [0.0_f32; DIMENSIONS];
        for (i, q) in query.iter_mut().enumerate() {
            *q = ((i as f32 * 0.37).sin()) * 0.0625;
        }
        assert_eq!(
            cached_cosine(&fast, &query).to_bits(),
            cosine_scalar_ref(&scalar, &query).to_bits()
        );
    }

    #[test]
    fn cached_cosine_raw_matches_cached_cosine_for_all_finite_f16_bits() {
        let mut query = [0.0_f32; DIMENSIONS];
        for (i, q) in query.iter_mut().enumerate() {
            *q = ((i as f32 * 0.19).cos()) * 0.125;
        }
        let mut raw = [0u8; RAW_VECTOR_BYTES];
        let mut vals = [f16::ZERO; DIMENSIONS];
        let mut lane = 0usize;
        for bits in 0u16..=u16::MAX {
            if (bits & 0x7c00) == 0x7c00 {
                continue;
            }
            vals[lane] = f16::from_bits(bits);
            raw[lane * 2..lane * 2 + 2].copy_from_slice(&bits.to_le_bytes());
            lane += 1;
            if lane == DIMENSIONS {
                assert_eq!(
                    cached_cosine_raw(&raw, &query).to_bits(),
                    cached_cosine(&vals, &query).to_bits()
                );
                lane = 0;
            }
        }
        if lane > 0 {
            vals[lane..].fill(f16::ZERO);
            raw[lane * 2..].fill(0);
            assert_eq!(
                cached_cosine_raw(&raw, &query).to_bits(),
                cached_cosine(&vals, &query).to_bits()
            );
        }
    }

    #[test]
    fn approx_cosine_respects_error_bound_and_rejects_non_finite() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut query = [0.0_f32; DIMENSIONS];
        let mut q_norm_sq = 0.0_f32;
        for q in &mut query {
            let v = ((next_u64() as i32) as f32) / (i32::MAX as f32);
            *q = v;
            q_norm_sq += v * v;
        }
        let q_norm = q_norm_sq.sqrt();
        for q in &mut query {
            *q /= q_norm;
        }
        let eps = approx_error_bound(&query).expect("finite unit query");
        let count = 256usize;
        let mut raw = vec![0u8; count * RAW_VECTOR_BYTES];
        let mut vecs = vec![[f16::ZERO; DIMENSIONS]; count];
        for doc in 0..count {
            match doc {
                0 => {}
                1 => vecs[doc].fill(f16::NEG_ZERO),
                2 => {
                    for i in 0..DIMENSIONS {
                        vecs[doc][i] = f16::from_f32(if i % 2 == 0 { 1000.0 } else { -1000.0 });
                    }
                    vecs[doc][0] = f16::from_f32(1000.5);
                }
                3 => vecs[doc].fill(f16::from_bits(1)),
                4 => vecs[doc].fill(f16::MAX),
                _ => {
                    for i in 0..DIMENSIONS {
                        let v = ((next_u64() as i32) as f32) / (i32::MAX as f32);
                        vecs[doc][i] = f16::from_f32(v);
                    }
                }
            }
            for (i, &val) in vecs[doc].iter().enumerate() {
                let off = doc * RAW_VECTOR_BYTES + i * 2;
                raw[off..off + 2].copy_from_slice(&val.to_bits().to_le_bytes());
            }
        }
        let mut approx = vec![0.0_f64; count];
        assert!(approx_cosines_raw(&raw, &query, &mut approx));
        for doc in 0..count {
            let exact = cached_cosine(&vecs[doc], &query);
            let diff = (approx[doc] - exact).abs();
            assert!(
                diff <= eps,
                "doc {doc}: approx={} exact={} diff={diff} eps={eps}",
                approx[doc],
                exact
            );
        }

        for bad_val in [f32::NAN, f32::INFINITY, 1e25] {
            let mut bad_query = query;
            bad_query[17] = bad_val;
            assert!(approx_error_bound(&bad_query).is_none());
        }
        for &bad_bits in &[0x7c00_u16, 0xfc00_u16, 0x7e01_u16, 0xffff_u16] {
            for &lane in &[0usize, 1, 7, 8, 15, 16, 127, 255] {
                let mut bad_raw = [0u8; RAW_VECTOR_BYTES];
                bad_raw[lane * 2..lane * 2 + 2].copy_from_slice(&bad_bits.to_le_bytes());
                let mut out = [0.0_f64; 1];
                assert!(!approx_cosines_raw(&bad_raw, &query, &mut out));
            }
        }
    }
}
