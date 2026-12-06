use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

use crate::condense_index::{Kind, Location, Node, parse_header_fast};

const IDX_MAGIC: [u8; 4] = *b"MTSX";
const IDX_VERSION: u16 = 1;
const IDX_HEADER_SIZE: usize = 320;
const IDX_RECORD_STRIDE: usize = 64;
const IDX_INTERN_SLOT_SIZE: usize = 8;
const BOUNDARY_SAMPLE_BYTES: usize = 4096;
const MAX_IDX_BYTES: u64 = 512 * 1024 * 1024;
const NO_IDX: u32 = u32::MAX;

const ETYPE_MESSAGE: u8 = 1;
const ETYPE_CUSTOM: u8 = 7;
const ETYPE_CUSTOM_MESSAGE: u8 = 8;

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub(crate) struct MtsxSeed {
    pub(crate) offset: u64,
    pub(crate) end_marker: Vec<u8>,
}

#[inline]
fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc = CRC32_TABLE[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

#[inline]
fn crc32(bytes: &[u8]) -> u32 {
    !crc32_update(!0u32, bytes)
}

#[inline]
fn header_crc32(hdr: &[u8]) -> u32 {
    let c = crc32_update(!0u32, &hdr[0..44]);
    !crc32_update(c, &hdr[48..IDX_HEADER_SIZE])
}

#[inline]
fn get_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn get_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn get_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

fn resolve_agent_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USERPROFILE").ok().filter(|s| !s.is_empty()))?;
    Some(PathBuf::from(home).join(".pi").join("agent"))
}

fn canonical_key_for_platform(raw: &str, is_windows: bool) -> String {
    if !is_windows {
        return raw.to_owned();
    }
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    stripped.replace('/', r"\").to_lowercase()
}

pub(crate) fn cache_path_for_session(agent_dir: &Path, jsonl_path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(jsonl_path).unwrap_or_else(|_| {
        if jsonl_path.is_absolute() {
            jsonl_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(jsonl_path))
                .unwrap_or_else(|_| jsonl_path.to_path_buf())
        }
    });
    let key = canonical_key_for_platform(&resolved.to_string_lossy(), cfg!(windows));
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    agent_dir
        .join("cache")
        .join("session-index")
        .join(format!("{hex}.v1.idx"))
}

fn read_exact_at(file: &mut File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

fn section_slice(data: &[u8], offset: u64, bytes: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let len = usize::try_from(bytes).ok()?;
    let end = start.checked_add(len)?;
    data.get(start..end)
}

fn kind_for_record(entry_type: u8, intern_id: u16, interns: &[&str]) -> Option<Kind> {
    match entry_type {
        ETYPE_MESSAGE => Some(Kind::Message),
        ETYPE_CUSTOM => {
            if intern_id == 0 {
                return None;
            }
            let custom = *interns.get(intern_id as usize)?;
            Some(match custom {
                "context-prune-index" => Kind::Index,
                "context-prune-chain" => Kind::Chain,
                "context-prune-dedup-alias" => Kind::LegacyAlias,
                _ => Kind::Other,
            })
        }
        ETYPE_CUSTOM_MESSAGE => {
            if intern_id == 0 {
                return None;
            }
            let custom = *interns.get(intern_id as usize)?;
            Some(if custom == "context-prune-summary" {
                Kind::Summary
            } else {
                Kind::Other
            })
        }
        _ => Some(Kind::Other),
    }
}

fn resolve_orphan_parent(file: &mut File, offset: u64, line_len: usize) -> Option<Option<String>> {
    let probe_len = line_len.min(4096);
    let mut buf = vec![0u8; probe_len];
    read_exact_at(file, &mut buf, offset).ok()?;
    if let Some(header) = parse_header_fast(&buf, probe_len < line_len) {
        return Some(header.parent_id);
    }
    let mut full = vec![0u8; line_len];
    read_exact_at(file, &mut full, offset).ok()?;
    let header = crate::condense_index::parse_header(&full).ok()?;
    Some(header.parent_id)
}

pub(crate) fn try_seed_journal(
    jsonl_path: &Path,
    jsonl_file: &mut File,
    jsonl_len: u64,
    nodes: &mut FxHashMap<String, Node>,
) -> Option<MtsxSeed> {
    let agent_dir = resolve_agent_dir()?;
    let idx_path = cache_path_for_session(&agent_dir, jsonl_path);
    try_seed_journal_from_idx(&idx_path, jsonl_file, jsonl_len, nodes)
}

pub(crate) fn try_seed_journal_from_idx(
    idx_path: &Path,
    jsonl_file: &mut File,
    jsonl_len: u64,
    nodes: &mut FxHashMap<String, Node>,
) -> Option<MtsxSeed> {
    let meta = std::fs::metadata(idx_path).ok()?;
    if meta.len() < IDX_HEADER_SIZE as u64 || meta.len() > MAX_IDX_BYTES {
        return None;
    }
    let data = std::fs::read(idx_path).ok()?;
    if data.len() < IDX_HEADER_SIZE {
        return None;
    }
    if data[0..4] != IDX_MAGIC
        || get_u16(&data, 4) != IDX_VERSION
        || get_u16(&data, 6) as usize != IDX_HEADER_SIZE
        || get_u16(&data, 8) as usize != IDX_RECORD_STRIDE
    {
        return None;
    }
    if header_crc32(&data) != get_u32(&data, 44) {
        return None;
    }

    let record_count = get_u32(&data, 12) as usize;
    let indexed_bytes = get_u64(&data, 16);
    let head_crc = get_u32(&data, 32);
    let mid_crc = get_u32(&data, 36);
    let tail_crc = get_u32(&data, 40);
    let records_offset = get_u64(&data, 48);
    let intern_count = get_u32(&data, 68) as usize;
    let intern_offset = get_u64(&data, 72);
    let string_pool_len = get_u32(&data, 92) as u64;
    let string_pool_offset = get_u64(&data, 96);

    if jsonl_len < indexed_bytes {
        return None;
    }

    let records_bytes = section_slice(
        &data,
        records_offset,
        (record_count as u64).checked_mul(IDX_RECORD_STRIDE as u64)?,
    )?;
    let intern_bytes = section_slice(
        &data,
        intern_offset,
        (intern_count as u64).checked_mul(IDX_INTERN_SLOT_SIZE as u64)?,
    )?;
    let string_pool = section_slice(&data, string_pool_offset, string_pool_len)?;

    let end_marker = if indexed_bytes == 0 {
        if head_crc != 0 || mid_crc != 0 || tail_crc != 0 {
            return None;
        }
        Vec::new()
    } else {
        let sample_len = (BOUNDARY_SAMPLE_BYTES as u64).min(indexed_bytes) as usize;
        let mut buf = vec![0u8; sample_len];
        read_exact_at(jsonl_file, &mut buf, 0).ok()?;
        if crc32(&buf) != head_crc {
            return None;
        }
        let mid_off = (indexed_bytes - sample_len as u64) / 2;
        read_exact_at(jsonl_file, &mut buf, mid_off).ok()?;
        if crc32(&buf) != mid_crc {
            return None;
        }
        let tail_off = indexed_bytes - sample_len as u64;
        read_exact_at(jsonl_file, &mut buf, tail_off).ok()?;
        if crc32(&buf) != tail_crc {
            return None;
        }
        if buf.last() != Some(&b'\n') {
            return None;
        }
        buf[buf.len().saturating_sub(128)..].to_vec()
    };

    let mut interns = Vec::with_capacity(intern_count);
    for slot in intern_bytes.chunks_exact(IDX_INTERN_SLOT_SIZE) {
        let off = get_u32(slot, 0) as usize;
        let len = get_u32(slot, 4) as usize;
        let slice = string_pool.get(off..off.checked_add(len)?)?;
        let text = std::str::from_utf8(slice).ok()?;
        interns.push(text);
    }

    let mut ids = Vec::with_capacity(record_count);
    for rec in records_bytes.chunks_exact(IDX_RECORD_STRIDE) {
        let id_off = get_u32(rec, 32) as usize;
        let id_len = get_u16(rec, 36) as usize;
        let slice = string_pool.get(id_off..id_off.checked_add(id_len)?)?;
        let id = std::str::from_utf8(slice).ok()?;
        if id.is_empty() {
            return None;
        }
        ids.push(id);
    }

    nodes.reserve(record_count);
    for (idx, rec) in records_bytes.chunks_exact(IDX_RECORD_STRIDE).enumerate() {
        let file_offset = get_u64(rec, 0);
        let line_len = get_u32(rec, 8) as usize;
        let parent_idx = get_u32(rec, 12);
        let entry_type = rec[40];
        let intern_id = get_u16(rec, 60);

        if line_len == 0 || file_offset.checked_add(line_len as u64)? > indexed_bytes {
            nodes.clear();
            return None;
        }
        let Some(kind) = kind_for_record(entry_type, intern_id, &interns) else {
            nodes.clear();
            return None;
        };
        let parent = if parent_idx == NO_IDX {
            let Some(parent) = resolve_orphan_parent(jsonl_file, file_offset, line_len) else {
                nodes.clear();
                return None;
            };
            parent
        } else {
            let Some(&parent_id) = ids.get(parent_idx as usize) else {
                nodes.clear();
                return None;
            };
            Some(parent_id.to_owned())
        };
        nodes.insert(
            ids[idx].to_owned(),
            Node {
                parent,
                kind,
                location: Location::File {
                    offset: file_offset,
                    bytes: line_len,
                },
            },
        );
    }

    Some(MtsxSeed {
        offset: indexed_bytes,
        end_marker,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn put_u16(b: &mut [u8], off: usize, v: u16) {
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn build_synthetic_idx(jsonl: &[u8], entries: &[(u64, u32, u32, u8, &str, Option<&str>)]) -> Vec<u8> {
        let mut pool = vec![0u8];
        let mut interns: Vec<(u32, u32)> = vec![(0, 0)];
        let mut records = Vec::new();
        for &(off, len, parent_idx, etype, id, custom) in entries {
            let id_off = pool.len() as u32;
            pool.extend_from_slice(id.as_bytes());
            let intern_id = if let Some(c) = custom {
                let c_off = pool.len() as u32;
                pool.extend_from_slice(c.as_bytes());
                let idx = interns.len() as u16;
                interns.push((c_off, c.len() as u32));
                idx
            } else {
                0
            };
            let mut rec = [0u8; IDX_RECORD_STRIDE];
            put_u64(&mut rec, 0, off);
            put_u32(&mut rec, 8, len);
            put_u32(&mut rec, 12, parent_idx);
            put_u32(&mut rec, 32, id_off);
            put_u16(&mut rec, 36, id.len() as u16);
            rec[40] = etype;
            put_u16(&mut rec, 60, intern_id);
            records.extend_from_slice(&rec);
        }
        let records_offset = IDX_HEADER_SIZE as u64;
        let intern_offset = records_offset + records.len() as u64;
        let mut intern_bytes = Vec::new();
        for &(off, len) in &interns {
            intern_bytes.extend_from_slice(&off.to_le_bytes());
            intern_bytes.extend_from_slice(&len.to_le_bytes());
        }
        let string_pool_offset = intern_offset + intern_bytes.len() as u64;
        let sample_len = BOUNDARY_SAMPLE_BYTES.min(jsonl.len());
        let head_crc = crc32(&jsonl[..sample_len]);
        let mid_off = (jsonl.len() - sample_len) / 2;
        let mid_crc = crc32(&jsonl[mid_off..mid_off + sample_len]);
        let tail_off = jsonl.len() - sample_len;
        let tail_crc = crc32(&jsonl[tail_off..]);

        let mut hdr = [0u8; IDX_HEADER_SIZE];
        hdr[0..4].copy_from_slice(&IDX_MAGIC);
        put_u16(&mut hdr, 4, IDX_VERSION);
        put_u16(&mut hdr, 6, IDX_HEADER_SIZE as u16);
        put_u16(&mut hdr, 8, IDX_RECORD_STRIDE as u16);
        put_u32(&mut hdr, 12, entries.len() as u32);
        put_u64(&mut hdr, 16, jsonl.len() as u64);
        put_u32(&mut hdr, 32, head_crc);
        put_u32(&mut hdr, 36, mid_crc);
        put_u32(&mut hdr, 40, tail_crc);
        put_u64(&mut hdr, 48, records_offset);
        put_u32(&mut hdr, 68, interns.len() as u32);
        put_u64(&mut hdr, 72, intern_offset);
        put_u32(&mut hdr, 92, pool.len() as u32);
        put_u64(&mut hdr, 96, string_pool_offset);
        let hcrc = header_crc32(&hdr);
        put_u32(&mut hdr, 44, hcrc);

        let mut out = Vec::new();
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&records);
        out.extend_from_slice(&intern_bytes);
        out.extend_from_slice(&pool);
        out
    }

    #[test]
    fn crc32_matches_ieee_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn canonical_key_matches_platform_rules() {
        assert_eq!(
            canonical_key_for_platform("/tmp/a/B.jsonl", false),
            "/tmp/a/B.jsonl"
        );
        assert_eq!(
            canonical_key_for_platform(r"\\?\D:\Temp/Session.jsonl", true),
            r"d:\temp\session.jsonl"
        );
        assert_eq!(
            canonical_key_for_platform(r"\\?\UNC\Host\Share/Dir/A.jsonl", true),
            r"\\host\share\dir\a.jsonl"
        );
    }

    #[test]
    fn seeds_nodes_from_valid_mtsx_and_rejects_corrupt_boundary() {
        let dir = std::env::temp_dir().join(format!("metis-condense-mtsx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jsonl_path = dir.join("sess.jsonl");
        let idx_path = dir.join("sess.v1.idx");

        let l0 = r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"hi"}}"#;
        let l1 = r#"{"type":"custom","id":"c1","parentId":"m1","customType":"context-prune-index","data":{"toolCalls":[]}}"#;
        let l2 = r#"{"type":"custom_message","id":"s1","parentId":"c1","customType":"context-prune-summary","content":"sum"}"#;
        let mut raw = Vec::new();
        let o0 = raw.len() as u64;
        writeln!(&mut raw, "{l0}").unwrap();
        let o1 = raw.len() as u64;
        writeln!(&mut raw, "{l1}").unwrap();
        let o2 = raw.len() as u64;
        writeln!(&mut raw, "{l2}").unwrap();
        std::fs::write(&jsonl_path, &raw).unwrap();

        let idx = build_synthetic_idx(
            &raw,
            &[
                (o0, l0.len() as u32, NO_IDX, ETYPE_MESSAGE, "m1", None),
                (o1, l1.len() as u32, 0, ETYPE_CUSTOM, "c1", Some("context-prune-index")),
                (o2, l2.len() as u32, 1, ETYPE_CUSTOM_MESSAGE, "s1", Some("context-prune-summary")),
            ],
        );
        std::fs::write(&idx_path, &idx).unwrap();

        let mut f = File::open(&jsonl_path).unwrap();
        let mut nodes = FxHashMap::default();
        let seed = try_seed_journal_from_idx(&idx_path, &mut f, raw.len() as u64, &mut nodes).unwrap();
        assert_eq!(seed.offset, raw.len() as u64);
        assert_eq!(nodes.len(), 3);
        assert!(nodes["m1"].parent.is_none());
        assert!(nodes["m1"].kind == Kind::Message);
        assert_eq!(nodes["c1"].parent.as_deref(), Some("m1"));
        assert!(nodes["c1"].kind == Kind::Index);
        assert_eq!(nodes["s1"].parent.as_deref(), Some("c1"));
        assert!(nodes["s1"].kind == Kind::Summary);

        let mut corrupted = raw.clone();
        corrupted[5] = b'X';
        std::fs::write(&jsonl_path, &corrupted).unwrap();
        let mut f2 = File::open(&jsonl_path).unwrap();
        let mut nodes2 = FxHashMap::default();
        assert!(try_seed_journal_from_idx(&idx_path, &mut f2, corrupted.len() as u64, &mut nodes2).is_none());
        assert!(nodes2.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_header_parser_handles_large_payload_and_rejects_torn_lines() {
        let huge = "x".repeat(8192);
        let line = format!(
            r#"{{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:00Z","message":{{"content":"{huge}"}}}}"#
        );
        let parsed = parse_header_fast(line.as_bytes(), false).unwrap();
        assert_eq!(parsed.ty, "message");
        assert_eq!(parsed.id.as_deref(), Some("a1"));
        assert_eq!(parsed.parent_id.as_deref(), Some("u1"));

        let torn = format!(r#"{{"type":"message","id":"a1","parentId":"u1","message":{{"content":"{huge}"#);
        assert!(parse_header_fast(torn.as_bytes(), false).is_none());
    }
}
