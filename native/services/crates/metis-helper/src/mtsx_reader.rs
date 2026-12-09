use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use metis_session_idx::builder::compute_boundary_crcs;
use metis_session_idx::format::{
    ETYPE_CUSTOM, ETYPE_CUSTOM_MESSAGE, ETYPE_MESSAGE, IDX_HEADER_SIZE, IDX_INTERN_SLOT_SIZE,
    IDX_MAGIC, IDX_RECORD_STRIDE, IDX_VERSION, IdxHeader, InternSlot, NO_IDX, Record64,
    cache_path_for_session, compute_header_crc32,
};
use rustc_hash::FxHashMap;

use crate::condense_index::{Kind, Location, Node, parse_header_fast};

const MAX_IDX_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) struct MtsxSeed {
    pub(crate) offset: u64,
    pub(crate) end_marker: Vec<u8>,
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
    let agent_dir = metis_sys::resolve_agent_dir()?;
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
    let hdr_bytes: &[u8; IDX_HEADER_SIZE] = data.get(..IDX_HEADER_SIZE)?.try_into().ok()?;
    let hdr = IdxHeader::decode(hdr_bytes);
    if hdr.magic != IDX_MAGIC
        || hdr.version != IDX_VERSION
        || hdr.header_size as usize != IDX_HEADER_SIZE
        || hdr.record_stride as usize != IDX_RECORD_STRIDE
        || compute_header_crc32(hdr_bytes) != hdr.header_crc32
    {
        return None;
    }
    if jsonl_len < hdr.indexed_bytes {
        return None;
    }

    let record_count = hdr.record_count as usize;
    let intern_count = hdr.intern_count as usize;
    let records_bytes = section_slice(
        &data,
        hdr.records_offset,
        (record_count as u64).checked_mul(IDX_RECORD_STRIDE as u64)?,
    )?;
    let intern_bytes = section_slice(
        &data,
        hdr.intern_offset,
        (intern_count as u64).checked_mul(IDX_INTERN_SLOT_SIZE as u64)?,
    )?;
    let string_pool = section_slice(&data, hdr.string_pool_offset, hdr.string_pool_len as u64)?;

    let (head_crc, mid_crc, tail_crc) = compute_boundary_crcs(jsonl_file, hdr.indexed_bytes).ok()?;
    if head_crc != hdr.head_crc32 || mid_crc != hdr.mid_crc32 || tail_crc != hdr.tail_crc32 {
        return None;
    }
    let end_marker = if hdr.indexed_bytes == 0 {
        Vec::new()
    } else {
        let tail_len = (128u64).min(hdr.indexed_bytes) as usize;
        let mut tail = vec![0u8; tail_len];
        read_exact_at(jsonl_file, &mut tail, hdr.indexed_bytes - tail_len as u64).ok()?;
        if tail.last() != Some(&b'\n') {
            return None;
        }
        tail
    };

    let mut interns = Vec::with_capacity(intern_count);
    for slot_bytes in intern_bytes.chunks_exact(IDX_INTERN_SLOT_SIZE) {
        let slot = InternSlot::decode(slot_bytes.try_into().ok()?);
        let off = slot.str_off as usize;
        let len = slot.str_len as usize;
        let slice = string_pool.get(off..off.checked_add(len)?)?;
        interns.push(std::str::from_utf8(slice).ok()?);
    }

    let mut records = Vec::with_capacity(record_count);
    let mut ids = Vec::with_capacity(record_count);
    for rec_bytes in records_bytes.chunks_exact(IDX_RECORD_STRIDE) {
        let rec = Record64::decode(rec_bytes.try_into().ok()?);
        let off = rec.id_off as usize;
        let len = rec.id_len as usize;
        let id = std::str::from_utf8(string_pool.get(off..off.checked_add(len)?)?).ok()?;
        if id.is_empty() {
            return None;
        }
        records.push(rec);
        ids.push(id);
    }

    nodes.reserve(record_count);
    for (idx, rec) in records.iter().enumerate() {
        let line_len = rec.line_len as usize;
        if line_len == 0 || rec.file_offset.checked_add(rec.line_len as u64)? > hdr.indexed_bytes {
            nodes.clear();
            return None;
        }
        let Some(kind) = kind_for_record(rec.entry_type, rec.intern_id, &interns) else {
            nodes.clear();
            return None;
        };
        let parent = if rec.parent_idx == NO_IDX {
            let Some(parent) = resolve_orphan_parent(jsonl_file, rec.file_offset, line_len) else {
                nodes.clear();
                return None;
            };
            parent
        } else {
            let Some(&parent_id) = ids.get(rec.parent_idx as usize) else {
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
                    offset: rec.file_offset,
                    bytes: line_len,
                },
            },
        );
    }

    Some(MtsxSeed {
        offset: hdr.indexed_bytes,
        end_marker,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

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
        writeln!(&mut raw, "{l0}").unwrap();
        writeln!(&mut raw, "{l1}").unwrap();
        writeln!(&mut raw, "{l2}").unwrap();
        std::fs::write(&jsonl_path, &raw).unwrap();

        let (idx, _) = metis_session_idx::build_index_bytes(&jsonl_path, 1).unwrap();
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
