//! Bounded read-only memory mapping for immutable prepared model artifacts.
use crate::Result;
use memmap2::Mmap;
use std::{fs::File, path::Path};

pub fn map_bounded(path: &Path, min_bytes: usize, max_bytes: usize, error: &str) -> Result<Mmap> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let len = usize::try_from(meta.len())?;
    if !meta.is_file() || len < min_bytes || len > max_bytes {
        return Err(error.into());
    }
    // SAFETY: prepared model artifacts are immutable once published and never modified in place.
    Ok(unsafe { Mmap::map(&file)? })
}
