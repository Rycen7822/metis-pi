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

pub(crate) const RAW_VECTOR_BYTES: usize = DIMENSIONS * 2;

pub(crate) fn cached_cosine(values: &[f16; DIMENSIONS], query: &[f32; DIMENSIONS]) -> f64 {
    let mut decoded = [0.0_f32; DIMENSIONS];
    values.convert_to_f32_slice(&mut decoded);
    cosine_ordered(decoded.into_iter(), query)
}

pub(crate) fn cached_cosine_raw(raw: &[u8; RAW_VECTOR_BYTES], query: &[f32; DIMENSIONS]) -> f64 {
    let mut decoded = [0.0_f32; DIMENSIONS];
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("f16c") {
        unsafe { decode_raw_f16c(raw, &mut decoded) };
        return cosine_ordered(decoded.into_iter(), query);
    }
    for (dst, chunk) in decoded.iter_mut().zip(raw.chunks_exact(2)) {
        *dst = f16::from_le_bytes([chunk[0], chunk[1]]).to_f32();
    }
    cosine_ordered(decoded.into_iter(), query)
}

pub(crate) fn has_fast_cosine() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("f16c")
            && is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

pub(crate) fn approx_error_bound(query: &[f32; DIMENSIONS]) -> Option<f64> {
    let mut sum_sq = 0.0_f64;
    for &q in query {
        if !q.is_finite() || q.abs() > 1e20 {
            return None;
        }
        let q64 = q as f64;
        sum_sq += q64 * q64;
    }
    let q_norm = sum_sq.sqrt();
    q_norm.is_finite().then_some((1e-4_f64 * q_norm).max(1e-12_f64))
}

pub(crate) fn approx_cosines_raw(
    raw: &[u8],
    query: &[f32; DIMENSIONS],
    out: &mut [f64],
) -> bool {
    debug_assert_eq!(raw.len(), out.len() * RAW_VECTOR_BYTES);
    #[cfg(target_arch = "x86_64")]
    if has_fast_cosine() {
        return unsafe { approx_cosines_avx2(raw, query, out) };
    }
    for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(RAW_VECTOR_BYTES)) {
        let mut non_finite = false;
        for pair in chunk.chunks_exact(2) {
            let bits = u16::from_le_bytes([pair[0], pair[1]]);
            non_finite |= (bits & 0x7c00) == 0x7c00;
        }
        if non_finite {
            return false;
        }
        let fixed: &[u8; RAW_VECTOR_BYTES] = chunk.try_into().expect("fixed code vector width");
        *dst = cached_cosine_raw(fixed, query);
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c")]
unsafe fn decode_raw_f16c(raw: &[u8; RAW_VECTOR_BYTES], dst: &mut [f32; DIMENSIONS]) {
    use std::arch::x86_64::{_mm_loadu_si128, _mm256_cvtph_ps, _mm256_storeu_ps};
    let src = raw.as_ptr();
    let out = dst.as_mut_ptr();
    for i in 0..(DIMENSIONS / 8) {
        let bits = unsafe { _mm_loadu_si128(src.add(i * 16).cast()) };
        let vals = _mm256_cvtph_ps(bits);
        unsafe { _mm256_storeu_ps(out.add(i * 8), vals) };
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c,fma")]
unsafe fn approx_cosines_avx2(
    raw: &[u8],
    query: &[f32; DIMENSIONS],
    out: &mut [f64],
) -> bool {
    use std::arch::x86_64::{
        _mm_add_ps, _mm_cvtss_f32, _mm_hadd_ps, _mm_movehdup_ps, _mm256_add_ps, _mm256_and_si256,
        _mm256_castps256_ps128, _mm256_castsi256_si128, _mm256_cmpeq_epi16, _mm256_cvtph_ps,
        _mm256_extractf128_ps, _mm256_extracti128_si256, _mm256_fmadd_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi16,
        _mm256_setzero_ps, _mm256_setzero_si256,
    };
    let exp_mask = _mm256_set1_epi16(0x7c00_u16 as i16);
    let q_ptr = query.as_ptr();
    let mut any_non_finite = _mm256_setzero_si256();
    for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(RAW_VECTOR_BYTES)) {
        let ptr = chunk.as_ptr();
        let mut dot0 = _mm256_setzero_ps();
        let mut dot1 = _mm256_setzero_ps();
        let mut dot2 = _mm256_setzero_ps();
        let mut dot3 = _mm256_setzero_ps();
        let mut norm0 = _mm256_setzero_ps();
        let mut norm1 = _mm256_setzero_ps();
        let mut norm2 = _mm256_setzero_ps();
        let mut norm3 = _mm256_setzero_ps();
        for step in 0..8 {
            let byte_off = step * 64;
            let float_off = step * 32;
            let v0 = unsafe { _mm256_loadu_si256(ptr.add(byte_off).cast()) };
            let v1 = unsafe { _mm256_loadu_si256(ptr.add(byte_off + 32).cast()) };
            let nf0 = _mm256_cmpeq_epi16(_mm256_and_si256(v0, exp_mask), exp_mask);
            let nf1 = _mm256_cmpeq_epi16(_mm256_and_si256(v1, exp_mask), exp_mask);
            any_non_finite = _mm256_or_si256(any_non_finite, _mm256_or_si256(nf0, nf1));

            let d0 = _mm256_cvtph_ps(_mm256_castsi256_si128(v0));
            let d1 = _mm256_cvtph_ps(_mm256_extracti128_si256::<1>(v0));
            let d2 = _mm256_cvtph_ps(_mm256_castsi256_si128(v1));
            let d3 = _mm256_cvtph_ps(_mm256_extracti128_si256::<1>(v1));

            let q0 = unsafe { _mm256_loadu_ps(q_ptr.add(float_off)) };
            let q1 = unsafe { _mm256_loadu_ps(q_ptr.add(float_off + 8)) };
            let q2 = unsafe { _mm256_loadu_ps(q_ptr.add(float_off + 16)) };
            let q3 = unsafe { _mm256_loadu_ps(q_ptr.add(float_off + 24)) };

            dot0 = _mm256_fmadd_ps(d0, q0, dot0);
            norm0 = _mm256_fmadd_ps(d0, d0, norm0);
            dot1 = _mm256_fmadd_ps(d1, q1, dot1);
            norm1 = _mm256_fmadd_ps(d1, d1, norm1);
            dot2 = _mm256_fmadd_ps(d2, q2, dot2);
            norm2 = _mm256_fmadd_ps(d2, d2, norm2);
            dot3 = _mm256_fmadd_ps(d3, q3, dot3);
            norm3 = _mm256_fmadd_ps(d3, d3, norm3);
        }
        let dot = _mm256_add_ps(_mm256_add_ps(dot0, dot1), _mm256_add_ps(dot2, dot3));
        let norm = _mm256_add_ps(_mm256_add_ps(norm0, norm1), _mm256_add_ps(norm2, norm3));
        let d4 = _mm_add_ps(_mm256_castps256_ps128(dot), _mm256_extractf128_ps::<1>(dot));
        let n4 = _mm_add_ps(
            _mm256_castps256_ps128(norm),
            _mm256_extractf128_ps::<1>(norm),
        );
        let dn4 = _mm_hadd_ps(d4, n4);
        let dn2 = _mm_hadd_ps(dn4, dn4);
        let dot_sum = _mm_cvtss_f32(dn2);
        let norm_sum = _mm_cvtss_f32(_mm_movehdup_ps(dn2));
        *dst = if norm_sum > 0.0 {
            (dot_sum * norm_sum.sqrt().recip()) as f64
        } else {
            0.0
        };
    }
    _mm256_movemask_epi8(any_non_finite) == 0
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
                1 => {
                    vecs[doc].fill(f16::NEG_ZERO);
                }
                2 => {
                    for i in 0..DIMENSIONS {
                        vecs[doc][i] = if i % 2 == 0 {
                            f16::from_f32(1000.0)
                        } else {
                            f16::from_f32(-1000.0)
                        };
                    }
                    vecs[doc][0] = f16::from_f32(1000.5);
                }
                3 => {
                    vecs[doc].fill(f16::from_bits(1));
                }
                4 => {
                    vecs[doc].fill(f16::MAX);
                }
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

        let mut bad_query = query;
        bad_query[17] = f32::NAN;
        assert!(approx_error_bound(&bad_query).is_none());
        bad_query[17] = f32::INFINITY;
        assert!(approx_error_bound(&bad_query).is_none());
        bad_query[17] = 1e25;
        assert!(approx_error_bound(&bad_query).is_none());

        for &bad_bits in &[0x7c00_u16, 0xfc00_u16, 0x7e01_u16, 0xffff_u16] {
            for &lane in &[0usize, 1, 7, 8, 15, 16, 127, 255] {
                let mut bad_raw = [0u8; RAW_VECTOR_BYTES];
                bad_raw[lane * 2..lane * 2 + 2].copy_from_slice(&bad_bits.to_le_bytes());
                let mut out = [0.0_f64; 1];
                assert!(
                    !approx_cosines_raw(&bad_raw, &query, &mut out),
                    "missed non-finite {bad_bits:#x} at lane {lane}"
                );
            }
        }
    }
}
