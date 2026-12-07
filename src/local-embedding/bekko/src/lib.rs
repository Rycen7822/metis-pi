//! Local Bekko128 encoding and scoring; independent of corpus and storage.
use half::{f16, slice::HalfFloatSliceExt};
use memmap2::Mmap;
use metis_embedding_common::{Result, fp16, mmap::map_bounded, wordpiece::WordPieceTokenizer};
use serde::Deserialize;
use std::{fs::File, io::BufReader, path::Path};

// Bekko-128 produces one fixed-width vector per text document or query.
pub const EMBEDDING_DIMENSION: usize = 128;
const ROWS: usize = 200_000;
pub const REVISION: &str = "c18167b8f244c1bc6de21ce9b710bac8a29c4615";

#[derive(Deserialize)]
struct Manifest {
    format_version: u32,
    model: String,
    revision: String,
    rows: usize,
    dimensions: usize,
    pack_bytes: usize,
    normalization_epsilon: f32,
    add_special_tokens: bool,
    truncation: bool,
}

pub struct Encoder {
    map: Mmap,
    tokenizer: WordPieceTokenizer,
    scales_offset: usize,
    epsilon: f32,
    use_avx2: bool,
}

impl Encoder {
    pub fn open(directory: &Path) -> Result<Self> {
        let manifest: Manifest =
            serde_json::from_reader(BufReader::new(File::open(directory.join("manifest.json"))?))?;
        if manifest.format_version != 1
            || manifest.model != "bekko_static_128"
            || manifest.revision != REVISION
            || manifest.rows != ROWS
            || manifest.dimensions != EMBEDDING_DIMENSION
            || manifest.add_special_tokens
            || manifest.truncation
            || manifest.normalization_epsilon != 1e-12
        {
            return Err("ARTIFACT_MISMATCH: unsupported Bekko manifest".into());
        }
        let expected_size = 64 + ROWS * EMBEDDING_DIMENSION + ROWS * 4;
        if manifest.pack_bytes != expected_size {
            return Err("ARTIFACT_MISMATCH: invalid Bekko pack size".into());
        }
        let map = map_bounded(
            &directory.join("bekko128.pack"),
            expected_size,
            expected_size,
            "ARTIFACT_MISMATCH: invalid Bekko pack size",
        )?;
        let u32_at = |at| u32::from_le_bytes(map[at..at + 4].try_into().unwrap());
        let u64_at = |at| u64::from_le_bytes(map[at..at + 8].try_into().unwrap());
        let scales_offset = 64 + ROWS * EMBEDDING_DIMENSION;
        if &map[..8] != b"SGRBK128"
            || u32_at(8) != 1
            || u32_at(12) != ROWS as u32
            || u32_at(16) != EMBEDDING_DIMENSION as u32
            || u32_at(20) != 0
            || u64_at(24) != 64
            || u64_at(32) != scales_offset as u64
            || u64_at(40) != expected_size as u64
        {
            return Err("ARTIFACT_MISMATCH: invalid Bekko pack header".into());
        }
        let tokenizer = WordPieceTokenizer::open(&directory.join("tokenizer.json"), 16 << 20, true)?;
        #[cfg(target_arch = "x86_64")]
        let use_avx2 = std::arch::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let use_avx2 = false;
        Ok(Self {
            map,
            tokenizer,
            scales_offset,
            epsilon: manifest.normalization_epsilon,
            use_avx2,
        })
    }

    pub fn encode(&self, text: &str) -> Result<([f32; EMBEDDING_DIMENSION], usize)> {
        let ids = self.tokenizer.encode(text)?;
        self.encode_ids(&ids, self.use_avx2)
            .map(|(_, normalized)| (normalized, ids.len()))
    }

    fn encode_ids(
        &self,
        ids: &[u32],
        use_avx2: bool,
    ) -> Result<([f32; EMBEDDING_DIMENSION], [f32; EMBEDDING_DIMENSION])> {
        let table = &self.map[64..self.scales_offset];
        let scales_bytes = &self.map[self.scales_offset..];
        let mut raw = [0.0; EMBEDDING_DIMENSION];
        for chunk in ids.chunks(64) {
            let mut scales = [0.0_f32; 64];
            for (dst, &id) in scales.iter_mut().zip(chunk) {
                if id as usize >= ROWS {
                    return Err("ARTIFACT_MISMATCH: token outside Bekko vocabulary".into());
                }
                let at = id as usize * 4;
                let scale = f32::from_le_bytes(scales_bytes[at..at + 4].try_into().unwrap());
                if !scale.is_finite() {
                    return Err("ARTIFACT_MISMATCH: non-finite Bekko scale".into());
                }
                *dst = scale;
            }
            let chunk_scales = &scales[..chunk.len()];
            #[cfg(target_arch = "x86_64")]
            if use_avx2 {
                // Rust's feature detector includes OSXSAVE/XCR0 validation.
                unsafe { accumulate_avx2(table, chunk_scales, chunk, &mut raw) };
            } else {
                accumulate_scalar(table, chunk_scales, chunk, &mut raw);
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                let _ = use_avx2;
                accumulate_scalar(table, chunk_scales, chunk, &mut raw);
            }
        }
        if !ids.is_empty() {
            for value in &mut raw {
                *value /= ids.len() as f32;
            }
        }
        let norm = raw
            .iter()
            .map(|x| x * x)
            .sum::<f32>()
            .sqrt()
            .max(self.epsilon);
        let normalized = raw.map(|x| x / norm);
        if normalized.iter().any(|x| !x.is_finite()) {
            return Err("non-finite Bekko output".into());
        }
        Ok((raw, normalized))
    }
}

fn accumulate_scalar(
    table: &[u8],
    scales: &[f32],
    ids: &[u32],
    sum: &mut [f32; EMBEDDING_DIMENSION],
) {
    for (&id, &scale) in ids.iter().zip(scales) {
        let row = &table[id as usize * EMBEDDING_DIMENSION..][..EMBEDDING_DIMENSION];
        for (value, &weight) in sum.iter_mut().zip(row) {
            *value += (weight as i8 as f32) * scale;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn accumulate_avx2(
    table: &[u8],
    scales: &[f32],
    ids: &[u32],
    sum: &mut [f32; EMBEDDING_DIMENSION],
) {
    use std::arch::x86_64::*;
    // Eight live YMM accumulators cover 64 dimensions. Each dimension retains
    // original token order; there is no FMA target or FP reassociation.
    unsafe {
        for stripe in (0..EMBEDDING_DIMENSION).step_by(64) {
            let mut accumulators: [__m256; 8] =
                std::array::from_fn(|i| _mm256_loadu_ps(sum.as_ptr().add(stripe + i * 8)));
            for (&id, &scale) in ids.iter().zip(scales) {
                let row = table
                    .as_ptr()
                    .add(id as usize * EMBEDDING_DIMENSION + stripe);
                let scale = _mm256_set1_ps(scale);
                for (i, accumulator) in accumulators.iter_mut().enumerate() {
                    let bytes = _mm_loadl_epi64(row.add(i * 8).cast());
                    let weights = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(bytes));
                    *accumulator = _mm256_add_ps(*accumulator, _mm256_mul_ps(weights, scale));
                }
            }
            for (i, accumulator) in accumulators.into_iter().enumerate() {
                _mm256_storeu_ps(sum.as_mut_ptr().add(stripe + i * 8), accumulator);
            }
        }
    }
}

pub struct Document {
    values: [f16; EMBEDDING_DIMENSION],
    inverse_norm: f32,
}

impl Document {
    pub fn from_stored(values: &[f16; EMBEDDING_DIMENSION], inverse_norm: f32) -> Self {
        Self {
            values: *values,
            inverse_norm,
        }
    }

    pub fn from_normalized(vector: &[f32; EMBEDDING_DIMENSION]) -> Self {
        let mut values = [f16::ZERO; EMBEDDING_DIMENSION];
        values.convert_from_f32_slice(vector);
        let mut decoded = [0.0_f32; EMBEDDING_DIMENSION];
        values.convert_to_f32_slice(&mut decoded);
        let norm = decoded.iter().map(|&v| v * v).sum::<f32>().sqrt();
        Self {
            values,
            inverse_norm: if norm > 0.0 { norm.recip() } else { 0.0 },
        }
    }

    pub fn stored(&self) -> (&[f16; EMBEDDING_DIMENSION], f32) {
        (&self.values, self.inverse_norm)
    }

    pub fn score(&self, query: &[f32; EMBEDDING_DIMENSION]) -> f64 {
        Self::score_stored(&self.values, self.inverse_norm, query)
    }

    pub fn score_stored(
        values: &[f16; EMBEDDING_DIMENSION],
        inverse_norm: f32,
        query: &[f32; EMBEDDING_DIMENSION],
    ) -> f64 {
        let dot = values
            .iter()
            .zip(query)
            .map(|(d, q)| d.to_f32() * q)
            .sum::<f32>();
        (dot * inverse_norm) as f64
    }
}

pub const DOCUMENT_BYTES: usize = EMBEDDING_DIMENSION * 2 + 4;

impl Document {
    pub fn to_bytes(&self) -> [u8; DOCUMENT_BYTES] {
        let mut bytes = [0; DOCUMENT_BYTES];
        for (slot, value) in bytes.chunks_exact_mut(2).zip(self.values) {
            slot.copy_from_slice(&value.to_bits().to_le_bytes());
        }
        bytes[DOCUMENT_BYTES - 4..].copy_from_slice(&self.inverse_norm.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: &[u8; DOCUMENT_BYTES]) -> Option<Self> {
        let mut values = [f16::ZERO; EMBEDDING_DIMENSION];
        for (value, pair) in values.iter_mut().zip(bytes.chunks_exact(2)) {
            *value = f16::from_bits(u16::from_le_bytes([pair[0], pair[1]]));
            if !value.is_finite() {
                return None;
            }
        }
        let inverse_norm = f32::from_le_bytes(bytes[DOCUMENT_BYTES - 4..].try_into().ok()?);
        (inverse_norm.is_finite() && inverse_norm >= 0.0).then_some(Self { values, inverse_norm })
    }

    pub fn score_bytes(
        bytes: &[u8; DOCUMENT_BYTES],
        query: &[f32; EMBEDDING_DIMENSION],
    ) -> Option<f64> {
        let inverse_norm = f32::from_le_bytes(bytes[DOCUMENT_BYTES - 4..].try_into().ok()?);
        if !inverse_norm.is_finite() || inverse_norm < 0.0 {
            return None;
        }
        let dot = fp16::dot_f16_bytes(&bytes[..EMBEDDING_DIMENSION * 2], query)?;
        let score = f64::from(dot * inverse_norm);
        score.is_finite().then_some(score)
    }
}

const SCAN_ROWS: usize = 1024;

/// Query-scoped scratch only, not a second persistent representation. The 1024
/// rows use [128 dimensions][8 rows] tiles: filling one tile stays in L1 rather
/// than striding 1024 rows across conflicting cache sets. SIMD lanes remain
/// independent documents; each dot keeps scalar dimension order and signed zero.
/// Full blocks flush automatically; finish consumes every tail row.
pub struct TextScan {
    values: Vec<f16>,
    inverse_norms: Vec<f32>,
    query: [f32; EMBEDDING_DIMENSION],
    rows: usize,
    scores: Vec<f64>,
    #[cfg(target_arch = "x86_64")]
    use_avx2: bool,
}

impl TextScan {
    pub fn new(query: &[f32; EMBEDDING_DIMENSION], count: usize) -> Self {
        Self {
            values: vec![f16::ZERO; SCAN_ROWS * EMBEDDING_DIMENSION],
            inverse_norms: vec![0.0; SCAN_ROWS],
            query: *query,
            rows: 0,
            scores: Vec::with_capacity(count),
            #[cfg(target_arch = "x86_64")]
            use_avx2: std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("f16c"),
        }
    }

    pub fn push(&mut self, document: Document) -> Result<()> {
        let base = self.rows / 8 * EMBEDDING_DIMENSION * 8;
        let lane = self.rows % 8;
        for (dimension, value) in document.values.into_iter().enumerate() {
            self.values[base + dimension * 8 + lane] = value;
        }
        self.inverse_norms[self.rows] = document.inverse_norm;
        self.rows += 1;
        if self.rows == SCAN_ROWS {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let first = self.scores.len();
        self.scores.resize(first + self.rows, 0.0);
        let output = &mut self.scores[first..];
        #[cfg(target_arch = "x86_64")]
        if self.use_avx2 {
            // The dispatch checks AVX2 OS state as well as the F16C feature.
            unsafe { scan_avx2(&self.values, &self.inverse_norms, &self.query, output) };
        } else {
            scan_scalar(&self.values, &self.inverse_norms, &self.query, output);
        }
        #[cfg(not(target_arch = "x86_64"))]
        scan_scalar(&self.values, &self.inverse_norms, &self.query, output);
        if output.iter().any(|score| !score.is_finite()) {
            return Err("non-finite cached text score".into());
        }
        self.rows = 0;
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<f64>> {
        self.flush()?;
        Ok(self.scores)
    }
}

fn scan_row(
    values: &[f16],
    inverse_norms: &[f32],
    query: &[f32; EMBEDDING_DIMENSION],
    row: usize,
) -> f64 {
    let base = row / 8 * EMBEDDING_DIMENSION * 8;
    let lane = row % 8;
    let dot = (0..EMBEDDING_DIMENSION)
        .map(|dimension| values[base + dimension * 8 + lane].to_f32() * query[dimension])
        .sum::<f32>();
    (dot * inverse_norms[row]) as f64
}

fn scan_scalar(
    values: &[f16],
    inverse_norms: &[f32],
    query: &[f32; EMBEDDING_DIMENSION],
    output: &mut [f64],
) {
    for (row, score) in output.iter_mut().enumerate() {
        *score = scan_row(values, inverse_norms, query, row);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c")]
unsafe fn scan_avx2(
    values: &[f16],
    inverse_norms: &[f32],
    query: &[f32; EMBEDDING_DIMENSION],
    output: &mut [f64],
) {
    use std::arch::x86_64::*;
    let full_rows = output.len() / 8 * 8;
    unsafe {
        for row in (0..full_rows).step_by(8) {
            // Sum<f32> uses -0.0 as its identity; preserve it for zero vectors.
            let mut dot = _mm256_set1_ps(-0.0);
            for (dimension, &q) in query.iter().enumerate() {
                let half = _mm_loadu_si128(
                    values
                        .as_ptr()
                        .add(row * EMBEDDING_DIMENSION + dimension * 8)
                        .cast(),
                );
                let document = _mm256_cvtph_ps(half);
                dot = _mm256_add_ps(dot, _mm256_mul_ps(document, _mm256_set1_ps(q)));
            }
            let normalized = _mm256_mul_ps(dot, _mm256_loadu_ps(inverse_norms.as_ptr().add(row)));
            let mut scores = [0.0_f32; 8];
            _mm256_storeu_ps(scores.as_mut_ptr(), normalized);
            for (target, score) in output[row..row + 8].iter_mut().zip(scores) {
                *target = score as f64;
            }
        }
    }
    for row in full_rows..output.len() {
        output[row] = scan_row(values, inverse_norms, query, row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_bytes_matches_scalar_and_rejects_invalid_payloads() {
        let mut v = [0.0_f32; EMBEDDING_DIMENSION];
        let mut q = [0.0_f32; EMBEDDING_DIMENSION];
        for i in 0..EMBEDDING_DIMENSION {
            v[i] = ((i as f32 * 0.29).sin()) * 0.125;
            q[i] = ((i as f32 * 0.41).cos()) * 0.125;
        }
        let doc = Document::from_normalized(&v);
        let bytes = doc.to_bytes();
        let fast = Document::score_bytes(&bytes, &q).unwrap();
        let exact = Document::from_bytes(&bytes).unwrap().score(&q);
        assert!((fast - exact).abs() < 1e-5, "fast={fast} exact={exact}");

        for lane in [0usize, 15, 64, 127] {
            for bad_bits in [0x7c00_u16, 0xfc00_u16, 0x7e01_u16] {
                let mut bad = bytes;
                bad[lane * 2..lane * 2 + 2].copy_from_slice(&bad_bits.to_le_bytes());
                assert!(Document::score_bytes(&bad, &q).is_none());
            }
        }
        let mut neg_inv = bytes;
        neg_inv[DOCUMENT_BYTES - 4..].copy_from_slice(&(-1.0_f32).to_le_bytes());
        assert!(Document::score_bytes(&neg_inv, &q).is_none());
    }
}
