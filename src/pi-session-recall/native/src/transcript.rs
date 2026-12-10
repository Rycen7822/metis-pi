//! Read-only projection of Pi session files. Root authorization and cache publication belong to the caller.
use crate::Result;
use memchr::memchr;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::HashSet,
    fs::File,
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    ops::Range,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

// Bound retained input even when a tool result occupies a huge single line.
const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;
const MAX_FRAGMENT_CHARS: usize = 512;
const PREFIX_FULL_HASH_LIMIT: u64 = 16 * 1024;
const PREFIX_SAMPLE_BYTES: usize = 4096;
const PREFIX_DIGEST_DOMAIN: &[u8] = b"metis-recall-prefix-v2\0";
const SQLITE_PREFIX_DIGEST_DOMAIN: &[u8] = b"metis-recall-sqlite-v2\0";

#[derive(Debug, Deserialize)]
pub struct Header {
    pub id: String,
    pub cwd: String,
}

#[derive(Debug)]
pub struct Entry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    pub offset: u64,
    pub len: usize,
    /// False for the snapshot's final line if it has no newline.
    pub terminated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordAnchor {
    pub file: FileId,
    pub line: Line,
    // One proof for every fragment of this line, including entry ID, parent and role.
    pub digest: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FragmentAnchor {
    pub record: RecordAnchor,
    /// String content uses block 0; arrays use the original block index.
    pub block: usize,
    /// UTF-8 byte range in the decoded block, not in the escaped JSON line.
    pub text_bytes: Range<usize>,
}

#[derive(Debug)]
pub struct Record {
    pub entry: Entry,
    pub anchor: RecordAnchor,
    visible: Option<Visible>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    OversizedRecord,
    InvalidRecord,
}

#[derive(Debug)]
pub enum Event {
    Record(Record),
    Gap { line: Line, reason: Gap },
}

#[derive(Clone, Debug)]
pub(crate) struct Prefix {
    pub end: u64,
    pub digest: [u8; 32],
}

struct JsonlReaderState {
    snapshot_len: u64,
    input: BufReader<File>,
    offset: u64,
    bytes: Vec<u8>,
    stable_end: u64,
}

struct SqliteReaderState {
    store: RefCell<metis_session_store::SessionStore>,
    max_seq: i64,
    next_seq: i64,
    last_read_seq: i64,
}

enum ReaderBackend {
    Jsonl(JsonlReaderState),
    Sqlite(SqliteReaderState),
}

pub struct SessionReader {
    pub header: Header,
    pub(crate) file: FileId,
    backend: ReaderBackend,
}

fn compute_prefix_digest(file: &File, end: u64) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    hash.update(PREFIX_DIGEST_DOMAIN);
    hash.update(end.to_le_bytes());
    if end == 0 {
        return Ok(hash.finalize().into());
    }
    if end <= PREFIX_FULL_HASH_LIMIT {
        let mut buf = vec![0u8; end as usize];
        file.read_exact_at(&mut buf, 0)?;
        hash.update(&buf);
        return Ok(hash.finalize().into());
    }
    let mut buf = [0u8; PREFIX_SAMPLE_BYTES];
    file.read_exact_at(&mut buf, 0)?;
    hash.update(buf);
    let mid_off = (end - PREFIX_SAMPLE_BYTES as u64) / 2;
    file.read_exact_at(&mut buf, mid_off)?;
    hash.update(buf);
    let tail_off = end - PREFIX_SAMPLE_BYTES as u64;
    file.read_exact_at(&mut buf, tail_off)?;
    hash.update(buf);
    Ok(hash.finalize().into())
}

fn compute_sqlite_prefix_digest(
    store: &metis_session_store::SessionStore,
    header_id: &str,
    seq: i64,
) -> Result<[u8; 32]> {
    let (rewrite_gen, count, sum_raw_len, last_id) =
        store.read_prefix_stats(seq).map_err(io::Error::other)?;
    let mut hash = Sha256::new();
    hash.update(SQLITE_PREFIX_DIGEST_DOMAIN);
    hash.update(header_id.as_bytes());
    hash.update(b"\0");
    hash.update(rewrite_gen.to_le_bytes());
    hash.update(seq.to_le_bytes());
    hash.update(count.to_le_bytes());
    hash.update(sum_raw_len.to_le_bytes());
    if seq > 0 {
        let Some(id) = last_id else {
            return Err("SQLite session prefix seq missing".into());
        };
        hash.update(id.as_bytes());
    }
    Ok(hash.finalize().into())
}

impl SessionReader {
    pub fn open_authorized(
        path: &Path,
        file: File,
        check: impl FnMut() -> Result<()>,
    ) -> Result<Self> {
        if metis_session_store::is_sqlite_session_path(path) {
            return Self::open_sqlite(path, file);
        }
        Self::open(file, check)
    }

    fn open_sqlite(path: &Path, file: File) -> Result<Self> {
        let stat = file.metadata()?;
        if !stat.is_file() {
            return Err("Recall requires a regular session file".into());
        }
        let expected_id = FileId {
            device: stat.dev(),
            inode: stat.ino(),
        };
        let path_stat = std::fs::metadata(path)?;
        if path_stat.dev() != expected_id.device || path_stat.ino() != expected_id.inode {
            return Err("Recall SQLite source changed during authorization".into());
        }
        let opts = metis_session_store::StoreOptions {
            read_only: true,
            skip_quick_check: true,
            ..Default::default()
        };
        let store = metis_session_store::SessionStore::open_or_create(path, opts, false)
            .map_err(io::Error::other)?;
        let raw_header = store
            .get_header()
            .map_err(io::Error::other)?
            .ok_or("Missing Pi session header")?;
        let header: WireHeader =
            serde_json::from_slice(&raw_header).map_err(|_| "Invalid Pi session header")?;
        if header.kind != "session" || header.header.id.is_empty() || header.header.cwd.is_empty() {
            return Err("Invalid Pi session header".into());
        }
        if header.version != Some(3) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Recall requires a v3 Pi session",
            )
            .into());
        }
        let max_seq = store.max_seq;
        Ok(Self {
            header: header.header,
            file: expected_id,
            backend: ReaderBackend::Sqlite(SqliteReaderState {
                store: RefCell::new(store),
                max_seq,
                next_seq: 1,
                last_read_seq: 0,
            }),
        })
    }

    /// The file must already have been authorized under the caller's session root.
    pub fn open(file: File, mut check: impl FnMut() -> Result<()>) -> Result<Self> {
        let stat = file.metadata()?;
        if !stat.is_file() {
            return Err("Recall requires a regular JSONL file".into());
        }
        let mut state = JsonlReaderState {
            snapshot_len: stat.len(),
            input: BufReader::with_capacity(256 * 1024, file),
            offset: 0,
            bytes: Vec::new(),
            stable_end: 0,
        };
        let Some((_, false)) = read_jsonl_line(&mut state, &mut check)? else {
            return Err("Missing or oversized Pi session header".into());
        };
        let header: WireHeader =
            serde_json::from_slice(&state.bytes).map_err(|_| "Invalid Pi session header")?;
        if header.kind != "session" || header.header.id.is_empty() || header.header.cwd.is_empty() {
            return Err("Invalid Pi session header".into());
        }
        if header.version != Some(3) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Recall requires a v3 Pi session",
            )
            .into());
        }
        Ok(Self {
            header: header.header,
            file: FileId {
                device: stat.dev(),
                inode: stat.ino(),
            },
            backend: ReaderBackend::Jsonl(state),
        })
    }

    pub fn next_record(&mut self, mut check: impl FnMut() -> Result<()>) -> Result<Option<Event>> {
        match &mut self.backend {
            ReaderBackend::Jsonl(state) => {
                while let Some((line, oversized)) = read_jsonl_line(state, &mut check)? {
                    if oversized {
                        return Ok(Some(Event::Gap {
                            line,
                            reason: Gap::OversizedRecord,
                        }));
                    }
                    if state.bytes.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let event = match decode_entry(&state.bytes) {
                        Ok((entry, visible)) => {
                            let digest = if visible.is_some() {
                                Sha256::digest(&state.bytes).into()
                            } else {
                                [0u8; 32]
                            };
                            Event::Record(Record {
                                entry,
                                anchor: RecordAnchor {
                                    file: self.file,
                                    line,
                                    digest,
                                },
                                visible,
                            })
                        }
                        Err(_) => Event::Gap {
                            line,
                            reason: Gap::InvalidRecord,
                        },
                    };
                    return Ok(Some(event));
                }
                Ok(None)
            }
            ReaderBackend::Sqlite(state) => {
                while state.next_seq <= state.max_seq {
                    check()?;
                    let seq = state.next_seq;
                    state.next_seq += 1;
                    state.last_read_seq = seq;
                    let meta = match state
                        .store
                        .borrow()
                        .read_entry_meta_by_seq(seq)
                        .map_err(io::Error::other)?
                    {
                        Some(m) => m,
                        None => continue,
                    };
                    let stored_len = meta.raw_len.max(0) as usize;
                    if stored_len > MAX_RECORD_BYTES {
                        return Ok(Some(Event::Gap {
                            line: Line {
                                offset: seq as u64,
                                len: stored_len,
                                terminated: true,
                            },
                            reason: Gap::OversizedRecord,
                        }));
                    }
                    let raw = match state
                        .store
                        .borrow_mut()
                        .read_entry_by_seq(seq, false)
                        .map_err(io::Error::other)?
                    {
                        Some(b) => b,
                        None => continue,
                    };
                    let line = Line {
                        offset: seq as u64,
                        len: raw.len(),
                        terminated: true,
                    };
                    if raw.len() > MAX_RECORD_BYTES {
                        return Ok(Some(Event::Gap {
                            line,
                            reason: Gap::OversizedRecord,
                        }));
                    }
                    if raw.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let event = match decode_entry(&raw) {
                        Ok((entry, visible)) => {
                            let digest = if visible.is_some() {
                                Sha256::digest(&raw).into()
                            } else {
                                [0u8; 32]
                            };
                            Event::Record(Record {
                                entry,
                                anchor: RecordAnchor {
                                    file: self.file,
                                    line,
                                    digest,
                                },
                                visible,
                            })
                        }
                        Err(_) => Event::Gap {
                            line,
                            reason: Gap::InvalidRecord,
                        },
                    };
                    return Ok(Some(event));
                }
                Ok(None)
            }
        }
    }

    pub(crate) fn prefix(&self) -> Result<Prefix> {
        match &self.backend {
            ReaderBackend::Jsonl(state) => Ok(Prefix {
                end: state.stable_end,
                digest: compute_prefix_digest(state.input.get_ref(), state.stable_end)?,
            }),
            ReaderBackend::Sqlite(state) => {
                let store = state.store.borrow();
                let seq = state.last_read_seq;
                let exclusive_cursor = if seq > 0 {
                    seq.saturating_add(1) as u64
                } else {
                    0
                };
                Ok(Prefix {
                    end: exclusive_cursor,
                    digest: compute_sqlite_prefix_digest(&store, &self.header.id, seq)?,
                })
            }
        }
    }

    /// Verify the complete previously committed prefix before treating the change as an append.
    pub(crate) fn resume(
        &mut self,
        prefix: &Prefix,
        check: &mut impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        match &mut self.backend {
            ReaderBackend::Jsonl(state) => {
                if prefix.end < state.offset || prefix.end > state.snapshot_len {
                    return Ok(false);
                }
                check()?;
                let digest = compute_prefix_digest(state.input.get_ref(), prefix.end)?;
                if digest != prefix.digest {
                    return Ok(false);
                }
                state.input.seek(SeekFrom::Start(prefix.end))?;
                state.offset = prefix.end;
                state.stable_end = prefix.end;
                Ok(true)
            }
            ReaderBackend::Sqlite(state) => {
                let target_seq = if prefix.end == 0 {
                    0
                } else {
                    (prefix.end - 1) as i64
                };
                if target_seq < 0 || target_seq > state.max_seq {
                    return Ok(false);
                }
                check()?;
                let store = state.store.borrow();
                let Ok(digest) =
                    compute_sqlite_prefix_digest(&store, &self.header.id, target_seq)
                else {
                    return Ok(false);
                };
                if digest != prefix.digest {
                    return Ok(false);
                }
                state.last_read_seq = target_seq;
                state.next_seq = target_seq + 1;
                Ok(true)
            }
        }
    }

    /// Reads just the anchored line via positional I/O, without changing the scan cursor.
    /// An append can leave an old anchor valid, but a replacement or changed line cannot.
    pub fn read_fragment(&self, anchor: &FragmentAnchor) -> Result<String> {
        let RecordAnchor { file, line, digest } = anchor.record;
        if self.file != file || line.len > MAX_RECORD_BYTES {
            return Err("Recall fragment is outside this source snapshot".into());
        }
        let raw = match &self.backend {
            ReaderBackend::Jsonl(state) => {
                if line
                    .offset
                    .checked_add(line.len as u64)
                    .is_none_or(|end| end > state.snapshot_len)
                {
                    return Err("Recall fragment is outside this source snapshot".into());
                }
                let mut raw = vec![0; line.len];
                let source = state.input.get_ref();
                source.read_exact_at(&mut raw, line.offset)?;
                if <[u8; 32]>::from(Sha256::digest(&raw)) != digest {
                    return Err("Recall source line changed".into());
                }
                if !line.terminated && source.metadata()?.len() > line.offset + line.len as u64 {
                    let mut next = [0];
                    source.read_exact_at(&mut next, line.offset + line.len as u64)?;
                    if next != [b'\n'] && next != [b'\r'] {
                        return Err("Recall source line was extended".into());
                    }
                    if next == [b'\r'] {
                        source.read_exact_at(&mut next, line.offset + line.len as u64 + 1)?;
                        if next != [b'\n'] {
                            return Err("Recall source line was extended".into());
                        }
                    }
                }
                raw
            }
            ReaderBackend::Sqlite(state) => {
                let seq = line.offset as i64;
                let Some(meta) = state
                    .store
                    .borrow()
                    .read_entry_meta_by_seq(seq)
                    .map_err(io::Error::other)?
                else {
                    return Err("Recall SQLite entry missing".into());
                };
                if meta.raw_len.max(0) as usize > MAX_RECORD_BYTES {
                    return Err("Recall SQLite entry exceeds size budget".into());
                }
                let Some(raw) = state
                    .store
                    .borrow_mut()
                    .read_entry_by_seq(seq, false)
                    .map_err(io::Error::other)?
                else {
                    return Err("Recall SQLite entry missing".into());
                };
                if raw.len() != line.len || <[u8; 32]>::from(Sha256::digest(&raw)) != digest {
                    return Err("Recall SQLite entry changed".into());
                }
                raw
            }
        };
        let (_, visible) = decode_entry(&raw).map_err(|_| "Invalid anchored Pi entry")?;
        visible
            .and_then(|content| {
                content
                    .blocks
                    .into_iter()
                    .find(|block| block.index == anchor.block)
                    .and_then(|block| block.text.get(anchor.text_bytes.clone()).map(str::to_owned))
            })
            .ok_or_else(|| "Recall text span does not match the anchored line".into())
    }
}

fn read_jsonl_line(
    state: &mut JsonlReaderState,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<Option<(Line, bool)>> {
    state.bytes.clear();
    let start = state.offset;
    let mut oversized = false;
    let terminated = loop {
        check()?;
        let remaining = state.snapshot_len - state.offset;
        if remaining == 0 {
            break false;
        }
        let buffer = state.input.fill_buf()?;
        if buffer.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Pi session was truncated",
            )
            .into());
        }
        let available = &buffer[..remaining.min(buffer.len() as u64) as usize];
        let newline = memchr(b'\n', available);
        let n = newline.map_or(available.len(), |i| i + 1);
        if !oversized && state.bytes.len() + n <= MAX_RECORD_BYTES {
            state.bytes.extend_from_slice(&available[..n]);
        } else {
            oversized = true;
            if start == 0 {
                return Err("Oversized Pi session header".into());
            }
            state.bytes.clear();
        }
        state.input.consume(n);
        state.offset += n as u64;
        if newline.is_some() {
            state.stable_end = state.offset;
            break true;
        }
    };
    if state.offset == start {
        return Ok(None);
    }
    Ok(Some((
        Line {
            offset: start,
            len: (state.offset - start).try_into()?,
            terminated,
        },
        oversized,
    )))
}

impl Record {
    pub fn visit_fragments(
        &self,
        mut emit: impl FnMut(Role, FragmentAnchor, &str) -> Result<()>,
    ) -> Result<()> {
        self.visit_indexed_fragments(|role, anchor, _, text, _, _| emit(role, anchor, text))
    }

    pub fn visit_indexed_fragments(
        &self,
        mut emit: impl FnMut(Role, FragmentAnchor, bool, &str, &str, &str) -> Result<()>,
    ) -> Result<()> {
        if let Some(visible) = &self.visible {
            for block in &visible.blocks {
                if let Some((summary_text, command_text)) = &block.tool_terms {
                    if !block.text.is_empty() {
                        let anchor = FragmentAnchor {
                            record: self.anchor,
                            block: block.index,
                            text_bytes: 0..block.text.len(),
                        };
                        emit(visible.role, anchor, true, &block.text, summary_text, command_text)?;
                    }
                    continue;
                }
                visit_paragraphs(&block.text, |text_bytes| {
                    let fragment = &block.text[text_bytes.clone()];
                    let anchor = FragmentAnchor {
                        record: self.anchor,
                        block: block.index,
                        text_bytes,
                    };
                    emit(visible.role, anchor, false, fragment, fragment, "")
                })?;
            }
        }
        Ok(())
    }
}

/// Walks from a specified leaf, never from the physically last row.
/// Lookup must reject absent entries and return None only for an actual root node.
pub fn branch(
    leaf: &str,
    mut parent: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Vec<String>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut next = Some(leaf.to_owned());
    while let Some(id) = next {
        if !seen.insert(id.clone()) {
            return Err("Cycle in Pi session branch".into());
        }
        next = parent(&id)?;
        chain.push(id);
    }
    chain.reverse();
    Ok(chain)
}

#[derive(Deserialize)]
struct WireHeader {
    #[serde(rename = "type")]
    kind: String,
    version: Option<u32>,
    #[serde(flatten)]
    header: Header,
}

#[derive(Deserialize)]
struct WireEntry<'a> {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    // Missing and explicit null are different: only null denotes a root.
    #[serde(rename = "parentId", deserialize_with = "Deserialize::deserialize")]
    parent_id: Option<String>,
    #[serde(borrow)]
    timestamp: Option<&'a RawValue>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Message<'a> {
    role: String,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: String,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
    name: Option<String>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Debug)]
struct VisibleBlock {
    index: usize,
    text: String,
    tool_terms: Option<(String, String)>,
}

#[derive(Debug)]
struct Visible {
    role: Role,
    blocks: Vec<VisibleBlock>,
}

#[inline]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn scan_json_str(b: &[u8], open: usize) -> Option<(String, usize)> {
    if b.get(open) != Some(&b'"') {
        return None;
    }
    let mut i = open + 1;
    let mut has_escape = false;
    while i < b.len() {
        let rel = memchr(b'"', &b[i..])?;
        let q = i + rel;
        let mut bs = 0usize;
        let mut k = q;
        while k > open + 1 && b[k - 1] == b'\\' {
            bs += 1;
            k -= 1;
        }
        if bs > 0 {
            has_escape = true;
        }
        if (bs & 1) == 0 {
            let raw = &b[open + 1..q];
            if !has_escape && memchr(b'\\', raw).is_some() {
                has_escape = true;
            }
            let text = if !has_escape {
                if raw.iter().any(|&c| c < 0x20) {
                    return None;
                }
                std::str::from_utf8(raw).ok()?.to_owned()
            } else {
                serde_json::from_slice::<String>(&b[open..=q]).ok()?
            };
            return Some((text, q + 1));
        }
        i = q + 1;
    }
    None
}

fn peek_message_role(b: &[u8], open_brace: usize) -> Option<String> {
    if b.get(open_brace) != Some(&b'{') {
        return None;
    }
    let mut i = skip_ws(b, open_brace + 1);
    for _ in 0..4 {
        let (key, next) = scan_json_str(b, i)?;
        i = skip_ws(b, next);
        if b.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(b, i + 1);
        if key == "role" {
            let (role, _) = scan_json_str(b, i)?;
            return Some(role);
        }
        if b.get(i) == Some(&b'"') {
            let (_, after) = scan_json_str(b, i)?;
            i = skip_ws(b, after);
        } else {
            return None;
        }
        if b.get(i) != Some(&b',') {
            return None;
        }
        i = skip_ws(b, i + 1);
    }
    None
}

fn try_decode_non_visible_fast(bytes: &[u8]) -> Option<Entry> {
    if bytes.len() <= 4096 {
        return None;
    }
    let mut trimmed = bytes;
    while trimmed.last().is_some_and(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let start = skip_ws(trimmed, 0);
    let body = trimmed.get(start..)?;
    if body.first() != Some(&b'{') || body.last() != Some(&b'}') {
        return None;
    }
    let mut i = skip_ws(body, 1);
    let mut kind: Option<String> = None;
    let mut id: Option<String> = None;
    let mut parent_id: Option<Option<String>> = None;
    let mut timestamp: Option<String> = None;
    let mut saw_timestamp = false;

    for _ in 0..8 {
        if i >= body.len() || body[i] == b'}' {
            break;
        }
        let (key, next) = scan_json_str(body, i)?;
        i = skip_ws(body, next);
        if body.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(body, i + 1);
        match key.as_str() {
            "type" => {
                let (val, next) = scan_json_str(body, i)?;
                if val == "session" {
                    return None;
                }
                kind = Some(val);
                i = next;
            }
            "id" => {
                let (val, next) = scan_json_str(body, i)?;
                if val.is_empty() {
                    return None;
                }
                id = Some(val);
                i = next;
            }
            "parentId" => {
                if body.get(i) == Some(&b'"') {
                    let (val, next) = scan_json_str(body, i)?;
                    if val.is_empty() {
                        return None;
                    }
                    parent_id = Some(Some(val));
                    i = next;
                } else if body[i..].starts_with(b"null") {
                    parent_id = Some(None);
                    i += 4;
                } else {
                    return None;
                }
            }
            "timestamp" => {
                saw_timestamp = true;
                if body.get(i) == Some(&b'"') {
                    let (val, next) = scan_json_str(body, i)?;
                    timestamp = Some(val);
                    i = next;
                } else {
                    return None;
                }
            }
            "message" => {
                let k = kind.as_deref()?;
                let entry_id = id?;
                let entry_parent = parent_id?;
                if k != "message" {
                    return Some(Entry {
                        id: entry_id,
                        parent_id: entry_parent,
                        timestamp,
                    });
                }
                let role = peek_message_role(body, i)?;
                if role != "user" && role != "assistant" {
                    return Some(Entry {
                        id: entry_id,
                        parent_id: entry_parent,
                        timestamp,
                    });
                }
                return None;
            }
            _ => {
                if let (Some(k), Some(entry_id), Some(entry_parent)) =
                    (kind.as_deref(), id.as_ref(), parent_id.as_ref())
                    && k != "message"
                    && saw_timestamp
                {
                    return Some(Entry {
                        id: entry_id.clone(),
                        parent_id: entry_parent.clone(),
                        timestamp,
                    });
                }
                if body.get(i) == Some(&b'"') {
                    let (_, after) = scan_json_str(body, i)?;
                    i = after;
                } else {
                    return None;
                }
            }
        }
        i = skip_ws(body, i);
        match body.get(i) {
            Some(b',') => i = skip_ws(body, i + 1),
            Some(b'}') => break,
            _ => return None,
        }
    }
    None
}

fn decode_entry(bytes: &[u8]) -> Result<(Entry, Option<Visible>)> {
    if let Some(entry) = try_decode_non_visible_fast(bytes) {
        return Ok((entry, None));
    }
    let wire: WireEntry<'_> = serde_json::from_slice(bytes)?;
    if wire.id.is_empty() || wire.parent_id.as_deref() == Some("") || wire.kind == "session" {
        return Err("Invalid Pi session tree entry".into());
    }
    let entry = Entry {
        id: wire.id,
        parent_id: wire.parent_id,
        timestamp: wire
            .timestamp
            .and_then(|raw| serde_json::from_str(raw.get()).ok()),
    };
    if wire.kind != "message" {
        return Ok((entry, None));
    }
    let message: Message<'_> =
        serde_json::from_str(wire.message.ok_or("Missing Pi message")?.get())?;
    let role = match message.role.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        _ => return Ok((entry, None)),
    };
    let content = message.content.ok_or("Missing Pi message content")?.get();
    let blocks = if content.starts_with('"') {
        vec![VisibleBlock {
            index: 0,
            text: serde_json::from_str(content)?,
            tool_terms: None,
        }]
    } else {
        let wire: Vec<Block<'_>> = serde_json::from_str(content)?;
        let mut visible = Vec::new();
        for (index, block) in wire.into_iter().enumerate() {
            if block.kind == "text" {
                let text = block.text.ok_or("Missing Pi text block")?;
                visible.push(VisibleBlock {
                    index,
                    text: serde_json::from_str(text.get())?,
                    tool_terms: None,
                });
            } else if block.kind == "toolCall"
                && role == Role::Assistant
                && let Some(tool_block) = decode_tool_call_block(index, block)
            {
                visible.push(tool_block);
            }
        }
        visible
    };
    Ok((entry, Some(Visible { role, blocks })))
}

fn clamp_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((idx, _)) => trimmed[..idx].to_owned(),
        None => trimmed.to_owned(),
    }
}

fn collapse_single_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    clamp_chars(&collapsed, max_chars)
}

fn parse_quoted_str(after: &str, max_len: usize) -> Option<String> {
    let quote = after.chars().next().filter(|&c| matches!(c, '"' | '\'' | '`'))?;
    let mut buf = String::new();
    let mut esc = false;
    for ch in after[quote.len_utf8()..].chars() {
        if esc {
            buf.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == quote {
            return (!buf.is_empty()).then_some(buf);
        } else if buf.len() < max_len {
            buf.push(ch);
        }
    }
    None
}

fn extract_codemode_group_summaries(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = "toolSummary(";
    let mut rest = code;
    while let Some(pos) = rest.find(needle) {
        rest = &rest[pos + needle.len()..];
        let Some(raw) = parse_quoted_str(rest.trim_start(), 240) else {
            continue;
        };
        let label = collapse_single_line(&raw, 160);
        if !label.is_empty() && !out.contains(&label) {
            out.push(label);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

fn denoise_shell_command(cmd: &str) -> String {
    let before_heredoc = match cmd.find("<<") {
        Some(pos) => &cmd[..pos],
        None => cmd,
    };
    let mut s = before_heredoc.trim();
    if let Some(rest) = s.strip_prefix("cd ") {
        if let Some(pos) = rest.find("&&") {
            s = rest[pos + 2..].trim();
        } else if let Some(pos) = rest.find(';') {
            s = rest[pos + 1..].trim();
        }
    }
    let mut kept = Vec::new();
    for tok in s.split_whitespace() {
        if matches!(
            tok,
            "2>&1" | "1>&2" | ">/dev/null" | "2>/dev/null" | "&>/dev/null" | "1>/dev/null"
        ) {
            continue;
        }
        if matches!(tok, "head" | "tail") && kept.last() == Some(&"|") {
            kept.pop();
            break;
        }
        if tok.len() >= 48 && !tok.contains('/') && !tok.contains('.') {
            continue;
        }
        kept.push(tok);
    }
    clamp_chars(&kept.join(" "), 320)
}

fn find_next_codemode_call(rest: &str) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for prefix in ["await s.", "await tools.", "await api."] {
        if let Some(pos) = rest.find(prefix)
            && best.is_none_or(|(bpos, _)| pos < bpos)
        {
            best = Some((pos, prefix.len()));
        }
    }
    best
}

fn extract_js_string_after_key(slice: &str, key: &str) -> Option<String> {
    for pat in [format!("\"{key}\":"), format!("'{key}':"), format!("{key}:")] {
        let Some(pos) = slice.find(pat.as_str()) else {
            continue;
        };
        if pat.starts_with(key)
            && pos > 0
            && (slice.as_bytes()[pos - 1].is_ascii_alphanumeric() || slice.as_bytes()[pos - 1] == b'_')
        {
            continue;
        }
        if let Some(val) = parse_quoted_str(slice[pos + pat.len()..].trim_start(), 160) {
            return Some(val);
        }
    }
    None
}

fn distill_codemode_code(code: &str) -> String {
    const KEYS: [&str; 7] = ["command", "cmd", "path", "file_path", "pattern", "query", "target"];
    let mut parts = Vec::new();
    let mut rest = code;
    while let Some((pos, plen)) = find_next_codemode_call(rest) {
        rest = &rest[pos + plen..];
        let name_end = rest.find('(').unwrap_or(0);
        if name_end == 0 || name_end > 40 {
            continue;
        }
        let tool = rest[..name_end].trim();
        rest = &rest[name_end + 1..];
        let call_slice = match rest.find("});") {
            Some(end) => {
                let slice = &rest[..end + 1];
                rest = &rest[end + 3..];
                slice
            }
            None => &rest[..rest.floor_char_boundary(rest.len().min(300))],
        };
        let mut arg_val = String::new();
        for key in KEYS {
            if let Some(raw) = extract_js_string_after_key(call_slice, key) {
                arg_val = if matches!(tool, "bash" | "execute_bash") {
                    denoise_shell_command(&raw)
                } else {
                    collapse_single_line(&raw, 120)
                };
                break;
            }
        }
        let item = if arg_val.is_empty() {
            tool.to_owned()
        } else {
            format!("{tool}: {arg_val}")
        };
        if !parts.contains(&item) {
            parts.push(item);
            if parts.len() >= 12 {
                break;
            }
        }
    }
    clamp_chars(&parts.join("; "), 420)
}

fn decode_tool_call_block(index: usize, block: Block<'_>) -> Option<VisibleBlock> {
    let raw_name = block.name.as_deref()?.trim();
    if raw_name.is_empty() {
        return None;
    }
    let args_raw = block.arguments?.get();
    let args: serde_json::Value = serde_json::from_str(args_raw).ok()?;
    let obj = args.as_object()?;
    let lower = raw_name.to_ascii_lowercase();
    let is_shell = matches!(lower.as_str(), "bash" | "exec_command" | "exec-command" | "powershell");
    let is_codemode = lower == "codemode";

    let mut summary_parts = Vec::new();
    if let Some(ts) = obj.get("toolSummary").and_then(|v| v.as_str()) {
        let clean = collapse_single_line(ts, 200);
        if !clean.is_empty() {
            summary_parts.push(clean);
        }
    }
    let command_raw = if is_shell {
        obj.get("command")
            .or_else(|| obj.get("cmd"))
            .and_then(|v| v.as_str())
    } else if is_codemode {
        obj.get("code").and_then(|v| v.as_str())
    } else {
        None
    };
    if is_codemode
        && let Some(code) = command_raw
    {
        for group_label in extract_codemode_group_summaries(code) {
            if !summary_parts.contains(&group_label) {
                summary_parts.push(group_label);
            }
        }
    }

    let summary_text = summary_parts.join("; ");
    let command_text = if let Some(cmd) = command_raw {
        if is_codemode {
            let distilled = distill_codemode_code(cmd);
            if distilled.is_empty() {
                clamp_chars(cmd, 320)
            } else {
                distilled
            }
        } else {
            denoise_shell_command(cmd)
        }
    } else if !summary_text.is_empty() {
        let fallback_keys = ["command", "cmd", "path", "file_path", "pattern", "query", "url", "action", "target"];
        fallback_keys
            .iter()
            .filter_map(|key| obj.get(*key).and_then(|v| v.as_str()))
            .map(|val| collapse_single_line(val, 200))
            .find(|val| !val.is_empty())
            .unwrap_or_default()
    } else {
        String::new()
    };

    if summary_text.is_empty() && command_text.is_empty() {
        return None;
    }
    let display = if summary_text.is_empty() {
        clamp_chars(&format!("[{raw_name}] {command_text}"), MAX_FRAGMENT_CHARS)
    } else if command_text.is_empty() {
        clamp_chars(&format!("[{raw_name}] {summary_text}"), MAX_FRAGMENT_CHARS)
    } else {
        clamp_chars(&format!("[{raw_name}] {summary_text}\n{command_text}"), MAX_FRAGMENT_CHARS)
    };
    Some(VisibleBlock {
        index,
        text: display,
        tool_terms: Some((summary_text, command_text)),
    })
}

fn visit_paragraphs(text: &str, mut emit: impl FnMut(Range<usize>) -> Result<()>) -> Result<()> {
    let mut paragraph_start = 0;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        if line.trim().is_empty() {
            visit_paragraph(text, paragraph_start..line_start, &mut emit)?;
            paragraph_start = line_start + line.len();
        }
        line_start += line.len();
    }
    visit_paragraph(text, paragraph_start..text.len(), &mut emit)
}

fn visit_paragraph(
    text: &str,
    range: Range<usize>,
    emit: &mut impl FnMut(Range<usize>) -> Result<()>,
) -> Result<()> {
    let mut rest = text[range.clone()].trim_end_matches(['\r', '\n']);
    let mut start = range.start;
    while !rest.is_empty() {
        let n = rest
            .char_indices()
            .nth(MAX_FRAGMENT_CHARS)
            .map_or(rest.len(), |(i, _)| i);
        emit(start..start + n)?;
        start += n;
        rest = &rest[n..];
    }
    Ok(())
}
