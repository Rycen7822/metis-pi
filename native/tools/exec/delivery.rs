use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::PathBuf;

use crate::protocol::DeliverySnapshot;

// Also used by the bridge client to address the little-endian UTF-16 files.
const SEGMENT_CHARS: u64 = 1024 * 1024;
pub(crate) const PROMOTION_CHARS: u64 = SEGMENT_CHARS;

/// The host owns the private directory. The producer appends to immutable
/// offsets and only reclaims segments outside the rolling window and both
/// published views (the current host view and a possible in-flight response).
pub(crate) struct CleanDelivery {
    directory: PathBuf,
    max_chars: u64,
    segments: BTreeSet<u64>,
    file: Option<File>,
    written: u64,
    observed: u64,
    published: [Option<RangeInclusive<u64>>; 2],
    failed: bool,
}

impl CleanDelivery {
    pub(crate) fn new(directory: PathBuf, max_chars: u64) -> Self {
        Self {
            directory,
            max_chars,
            segments: BTreeSet::new(),
            file: None,
            written: 0,
            observed: 0,
            published: [None, None],
            failed: false,
        }
    }

    pub(crate) fn append(&mut self, text: &str) {
        let before = self.written / SEGMENT_CHARS;
        if self.failed {
            self.observed += text.encode_utf16().count() as u64;
            return;
        }
        let bytes = text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
        self.observed += (bytes.len() / 2) as u64;
        self.failed = self.write_segments(&bytes).is_err();
        if self.written / SEGMENT_CHARS != before {
            self.prune();
        }
    }

    fn write_segments(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let offset = self.written % SEGMENT_CHARS;
            if offset == 0 {
                let index = self.written / SEGMENT_CHARS;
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
            self.file.as_mut().expect("active segment").write_all(&bytes[..count])?;
            self.written += (count / 2) as u64;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    pub(crate) fn snapshot(&self) -> DeliverySnapshot {
        DeliverySnapshot {
            start_offset: self.written.saturating_sub(self.max_chars),
            available_end_offset: self.written,
            end_offset: self.observed,
        }
    }

    pub(crate) fn publish(&mut self) {
        let view = self.snapshot();
        let segments = (view.start_offset < view.available_end_offset).then(|| {
            view.start_offset / SEGMENT_CHARS..=(view.available_end_offset - 1) / SEGMENT_CHARS
        });
        if self.published[0] != segments {
            self.published[1] = std::mem::replace(&mut self.published[0], segments);
            self.prune();
        }
    }

    fn prune(&mut self) {
        let first_live = self.snapshot().start_offset / SEGMENT_CHARS;
        self.segments.retain(|index| {
            if *index >= first_live || self.published.iter().flatten().any(|range| range.contains(index)) {
                return true;
            }
            let keep = fs::remove_file(self.directory.join(index.to_string()))
                .is_err_and(|error| error.kind() != io::ErrorKind::NotFound);
            // A filesystem that won't reclaim old segments must not grow the spool.
            self.failed |= keep;
            keep
        });
    }
}
