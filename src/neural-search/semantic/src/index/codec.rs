use crate::Result;
use std::io;

const MAX_METADATA: usize = 8 * 1024 * 1024;
const RETAINED_METADATA_BUFFER: usize = 64 * 1024;
const MAX_SCOPE_METADATA: usize = 128 * 1024 * 1024;

pub(crate) struct Encoder {
    zstd: zstd::bulk::Compressor<'static>,
    json: Vec<u8>,
    compressed: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            zstd: zstd::bulk::Compressor::new(1)?,
            json: Vec::new(),
            compressed: Vec::new(),
        })
    }

    /// Zero raw_length denotes an uncompressed frame. Keep incompressible data raw.
    pub(crate) fn pack_metadata(
        &mut self,
        value: &impl serde::Serialize,
    ) -> Result<(usize, &[u8])> {
        if self.json.capacity() > RETAINED_METADATA_BUFFER {
            self.json = Vec::new();
        }
        if self.compressed.capacity() > RETAINED_METADATA_BUFFER {
            self.compressed = Vec::new();
        }
        self.json.clear();
        serde_json::to_writer(&mut self.json, value)?;
        if self.json.len() > MAX_METADATA {
            self.json = Vec::new();
            // Admission failure, not invalid source: the caller must continue uncached.
            return Err(io::Error::other("cache metadata scratch admission exhausted").into());
        }
        let bound = zstd::zstd_safe::compress_bound(self.json.len());
        self.compressed.clear();
        self.compressed.reserve(bound);
        self.zstd
            .compress_to_buffer(&self.json, &mut self.compressed)?;
        if self.compressed.len() < self.json.len() {
            Ok((self.json.len(), &self.compressed))
        } else {
            Ok((0, &self.json))
        }
    }
}

pub(crate) struct Decoder {
    zstd: zstd::bulk::Decompressor<'static>,
    buffer: Vec<u8>,
}

impl Decoder {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            zstd: zstd::bulk::Decompressor::new()?,
            buffer: Vec::new(),
        })
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(crate) fn metadata<'a>(
    stored: &'a [u8],
    raw_length: usize,
    decoder: &'a mut Decoder,
) -> Result<&'a [u8]> {
    if stored.len() > MAX_METADATA || raw_length > MAX_METADATA {
        return Err(invalid("cache metadata scratch bound exceeded").into());
    }
    if raw_length == 0 {
        return Ok(stored);
    }
    if stored.len() >= raw_length {
        return Err(invalid("invalid compressed metadata length").into());
    }
    let bound = zstd::bulk::Decompressor::upper_bound(stored)
        .unwrap_or(raw_length)
        .min(raw_length);
    decoder.buffer.clear();
    if decoder.buffer.capacity() > RETAINED_METADATA_BUFFER && bound <= RETAINED_METADATA_BUFFER {
        decoder.buffer.shrink_to(RETAINED_METADATA_BUFFER);
    }
    decoder.buffer.reserve(bound);
    let written = decoder
        .zstd
        .decompress_to_buffer(stored, &mut decoder.buffer)
        .map_err(|_| invalid("invalid compressed metadata"))?;
    if written != raw_length || decoder.buffer.len() != raw_length {
        return Err(invalid("partial compressed metadata").into());
    }
    Ok(decoder.buffer.as_slice())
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
