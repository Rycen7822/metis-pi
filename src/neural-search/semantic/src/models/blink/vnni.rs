use super::{DIMENSIONS, Row, known_rows, sum_float};
use crate::Result;
use std::arch::x86_64::{
    __m256i, _mm256_add_epi32, _mm256_dpbusd_avx_epi32, _mm256_loadu_si256,
    _mm256_permute2x128_si256, _mm256_set1_epi8, _mm256_setzero_si256, _mm256_storeu_si256,
    _mm256_unpackhi_epi8, _mm256_unpackhi_epi16, _mm256_unpacklo_epi8, _mm256_unpacklo_epi16,
};

const MAX_EXACT_TOKENS: usize = (1 << f32::MANTISSA_DIGITS) / i8::MIN.unsigned_abs() as usize;
const ROWS_PER_DOT: usize = 4;
const BATCH_ROWS: usize = 256;
const REGISTER_BYTES: usize = size_of::<__m256i>();
const I32_LANES: usize = REGISTER_BYTES / size_of::<i32>();
const TILE_WIDTH: usize = 2 * REGISTER_BYTES;
const JOIN_LOW_HALVES: i32 = 0x20;
const JOIN_HIGH_HALVES: i32 = 0x31;

const _: () = {
    assert!(BATCH_ROWS.is_multiple_of(ROWS_PER_DOT));
    assert!(DIMENSIONS.is_multiple_of(TILE_WIDTH));
};

static ZERO_ROW: Row = [0; DIMENSIONS];

pub(super) struct Pool(());

impl Pool {
    pub(super) fn detect() -> Option<Self> {
        (is_x86_feature_detected!("avx2") && is_x86_feature_detected!("avxvnni"))
            .then_some(Self(()))
    }

    pub(super) fn sum(
        &self,
        table: &[Row],
        ids: &[u32],
        unknown: u32,
    ) -> Result<([f32; DIMENSIONS], usize)> {
        if ids.len() > MAX_EXACT_TOKENS {
            return sum_float(table, ids, unknown);
        }
        let mut total = [0i32; DIMENSIONS];
        let mut count = 0;
        let mut groups = [[&ZERO_ROW; ROWS_PER_DOT]; BATCH_ROWS / ROWS_PER_DOT];
        for block in ids.chunks(BATCH_ROWS) {
            let rows = groups.as_flattened_mut();
            let mut n = 0;
            for row in known_rows(table, block, unknown) {
                rows[n] = row?;
                n += 1;
            }
            if n == 0 {
                continue;
            }
            count += n;
            let used_groups = n.div_ceil(ROWS_PER_DOT);
            rows[n..used_groups * ROWS_PER_DOT].fill(&ZERO_ROW);
            // SAFETY: detect constructs Pool only when both instruction sets are usable.
            unsafe { add_batch(&groups[..used_groups], &mut total) };
        }
        Ok((total.map(|value| value as f32), count))
    }
}

#[target_feature(enable = "avx2,avxvnni")]
unsafe fn add_batch(groups: &[[&Row; ROWS_PER_DOT]], total: &mut [i32; DIMENSIONS]) {
    let ones = _mm256_set1_epi8(1);
    for (tile, dst) in total.chunks_exact_mut(TILE_WIDTH).enumerate() {
        let mut lanes = [[_mm256_setzero_si256(); ROWS_PER_DOT]; TILE_WIDTH / REGISTER_BYTES];
        for group in groups {
            for (i, sums) in lanes.iter_mut().enumerate() {
                let offset = tile * TILE_WIDTH + i * REGISTER_BYTES;
                let [a, b, c, d] = group.map(|row| {
                    // SAFETY: each 32-byte load is inside a complete tile of the fixed-width row.
                    unsafe { _mm256_loadu_si256(row.as_ptr().add(offset).cast()) }
                });
                let ab_lo = _mm256_unpacklo_epi8(a, b);
                let ab_hi = _mm256_unpackhi_epi8(a, b);
                let cd_lo = _mm256_unpacklo_epi8(c, d);
                let cd_hi = _mm256_unpackhi_epi8(c, d);
                let interleaved = [
                    _mm256_unpacklo_epi16(ab_lo, cd_lo),
                    _mm256_unpackhi_epi16(ab_lo, cd_lo),
                    _mm256_unpacklo_epi16(ab_hi, cd_hi),
                    _mm256_unpackhi_epi16(ab_hi, cd_hi),
                ];
                for (sum, bytes) in sums.iter_mut().zip(interleaved) {
                    *sum = _mm256_dpbusd_avx_epi32(*sum, ones, bytes);
                }
            }
        }
        for ([a, b, c, d], dst) in lanes.into_iter().zip(dst.chunks_exact_mut(REGISTER_BYTES)) {
            let ordered = [
                _mm256_permute2x128_si256::<JOIN_LOW_HALVES>(a, b),
                _mm256_permute2x128_si256::<JOIN_LOW_HALVES>(c, d),
                _mm256_permute2x128_si256::<JOIN_HIGH_HALVES>(a, b),
                _mm256_permute2x128_si256::<JOIN_HIGH_HALVES>(c, d),
            ];
            for (sum, dst) in ordered.into_iter().zip(dst.chunks_exact_mut(I32_LANES)) {
                let ptr = dst.as_mut_ptr().cast::<__m256i>();
                // SAFETY: dst is eight i32s, and both intrinsics allow unaligned access.
                unsafe { _mm256_storeu_si256(ptr, _mm256_add_epi32(_mm256_loadu_si256(ptr), sum)) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_preserves_signed_coordinates_counts_and_tails() -> Result<()> {
        let Some(pool) = Pool::detect() else {
            return Ok(());
        };
        let table = [
            std::array::from_fn(|i| i as u8),
            std::array::from_fn(|i| (i as u8).wrapping_mul(173)),
            [i8::MIN as u8; DIMENSIONS],
            [i8::MAX as u8; DIMENSIONS],
        ];
        let unknown = u32::MAX;
        for len in [0, 1, 3, 4, 5, 255, 256, 257, 515] {
            let ids: Vec<_> = (0..len)
                .map(|i| {
                    if i % 7 == 6 {
                        unknown
                    } else {
                        (i % table.len()) as u32
                    }
                })
                .collect();
            let (reference, count) = sum_float(&table, &ids, unknown)?;
            let (actual, actual_count) = pool.sum(&table, &ids, unknown)?;
            assert_eq!(actual_count, count, "input length {len}");
            assert_eq!(
                actual.map(f32::to_bits),
                reference.map(f32::to_bits),
                "input length {len}"
            );
        }
        assert_eq!(
            pool.sum(&table, &[unknown], unknown)?,
            ([0.0; DIMENSIONS], 0)
        );
        assert!(
            pool.sum(&table, &[unknown, table.len() as u32], unknown)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn pool_leaves_inexact_long_sums_in_float_order() -> Result<()> {
        let Some(pool) = Pool::detect() else {
            return Ok(());
        };
        let table = [
            [i8::MIN as u8; DIMENSIONS],
            [(-1i8) as u8; DIMENSIONS],
            [1; DIMENSIONS],
        ];
        let mut ids = vec![0; MAX_EXACT_TOKENS];
        ids.extend([1, 2]);
        let (sum, count) = pool.sum(&table, &ids, u32::MAX)?;
        let boundary = (1u32 << f32::MANTISSA_DIGITS) as f32;
        assert_eq!(sum, [1.0 - boundary; DIMENSIONS]);
        assert_eq!(count, ids.len());
        Ok(())
    }
}
