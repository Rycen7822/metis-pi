use crate::Result;
use std::{borrow::Cow, io};

const MAX_METADATA: usize = 8 * 1024 * 1024;
const MAX_SCOPE_METADATA: usize = 128 * 1024 * 1024;

pub(crate) struct Decoder {
    zstd: zstd::bulk::Decompressor<'static>,
}

impl Decoder {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            zstd: zstd::bulk::Decompressor::new()?,
        })
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Zero raw_length denotes an uncompressed frame. Keep incompressible data raw.
pub(crate) fn pack_metadata(raw: Vec<u8>) -> Result<(usize, Vec<u8>)> {
    if raw.len() > MAX_METADATA {
        // Admission failure, not invalid source: the caller must continue uncached.
        return Err(io::Error::other("cache metadata scratch admission exhausted").into());
    }
    let encoded = zstd::bulk::compress(&raw, 1)?;
    if encoded.len() < raw.len() {
        Ok((raw.len(), encoded))
    } else {
        Ok((0, raw))
    }
}
pub(crate) fn metadata<'a>(
    stored: &'a [u8],
    raw_length: usize,
    decoder: &mut Decoder,
) -> Result<Cow<'a, [u8]>> {
    if stored.len() > MAX_METADATA || raw_length > MAX_METADATA {
        return Err(invalid("cache metadata scratch bound exceeded").into());
    }
    if raw_length == 0 {
        return Ok(Cow::Borrowed(stored));
    }
    if stored.len() >= raw_length {
        return Err(invalid("invalid compressed metadata length").into());
    }
    let decoded = decoder
        .zstd
        .decompress(stored, raw_length)
        .map_err(|_| invalid("invalid compressed metadata"))?;
    if decoded.len() != raw_length {
        return Err(invalid("partial compressed metadata").into());
    }
    Ok(Cow::Owned(decoded))
}

/// Stream the potentially large source manifest; never materialize its JSON.
pub(crate) fn write_scope_metadata(
    output: &mut impl io::Write,
    value: &impl serde::Serialize,
) -> Result<usize> {
    struct Counted<W> {
        writer: W,
        count: usize,
    }
    impl<W: io::Write> io::Write for Counted<W> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_SCOPE_METADATA - self.count {
                return Err(io::Error::other(
                    "scope metadata scratch admission exhausted",
                ));
            }
            let count = self.writer.write(bytes)?;
            self.count += count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.writer.flush()
        }
    }
    let writer = zstd::stream::write::Encoder::new(output, 1)?;
    let mut counted = Counted { writer, count: 0 };
    serde_json::to_writer(&mut counted, value)?;
    counted.writer.finish()?;
    Ok(counted.count)
}
pub(crate) fn scope_metadata(stored: &[u8], raw_length: usize) -> Result<Vec<u8>> {
    if raw_length == 0 || raw_length > MAX_SCOPE_METADATA {
        return Err(invalid("scope metadata scratch bound exceeded").into());
    }
    let decoded = zstd::bulk::decompress(stored, raw_length)
        .map_err(|_| invalid("invalid scope metadata frame"))?;
    if decoded.len() != raw_length {
        return Err(invalid("partial scope metadata").into());
    }
    Ok(decoded)
}
