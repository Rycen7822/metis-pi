use super::storage::{BudgetFile, IndexCache};
use super::{
    MAGIC, Metadata, SCOPE_HEADER_BYTES, artifact, codec, model_tag, record::write_record, reuse,
};
use crate::{
    Result,
    chunk::Chunk,
    lexical::with_borrowed_term_counts,
    models::{Assets, DocumentVector, ModelKind},
    source::snapshot::SourceSnapshot,
};
use std::{
    io::{self, Seek, SeekFrom, Write},
    ops::ControlFlow,
    path::Path,
};

const WRITE_BUFFER_BYTES: usize = 32 * 1024;

struct HashedOutput<W> {
    inner: W,
    buf: Vec<u8>,
    crc: crc32fast::Hasher,
    position: u64,
}
impl<W: Write> HashedOutput<W> {
    fn new(inner: W, start: u64) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(WRITE_BUFFER_BYTES),
            crc: crc32fast::Hasher::new(),
            position: start,
        }
    }
    fn flush_buffer(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.inner.write_all(&self.buf)?;
            self.crc.update(&self.buf);
            self.buf.clear();
        }
        Ok(())
    }
}
impl<W: Write> Write for HashedOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= WRITE_BUFFER_BYTES {
            self.flush_buffer()?;
            let count = self.inner.write(bytes)?;
            self.crc.update(&bytes[..count]);
            self.position += count as u64;
            return Ok(count);
        }
        if self.buf.len() + bytes.len() > WRITE_BUFFER_BYTES {
            self.flush_buffer()?;
        }
        self.buf.extend_from_slice(bytes);
        self.position += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()?;
        self.inner.flush()
    }
}
impl<W: Write> Seek for HashedOutput<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Current(0) => Ok(self.position),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hashed output only supports sequential writes",
            )),
        }
    }
}

struct ActiveWriter {
    output: HashedOutput<BudgetFile>,
    encoder: codec::Encoder,
    text_scratch: String,
}

fn recoverable(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|e| {
        !matches!(
            e.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        )
    }) || error
        .downcast_ref::<serde_json::Error>()
        .is_some_and(serde_json::Error::is_io)
}

pub(crate) struct ScopeIndexWriter {
    writer: Option<ActiveWriter>,
    offsets: Vec<(u64, u64)>,
    metadata: Metadata,
    total_length: usize,
    reuse: Option<reuse::RebuildSource>,
}
impl ScopeIndexWriter {
    pub fn begin(
        cache: &IndexCache,
        target: &Path,
        source_snapshot: SourceSnapshot,
        assets: &Assets,
        kind: ModelKind,
        prose_only: bool,
    ) -> Result<Self> {
        let metadata = Metadata {
            source_snapshot,
            artifact: artifact(assets, kind)?,
            kind: model_tag(kind),
            prose_only,
        };
        let admission = (|| -> Result<ActiveWriter> {
            let mut output = cache.begin(target)?;
            output.write_all(&[0u8; SCOPE_HEADER_BYTES])?;
            Ok(ActiveWriter {
                output: HashedOutput::new(output, SCOPE_HEADER_BYTES as u64),
                encoder: codec::Encoder::new()?,
                text_scratch: String::new(),
            })
        })();
        let writer = match admission {
            Ok(writer) => Some(writer),
            Err(error) => {
                crate::request::check()?;
                crate::request::diagnostic(format_args!(
                    "sgrep: cache admission unavailable; evaluating complete scope: {error}"
                ));
                None
            }
        };
        Ok(Self {
            writer,
            offsets: Vec::new(),
            metadata,
            total_length: 0,
            reuse: None,
        })
    }
    pub fn reuse_records(&mut self, previous: Option<reuse::RebuildSource>) {
        self.reuse = previous.filter(|source| source.matches(&self.metadata));
    }
    pub fn reuse_record(
        &mut self,
        record: reuse::ReusedRecord,
        range: (usize, usize),
        load_chunk: impl FnOnce() -> Result<Chunk>,
    ) -> Result<Option<f64>> {
        crate::request::check()?;
        let Some(source) = self.reuse.as_ref() else {
            return Ok(None);
        };
        if let Some(active) = &mut self.writer {
            let result = if range != (record.start, record.end) {
                let chunk = load_chunk()?;
                with_borrowed_term_counts(
                    &chunk.path,
                    &chunk.content,
                    &mut active.text_scratch,
                    |counts, _| {
                        source.copy(
                            record,
                            &mut active.output,
                            Some((&chunk, counts)),
                            &mut active.encoder,
                        )
                    },
                )
            } else {
                source.copy::<[(&str, usize); 0]>(
                    record,
                    &mut active.output,
                    None,
                    &mut active.encoder,
                )
            };
            match result {
                Ok(location) => self.record_written(location, record.word_count)?,
                Err(error) => {
                    crate::request::check()?;
                    if !recoverable(error.as_ref()) {
                        return Err(error);
                    }
                    self.disable_output("cache copy disabled; scoring continues", &error);
                }
            }
        }
        Ok(Some(record.score))
    }
    pub fn active(&mut self) -> Option<&mut Self> {
        self.writer.as_ref()?;
        Some(self)
    }

    pub fn append(&mut self, chunk: &Chunk, vector: DocumentVector<'_>) -> Result<ControlFlow<()>> {
        let active = self.writer.as_mut().ok_or("missing index output")?;
        let result = with_borrowed_term_counts(
            &chunk.path,
            &chunk.content,
            &mut active.text_scratch,
            |counts, words| {
                write_record(
                    &mut active.output,
                    chunk,
                    counts,
                    vector,
                    &mut active.encoder,
                )
                .map(|location| (location, words))
            },
        );
        match result {
            Ok((location, words)) => {
                self.record_written(location, words)?;
                Ok(ControlFlow::Continue(()))
            }
            Err(error) if recoverable(error.as_ref()) => {
                crate::request::check()?;
                self.disable_output(
                    "cache write disabled; remaining scope still evaluated",
                    &error,
                );
                Ok(ControlFlow::Break(()))
            }
            Err(error) => Err(error),
        }
    }

    fn record_written(&mut self, location: (u64, u64), words: usize) -> Result<()> {
        self.offsets.push(location);
        self.total_length = self
            .total_length
            .checked_add(words)
            .ok_or("corpus length overflow")?;
        Ok(())
    }

    fn disable_output(&mut self, message: &str, error: &dyn std::fmt::Display) {
        if let Some(mut active) = self.writer.take() {
            active.output.inner.failure(error);
        }
        self.offsets.clear();
        crate::request::diagnostic(format_args!("sgrep: {message}: {error}"));
    }

    pub fn finish(mut self, expected_chunks: usize) -> Result<()> {
        let Some(active) = self.writer.take() else {
            return Ok(());
        };
        if self.offsets.len() != expected_chunks {
            return Err("incomplete index transaction".into());
        }
        let mut hashed = active.output;
        let body = (|| -> Result<(u64, u64, usize)> {
            let records = hashed.stream_position()?;
            for &(start, length) in &self.offsets {
                hashed.write_all(&start.to_le_bytes())?;
                hashed.write_all(&length.to_le_bytes())?;
            }
            let metadata_start = hashed.stream_position()?;
            let metadata_raw_bytes = codec::write_scope_metadata(&mut hashed, &self.metadata)?;
            hashed.flush_buffer()?;
            Ok((records, metadata_start, metadata_raw_bytes))
        })();
        let (records, metadata_start, metadata_raw_bytes) = match body {
            Ok(parts) => parts,
            Err(error) => {
                hashed.inner.failure(&error);
                return Err(error);
            }
        };
        let (mut output, body_crc, end) = (hashed.inner, hashed.crc, hashed.position);
        let result = (|| -> Result<()> {
            if output.stream_position()? != end {
                return Err("truncated index transaction".into());
            }
            let values = [
                self.offsets.len() as u64,
                metadata_start,
                end - metadata_start,
                records,
                metadata_start, // Format08's term table is empty.
                0,
                self.total_length as u64,
                end,
                1,
                1,
                metadata_raw_bytes as u64,
            ];
            let mut header = [0u8; SCOPE_HEADER_BYTES];
            header[..8].copy_from_slice(MAGIC);
            for (bytes, value) in header[8..96].chunks_exact_mut(8).zip(values) {
                bytes.copy_from_slice(&value.to_le_bytes());
            }
            output.seek(SeekFrom::Start(0))?;
            output.write_all(&header)?;
            // CRC is format integrity, not a file-identity/hash gate. Combine avoids full re-read.
            let mut crc = crc32fast::Hasher::new();
            crc.update(&header);
            crc.combine(&body_crc);
            output.seek(SeekFrom::Start(end))?;
            output.write_all(&crc.finalize().to_le_bytes())?;
            output.truncate(end + 4)?;
            Ok(())
        })();
        if let Err(error) = result {
            output.failure(&error);
            return Err(error);
        }
        output.publish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn streaming_crc_combine_matches_linear_file_checksum() -> Result<()> {
        for body_len in [0, 17, WRITE_BUFFER_BYTES - 1, WRITE_BUFFER_BYTES, 110_000] {
            let mut backing = Cursor::new(vec![0u8; SCOPE_HEADER_BYTES]);
            backing.seek(SeekFrom::Start(SCOPE_HEADER_BYTES as u64))?;
            let mut hashed = HashedOutput::new(backing, SCOPE_HEADER_BYTES as u64);
            let mut remaining = body_len;
            let mut seed = 0x5Au8;
            while remaining > 0 {
                let step = remaining.min(137);
                let chunk: Vec<u8> = (0..step)
                    .map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)))
                    .collect();
                seed = seed.wrapping_add(13);
                hashed.write_all(&chunk)?;
                remaining -= step;
            }
            hashed.flush_buffer()?;
            let (mut backing, body_crc, end) = (hashed.inner, hashed.crc, hashed.position);
            assert_eq!(end, (SCOPE_HEADER_BYTES + body_len) as u64);
            let mut header = [0u8; SCOPE_HEADER_BYTES];
            header[..8].copy_from_slice(MAGIC);
            header[8..16].copy_from_slice(&(body_len as u64).to_le_bytes());
            backing.seek(SeekFrom::Start(0))?;
            backing.write_all(&header)?;
            let mut combined = crc32fast::Hasher::new();
            combined.update(&header);
            combined.combine(&body_crc);
            let mut linear = crc32fast::Hasher::new();
            linear.update(&backing.into_inner());
            assert_eq!(
                combined.finalize(),
                linear.finalize(),
                "body_len={body_len}"
            );
        }
        Ok(())
    }
}
