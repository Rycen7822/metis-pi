use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::PathBuf;

use crate::protocol::DeliverySnapshot;

// Also used by the bridge client to address the little-endian UTF-16 files.
const SEGMENT_CHARS: u64 = 1024 * 1024;
pub(crate) const PROMOTION_CHARS: u64 = SEGMENT_CHARS;
const FALLBACK_CHARS: u64 = 64 * 1024;

/// The host owns the private directory. The producer appends to immutable
/// offsets and only reclaims segments outside the rolling window and both
/// published views (the current host view and a possible in-flight response).
pub(crate) struct CleanDelivery {
    directory: PathBuf,
    max_chars: u64,
    segments: BTreeSet<u64>,
    file: Option<File>,
    end_offset: u64,
    published: [Option<RangeInclusive<u64>>; 2],
    tail: Option<VecDeque<u16>>,
}

impl CleanDelivery {
    pub(crate) fn new(directory: PathBuf, max_chars: u64) -> Self {
        Self {
            directory,
            max_chars,
            segments: BTreeSet::new(),
            file: None,
            end_offset: 0,
            published: [None, None],
            tail: None,
        }
    }

    pub(crate) fn append(&mut self, text: &str) {
        if self.tail.is_none() {
            let bytes: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let end = self.end_offset + (bytes.len() / 2) as u64;
            if self.write_segments(&bytes).is_ok()
                && (self.end_offset / SEGMENT_CHARS == end / SEGMENT_CHARS
                    || self.prune(Some(end.saturating_sub(self.max_chars) / SEGMENT_CHARS)))
            {
                self.end_offset = end;
                return;
            }
            self.file = None;
            // Existing readers can still hold a disk view, but new output stays in memory.
            self.prune(None);
        }

        let tail = self.tail.get_or_insert_with(VecDeque::new);
        let before = tail.len();
        tail.extend(text.encode_utf16());
        self.end_offset += (tail.len() - before) as u64;
        let limit = self.max_chars.min(FALLBACK_CHARS) as usize;
        tail.drain(..tail.len().saturating_sub(limit));
        if matches!(tail.front(), Some(0xdc00..=0xdfff)) {
            tail.pop_front();
        }
    }

    fn write_segments(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        let mut position = self.end_offset;
        while !bytes.is_empty() {
            let offset = position % SEGMENT_CHARS;
            if offset == 0 {
                let index = position / SEGMENT_CHARS;
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                self.file = Some(options.open(self.directory.join(index.to_string()))?);
                self.segments.insert(index);
            }
            let count = bytes.len().min(((SEGMENT_CHARS - offset) * 2) as usize);
            let file = self.file.as_mut().expect("active segment");
            file.write_all(&bytes[..count])?;
            position += (count / 2) as u64;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    pub(crate) fn in_memory(&self) -> bool {
        self.tail.is_some()
    }

    pub(crate) fn publish(&mut self) -> DeliverySnapshot {
        let end = self.end_offset;
        let (start, tail) = match self.tail.as_mut() {
            Some(tail) => (
                end - tail.len() as u64,
                Some(String::from_utf16(tail.make_contiguous()).expect("whole UTF-16 characters")),
            ),
            None => (end.saturating_sub(self.max_chars), None),
        };
        let segments = (tail.is_none() && start < end)
            .then(|| start / SEGMENT_CHARS..=(end - 1) / SEGMENT_CHARS);
        if self.published[0] != segments || tail.is_some() {
            self.published[1] = std::mem::replace(&mut self.published[0], segments);
            if tail.is_some() {
                self.prune(None);
            }
        }
        DeliverySnapshot {
            start_offset: start,
            available_end_offset: end,
            end_offset: end,
            tail,
        }
    }

    // If the filesystem won't reclaim old segments, stop growing the spool.
    fn prune(&mut self, first_live: Option<u64>) -> bool {
        let mut reclaimed = true;
        self.segments.retain(|index| {
            let pinned = self
                .published
                .iter()
                .flatten()
                .any(|range| range.contains(index));
            if pinned || first_live.is_some_and(|first| *index >= first) {
                return true;
            }
            let keep = fs::remove_file(self.directory.join(index.to_string()))
                .is_err_and(|error| error.kind() != io::ErrorKind::NotFound);
            reclaimed &= !keep;
            keep
        });
        reclaimed
    }
}
