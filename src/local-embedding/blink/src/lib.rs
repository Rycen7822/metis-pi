//! Pinned local Blink-code-16M-int8 encoder and FP16 document representation.
#[cfg(target_arch = "x86_64")]
mod vnni;

use half::{f16, slice::HalfFloatSliceExt};
use memmap2::Mmap;
use serde::Deserialize;
use std::{collections::BTreeMap, fs::File, path::Path};

// This prepared vocabulary is WordPiece. Fixed dispatch avoids ModelWrapper's
// intermediate JSON tree without changing the tokenizer's other components.
type Tokenizer = tokenizers::TokenizerImpl<
    tokenizers::models::wordpiece::WordPiece,
    tokenizers::normalizers::NormalizerWrapper,
    tokenizers::pre_tokenizers::PreTokenizerWrapper,
    tokenizers::processors::PostProcessorWrapper,
    tokenizers::decoders::DecoderWrapper,
>;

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

fn map_bounded(path: &Path, min: usize, max: usize) -> Result<Mmap> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let len = usize::try_from(meta.len())?;
    if !meta.is_file() || len < min || len > max {
        return Err("Unsupported Blink-code-16M-int8 artifact".into());
    }
    // Prepared model files are immutable while mapped; never edited in place.
    Ok(unsafe { Mmap::map(&file)? })
}

pub struct Encoder {
    weights: Mmap,
    tokenizer: Tokenizer,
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
            return Err("Unsupported Blink tensor representation".into());
        }
        let mut tokenizer: Tokenizer = {
            let json = map_bounded(&directory.join("tokenizer.json"), 1, 4 << 20)?;
            std::str::from_utf8(&json)?.parse()?
        };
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
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2")
        && is_x86_feature_detected!("f16c")
        && is_x86_feature_detected!("fma")
    {
        // SAFETY: runtime detection guarantees AVX2, F16C and FMA are available.
        return unsafe { similarity_avx2_fma(bytes, query) };
    }
    similarity_scalar(bytes, query)
}

fn similarity_scalar(bytes: &[u8; DOCUMENT_BYTES], query: &Vector) -> Result<f64> {
    let mut dot = 0.0_f32;
    let mut norm = 0.0_f32;
    for (chunk, &q) in bytes.chunks_exact(2).zip(query) {
        let d = f16::from_le_bytes([chunk[0], chunk[1]]).to_f32();
        if !d.is_finite() {
            return Err("Invalid Blink vector in Recall cache".into());
        }
        dot += d * q;
        norm += d * d;
    }
    finish_cosine(dot, norm)
}

#[inline]
fn finish_cosine(dot: f32, norm: f32) -> Result<f64> {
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c,fma")]
unsafe fn similarity_avx2_fma(bytes: &[u8; DOCUMENT_BYTES], query: &Vector) -> Result<f64> {
    use std::arch::x86_64::{
        _mm_add_ps, _mm_cvtss_f32, _mm_hadd_ps, _mm_movehdup_ps, _mm256_add_ps, _mm256_and_si256,
        _mm256_castps256_ps128, _mm256_castsi256_si128, _mm256_cmpeq_epi16, _mm256_cvtph_ps,
        _mm256_extractf128_ps, _mm256_extracti128_si256, _mm256_fmadd_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi16,
        _mm256_setzero_ps, _mm256_setzero_si256,
    };
    let exp_mask = _mm256_set1_epi16(0x7c00_u16 as i16);
    let mut any_nf = _mm256_setzero_si256();
    let mut dot0 = _mm256_setzero_ps();
    let mut dot1 = _mm256_setzero_ps();
    let mut dot2 = _mm256_setzero_ps();
    let mut dot3 = _mm256_setzero_ps();
    let mut norm0 = _mm256_setzero_ps();
    let mut norm1 = _mm256_setzero_ps();
    let mut norm2 = _mm256_setzero_ps();
    let mut norm3 = _mm256_setzero_ps();
    let src = bytes.as_ptr();
    let q_ptr = query.as_ptr();
    for step in 0..8 {
        let bo = step * 64;
        let fo = step * 32;
        // SAFETY: bytes is 512 bytes (8 * 64) and query is 256 f32s (8 * 32).
        let v0 = unsafe { _mm256_loadu_si256(src.add(bo).cast()) };
        let v1 = unsafe { _mm256_loadu_si256(src.add(bo + 32).cast()) };
        let nf0 = _mm256_cmpeq_epi16(_mm256_and_si256(v0, exp_mask), exp_mask);
        let nf1 = _mm256_cmpeq_epi16(_mm256_and_si256(v1, exp_mask), exp_mask);
        any_nf = _mm256_or_si256(any_nf, _mm256_or_si256(nf0, nf1));

        let d0 = _mm256_cvtph_ps(_mm256_castsi256_si128(v0));
        let d1 = _mm256_cvtph_ps(_mm256_extracti128_si256::<1>(v0));
        let d2 = _mm256_cvtph_ps(_mm256_castsi256_si128(v1));
        let d3 = _mm256_cvtph_ps(_mm256_extracti128_si256::<1>(v1));

        let q0 = unsafe { _mm256_loadu_ps(q_ptr.add(fo)) };
        let q1 = unsafe { _mm256_loadu_ps(q_ptr.add(fo + 8)) };
        let q2 = unsafe { _mm256_loadu_ps(q_ptr.add(fo + 16)) };
        let q3 = unsafe { _mm256_loadu_ps(q_ptr.add(fo + 24)) };

        dot0 = _mm256_fmadd_ps(d0, q0, dot0);
        norm0 = _mm256_fmadd_ps(d0, d0, norm0);
        dot1 = _mm256_fmadd_ps(d1, q1, dot1);
        norm1 = _mm256_fmadd_ps(d1, d1, norm1);
        dot2 = _mm256_fmadd_ps(d2, q2, dot2);
        norm2 = _mm256_fmadd_ps(d2, d2, norm2);
        dot3 = _mm256_fmadd_ps(d3, q3, dot3);
        norm3 = _mm256_fmadd_ps(d3, d3, norm3);
    }
    if _mm256_movemask_epi8(any_nf) != 0 {
        return Err("Invalid Blink vector in Recall cache".into());
    }
    let dot = _mm256_add_ps(_mm256_add_ps(dot0, dot1), _mm256_add_ps(dot2, dot3));
    let norm = _mm256_add_ps(_mm256_add_ps(norm0, norm1), _mm256_add_ps(norm2, norm3));
    let d4 = _mm_add_ps(_mm256_castps256_ps128(dot), _mm256_extractf128_ps::<1>(dot));
    let n4 = _mm_add_ps(_mm256_castps256_ps128(norm), _mm256_extractf128_ps::<1>(norm));
    let dn4 = _mm_hadd_ps(d4, n4);
    let dn2 = _mm_hadd_ps(dn4, dn4);
    finish_cosine(_mm_cvtss_f32(dn2), _mm_cvtss_f32(_mm_movehdup_ps(dn2)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_roundtrip_matches_scalar_and_rejects_non_finite() {
        let mut v = [0.0_f32; DIMENSIONS];
        let mut q = [0.0_f32; DIMENSIONS];
        for i in 0..DIMENSIONS {
            v[i] = ((i as f32 * 0.23).sin()) * 0.125;
            q[i] = ((i as f32 * 0.37).cos()) * 0.125;
        }
        for vec in [&mut v, &mut q] {
            let norm = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
            vec.iter_mut().for_each(|x| *x /= norm);
        }
        let bytes = document(&v);
        let self_sim = similarity(&bytes, &v).unwrap();
        assert!((self_sim - 1.0).abs() < 1e-3, "self similarity was {self_sim}");
        let simd_score = similarity(&bytes, &q).unwrap();
        let scalar_score = similarity_scalar(&bytes, &q).unwrap();
        assert!(
            (simd_score - scalar_score).abs() < 1e-5,
            "simd={simd_score} scalar={scalar_score}"
        );

        let zero = document(&[0.0; DIMENSIONS]);
        assert_eq!(similarity(&zero, &v).unwrap(), 0.0);

        for lane in [0usize, 7, 15, 128, 255] {
            for bad_bits in [0x7c00_u16, 0xfc00_u16, 0x7e01_u16, 0xffff_u16] {
                let mut bad = bytes;
                bad[lane * 2..lane * 2 + 2].copy_from_slice(&bad_bits.to_le_bytes());
                assert!(similarity(&bad, &v).is_err(), "lane={lane} bits={bad_bits:#x}");
            }
        }
    }
}
