use crate::{Chunk, request};
use std::{
    fs::OpenOptions,
    io::Read,
    ops::Range,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path},
};

const MAX_PROOF_BYTES: u64 = 8 * 1024 * 1024;

pub(super) struct ExcerptProofs<'a> {
    root: &'a Path,
    last: Option<(&'a str, Option<RawSource>)>,
}

impl<'a> ExcerptProofs<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self { root, last: None }
    }

    pub(super) fn covered(&mut self, victim: &'a Chunk, retained: &Chunk) -> bool {
        if victim.path != retained.path
            || victim.end < retained.start
            || victim.start > retained.end
            || request::check().is_err()
        {
            return false;
        }
        if self
            .last
            .as_ref()
            .is_none_or(|(path, _)| *path != victim.path)
        {
            self.last = None;
            self.last = Some((&victim.path, RawSource::open(self.root, &victim.path)));
        }
        let Some((_, Some(source))) = &self.last else {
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
    fn open(root: &Path, relative: &str) -> Option<Self> {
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
        let mut bytes = Vec::new();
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
