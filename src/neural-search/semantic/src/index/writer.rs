use super::storage::{BudgetFile, IndexCache};
use super::{Metadata, SCOPE_HEADER_BYTES, artifact, format09, model_tag, reuse};
use crate::{
    Result,
    chunk::Chunk,
    models::{Assets, DocumentVector, ModelKind},
    source::snapshot::SourceSnapshot,
};
use std::{
    io::{self, Seek, SeekFrom, Write},
    ops::ControlFlow,
    path::Path,
};

const WRITE_BUFFER_BYTES: usize = 32 * 1024;

pub(super) struct HashedOutput<W> {
    pub(super) inner: W,
    buf: Vec<u8>,
    pub(super) crc: crc32fast::Hasher,
    pub(super) position: u64,
}
impl<W: Write> HashedOutput<W> {
    pub(super) fn new(inner: W, start: u64) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(WRITE_BUFFER_BYTES),
            crc: crc32fast::Hasher::new(),
            position: start,
        }
    }
    pub(super) fn flush_buffer(&mut self) -> io::Result<()> {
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
    format09: format09::Writer09,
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
    metadata: Metadata,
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
                format09: format09::Writer09::new(kind)?,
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
            metadata,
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
        let Some(source) = self.reuse.as_mut() else {
            return Ok(None);
        };
        if let Some(active) = &mut self.writer {
            let result = (|| -> Result<()> {
                let chunk = if range != (record.start, record.end) {
                    load_chunk()?
                } else {
                    source.read_chunk(record.record_id)?
                };
                let vector = source.read_code_vector(record.record_id)?;
                let words = active.format09.append(
                    &mut active.output,
                    &chunk,
                    DocumentVector::Code(&vector),
                )?;
                if words != record.word_count {
                    return Err(super::CorruptRecord::wrap(
                        "reused chunk word count mismatch".into(),
                    ));
                }
                Ok(())
            })();
            if let Err(error) = result {
                crate::request::check()?;
                if !recoverable(error.as_ref()) {
                    return Err(error);
                }
                self.disable_output("cache copy disabled; scoring continues", &error);
            }
        }
        Ok(Some(record.score))
    }
    pub fn active(&mut self) -> Option<&mut Self> {
        self.writer.as_ref()?;
        Some(self)
    }

    pub fn set_source_metadata(&mut self, source_snapshot: SourceSnapshot, prose_only: bool) {
        self.metadata.source_snapshot = source_snapshot;
        self.metadata.prose_only = prose_only;
    }

    fn finish_append(&mut self, result: Result<()>) -> Result<ControlFlow<()>> {
        match result {
            Ok(()) => Ok(ControlFlow::Continue(())),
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

    pub fn append(&mut self, chunk: &Chunk, vector: DocumentVector<'_>) -> Result<ControlFlow<()>> {
        let active = self.writer.as_mut().ok_or("missing index output")?;
        let res = active
            .format09
            .append(&mut active.output, chunk, vector)
            .map(|_| ());
        self.finish_append(res)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_code_precounted<'a>(
        &mut self,
        path: &str,
        start: usize,
        end: usize,
        content: &str,
        vector: &[half::f16; crate::models::CODE_EMBEDDING_DIMENSION],
        words: usize,
        counts: impl Iterator<Item = (&'a str, usize)>,
        hazard: bool,
    ) -> Result<ControlFlow<()>> {
        let active = self.writer.as_mut().ok_or("missing index output")?;
        let res = active.format09.append_code_precounted(
            &mut active.output,
            path,
            start,
            end,
            content,
            vector,
            words,
            counts,
            hazard,
        );
        self.finish_append(res)
    }

    fn disable_output(&mut self, message: &str, error: &dyn std::fmt::Display) {
        if let Some(mut active) = self.writer.take() {
            active.output.inner.failure(error);
        }
        crate::request::diagnostic(format_args!("sgrep: {message}: {error}"));
    }

    pub fn finish(mut self, expected_chunks: usize) -> Result<()> {
        let Some(active) = self.writer.take() else {
            return Ok(());
        };
        active
            .format09
            .finish(active.output, &self.metadata, expected_chunks)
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
            header[..8].copy_from_slice(format09::MAGIC09);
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
