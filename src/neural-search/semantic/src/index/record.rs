use super::{codec, model_tag, stored_model};
use crate::{
    Result,
    chunk::Chunk,
    models::{CODE_EMBEDDING_DIMENSION, DocumentVector, ModelKind, TEXT_EMBEDDING_DIMENSION},
};
use half::f16;
use serde::{Deserialize, Serialize};
use std::{
    borrow::{Borrow, Cow},
    collections::HashMap,
    hash::Hash,
    io::{Error, ErrorKind, Seek, Write},
};

const MAGIC: &[u8; 8] = b"SGRPDOC2";
// Record header: magic@0, byte length@8, encoded metadata bytes@16,
// model tag@24, vector count@32, semantic bytes@40, source text bytes@48,
// uncompressed metadata bytes@56. Fields after magic are little-endian u64.
pub(super) const HEADER_BYTES: usize = 64;
const CODE_PAYLOAD_BYTES: usize = CODE_EMBEDDING_DIMENSION * size_of::<f16>();
const TEXT_VECTOR_BYTES: usize = TEXT_EMBEDDING_DIMENSION * size_of::<f16>();
// One rounded FP16 vector followed by its original FP32 inverse norm.
const TEXT_PAYLOAD_BYTES: usize = TEXT_VECTOR_BYTES + size_of::<f32>();
// Poll cancellation between bounded writes, including large source excerpts.
const COPY_IO_BYTES: usize = 64 * 1024;

/// Errors originating in stored bytes, never errors returned by a score sink.
#[derive(Debug)]
pub struct CorruptRecord(pub Box<dyn std::error::Error + Send + Sync>);
impl std::fmt::Display for CorruptRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid cached record: {}", self.0)
    }
}
impl std::error::Error for CorruptRecord {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}
impl CorruptRecord {
    pub fn wrap(
        error: Box<dyn std::error::Error + Send + Sync>,
    ) -> Box<dyn std::error::Error + Send + Sync> {
        if error.is::<Self>() {
            error
        } else {
            Box::new(Self(error))
        }
    }
}
fn invalid(message: &str) -> Box<dyn std::error::Error + Send + Sync> {
    CorruptRecord::wrap(Error::new(ErrorKind::InvalidData, message).into())
}
fn read_usize(data: &[u8], at: usize) -> Result<usize> {
    let bytes = data
        .get(at..at.checked_add(8).ok_or_else(|| invalid("index overflow"))?)
        .ok_or_else(|| invalid("truncated record field"))?;
    Ok(usize::try_from(u64::from_le_bytes(bytes.try_into()?))?)
}
fn metadata_end(data: &[u8]) -> Result<usize> {
    HEADER_BYTES
        .checked_add(read_usize(data, 16)?)
        .ok_or_else(|| invalid("metadata overflow"))
}

fn half_bytes(values: &[f16], output: &mut impl Write) -> Result<()> {
    let mut buffer = [0u8; CODE_PAYLOAD_BYTES];
    for (bytes, value) in buffer.chunks_exact_mut(2).zip(values) {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
    output.write_all(&buffer[..values.len() * 2])?;
    Ok(())
}
#[derive(Serialize)]
struct MetadataRef<'a> {
    chunk: &'a Chunk,
    counts: &'a HashMap<String, usize>,
}
#[derive(Deserialize)]
struct Metadata<K: Eq + Hash> {
    chunk: Chunk,
    counts: HashMap<K, usize>,
}

impl<K: Eq + Hash> Metadata<K> {
    fn decode<'de>(data: &'de [u8], content_bytes: usize) -> Result<(Self, usize)>
    where
        K: Deserialize<'de>,
    {
        let metadata: Self = serde_json::from_slice(data)?;
        let chunk = &metadata.chunk;
        if content_bytes != chunk.content.len() || chunk.start == 0 || chunk.end < chunk.start {
            return Err(invalid("invalid chunk range/size"));
        }
        let length = metadata.counts.values().try_fold(0usize, |sum, &n| {
            if n == 0 {
                return Err(invalid("zero lexical frequency"));
            }
            sum.checked_add(n)
                .ok_or_else(|| invalid("lexical length overflow"))
        })?;
        Ok((metadata, length))
    }
}

#[derive(Deserialize, Hash, PartialEq, Eq)]
struct Word<'a>(#[serde(borrow)] Cow<'a, str>);
impl Borrow<str> for Word<'_> {
    fn borrow(&self) -> &str {
        &self.0
    }
}

pub(super) fn write_record(
    output: &mut (impl Write + Seek),
    chunk: &Chunk,
    vector: DocumentVector<'_>,
) -> Result<(u64, u64)> {
    let (kind, values, inverse_norm, payload_bytes) = match vector {
        DocumentVector::Text {
            values,
            inverse_norm,
        } => {
            if !inverse_norm.is_finite() || inverse_norm < 0.0 {
                return Err(invalid("invalid inverse norm"));
            }
            (
                ModelKind::Text,
                values.as_slice(),
                Some(inverse_norm),
                TEXT_PAYLOAD_BYTES,
            )
        }
        DocumentVector::Code(values) => {
            (ModelKind::Code, values.as_slice(), None, CODE_PAYLOAD_BYTES)
        }
    };
    if values.iter().any(|value| !value.is_finite()) {
        return Err(invalid("non-finite document vector"));
    }
    let (uncompressed, metadata) = codec::pack_metadata(serde_json::to_vec(&MetadataRef {
        chunk,
        counts: &chunk.counts,
    })?)?;
    let start = output.stream_position()?;
    let length = HEADER_BYTES + metadata.len() + payload_bytes;
    let fields = [
        length,
        metadata.len(),
        usize::from(model_tag(kind)),
        1,
        payload_bytes,
        chunk.content.len(),
        uncompressed,
    ];
    let mut header = [0u8; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    for (bytes, value) in header[8..].chunks_exact_mut(8).zip(fields) {
        bytes.copy_from_slice(&(value as u64).to_le_bytes());
    }
    output.write_all(&header)?;
    output.write_all(&metadata)?;
    half_bytes(values, output)?;
    if let Some(norm) = inverse_norm {
        output.write_all(&norm.to_le_bytes())?;
    }
    Ok((start, length as u64))
}

pub struct Record<'a> {
    data: &'a [u8],
    pub chunk: Chunk,
    pub length: usize,
    kind: ModelKind,
    semantic: usize,
}

impl<'a> Record<'a> {
    pub fn open(data: &'a [u8], offset: usize, decoder: &mut codec::Decoder) -> Result<Self> {
        Self::open_with(data, offset, decoder, |decoded, content_bytes, _| {
            let (mut metadata, length) = Metadata::<String>::decode(decoded, content_bytes)?;
            metadata.chunk.counts = metadata.counts;
            Ok((metadata.chunk, length))
        })
    }

    pub(super) fn open_packed(
        data: &'a [u8],
        decoder: &mut codec::Decoder,
        expected: ModelKind,
        counts: impl FnOnce(usize, &dyn Fn(&str) -> usize) -> Result<()>,
    ) -> Result<Self> {
        Self::open_with(data, 0, decoder, |decoded, content_bytes, kind| {
            let (metadata, length) = Metadata::<Word<'_>>::decode(decoded, content_bytes)?;
            if kind != expected {
                return Err(invalid("record/scope model mismatch"));
            }
            counts(length, &|word| {
                metadata.counts.get(word).copied().unwrap_or(0)
            })?;
            Ok((metadata.chunk, length))
        })
    }

    fn open_with(
        data: &'a [u8],
        offset: usize,
        decoder: &mut codec::Decoder,
        decode: impl FnOnce(&[u8], usize, ModelKind) -> Result<(Chunk, usize)>,
    ) -> Result<Self> {
        let data = data
            .get(offset..)
            .ok_or_else(|| invalid("invalid record offset"))?;
        if data.get(..8) != Some(MAGIC) {
            return Err(invalid("unknown record format"));
        }
        let length = read_usize(data, 8)?;
        let data = data
            .get(..length)
            .filter(|d| d.len() >= HEADER_BYTES)
            .ok_or_else(|| invalid("incomplete/truncated record"))?;
        let semantic = metadata_end(data)?;
        let kind =
            stored_model(read_usize(data, 24)?).ok_or_else(|| invalid("unknown representation"))?;
        let payload = match kind {
            ModelKind::Text => TEXT_PAYLOAD_BYTES,
            ModelKind::Code => CODE_PAYLOAD_BYTES,
        };
        if data.len().checked_sub(semantic) != Some(payload)
            || read_usize(data, 40)? != payload
            || read_usize(data, 32)? != 1
        {
            return Err(invalid("invalid record boundaries"));
        }
        let decoded = codec::metadata(
            &data[HEADER_BYTES..semantic],
            read_usize(data, 56)?,
            decoder,
        )?;
        let (mut chunk, length) = decode(&decoded, read_usize(data, 48)?, kind)?;
        chunk.scores = None;
        Ok(Self {
            data,
            chunk,
            length,
            kind,
            semantic,
        })
    }
    pub fn kind(&self) -> ModelKind {
        self.kind
    }
    pub fn with_vector<T>(
        &self,
        use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
    ) -> Result<T> {
        let payload = &self.data[self.semantic..];
        match self.kind {
            ModelKind::Text => {
                let values = read_vector(&payload[..TEXT_VECTOR_BYTES])?;
                let inverse_norm = f32::from_le_bytes(payload[TEXT_VECTOR_BYTES..].try_into()?);
                if !inverse_norm.is_finite() || inverse_norm < 0.0 {
                    return Err(invalid("invalid inverse norm"));
                }
                use_vector(DocumentVector::Text {
                    values: &values,
                    inverse_norm,
                })
            }
            ModelKind::Code => {
                let values = read_vector(payload)?;
                use_vector(DocumentVector::Code(&values))
            }
        }
    }
}

pub(super) fn read_chunk(data: &[u8], decoder: &mut codec::Decoder) -> Result<Chunk> {
    #[derive(Deserialize)]
    struct Source {
        chunk: Chunk,
    }

    let encoded = data
        .get(HEADER_BYTES..metadata_end(data)?)
        .ok_or_else(|| invalid("truncated ranked metadata"))?;
    let decoded = codec::metadata(encoded, read_usize(data, 56)?, decoder)?;
    Ok(serde_json::from_slice::<Source>(&decoded)?.chunk)
}

pub(super) fn stored_length(data: &[u8]) -> Result<usize> {
    read_usize(data, 8)
}

pub(super) fn decoded_metadata_length(data: &[u8]) -> Result<usize> {
    match read_usize(data, 56)? {
        0 => read_usize(data, 16),
        length => Ok(length),
    }
}

fn read_vector<const N: usize>(bytes: &[u8]) -> Result<[f16; N]> {
    let mut values = [f16::ZERO; N];
    for (value, bytes) in values.iter_mut().zip(bytes.chunks_exact(2)) {
        *value = f16::from_le_bytes(bytes.try_into()?);
        if !value.is_finite() {
            return Err(invalid("non-finite cached vector"));
        }
    }
    Ok(values)
}

/// Copy only after complete scoring and current source identity checks. Relocated
/// records keep identical encoder input/payload, but receive current line metadata.
pub(crate) fn copy_checked(
    data: &[u8],
    output: &mut (impl Write + Seek),
    relocated: Option<&Chunk>,
) -> Result<(u64, u64)> {
    let start = output.stream_position()?;
    let bytes = if let Some(chunk) = relocated {
        let payload = data
            .get(metadata_end(data)?..)
            .ok_or_else(|| invalid("invalid semantic section"))?;
        let (raw_bytes, metadata) = codec::pack_metadata(serde_json::to_vec(&MetadataRef {
            chunk,
            counts: &chunk.counts,
        })?)?;
        let mut header: [u8; HEADER_BYTES] = data
            .get(..HEADER_BYTES)
            .ok_or_else(|| invalid("truncated checked record"))?
            .try_into()?;
        let total = HEADER_BYTES
            .checked_add(metadata.len())
            .and_then(|n| n.checked_add(payload.len()))
            .ok_or_else(|| invalid("record length overflow"))?;
        for (offset, value) in [
            (8, total),
            (16, metadata.len()),
            (48, chunk.content.len()),
            (56, raw_bytes),
        ] {
            header[offset..offset + 8].copy_from_slice(&(value as u64).to_le_bytes());
        }
        output.write_all(&header)?;
        output.write_all(&metadata)?;
        payload
    } else {
        data
    };
    for block in bytes.chunks(COPY_IO_BYTES) {
        crate::request::check()?;
        output.write_all(block)?;
    }
    Ok((start, output.stream_position()? - start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn chunk(path: &str, content: &str) -> Chunk {
        Chunk {
            path: path.into(),
            start: 1,
            end: content.lines().count(),
            content: content.into(),
            counts: HashMap::from([("alpha".into(), 1)]),
            scores: None,
        }
    }

    #[test]
    fn packed_map_retains_escaped_and_duplicate_key_semantics() -> Result<()> {
        let json = br#"{"counts":{"alpha":0,"\u0061lpha":65535,"be\u0074a":7,"plain":1},
            "chunk":{"path":"document.rs","start":1,"end":1,"content":"alpha\n"}}"#;
        let (owned, owned_length) = Metadata::<String>::decode(json, 6)?;
        let (packed, packed_length) = Metadata::<Word<'_>>::decode(json, 6)?;
        assert_eq!(packed.counts.len(), 3);
        assert_eq!((owned_length, packed_length), (65_543, 65_543));
        for (key, tf) in [("alpha", 65535), ("beta", 7), ("plain", 1)] {
            assert_eq!(owned.counts.get(key), Some(&tf));
            assert_eq!(packed.counts.get(key), Some(&tf));
        }
        let plain = packed.counts.get_key_value("plain").expect("plain").0;
        let escaped = packed.counts.get_key_value("beta").expect("escaped").0;
        assert!(matches!(plain.0, Cow::Borrowed(_)));
        assert!(matches!(escaped.0, Cow::Owned(_)));
        Ok(())
    }

    #[test]
    fn adjacent_records_keep_their_vectors_and_source_boundaries() -> Result<()> {
        let mut output = Cursor::new(Vec::new());
        let mut expected = Vec::new();
        for (name, content, value) in [("a.rs", "alpha\n", 0.25), ("b.rs", "beta\n", -0.75)] {
            let source = chunk(name, content);
            let vector = [f16::from_f32(value); CODE_EMBEDDING_DIMENSION];
            let (offset, size) = write_record(&mut output, &source, DocumentVector::Code(&vector))?;
            expected.push((source, vector, offset as usize, size as usize));
        }
        assert_eq!(expected[1].2, expected[0].2 + expected[0].3);
        let mut decoder = codec::Decoder::new()?;
        for (source, vector, offset, size) in expected {
            let record = Record::open(output.get_ref(), offset, &mut decoder)?;
            assert_eq!(record.data.len(), size);
            assert_eq!(record.chunk.path, source.path);
            assert_eq!(record.chunk.content, source.content);
            assert_eq!(record.chunk.counts, source.counts);
            record.with_vector(|block| {
                let DocumentVector::Code(restored) = block else {
                    panic!("code vector expected");
                };
                assert_eq!(*restored, vector);
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn relocated_record_keeps_payload_and_counts_but_updates_lines() -> Result<()> {
        let source = chunk("source.py", "alpha\nbeta\n");
        let values = [f16::from_f32(0.25); CODE_EMBEDDING_DIMENSION];
        let mut original = Cursor::new(Vec::new());
        write_record(&mut original, &source, DocumentVector::Code(&values))?;
        let mut decoder = codec::Decoder::new()?;
        let record = Record::open(original.get_ref(), 0, &mut decoder)?;
        let old_payload = record.semantic;
        let mut moved = record.chunk;
        moved.start = 10;
        moved.end = 11;
        let mut output = Cursor::new(Vec::new());
        copy_checked(original.get_ref(), &mut output, Some(&moved))?;
        let restored = Record::open(output.get_ref(), 0, &mut decoder)?;
        assert_eq!((restored.chunk.start, restored.chunk.end), (10, 11));
        assert_eq!(restored.chunk.content, source.content);
        assert_eq!(restored.chunk.counts, source.counts);
        assert_eq!(
            &original.get_ref()[old_payload..],
            &output.get_ref()[restored.semantic..]
        );
        let mut unchanged = Cursor::new(Vec::new());
        copy_checked(original.get_ref(), &mut unchanged, None)?;
        assert_eq!(unchanged.into_inner(), original.into_inner());
        Ok(())
    }

    #[test]
    fn retired_code_representation_is_rejected_without_decoding_payload() -> Result<()> {
        let mut output = Cursor::new(Vec::new());
        let chunk = chunk("src.rs", "alpha\n");
        let values = [f16::ZERO; CODE_EMBEDDING_DIMENSION];
        write_record(&mut output, &chunk, DocumentVector::Code(&values))?;
        output.get_mut()[24..32].copy_from_slice(&2_u64.to_le_bytes());
        let mut decoder = codec::Decoder::new()?;
        let result = Record::open(output.get_ref(), 0, &mut decoder);
        assert!(matches!(result, Err(error) if error.is::<CorruptRecord>()));
        Ok(())
    }
}
