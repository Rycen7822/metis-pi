//! Bounded resident views over a leased, immutable corpus-index inode.
//! These calls release this mapping's PTEs, not the shared file cache or another
//! reader's view. This is not host page-cache eviction or a cold-page claim.
use crate::{Result, request};
use memmap2::{Mmap, UncheckedAdvice};
use std::thread;

pub(super) const WINDOW: usize = 8 << 20;
// Indexes within this limit stay mapped across open -> validate -> scan so pages
// fault once; ScopeScan still releases incrementally via `consumed` and `finish`.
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

pub(super) fn consumed(map: &Mmap, cursor: &mut usize, end: usize) -> Result<()> {
    if end.saturating_sub(*cursor) >= WINDOW {
        release(map, *cursor, end)?;
        *cursor = end;
    }
    Ok(())
}

fn hash_serial(data: &[u8]) -> Result<crc32fast::Hasher> {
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
}
