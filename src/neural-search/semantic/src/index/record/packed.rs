//! Allocation-light warm-scan metadata decoder with exact serde_json fallback.
use super::{
    HEADER_BYTES, Metadata, Word, codec, invalid, parse_header, read_usize, with_vector_payload,
};
use crate::{
    Result,
    lexical::ExactIdentifierMatcher,
    models::{DocumentVector, ModelKind},
};
use foldhash::fast::{FixedState, RandomState as FastHash};
use hashbrown::{HashTable, hash_table::Entry};
use std::{
    borrow::Cow,
    hash::{BuildHasher, Hasher},
};

const INITIAL_COUNTS_CAP: usize = 256;
const RETAINED_COUNTS_CAP: usize = 512;
const RETAINED_ESCAPED_BYTES: usize = 1024;
const RETAINED_CONTENT_BYTES: usize = 64 * 1024;
const FAST_HASH: FixedState = FixedState::with_seed(0x9e37_79b9_7f4a_7c15);
const SEEN_SLOTS: usize = 512;
const SEEN_MASK: usize = SEEN_SLOTS - 1;
const SEEN_MAX_ENTRIES: usize = 256;
const SEEN_MAX_PROBES: usize = 8;

// 0 = ordinary JSON string byte (>= 0x20, not '"' or '\\'); 1 = terminator, escape, or control.
const JSON_STR_SPECIAL: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 0x20 {
        table[i] = 1;
        i += 1;
    }
    table[b'"' as usize] = 1;
    table[b'\\' as usize] = 1;
    table
};

#[derive(Clone, Copy)]
enum KeyRef {
    Borrowed { start: u32, len: u32 },
    Escaped { start: u32, len: u32 },
}
impl KeyRef {
    #[inline]
    fn resolve<'a>(self, text: &'a str, escaped: &'a str) -> &'a str {
        match self {
            Self::Borrowed { start, len } => &text[start as usize..(start + len) as usize],
            Self::Escaped { start, len } => &escaped[start as usize..(start + len) as usize],
        }
    }
}

#[inline]
fn hash_word(state: &FastHash, word: &str) -> u64 {
    let mut hasher = state.build_hasher();
    hasher.write(word.as_bytes());
    hasher.finish()
}
#[inline]
fn hash_fast(word: &str) -> u64 {
    let mut hasher = FAST_HASH.build_hasher();
    hasher.write(word.as_bytes());
    hasher.finish()
}

pub(in crate::index) struct QueryTerms<'a> {
    words: &'a [String],
    hashes: Vec<u64>,
    bloom: u64,
}
impl<'a> QueryTerms<'a> {
    pub(in crate::index) fn new(words: &'a [String]) -> Self {
        let mut hashes = Vec::with_capacity(words.len());
        let mut bloom = 0u64;
        for word in words {
            let h = hash_fast(word);
            hashes.push(h);
            bloom |= 1u64 << (h & 63);
        }
        Self {
            words,
            hashes,
            bloom,
        }
    }
}

pub(in crate::index) struct CountsScratch {
    hasher: FastHash,
    table: HashTable<(KeyRef, usize)>,
    escaped: String,
    content: String,
    seen: Box<[u64; SEEN_SLOTS]>,
    seen_gen: u16,
}
impl CountsScratch {
    pub(in crate::index) fn new() -> Self {
        Self {
            hasher: FastHash::default(),
            table: HashTable::with_capacity(INITIAL_COUNTS_CAP),
            escaped: String::new(),
            content: String::new(),
            seen: Box::new([0u64; SEEN_SLOTS]),
            seen_gen: 0,
        }
    }

    fn reset(&mut self) {
        self.table.clear();
        if self.table.capacity() > RETAINED_COUNTS_CAP {
            self.table.shrink_to(RETAINED_COUNTS_CAP, |_| 0);
        }
        self.escaped.clear();
        if self.escaped.capacity() > RETAINED_ESCAPED_BYTES {
            self.escaped.shrink_to(RETAINED_ESCAPED_BYTES);
        }
        self.content.clear();
        if self.content.capacity() > RETAINED_CONTENT_BYTES {
            self.content.shrink_to(RETAINED_CONTENT_BYTES);
        }
    }

    #[inline]
    fn next_seen_gen(&mut self) -> u16 {
        self.seen_gen = self.seen_gen.wrapping_add(1);
        if self.seen_gen == 0 {
            self.seen.fill(0);
            self.seen_gen = 1;
        }
        self.seen_gen
    }

    fn insert(&mut self, text: &str, key: KeyRef, value: usize) {
        let word = key.resolve(text, &self.escaped);
        let hash = hash_word(&self.hasher, word);
        let (escaped, hasher) = (&self.escaped, &self.hasher);
        match self.table.entry(
            hash,
            |&(existing, _)| existing.resolve(text, escaped) == word,
            |&(existing, _)| hash_word(hasher, existing.resolve(text, escaped)),
        ) {
            Entry::Occupied(mut slot) => slot.get_mut().1 = value,
            Entry::Vacant(slot) => {
                slot.insert((key, value));
            }
        }
    }
}

pub(in crate::index) struct PackedCounts<'a> {
    text: &'a str,
    scratch: &'a CountsScratch,
}
impl<'a> PackedCounts<'a> {
    #[inline]
    pub(in crate::index) fn len(&self) -> usize {
        self.scratch.table.len()
    }
    #[inline]
    pub(in crate::index) fn get(&self, word: &str) -> Option<usize> {
        let hash = hash_word(&self.scratch.hasher, word);
        let (text, escaped) = (self.text, &self.scratch.escaped);
        self.scratch
            .table
            .find(hash, |&(key, _)| key.resolve(text, escaped) == word)
            .map(|&(_, count)| count)
    }
    #[inline]
    pub(in crate::index) fn contains_key(&self, word: &str) -> bool {
        self.get(word).is_some()
    }
    pub(in crate::index) fn iter(&self) -> impl Iterator<Item = (&'a str, usize)> + '_ {
        let (text, escaped) = (self.text, &self.scratch.escaped);
        self.scratch
            .table
            .iter()
            .map(move |&(key, count)| (key.resolve(text, escaped), count))
    }
}

struct PackedChunk {
    start: usize,
    end: usize,
    content_len: usize,
    exact_match: bool,
}

#[inline]
fn parse_json_usize(bytes: &[u8], pos: &mut usize) -> Option<usize> {
    let first = *bytes.get(*pos)?;
    if !first.is_ascii_digit() {
        return None;
    }
    *pos += 1;
    let mut value = usize::from(first - b'0');
    if first == b'0' {
        // RFC 8259 forbids leading zeros such as 01.
        return (!bytes.get(*pos).is_some_and(u8::is_ascii_digit)).then_some(0);
    }
    while let Some(&b) = bytes.get(*pos) {
        if !b.is_ascii_digit() {
            break;
        }
        value = value.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
        *pos += 1;
    }
    Some(value)
}

#[inline]
fn unescape_simple(esc: u8) -> Option<&'static str> {
    Some(match esc {
        b'"' => "\"",
        b'\\' => "\\",
        b'/' => "/",
        b'b' => "\x08",
        b'f' => "\x0c",
        b'n' => "\n",
        b'r' => "\r",
        b't' => "\t",
        _ => return None,
    })
}

#[inline(always)]
fn scan_json_str<'a>(text: &'a str, pos: &mut usize, mut on_part: impl FnMut(&str)) -> Option<()> {
    let bytes = text.as_bytes();
    loop {
        let seg = *pos;
        while *pos < bytes.len() && JSON_STR_SPECIAL[bytes[*pos] as usize] == 0 {
            *pos += 1;
        }
        on_part(&text[seg..*pos]);
        match *bytes.get(*pos)? {
            b'"' => {
                *pos += 1;
                return Some(());
            }
            b'\\' => {
                on_part(unescape_simple(*bytes.get(*pos + 1)?)?);
                *pos += 2;
            }
            _ => return None,
        }
    }
}

/// Scans canonical `{"chunk":{"path":"...","start":N,"end":N,"content":"..."},"counts":{`.
/// Returns `(chunk, next_pos)` or `None` on any non-canonical layout or `\u` escape.
#[inline]
fn scan_canonical_chunk(
    text: &str,
    content_bytes: usize,
    content_buf: &mut String,
    exact: Option<&ExactIdentifierMatcher>,
) -> Option<(PackedChunk, usize)> {
    let bytes = text.as_bytes();
    let mut pos = b"{\"chunk\":{\"path\":\"".len();
    if !bytes.starts_with(b"{\"chunk\":{\"path\":\"") {
        return None;
    }
    while pos < bytes.len() && JSON_STR_SPECIAL[bytes[pos] as usize] == 0 {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    if !bytes[pos..].starts_with(b",\"start\":") {
        return None;
    }
    pos += b",\"start\":".len();
    let start = parse_json_usize(bytes, &mut pos)?;
    if !bytes[pos..].starts_with(b",\"end\":") {
        return None;
    }
    pos += b",\"end\":".len();
    let end = parse_json_usize(bytes, &mut pos)?;
    if !bytes[pos..].starts_with(b",\"content\":\"") {
        return None;
    }
    pos += b",\"content\":\"".len();

    let (content_len, exact_match) = if let Some(matcher) = exact {
        content_buf.clear();
        if content_buf.capacity() > RETAINED_CONTENT_BYTES
            && content_bytes <= RETAINED_CONTENT_BYTES
        {
            content_buf.shrink_to(RETAINED_CONTENT_BYTES);
        }
        content_buf.reserve(content_bytes.min(RETAINED_CONTENT_BYTES));
        scan_json_str(text, &mut pos, |part| content_buf.push_str(part))?;
        (content_buf.len(), matcher.is_match(content_buf))
    } else {
        let mut len = 0usize;
        scan_json_str(text, &mut pos, |part| len += part.len())?;
        (len, false)
    };

    if !bytes[pos..].starts_with(b"},\"counts\":{") {
        return None;
    }
    pos += b"},\"counts\":{".len();
    Some((
        PackedChunk {
            start,
            end,
            content_len,
            exact_match,
        },
        pos,
    ))
}

#[inline(always)]
fn scan_canonical_counts<'a>(
    text: &'a str,
    mut pos: usize,
    mut on_entry: impl FnMut(usize, &'a str, usize) -> Option<()>,
) -> Option<()> {
    let bytes = text.as_bytes();
    if bytes.get(pos) == Some(&b'}') {
        pos += 1;
    } else {
        loop {
            if bytes.get(pos) != Some(&b'"') {
                return None;
            }
            pos += 1;
            let key_start = pos;
            while pos < bytes.len() && JSON_STR_SPECIAL[bytes[pos] as usize] == 0 {
                pos += 1;
            }
            if bytes.get(pos) != Some(&b'"') {
                return None;
            }
            let word = &text[key_start..pos];
            pos += 1;
            if bytes.get(pos) != Some(&b':') {
                return None;
            }
            pos += 1;
            let value = parse_json_usize(bytes, &mut pos)?;
            on_entry(key_start, word, value)?;
            match bytes.get(pos)? {
                b',' => pos += 1,
                b'}' => {
                    pos += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    (bytes.get(pos) == Some(&b'}') && pos + 1 == bytes.len()).then_some(())
}

/// Fast path for fused 1-pass query scans: avoids building a full HashTable by tracking
/// unique keys in a 4 KiB generation-tagged fingerprint table and filtering query terms
/// with a 64-bit Bloom mask. Any duplicate key, zero count, hash collision, or non-canonical
/// JSON returns None so the caller falls back to full exact decoding.
fn try_decode_canonical_query(
    text: &str,
    content_bytes: usize,
    scratch: &mut CountsScratch,
    exact: Option<&ExactIdentifierMatcher>,
    query: &QueryTerms<'_>,
    out_tfs: &mut [usize],
) -> Option<(PackedChunk, usize)> {
    let (chunk, pos) = scan_canonical_chunk(text, content_bytes, &mut scratch.content, exact)?;
    out_tfs.fill(0);
    let mut length = 0usize;
    let epoch = scratch.next_seen_gen();
    let seen = &mut *scratch.seen;
    let mut entries = 0usize;
    scan_canonical_counts(text, pos, |_, word, value| {
        if value == 0 || entries >= SEEN_MAX_ENTRIES {
            return None;
        }
        entries += 1;
        let hash = hash_fast(word);
        let fp = (hash & !0xFFFF) | u64::from(epoch);
        let mut idx = (hash as usize) & SEEN_MASK;
        for _ in 0..SEEN_MAX_PROBES {
            let slot = seen[idx];
            if (slot as u16) != epoch {
                seen[idx] = fp;
                length = length.checked_add(value)?;
                if (query.bloom & (1u64 << (hash & 63))) != 0 {
                    for ((&qh, qword), out) in
                        query.hashes.iter().zip(query.words).zip(out_tfs.iter_mut())
                    {
                        if qh == hash && qword.as_str() == word {
                            *out = value;
                        }
                    }
                }
                return Some(());
            }
            if slot == fp {
                return None;
            }
            idx = (idx + 1) & SEEN_MASK;
        }
        None
    })?;
    Some((chunk, length))
}

fn decode_packed_metadata<'de>(
    data: &'de [u8],
    content_bytes: usize,
    scratch: &mut CountsScratch,
    exact: Option<&ExactIdentifierMatcher>,
) -> Result<(&'de str, usize, bool)> {
    let text = simdutf8::basic::from_utf8(data).map_err(|_| invalid("non-utf8 metadata"))?;
    scratch.reset();
    let canonical = scan_canonical_chunk(text, content_bytes, &mut scratch.content, exact)
        .and_then(|(chunk, pos)| {
            scan_canonical_counts(text, pos, |start, word, value| {
                let key = KeyRef::Borrowed {
                    start: u32::try_from(start).ok()?,
                    len: u32::try_from(word.len()).ok()?,
                };
                scratch.insert(text, key, value);
                Some(())
            })
            .map(|()| chunk)
        });
    if let Some(chunk) = canonical {
        if content_bytes != chunk.content_len || chunk.start == 0 || chunk.end < chunk.start {
            return Err(invalid("invalid chunk range/size"));
        }
        let length = scratch.table.iter().try_fold(0usize, |sum, &(_, n)| {
            if n == 0 {
                return Err(invalid("zero lexical frequency"));
            }
            sum.checked_add(n)
                .ok_or_else(|| invalid("lexical length overflow"))
        })?;
        return Ok((text, length, chunk.exact_match));
    }
    scratch.reset();
    let (metadata, length) = Metadata::<Word<'_>>::decode(data, content_bytes)?;
    let exact_match = exact.is_some_and(|m| m.is_match(&metadata.chunk.content));
    let base = text.as_ptr() as usize;
    for (Word(word), count) in metadata.counts {
        let key = match word {
            Cow::Borrowed(s)
                if (s.as_ptr() as usize) >= base
                    && (s.as_ptr() as usize) + s.len() <= base + text.len() =>
            {
                KeyRef::Borrowed {
                    start: u32::try_from(s.as_ptr() as usize - base)
                        .map_err(|_| invalid("key offset overflow"))?,
                    len: u32::try_from(s.len()).map_err(|_| invalid("key length overflow"))?,
                }
            }
            other => {
                let start = u32::try_from(scratch.escaped.len())
                    .map_err(|_| invalid("escaped key buffer overflow"))?;
                let len = u32::try_from(other.len())
                    .map_err(|_| invalid("escaped key length overflow"))?;
                scratch.escaped.push_str(&other);
                KeyRef::Escaped { start, len }
            }
        };
        scratch.insert(text, key, count);
    }
    Ok((text, length, exact_match))
}

pub(in crate::index) struct PackedRecord<'a> {
    data: &'a [u8],
    kind: ModelKind,
    semantic: usize,
    pub(in crate::index) exact_match: bool,
}
impl<'a> PackedRecord<'a> {
    pub(in crate::index) fn open_for_query(
        data: &'a [u8],
        decoder: &mut codec::Decoder,
        scratch: &mut CountsScratch,
        expected: ModelKind,
        exact: Option<&ExactIdentifierMatcher>,
        query: &QueryTerms<'_>,
        out_tfs: &mut [usize],
    ) -> Result<(Self, usize)> {
        let (data, kind, semantic) = parse_header(data, 0)?;
        if kind != expected {
            return Err(invalid("record/scope model mismatch"));
        }
        let content_bytes = read_usize(data, 48)?;
        let decoded = codec::metadata(
            &data[HEADER_BYTES..semantic],
            read_usize(data, 56)?,
            decoder,
        )?;
        let text = simdutf8::basic::from_utf8(decoded).map_err(|_| invalid("non-utf8 metadata"))?;
        if let Some((chunk, length)) =
            try_decode_canonical_query(text, content_bytes, scratch, exact, query, out_tfs)
        {
            if content_bytes != chunk.content_len || chunk.start == 0 || chunk.end < chunk.start {
                return Err(invalid("invalid chunk range/size"));
            }
            return Ok((
                Self {
                    data,
                    kind,
                    semantic,
                    exact_match: chunk.exact_match,
                },
                length,
            ));
        }
        let (text, length, exact_match) =
            decode_packed_metadata(decoded, content_bytes, scratch, exact)?;
        let counts = PackedCounts { text, scratch };
        for (slot, word) in out_tfs.iter_mut().zip(query.words) {
            *slot = counts.get(word).unwrap_or(0);
        }
        Ok((
            Self {
                data,
                kind,
                semantic,
                exact_match,
            },
            length,
        ))
    }

    pub(in crate::index) fn open(
        data: &'a [u8],
        decoder: &mut codec::Decoder,
        scratch: &mut CountsScratch,
        expected: ModelKind,
        exact: Option<&ExactIdentifierMatcher>,
        use_counts: impl FnOnce(usize, &PackedCounts<'_>) -> Result<()>,
    ) -> Result<Self> {
        let (data, kind, semantic) = parse_header(data, 0)?;
        if kind != expected {
            return Err(invalid("record/scope model mismatch"));
        }
        let content_bytes = read_usize(data, 48)?;
        let decoded = codec::metadata(
            &data[HEADER_BYTES..semantic],
            read_usize(data, 56)?,
            decoder,
        )?;
        let (text, length, exact_match) =
            decode_packed_metadata(decoded, content_bytes, scratch, exact)?;
        use_counts(length, &PackedCounts { text, scratch })?;
        Ok(Self {
            data,
            kind,
            semantic,
            exact_match,
        })
    }

    pub(in crate::index) fn with_vector<T>(
        &self,
        use_vector: impl FnOnce(DocumentVector<'_>) -> Result<T>,
    ) -> Result<T> {
        with_vector_payload(self.data, self.semantic, self.kind, use_vector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chunk::Chunk, index::record::write_record, models::CODE_EMBEDDING_DIMENSION};
    use half::f16;
    use std::{collections::HashMap, io::Cursor};

    #[test]
    fn packed_map_retains_escaped_and_duplicate_key_semantics() -> Result<()> {
        let json = br#"{"counts":{"alpha":0,"\u0061lpha":65535,"be\u0074a":7,"plain":1},
            "chunk":{"path":"document.rs","start":1,"end":1,"content":"alpha\n"}}"#;
        let (owned, owned_length) = Metadata::<String>::decode(json, 6)?;
        let mut scratch = CountsScratch::new();
        let (text, packed_length, exact) = decode_packed_metadata(json, 6, &mut scratch, None)?;
        let packed = PackedCounts {
            text,
            scratch: &scratch,
        };
        assert!(!exact && packed.len() == 3 && (owned_length, packed_length) == (65_543, 65_543));
        for (key, tf) in [("alpha", 65535), ("beta", 7), ("plain", 1)] {
            assert_eq!(owned.counts.get(key), Some(&tf));
            assert_eq!(packed.get(key), Some(tf));
        }
        assert!(packed.get("missing").is_none());
        let matcher = crate::lexical::exact_identifier_pattern("setActiveCell")?;
        let json2 = br#"{"chunk":{"path":"a.java","start":2,"end":3,"content":"s.setActiveCell();\n"},"counts":{"set":1,"active":1,"cell":1}}"#;
        let (text2, len2, exact2) =
            decode_packed_metadata(json2, 19, &mut scratch, matcher.as_ref())?;
        let packed2 = PackedCounts {
            text: text2,
            scratch: &scratch,
        };
        assert!(exact2 && (len2, packed2.len()) == (3, 3));
        assert_eq!((packed2.get("alpha"), packed2.get("cell")), (None, Some(1)));
        assert!(decode_packed_metadata(json2, 18, &mut scratch, None).is_err());
        for bad in [
            br#"{"chunk":{"path":123,"start":1,"end":1,"content":"a"},"counts":{"a":1}}"#
                .as_slice(),
            br#"{"chunk":{"path":"p","start":1,"end":1,"content":"a"},"counts":{"a":0}}"#,
            br#"{"chunk":{"path":"p","start":1,"end":1,"content":"a"},"counts":{"a":1}} x"#,
        ] {
            assert!(decode_packed_metadata(bad, 1, &mut scratch, None).is_err());
        }
        let trailing =
            br#"{"chunk":{"path":"p","start":1,"end":1,"content":"a"},"counts":{"a":1}} "#;
        assert!(decode_packed_metadata(trailing, 1, &mut scratch, None).is_ok());
        Ok(())
    }

    #[test]
    fn packed_query_fast_path_and_fallbacks_preserve_semantics() -> Result<()> {
        let mut output = Cursor::new(Vec::new());
        let mut encoder = codec::Encoder::new()?;
        let source = Chunk {
            path: "src/Sheet.java".into(),
            start: 10,
            end: 12,
            content: "if (x) {\n\tsheet.setActiveCell(\"A1\");\n}\n".into(),
            counts: HashMap::from([
                ("sheet".into(), 2),
                ("set".into(), 1),
                ("active".into(), 3),
                ("cell".into(), 4),
            ]),
            scores: None,
        };
        let vector = [f16::from_f32(0.5); CODE_EMBEDDING_DIMENSION];
        write_record(
            &mut output,
            &source,
            &source.counts,
            DocumentVector::Code(&vector),
            &mut encoder,
        )?;

        let words = vec!["sheet".into(), "cell".into(), "missing".into()];
        let qt = QueryTerms::new(&words);
        let matcher = crate::lexical::exact_identifier_pattern("setActiveCell")?;
        let mut decoder = codec::Decoder::new()?;
        let mut scratch = CountsScratch::new();
        let mut tfs = vec![99; words.len()];
        let (rec, len) = PackedRecord::open_for_query(
            output.get_ref(),
            &mut decoder,
            &mut scratch,
            ModelKind::Code,
            matcher.as_ref(),
            &qt,
            &mut tfs,
        )?;
        assert!(rec.exact_match && len == 10 && tfs == [2, 4, 0]);

        let dup_json = concat!(
            r#"{"chunk":{"path":"a.rs","start":1,"end":1,"content":"setActiveCell"},"#,
            r#""counts":{"sheet":0,"sheet":7,"cell":2}}"#
        );
        assert!(
            try_decode_canonical_query(dup_json, 13, &mut scratch, matcher.as_ref(), &qt, &mut tfs)
                .is_none()
        );
        let (text, fallback_len, exact) =
            decode_packed_metadata(dup_json.as_bytes(), 13, &mut scratch, matcher.as_ref())?;
        let counts = PackedCounts {
            text,
            scratch: &scratch,
        };
        assert!(exact && fallback_len == 9);
        assert_eq!(
            (counts.get("sheet"), counts.get("cell")),
            (Some(7), Some(2))
        );

        let leading_zero =
            r#"{"chunk":{"path":"a.rs","start":01,"end":1,"content":"a"},"counts":{"a":1}}"#;
        assert!(decode_packed_metadata(leading_zero.as_bytes(), 1, &mut scratch, None).is_err());
        let raw_ctrl = "{\"chunk\":{\"path\":\"a.rs\",\"start\":1,\"end\":1,\"content\":\"a\nb\"},\"counts\":{\"a\":1}}";
        assert!(decode_packed_metadata(raw_ctrl.as_bytes(), 3, &mut scratch, None).is_err());

        let unicode_esc = r#"{"chunk":{"path":"a.rs","start":1,"end":1,"content":"setActive\u0043ell"},"counts":{"set":1}}"#;
        assert!(
            try_decode_canonical_query(
                unicode_esc,
                13,
                &mut scratch,
                matcher.as_ref(),
                &qt,
                &mut tfs
            )
            .is_none()
        );
        let (_, u_len, u_exact) =
            decode_packed_metadata(unicode_esc.as_bytes(), 13, &mut scratch, matcher.as_ref())?;
        assert!(u_len == 1 && u_exact);
        Ok(())
    }
}
