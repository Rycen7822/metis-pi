//! Runtime-dispatched x86-64 AVX2 + F16C + FMA FP16 decode, dot, and cosine kernels.
use half::f16;

#[inline]
pub fn has_avx2_f16c_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("f16c")
            && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[inline]
fn finish_cosine(dot: f32, norm: f32) -> f64 {
    if norm > 0.0 {
        f64::from(dot * norm.sqrt().recip())
    } else {
        0.0
    }
}

/// Decodes `D` packed little-endian FP16 values (`D * 2` bytes) into `dst`.
pub fn decode_f16_bytes<const D: usize>(raw: &[u8], dst: &mut [f32; D]) {
    const { assert!(D.is_multiple_of(8)) };
    assert_eq!(raw.len(), D * 2);
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("f16c") {
        // SAFETY: runtime detection guarantees AVX2 and F16C, and raw.len() == D * 2.
        unsafe { decode_f16_f16c::<D>(raw, dst) };
        return;
    }
    for (out, pair) in dst.iter_mut().zip(raw.chunks_exact(2)) {
        *out = f16::from_le_bytes([pair[0], pair[1]]).to_f32();
    }
}

/// Computes `dot(fp16_le(raw), query)` in one pass, returning `None` if any lane is non-finite.
pub fn dot_f16_bytes<const D: usize>(raw: &[u8], query: &[f32; D]) -> Option<f32> {
    const { assert!(D.is_multiple_of(32)) };
    if raw.len() != D * 2 {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    if has_avx2_f16c_fma() {
        // SAFETY: runtime detection guarantees AVX2, F16C and FMA, and raw.len() == D * 2.
        return unsafe { dot_f16_avx2_fma::<D>(raw, query) };
    }
    let mut dot = 0.0_f32;
    for (pair, &q) in raw.chunks_exact(2).zip(query) {
        let d = f16::from_le_bytes([pair[0], pair[1]]).to_f32();
        if !d.is_finite() {
            return None;
        }
        dot += d * q;
    }
    Some(dot)
}

/// Computes `dot / ||d||` for one packed FP16 vector; returns `None` on any non-finite input/output.
pub fn cosine_f16_bytes<const D: usize>(raw: &[u8], query: &[f32; D]) -> Option<f64> {
    const { assert!(D.is_multiple_of(32)) };
    if raw.len() != D * 2 {
        return None;
    }
    let mut out = [0.0_f64; 1];
    if !cosine_f16_batch::<D>(raw, query, &mut out) || !out[0].is_finite() {
        return None;
    }
    Some(out[0])
}

/// Computes `dot / ||d||` for a contiguous batch of packed FP16 vectors.
/// Returns `false` if any FP16 lane in the batch is NaN or Inf.
pub fn cosine_f16_batch<const D: usize>(raw: &[u8], query: &[f32; D], out: &mut [f64]) -> bool {
    const { assert!(D.is_multiple_of(32)) };
    let stride = D * 2;
    assert_eq!(raw.len(), out.len() * stride);
    #[cfg(target_arch = "x86_64")]
    if has_avx2_f16c_fma() {
        // SAFETY: runtime detection guarantees AVX2, F16C and FMA, and raw.len() == out.len() * stride.
        return unsafe { cosine_f16_batch_avx2_fma::<D>(raw, query, out) };
    }
    for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(stride)) {
        let mut dot = 0.0_f32;
        let mut norm = 0.0_f32;
        for (pair, &q) in chunk.chunks_exact(2).zip(query) {
            let bits = u16::from_le_bytes([pair[0], pair[1]]);
            if (bits & 0x7c00) == 0x7c00 {
                return false;
            }
            let d = f16::from_bits(bits).to_f32();
            dot += d * q;
            norm += d * d;
        }
        *dst = finish_cosine(dot, norm);
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c")]
unsafe fn decode_f16_f16c<const D: usize>(raw: &[u8], dst: &mut [f32; D]) {
    use std::arch::x86_64::{_mm_loadu_si128, _mm256_cvtph_ps, _mm256_storeu_ps};
    let src = raw.as_ptr();
    let out = dst.as_mut_ptr();
    for i in 0..(D / 8) {
        // SAFETY: caller verified raw.len() == D * 2 and dst has D f32s.
        let bits = unsafe { _mm_loadu_si128(src.add(i * 16).cast()) };
        let vals = _mm256_cvtph_ps(bits);
        unsafe { _mm256_storeu_ps(out.add(i * 8), vals) };
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2,f16c,fma")]
unsafe fn reduce_f16_row_avx2<const D: usize, const WITH_NORM: bool>(
    src: *const u8,
    q_ptr: *const f32,
    exp_mask: std::arch::x86_64::__m256i,
    any_nf: &mut std::arch::x86_64::__m256i,
) -> (f32, f32) {
    use std::arch::x86_64::{
        _mm_add_ps, _mm_cvtss_f32, _mm_hadd_ps, _mm_movehdup_ps, _mm256_add_ps, _mm256_and_si256,
        _mm256_castps256_ps128, _mm256_castsi256_si128, _mm256_cmpeq_epi16, _mm256_cvtph_ps,
        _mm256_extractf128_ps, _mm256_extracti128_si256, _mm256_fmadd_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_or_si256, _mm256_setzero_ps,
    };
    let mut dot = [_mm256_setzero_ps(); 4];
    let mut norm = [_mm256_setzero_ps(); 4];
    for step in 0..(D / 32) {
        let bo = step * 64;
        let fo = step * 32;
        // SAFETY: caller guarantees src has D * 2 bytes and q_ptr has D f32s.
        let v0 = unsafe { _mm256_loadu_si256(src.add(bo).cast()) };
        let v1 = unsafe { _mm256_loadu_si256(src.add(bo + 32).cast()) };
        let nf0 = _mm256_cmpeq_epi16(_mm256_and_si256(v0, exp_mask), exp_mask);
        let nf1 = _mm256_cmpeq_epi16(_mm256_and_si256(v1, exp_mask), exp_mask);
        *any_nf = _mm256_or_si256(*any_nf, _mm256_or_si256(nf0, nf1));

        let d = [
            _mm256_cvtph_ps(_mm256_castsi256_si128(v0)),
            _mm256_cvtph_ps(_mm256_extracti128_si256::<1>(v0)),
            _mm256_cvtph_ps(_mm256_castsi256_si128(v1)),
            _mm256_cvtph_ps(_mm256_extracti128_si256::<1>(v1)),
        ];
        for lane in 0..4 {
            let q = unsafe { _mm256_loadu_ps(q_ptr.add(fo + lane * 8)) };
            dot[lane] = _mm256_fmadd_ps(d[lane], q, dot[lane]);
            if WITH_NORM {
                norm[lane] = _mm256_fmadd_ps(d[lane], d[lane], norm[lane]);
            }
        }
    }
    let dot_v = _mm256_add_ps(_mm256_add_ps(dot[0], dot[1]), _mm256_add_ps(dot[2], dot[3]));
    let d4 = _mm_add_ps(_mm256_castps256_ps128(dot_v), _mm256_extractf128_ps::<1>(dot_v));
    if WITH_NORM {
        let norm_v = _mm256_add_ps(
            _mm256_add_ps(norm[0], norm[1]),
            _mm256_add_ps(norm[2], norm[3]),
        );
        let n4 = _mm_add_ps(
            _mm256_castps256_ps128(norm_v),
            _mm256_extractf128_ps::<1>(norm_v),
        );
        let dn4 = _mm_hadd_ps(d4, n4);
        let dn2 = _mm_hadd_ps(dn4, dn4);
        (_mm_cvtss_f32(dn2), _mm_cvtss_f32(_mm_movehdup_ps(dn2)))
    } else {
        let d2 = _mm_hadd_ps(d4, d4);
        let d1 = _mm_hadd_ps(d2, d2);
        (_mm_cvtss_f32(d1), 0.0)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c,fma")]
unsafe fn dot_f16_avx2_fma<const D: usize>(raw: &[u8], query: &[f32; D]) -> Option<f32> {
    use std::arch::x86_64::{_mm256_movemask_epi8, _mm256_set1_epi16, _mm256_setzero_si256};
    let exp_mask = _mm256_set1_epi16(0x7c00_u16 as i16);
    let mut any_nf = _mm256_setzero_si256();
    // SAFETY: caller verified raw.len() == D * 2 and query has D f32s.
    let (dot, _) = unsafe {
        reduce_f16_row_avx2::<D, false>(raw.as_ptr(), query.as_ptr(), exp_mask, &mut any_nf)
    };
    (_mm256_movemask_epi8(any_nf) == 0).then_some(dot)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c,fma")]
unsafe fn cosine_f16_batch_avx2_fma<const D: usize>(
    raw: &[u8],
    query: &[f32; D],
    out: &mut [f64],
) -> bool {
    use std::arch::x86_64::{_mm256_movemask_epi8, _mm256_set1_epi16, _mm256_setzero_si256};
    let exp_mask = _mm256_set1_epi16(0x7c00_u16 as i16);
    let mut any_nf = _mm256_setzero_si256();
    for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(D * 2)) {
        // SAFETY: each chunk has D * 2 bytes and query has D f32s.
        let (dot, norm) = unsafe {
            reduce_f16_row_avx2::<D, true>(chunk.as_ptr(), query.as_ptr(), exp_mask, &mut any_nf)
        };
        *dst = finish_cosine(dot, norm);
    }
    _mm256_movemask_epi8(any_nf) == 0
}
