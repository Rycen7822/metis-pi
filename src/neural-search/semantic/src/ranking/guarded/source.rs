use crate::{Chunk, request};
use std::{
    fs::OpenOptions,
    io::Read,
    ops::Range,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path},
};

const MAX_PROOF_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PROOF_FILES: usize = 5;

pub(super) struct ExcerptProofs<'a> {
    root: &'a Path,
    entries: Vec<(&'a str, Option<RawSource>)>,
    total_bytes: u64,
}

impl<'a> ExcerptProofs<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            entries: Vec::new(),
            total_bytes: 0,
        }
    }

    fn evict_oldest(&mut self) {
        if !self.entries.is_empty() {
            let (_, removed) = self.entries.remove(0);
            if let Some(source) = removed {
                self.total_bytes = self.total_bytes.saturating_sub(source.bytes.len() as u64);
            }
        }
    }

    fn reserve(&mut self, incoming_bytes: u64) {
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_PROOF_FILES
                || self.total_bytes.saturating_add(incoming_bytes) > MAX_PROOF_BYTES)
        {
            self.evict_oldest();
        }
    }

    fn lookup(&mut self, path: &'a str) -> Option<&RawSource> {
        if let Some(index) = self.entries.iter().position(|(key, _)| *key == path) {
            let last = self.entries.len() - 1;
            if index != last {
                self.entries[index..].rotate_left(1);
            }
            return self.entries[last].1.as_ref();
        }
        let source = RawSource::open(self.root, path, |incoming| self.reserve(incoming));
        let len = source.as_ref().map_or(0, |src| src.bytes.len() as u64);
        self.reserve(len);
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.entries.push((path, source));
        self.entries.last()?.1.as_ref()
    }

    pub(super) fn covered(&mut self, victim: &'a Chunk, retained: &Chunk) -> bool {
        if victim.path != retained.path
            || victim.end < retained.start
            || victim.start > retained.end
            || request::check().is_err()
        {
            return false;
        }
        let Some(source) = self.lookup(&victim.path) else {
            return false;
        };
        let (Some(a), Some(b)) = (source.exact_span(victim), source.exact_span(retained)) else {
            return false;
        };
        let overlap = a.end.min(b.end).saturating_sub(a.start.max(b.start));
        5 * overlap >= 4 * a.len()
    }
}

struct RawSource {
    bytes: Vec<u8>,
    line_starts: Vec<u32>,
}

impl RawSource {
    fn open(root: &Path, relative: &str, mut reserve: impl FnMut(u64)) -> Option<Self> {
        if relative.contains('\u{fffd}')
            || !Path::new(relative)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let path = root.join(relative);
        if path.canonicalize().ok()? != path {
            return None;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_PROOF_BYTES {
            return None;
        }
        reserve(metadata.len());
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_PROOF_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_PROOF_BYTES {
            return None;
        }
        let mut line_starts = vec![0];
        line_starts.extend(memchr::memchr_iter(b'\n', &bytes).map(|at| (at + 1) as u32));
        if line_starts.last().copied() != Some(bytes.len() as u32) {
            line_starts.push(bytes.len() as u32);
        }
        Some(Self { bytes, line_starts })
    }

    fn exact_span(&self, chunk: &Chunk) -> Option<Range<usize>> {
        let start = *self.line_starts.get(chunk.start.checked_sub(1)?)? as usize;
        let end = *self.line_starts.get(chunk.end)? as usize;
        (start < end && self.bytes.get(start..end)? == chunk.content.as_bytes())
            .then_some(start..end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn chunk(path: &str, start: usize, end: usize, content: &str) -> Chunk {
        Chunk {
            path: path.into(),
            start,
            end,
            content: content.into(),
            counts: HashMap::new(),
            scores: None,
        }
    }

    #[test]
    fn proof_cache_holds_multiple_files_within_file_and_byte_limits() -> crate::Result<()> {
        let dir = tempfile::tempdir()?;
        for i in 0..7 {
            std::fs::write(dir.path().join(format!("f{i}.rs")), "a\nb\nc\n")?;
        }
        let mut proofs = ExcerptProofs::new(dir.path());
        let chunks: Vec<_> = (0..7)
            .map(|i| {
                (
                    chunk(&format!("f{i}.rs"), 2, 2, "b\n"),
                    chunk(&format!("f{i}.rs"), 1, 3, "a\nb\nc\n"),
                )
            })
            .collect();

        assert!(proofs.covered(&chunks[0].0, &chunks[0].1));
        assert!(proofs.covered(&chunks[1].0, &chunks[1].1));
        assert_eq!(proofs.entries.len(), 2);
        assert!(proofs.covered(&chunks[0].0, &chunks[0].1));
        assert_eq!(proofs.entries.last().map(|(p, _)| *p), Some("f0.rs"));

        for (victim, retained) in &chunks[2..] {
            assert!(proofs.covered(victim, retained));
        }
        assert_eq!(proofs.entries.len(), MAX_PROOF_FILES);
        assert!(proofs.total_bytes <= MAX_PROOF_BYTES);
        assert!(
            proofs
                .entries
                .iter()
                .all(|(p, _)| *p != "f0.rs" && *p != "f1.rs")
        );
        Ok(())
    }
}
