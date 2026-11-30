use super::storage::{BudgetFile, IndexCache};
use super::{
    MAGIC, Metadata, SCOPE_HEADER_BYTES, artifact, codec, model_tag, record::write_record, reuse,
};
use crate::{
    Result,
    chunk::Chunk,
    lexical::term_counts,
    models::{Assets, DocumentVector, ModelKind},
    source::snapshot::SourceSnapshot,
};
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    ops::ControlFlow,
    path::Path,
};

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
    output: Option<BudgetFile>,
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
        let admission = (|| -> Result<BudgetFile> {
            let mut output = cache.begin(target)?;
            output.write_all(&[0u8; SCOPE_HEADER_BYTES])?;
            Ok(output)
        })();
        let output = match admission {
            Ok(output) => Some(output),
            Err(error) => {
                crate::request::check()?;
                crate::request::diagnostic(format_args!(
                    "sgrep: cache admission unavailable; evaluating complete scope: {error}"
                ));
                None
            }
        };
        Ok(Self {
            output,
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
        let Some(source) = &self.reuse else {
            return Ok(None);
        };
        if let Some(output) = &mut self.output {
            let relocated = if range != (record.start, record.end) {
                let mut chunk = load_chunk()?;
                chunk.counts = term_counts(&chunk.path, &chunk.content);
                Some(chunk)
            } else {
                None
            };
            match source.copy(record, output, relocated.as_ref()) {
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
    pub fn prepare_batch(&mut self, chunks: &mut [Chunk]) -> Option<&mut Self> {
        self.output.as_ref()?;
        for chunk in chunks {
            chunk.counts = term_counts(&chunk.path, &chunk.content);
        }
        Some(self)
    }

    pub fn append(&mut self, chunk: &Chunk, vector: DocumentVector<'_>) -> Result<ControlFlow<()>> {
        let output = self.output.as_mut().ok_or("missing index output")?;
        match write_record(output, chunk, vector) {
            Ok(location) => {
                self.record_written(location, chunk.counts.values().sum())?;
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
        if let Some(mut output) = self.output.take() {
            output.failure(error);
        }
        self.offsets.clear();
        crate::request::diagnostic(format_args!("sgrep: {message}: {error}"));
    }

    pub fn finish(mut self, expected_chunks: usize) -> Result<()> {
        let Some(mut output) = self.output.take() else {
            return Ok(());
        };
        if self.offsets.len() != expected_chunks {
            return Err("incomplete index transaction".into());
        }
        let result = (|| -> Result<()> {
            let records = output.stream_position()?;
            for &(start, length) in &self.offsets {
                output.write_all(&start.to_le_bytes())?;
                output.write_all(&length.to_le_bytes())?;
            }
            let metadata_start = output.stream_position()?;
            let metadata_raw_bytes = codec::write_scope_metadata(&mut output, &self.metadata)?;
            let end = output.stream_position()?;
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
            output.seek(SeekFrom::Start(0))?;
            output.write_all(MAGIC)?;
            for value in values {
                output.write_all(&value.to_le_bytes())?;
            }
            // CRC is format integrity, not a file-identity/hash gate. No full index Vec.
            output.seek(SeekFrom::Start(0))?;
            let mut crc = crc32fast::Hasher::new();
            let mut buffer = [0u8; 65536];
            let mut left = end;
            while left > 0 {
                let count = output.read(&mut buffer[..left.min(65536) as usize])?;
                if count == 0 {
                    return Err("truncated index transaction".into());
                }
                crc.update(&buffer[..count]);
                left -= count as u64;
            }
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
