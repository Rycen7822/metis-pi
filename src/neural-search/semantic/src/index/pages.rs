//! Bounded resident views over a leased, immutable corpus-index inode.
//! These calls release this mapping's PTEs, not the shared file cache or another
//! reader's view. This is not host page-cache eviction or a cold-page claim.
use crate::{Result, request};
use memmap2::{Mmap, UncheckedAdvice};
use std::thread;

pub(super) const WINDOW: usize = 8 << 20;
// Indexes within this limit stay mapped across open -> validate -> scan and across
// daemon VerifiedHandleCache hits so resident PTEs fault once; larger indexes release
// pages incrementally via `consumed` and `release_if_large`.
pub(super) const KEEP_MAPPED_LIMIT: usize = 64 << 20;
const PARALLEL_CRC_MIN_BYTES: usize = 1 << 20;
const CRC_STEP: usize = 4 << 20;
const SUPER_WINDOW: usize = 4 * WINDOW;

/// Call after all byte slices/records from the consumed range have been dropped.
pub(super) fn release(map: &Mmap, start: usize, end: usize) -> Result<()> {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0 {
        return Err("cannot determine cache page geometry".into());
    }
    let page = page as usize;
    let start = start / page * page;
    let end = end / page * page;
    if end > start {
        // SAFETY: a read-only file mapping with a durable immutable-inode
        // lease. No borrowed bytes survive this call; future faults reload
        // identical bytes. Never used on anonymous or model/allocator mappings.
        unsafe {
            map.unchecked_advise_range(UncheckedAdvice::DontNeed, start, end - start)?;
        }
    }
    Ok(())
}

pub(super) fn release_if_large(map: &Mmap, start: usize, end: usize) -> Result<()> {
    if map.len() > KEEP_MAPPED_LIMIT {
        release(map, start, end)?;
    }
    Ok(())
}

pub(super) fn consumed(map: &Mmap, cursor: &mut usize, end: usize) -> Result<()> {
    if map.len() > KEEP_MAPPED_LIMIT && end.saturating_sub(*cursor) >= WINDOW {
        release(map, *cursor, end)?;
        *cursor = end;
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn has_vpclmulqdq() -> bool {
    is_x86_feature_detected!("avx2")
        && is_x86_feature_detected!("vpclmulqdq")
        && is_x86_feature_detected!("pclmulqdq")
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,vpclmulqdq,pclmulqdq")]
unsafe fn crc32_vpclmulqdq(initial: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{
        __m256i, _mm_and_si128, _mm_clmulepi64_si128, _mm_extract_epi32, _mm_set_epi32,
        _mm_set_epi64x, _mm_srli_si128, _mm_xor_si128, _mm256_castsi256_si128,
        _mm256_clmulepi64_epi128, _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set_epi32,
        _mm256_set_epi64x, _mm256_xor_si256,
    };

    #[target_feature(enable = "avx2,vpclmulqdq")]
    unsafe fn fold_ymm(acc: __m256i, next: __m256i, rk: __m256i) -> __m256i {
        let lo = _mm256_clmulepi64_epi128::<0x00>(acc, rk);
        let hi = _mm256_clmulepi64_epi128::<0x11>(acc, rk);
        _mm256_xor_si256(_mm256_xor_si256(lo, hi), next)
    }

    debug_assert!(data.len() >= 256 && data.len().is_multiple_of(256));
    let mut ptr = data.as_ptr();
    let end = unsafe { ptr.add(data.len()) };

    let init = _mm256_set_epi32(0, 0, 0, 0, 0, 0, 0, (!initial) as i32);
    let mut x0 = _mm256_xor_si256(unsafe { _mm256_loadu_si256(ptr.cast()) }, init);
    let mut x1 = unsafe { _mm256_loadu_si256(ptr.add(32).cast()) };
    let mut x2 = unsafe { _mm256_loadu_si256(ptr.add(64).cast()) };
    let mut x3 = unsafe { _mm256_loadu_si256(ptr.add(96).cast()) };
    let mut x4 = unsafe { _mm256_loadu_si256(ptr.add(128).cast()) };
    let mut x5 = unsafe { _mm256_loadu_si256(ptr.add(160).cast()) };
    let mut x6 = unsafe { _mm256_loadu_si256(ptr.add(192).cast()) };
    let mut x7 = unsafe { _mm256_loadu_si256(ptr.add(224).cast()) };
    ptr = unsafe { ptr.add(256) };

    let rk_2048 = _mm256_set_epi64x(
        0x1322d1430_u64 as i64,
        0x11542778a_u64 as i64,
        0x1322d1430_u64 as i64,
        0x11542778a_u64 as i64,
    );
    while ptr < end {
        x0 = unsafe { fold_ymm(x0, _mm256_loadu_si256(ptr.cast()), rk_2048) };
        x1 = unsafe { fold_ymm(x1, _mm256_loadu_si256(ptr.add(32).cast()), rk_2048) };
        x2 = unsafe { fold_ymm(x2, _mm256_loadu_si256(ptr.add(64).cast()), rk_2048) };
        x3 = unsafe { fold_ymm(x3, _mm256_loadu_si256(ptr.add(96).cast()), rk_2048) };
        x4 = unsafe { fold_ymm(x4, _mm256_loadu_si256(ptr.add(128).cast()), rk_2048) };
        x5 = unsafe { fold_ymm(x5, _mm256_loadu_si256(ptr.add(160).cast()), rk_2048) };
        x6 = unsafe { fold_ymm(x6, _mm256_loadu_si256(ptr.add(192).cast()), rk_2048) };
        x7 = unsafe { fold_ymm(x7, _mm256_loadu_si256(ptr.add(224).cast()), rk_2048) };
        ptr = unsafe { ptr.add(256) };
    }

    let rk_1024 = _mm256_set_epi64x(
        0x14a7fe880_u64 as i64,
        0x1e88ef372_u64 as i64,
        0x14a7fe880_u64 as i64,
        0x1e88ef372_u64 as i64,
    );
    x4 = unsafe { fold_ymm(x0, x4, rk_1024) };
    x5 = unsafe { fold_ymm(x1, x5, rk_1024) };
    x6 = unsafe { fold_ymm(x2, x6, rk_1024) };
    x7 = unsafe { fold_ymm(x3, x7, rk_1024) };

    let rk_512 = _mm256_set_epi64x(
        0x1c6e41596_u64 as i64,
        0x154442bd4_u64 as i64,
        0x1c6e41596_u64 as i64,
        0x154442bd4_u64 as i64,
    );
    x6 = unsafe { fold_ymm(x4, x6, rk_512) };
    x7 = unsafe { fold_ymm(x5, x7, rk_512) };

    let rk_256 = _mm256_set_epi64x(
        0x15a546366_u64 as i64,
        0x0f1da05aa_u64 as i64,
        0x15a546366_u64 as i64,
        0x0f1da05aa_u64 as i64,
    );
    let y = unsafe { fold_ymm(x6, x7, rk_256) };

    let lo128 = _mm256_castsi256_si128(y);
    let hi128 = _mm256_extracti128_si256::<1>(y);
    let rk_128 = _mm_set_epi64x(0x0ccaa009e_u64 as i64, 0x1751997d0_u64 as i64);
    let x = _mm_xor_si128(
        _mm_xor_si128(
            _mm_clmulepi64_si128::<0x00>(lo128, rk_128),
            _mm_clmulepi64_si128::<0x11>(lo128, rk_128),
        ),
        hi128,
    );

    let low32_mask = _mm_set_epi32(0, 0, 0, -1);
    let x64 = _mm_xor_si128(
        _mm_clmulepi64_si128::<0x10>(x, rk_128),
        _mm_srli_si128::<8>(x),
    );
    let k5 = _mm_set_epi64x(0, 0x163cd6124_u64 as i64);
    let x64 = _mm_xor_si128(
        _mm_clmulepi64_si128::<0x00>(_mm_and_si128(x64, low32_mask), k5),
        _mm_srli_si128::<4>(x64),
    );

    let barrett = _mm_set_epi64x(0x1db710641_u64 as i64, 0x1f7011641_u64 as i64);
    let q = _mm_clmulepi64_si128::<0x00>(_mm_and_si128(x64, low32_mask), barrett);
    let p = _mm_clmulepi64_si128::<0x10>(_mm_and_si128(q, low32_mask), barrett);
    let state = _mm_extract_epi32::<1>(_mm_xor_si128(x64, p)) as u32;
    !state
}

fn hash_serial(data: &[u8]) -> Result<crc32fast::Hasher> {
    #[cfg(target_arch = "x86_64")]
    if data.len() >= 256 && has_vpclmulqdq() {
        let mut crc = 0u32;
        let mut total_len = 0u64;
        for chunk in data.chunks(CRC_STEP) {
            request::check()?;
            let processed = (chunk.len() / 256) * 256;
            if processed >= 256 {
                // SAFETY: has_vpclmulqdq() verified AVX2 + VPCLMULQDQ + PCLMULQDQ,
                // and processed is a non-zero multiple of 256 within chunk.
                crc = unsafe { crc32_vpclmulqdq(crc, &chunk[..processed]) };
                total_len += processed as u64;
            }
            if processed < chunk.len() {
                let mut tail = crc32fast::Hasher::new_with_initial(crc);
                tail.update(&chunk[processed..]);
                crc = tail.finalize();
                total_len += (chunk.len() - processed) as u64;
            }
        }
        return Ok(crc32fast::Hasher::new_with_initial_len(crc, total_len));
    }
    let mut hasher = crc32fast::Hasher::new();
    for chunk in data.chunks(CRC_STEP) {
        request::check()?;
        hasher.update(chunk);
    }
    Ok(hasher)
}

fn hash_slice(data: &[u8], lanes: usize) -> Result<crc32fast::Hasher> {
    if lanes <= 1 || data.len() < PARALLEL_CRC_MIN_BYTES {
        return hash_serial(data);
    }
    let parts: Vec<&[u8]> = data.chunks(data.len().div_ceil(lanes)).collect();
    if parts.len() <= 1 {
        return hash_serial(data);
    }
    let context = request::current();
    thread::scope(|scope| {
        let jobs: Vec<_> = parts[1..]
            .iter()
            .map(|&part| {
                let context = context.clone();
                thread::Builder::new()
                    .name("semantic-crc".into())
                    .spawn_scoped(scope, move || match context {
                        Some(ctx) => request::enter(ctx, || hash_serial(part)),
                        None => hash_serial(part),
                    })
            })
            .collect();
        let mut total = hash_serial(parts[0]);
        for job in jobs {
            let part = match job {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err("crc worker panicked".into())),
                Err(error) => Err(error.into()),
            };
            total = match (total, part) {
                (Ok(mut acc), Ok(next)) => {
                    acc.combine(&next);
                    Ok(acc)
                }
                (Err(err), _) => Err(err),
                (_, Err(err)) => Err(err),
            };
        }
        total
    })
}

pub(super) fn checksum_with_budget(
    map: &Mmap,
    end: usize,
    avail_lanes: impl Fn() -> usize,
    release_windows: bool,
) -> Result<u32> {
    let mut total = crc32fast::Hasher::new();
    let mut pos = 0usize;
    while pos < end {
        request::check()?;
        let lanes = avail_lanes().max(1);
        let next = if release_windows {
            (pos + SUPER_WINDOW).min(end)
        } else if lanes > 1 {
            end
        } else {
            (pos + CRC_STEP).min(end)
        };
        let part = hash_slice(&map[pos..next], lanes)?;
        total.combine(&part);
        if release_windows {
            // No slice/chunks iterator remains live across the release.
            release(map, pos, next)?;
        }
        pos = next;
    }
    Ok(total.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_crc_combine_is_bit_exact() -> Result<()> {
        let sizes = [
            0usize,
            1,
            7,
            4095,
            4096,
            (1 << 20) - 1,
            1 << 20,
            (1 << 20) + 13,
            (5 << 20) + 777,
        ];
        for size in sizes {
            let data: Vec<u8> = (0..size)
                .map(|i| ((i.wrapping_mul(251) ^ (i >> 7)) & 0xff) as u8)
                .collect();
            let expected = crc32fast::hash(&data);
            for lanes in [1, 2, 3, 4] {
                let actual = hash_slice(&data, lanes)?.finalize();
                assert_eq!(actual, expected, "size={size} lanes={lanes}");
            }
        }
        // Mixed serial step followed by parallel tail via combine.
        let data: Vec<u8> = (0usize..((6 << 20) + 333))
            .map(|i| ((i.wrapping_mul(131) + 17) & 0xff) as u8)
            .collect();
        let expected = crc32fast::hash(&data);
        let mut combined = hash_slice(&data[..CRC_STEP], 1)?;
        combined.combine(&hash_slice(&data[CRC_STEP..], 4)?);
        assert_eq!(combined.finalize(), expected);
        Ok(())
    }

    #[test]
    fn vpclmulqdq_crc32_matches_crc32fast_exhaustively() -> Result<()> {
        let max_len = 2048 + 64;
        let data: Vec<u8> = (0usize..max_len)
            .map(|i| ((i.wrapping_mul(197) ^ (i >> 3) ^ 0x5a) & 0xff) as u8)
            .collect();
        for len in 0..=1030 {
            let expected = crc32fast::hash(&data[..len]);
            let actual = hash_serial(&data[..len])?.finalize();
            assert_eq!(actual, expected, "len={len}");
        }
        // Test unaligned starts and non-zero initial CRCs directly.
        #[cfg(target_arch = "x86_64")]
        if has_vpclmulqdq() {
            for offset in 0..64 {
                for blocks in [1usize, 2, 3, 4, 7] {
                    let len = blocks * 256;
                    let slice = &data[offset..offset + len];
                    for initial in [0u32, 1, 0x1234_5678, 0xffff_ffff] {
                        let mut ref_h = crc32fast::Hasher::new_with_initial(initial);
                        ref_h.update(slice);
                        let actual = unsafe { crc32_vpclmulqdq(initial, slice) };
                        assert_eq!(
                            actual,
                            ref_h.finalize(),
                            "offset={offset} len={len} initial={initial:#x}"
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
