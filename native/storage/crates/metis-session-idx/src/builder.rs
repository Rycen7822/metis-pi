use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, UNIX_EPOCH};

use serde::Serialize;

use crate::format::{
    BOUNDARY_SAMPLE_BYTES, ETYPE_BRANCH_SUMMARY, ETYPE_COMPACTION, ETYPE_CONTEXT_EDIT, ETYPE_LABEL,
    ETYPE_MESSAGE, ETYPE_MODEL_CHANGE, ETYPE_SESSION_INFO, ETYPE_THINKING_LEVEL_CHANGE, ETYPE_USAGE,
    HFLAG_HAS_COMPACTION, HFLAG_HAS_LABELS, HFLAG_HAS_SESSION_NAME, HFLAG_HAS_SIDE_BRANCHES,
    HFLAG_HAS_SPARSE_SPECIAL, HFLAG_HAS_THINKING_ENTRY, HashSlot, IDX_FORMAT_MINOR_V1_1,
    IDX_HASH_SLOT_SIZE, IDX_HEADER_SIZE, IDX_INTERN_SLOT_SIZE, IDX_LABEL_SLOT_SIZE, IDX_MAGIC,
    IDX_RECORD_STRIDE, IDX_SPARSE_SLOT_SIZE, IDX_VERSION, IdxHeader, InternSlot, LabelSlot, NO_IDX,
    RFLAG_BRANCH_POINT, RFLAG_HAS_LABEL, RFLAG_ON_ACTIVE_BRANCH, RFLAG_OVERSIZED,
    RFLAG_THINKING_MASK, RFLAG_THINKING_SHIFT, ROLE_ASSISTANT, ROLE_TOOL_RESULT, ROLE_USER,
    Record64, SFLAG_ON_ACTIVE_BRANCH, SparseSlot, THINK_OFF, compute_header_crc32, fnv1a_fmix32,
    special_kind_for_record,
};
use crate::io_ext::{read_at, read_exact_at};
use crate::scanner::{ScannedEntry, ScannedUsage, find_next_newline, scan_byte_range, scan_jsonl_line};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_le_bytes(chunk.try_into().unwrap());
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &b in chunks.remainder() {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }
}

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

#[derive(Debug, Clone, Serialize)]
pub struct BuildStats {
    pub jsonl_bytes: u64,
    pub idx_bytes: u64,
    pub record_count: u32,
    pub hot_tail_start_idx: u32,
    pub hot_tail_count: u32,
    pub compaction_count: u32,
    pub branch_point_count: u32,
    pub oversized_count: u32,
    pub label_count: u32,
    pub sparse_special_count: u32,
    pub intern_count: u32,
    pub hash_cap: u32,
    pub string_pool_len: u32,
    pub active_branch_len: u32,
    pub threads: usize,
    pub scan_ms: f64,
    pub link_ms: f64,
    pub write_ms: f64,
    pub total_ms: f64,
}

pub fn compute_boundary_crcs(file: &File, indexed_bytes: u64) -> io::Result<(u32, u32, u32)> {
    if indexed_bytes == 0 {
        return Ok((0, 0, 0));
    }
    let sample_len = (BOUNDARY_SAMPLE_BYTES as u64).min(indexed_bytes) as usize;
    let mut buf = vec![0u8; sample_len];

    read_exact_at(file, &mut buf, 0)?;
    let head = crc32fast::hash(&buf);

    let mid_off = (indexed_bytes - sample_len as u64) / 2;
    read_exact_at(file, &mut buf, mid_off)?;
    let mid = crc32fast::hash(&buf);

    let tail_off = indexed_bytes - sample_len as u64;
    read_exact_at(file, &mut buf, tail_off)?;
    let tail = crc32fast::hash(&buf);

    Ok((head, mid, tail))
}

fn align_up(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

fn write_pad<W: Write>(w: &mut W, cur: &mut u64, target: u64) -> io::Result<()> {
    if target > *cur {
        let zeros = [0u8; 64];
        let mut rem = (target - *cur) as usize;
        while rem > 0 {
            let n = rem.min(zeros.len());
            w.write_all(&zeros[..n])?;
            rem -= n;
        }
        *cur = target;
    }
    Ok(())
}

pub fn build_index(jsonl_path: &Path, idx_path: &Path, threads: usize) -> io::Result<BuildStats> {
    if let Some(parent) = idx_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = idx_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("session.v1.idx");
    let tmp_path = idx_path.with_file_name(format!("{file_name}.tmp-{}-{seq}", std::process::id()));
    let res = (|| -> io::Result<BuildStats> {
        let out_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(2 * 1024 * 1024, out_file);
        let stats = write_index_to_writer(jsonl_path, threads, &mut writer)?;
        writer.flush()?;
        drop(writer);
        fs::rename(&tmp_path, idx_path)?;
        Ok(stats)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

pub fn build_index_bytes(jsonl_path: &Path, threads: usize) -> io::Result<(Vec<u8>, BuildStats)> {
    let mut out = Vec::new();
    let stats = write_index_to_writer(jsonl_path, threads, &mut out)?;
    Ok((out, stats))
}

fn snap_complete_jsonl_end(file: &File, file_size: u64) -> io::Result<u64> {
    if file_size == 0 {
        return Ok(0);
    }
    let mut last = [0u8; 1];
    read_exact_at(file, &mut last, file_size - 1)?;
    if last[0] == b'\n' {
        return Ok(file_size);
    }
    const CHUNK: u64 = 64 * 1024;
    let mut end = file_size;
    let mut buf = vec![0u8; CHUNK as usize];
    let mut last_nl_end = 0u64;
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        let len = (end - start) as usize;
        let n = read_at(file, &mut buf[..len], start)?;
        if n == 0 {
            break;
        }
        if let Some(pos) = buf[..n].iter().rposition(|&b| b == b'\n') {
            last_nl_end = start + pos as u64 + 1;
            break;
        }
        end = start;
    }
    let tail_len = file_size - last_nl_end;
    if tail_len > 0 && tail_len <= 1024 * 1024 {
        let mut tail = vec![0u8; tail_len as usize];
        read_exact_at(file, &mut tail, last_nl_end)?;
        if tail.last() == Some(&b'\r') {
            tail.pop();
        }
        if scan_jsonl_line(&tail, last_nl_end).is_some() && file.metadata()?.len() == file_size {
            return Ok(file_size);
        }
    }
    Ok(last_nl_end)
}

fn write_index_to_writer<W: Write>(
    jsonl_path: &Path,
    threads: usize,
    writer: &mut W,
) -> io::Result<BuildStats> {
    let t_total = Instant::now();
    let file = File::open(jsonl_path)?;
    let meta = file.metadata()?;
    let raw_size = meta.len();
    let file_size = snap_complete_jsonl_end(&file, raw_size)?;
    let before_crcs = compute_boundary_crcs(&file, file_size)?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let effective_threads = if file_size < 16 * 1024 * 1024 {
        1
    } else {
        threads.clamp(1, 32)
    };

    let t_scan = Instant::now();
    let scanned_chunks: Vec<Vec<ScannedEntry>> = if effective_threads == 1 {
        let mut entries = Vec::with_capacity((file_size / 4096) as usize);
        scan_byte_range(&file, 0, file_size, |e| entries.push(e))?;
        vec![entries]
    } else {
        let mut boundaries = Vec::with_capacity(effective_threads + 1);
        boundaries.push(0u64);
        for t in 1..effective_threads {
            let approx = (file_size * t as u64) / effective_threads as u64;
            let aligned = find_next_newline(&file, approx, file_size)?;
            if aligned > *boundaries.last().unwrap() && aligned < file_size {
                boundaries.push(aligned);
            }
        }
        boundaries.push(file_size);

        let mut results: Vec<io::Result<Vec<ScannedEntry>>> = Vec::new();
        let file_ref = &file;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(boundaries.len() - 1);
            for w in boundaries.windows(2) {
                let (s, e) = (w[0], w[1]);
                handles.push(scope.spawn(move || {
                    let mut local = Vec::with_capacity(((e - s) / 4096) as usize);
                    #[cfg(unix)]
                    {
                        scan_byte_range(file_ref, s, e, |entry| local.push(entry))?;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = file_ref;
                        let worker_file = File::open(jsonl_path)?;
                        scan_byte_range(&worker_file, s, e, |entry| local.push(entry))?;
                    }
                    Ok(local)
                }));
            }
            for h in handles {
                results.push(h.join().map_err(|_| io::Error::other("scanner worker panicked"))?);
            }
            Ok::<(), io::Error>(())
        })?;
        let mut out = Vec::with_capacity(results.len());
        for r in results {
            out.push(r?);
        }
        out
    };
    let scan_ms = t_scan.elapsed().as_secs_f64() * 1000.0;

    let t_link = Instant::now();
    let est_records: usize = scanned_chunks.iter().map(Vec::len).sum();
    let mut string_pool: Vec<u8> = Vec::with_capacity(est_records * 12 + 4096);
    string_pool.push(0);

    let mut intern_slots: Vec<InternSlot> = vec![InternSlot { str_off: 0, str_len: 0 }];
    let mut intern_map: FastHashMap<Vec<u8>, u16> = FastHashMap::default();

    let mut session_header_off = 0u32;
    let mut session_header_len = 0u32;

    let mut records: Vec<Record64> = Vec::with_capacity(est_records);
    let mut id_to_idx: FastHashMap<Vec<u8>, u32> =
        FastHashMap::with_capacity_and_hasher(est_records, Default::default());

    let mut parent_ids: Vec<Option<Vec<u8>>> = Vec::with_capacity(est_records);
    let mut aux_target_ids: Vec<Option<Vec<u8>>> = Vec::with_capacity(est_records);
    let mut entry_usages: Vec<ScannedUsage> = Vec::with_capacity(est_records);

    let mut last_session_name: Option<(u32, u32)> = None;
    let mut compaction_count = 0u32;
    let mut oversized_count = 0u32;

    for chunk in scanned_chunks {
        for item in chunk {
            if item.is_header {
                if session_header_len == 0
                    && let Some(raw) = item.raw_header
                {
                    session_header_off = string_pool.len() as u32;
                    session_header_len = raw.len() as u32;
                    string_pool.extend_from_slice(&raw);
                }
                continue;
            }
            let idx = records.len() as u32;
            let id_off = string_pool.len() as u32;
            let id_len = item.id.len().min(u16::MAX as usize) as u16;
            string_pool.extend_from_slice(&item.id[..id_len as usize]);
            id_to_idx.insert(item.id, idx);

            let intern_id = if let Some(key) = item.intern_key {
                if let Some(&existing) = intern_map.get(&key) {
                    existing
                } else if intern_slots.len() < u16::MAX as usize {
                    let off = string_pool.len() as u32;
                    let len = key.len() as u32;
                    string_pool.extend_from_slice(&key);
                    let id_num = intern_slots.len() as u16;
                    intern_slots.push(InternSlot { str_off: off, str_len: len });
                    intern_map.insert(key, id_num);
                    id_num
                } else {
                    0
                }
            } else {
                0
            };

            let mut aux0 = NO_IDX;
            let mut aux1 = 0u32;
            let mut aux2 = 0u32;
            let mut aux3 = 0u32;

            match item.entry_type {
                ETYPE_COMPACTION => {
                    compaction_count += 1;
                    aux1 = item.tokens_before;
                }
                ETYPE_LABEL => {
                    if let Some(txt) = item.text_aux
                        && !txt.is_empty()
                    {
                        aux1 = string_pool.len() as u32;
                        aux2 = txt.len() as u32;
                        string_pool.extend_from_slice(&txt);
                    }
                }
                ETYPE_SESSION_INFO => {
                    if let Some(txt) = item.text_aux {
                        let trimmed = std::str::from_utf8(&txt).map(str::trim).unwrap_or("");
                        if !trimmed.is_empty() {
                            aux1 = string_pool.len() as u32;
                            aux2 = trimmed.len() as u32;
                            string_pool.extend_from_slice(trimmed.as_bytes());
                            last_session_name = Some((aux1, aux2));
                        } else {
                            last_session_name = None;
                        }
                    } else {
                        last_session_name = None;
                    }
                }
                ETYPE_MESSAGE | ETYPE_USAGE => {
                    if item.usage.present {
                        aux0 = item.usage.input.min(u32::MAX as u64) as u32;
                        aux1 = item.usage.output.min(u32::MAX as u64) as u32;
                        aux2 = item.usage.cache_read.min(u32::MAX as u64) as u32;
                        aux3 = item.usage.cache_write.min(u32::MAX as u64) as u32;
                    }
                }
                _ => {}
            }

            if (item.flags & RFLAG_OVERSIZED) != 0 {
                oversized_count += 1;
            }

            records.push(Record64 {
                file_offset: item.file_offset,
                line_len: item.line_len,
                parent_idx: NO_IDX,
                first_child_idx: NO_IDX,
                next_sibling_idx: NO_IDX,
                timestamp_ms: item.timestamp_ms,
                id_off,
                id_len,
                child_count: 0,
                entry_type: item.entry_type,
                role: item.role,
                flags: item.flags,
                aux0,
                aux1,
                aux2,
                aux3,
                intern_id,
                tool_call_count: item.tool_call_count,
            });
            parent_ids.push(item.parent_id);
            aux_target_ids.push(item.aux_target_id);
            entry_usages.push(item.usage);
        }
    }

    let record_count = records.len() as u32;

    let mut last_child = vec![NO_IDX; records.len()];
    let mut root_first_idx = NO_IDX;
    let mut root_last_idx = NO_IDX;
    let mut branch_point_count = 0u32;
    let mut active_labels: FastHashMap<u32, (u32, u32, u32)> = FastHashMap::default();

    for i in 0..records.len() {
        let idx = i as u32;
        let pid = parent_ids[i]
            .as_ref()
            .and_then(|k| id_to_idx.get(k).copied())
            .filter(|&p| p != idx)
            .unwrap_or(NO_IDX);
        records[i].parent_idx = pid;
        if pid == NO_IDX {
            if root_first_idx == NO_IDX {
                root_first_idx = idx;
            } else {
                records[root_last_idx as usize].next_sibling_idx = idx;
            }
            root_last_idx = idx;
        } else {
            let p = pid as usize;
            if records[p].first_child_idx == NO_IDX {
                records[p].first_child_idx = idx;
            } else {
                let prev_last = last_child[p] as usize;
                records[prev_last].next_sibling_idx = idx;
            }
            last_child[p] = idx;
            records[p].child_count = records[p].child_count.saturating_add(1);
            if records[p].child_count == 2 {
                records[p].flags |= RFLAG_BRANCH_POINT;
                branch_point_count += 1;
            }
        }

        let et = records[i].entry_type;
        if matches!(et, ETYPE_COMPACTION | ETYPE_LABEL | ETYPE_CONTEXT_EDIT | ETYPE_BRANCH_SUMMARY)
            && let Some(ref tid) = aux_target_ids[i]
            && let Some(&target_idx) = id_to_idx.get(tid)
        {
            records[i].aux0 = target_idx;
            if et == ETYPE_LABEL {
                if records[i].aux2 > 0 {
                    active_labels.insert(target_idx, (idx, records[i].aux1, records[i].aux2));
                } else {
                    active_labels.remove(&target_idx);
                }
            }
        }
    }

    let mut label_slots: Vec<LabelSlot> = active_labels
        .into_iter()
        .map(|(target_idx, (label_entry_idx, label_str_off, label_str_len))| {
            records[target_idx as usize].flags |= RFLAG_HAS_LABEL;
            LabelSlot {
                target_idx,
                label_entry_idx,
                label_str_off,
                label_str_len,
            }
        })
        .collect();
    label_slots.sort_unstable_by_key(|s| s.target_idx);

    let leaf_idx = if record_count > 0 { record_count - 1 } else { NO_IDX };
    let mut active_branch: Vec<u32> = Vec::new();
    if leaf_idx != NO_IDX {
        let mut cur = leaf_idx;
        let mut steps = 0u32;
        while cur != NO_IDX && steps < record_count {
            active_branch.push(cur);
            records[cur as usize].flags |= RFLAG_ON_ACTIVE_BRANCH;
            cur = records[cur as usize].parent_idx;
            steps += 1;
        }
        active_branch.reverse();
    }
    let active_branch_len = active_branch.len() as u32;

    let mut latest_compaction_idx = NO_IDX;
    let mut active_model_intern_id = 0u16;
    let mut active_thinking_level = THINK_OFF;
    let mut has_thinking_entry = false;
    for &idx in &active_branch {
        let rec = &records[idx as usize];
        match rec.entry_type {
            ETYPE_COMPACTION => latest_compaction_idx = idx,
            ETYPE_THINKING_LEVEL_CHANGE => {
                has_thinking_entry = true;
                active_thinking_level = ((rec.flags & RFLAG_THINKING_MASK) >> RFLAG_THINKING_SHIFT) as u8;
            }
            ETYPE_MODEL_CHANGE => {
                if rec.intern_id != 0 {
                    active_model_intern_id = rec.intern_id;
                }
            }
            ETYPE_MESSAGE if rec.role == ROLE_ASSISTANT => {
                if rec.intern_id != 0 {
                    active_model_intern_id = rec.intern_id;
                }
            }
            _ => {}
        }
    }

    let hot_tail_start_idx = if latest_compaction_idx != NO_IDX {
        let first_kept = records[latest_compaction_idx as usize].aux0;
        if first_kept != NO_IDX && first_kept < record_count {
            first_kept.min(latest_compaction_idx)
        } else {
            latest_compaction_idx
        }
    } else {
        0
    };
    let hot_tail_count = record_count.saturating_sub(hot_tail_start_idx);

    let mut sparse_slots: Vec<SparseSlot> = Vec::new();
    let mut user_msg_count = 0u32;
    let mut assistant_msg_count = 0u32;
    let mut tool_result_count = 0u32;
    let mut total_msg_count = 0u32;
    let mut total_tool_calls = 0u32;
    let mut rollup_in = 0u64;
    let mut rollup_out = 0u64;
    let mut rollup_cr = 0u64;
    let mut rollup_cw = 0u64;
    let mut rollup_cost = 0.0f64;

    let mut pre_user = 0u32;
    let mut pre_asst = 0u32;
    let mut pre_tr = 0u32;
    let mut pre_total_msg = 0u32;
    let mut pre_tc = 0u32;
    let mut pre_in = 0u64;
    let mut pre_out = 0u64;
    let mut pre_cr = 0u64;
    let mut pre_cw = 0u64;
    let mut pre_cost = 0.0f64;
    let mut has_pre_tail_conversation = 0u8;

    for (i, rec) in records.iter().enumerate() {
        if let Some(special_kind) = special_kind_for_record(rec.entry_type, rec.role) {
            let slot_flags = if (rec.flags & RFLAG_ON_ACTIVE_BRANCH) != 0 {
                SFLAG_ON_ACTIVE_BRANCH
            } else {
                0
            };
            sparse_slots.push(SparseSlot {
                record_idx: i as u32,
                special_kind,
                slot_flags,
                intern_id: rec.intern_id,
            });
        }

        let is_pre = (i as u32) < hot_tail_start_idx;
        let u = &entry_usages[i];
        let has_u = u.present;

        let mut add_usage = |is_pre_entry: bool| {
            rollup_in += u.input;
            rollup_out += u.output;
            rollup_cr += u.cache_read;
            rollup_cw += u.cache_write;
            rollup_cost += u.cost_total;
            if is_pre_entry {
                pre_in += u.input;
                pre_out += u.output;
                pre_cr += u.cache_read;
                pre_cw += u.cache_write;
                pre_cost += u.cost_total;
            }
        };

        if matches!(rec.entry_type, ETYPE_USAGE | ETYPE_COMPACTION | ETYPE_BRANCH_SUMMARY) && has_u {
            add_usage(is_pre);
        }

        if rec.entry_type == ETYPE_MESSAGE {
            total_msg_count += 1;
            if is_pre {
                pre_total_msg += 1;
            }
            match rec.role {
                ROLE_USER => {
                    user_msg_count += 1;
                    if is_pre {
                        pre_user += 1;
                        has_pre_tail_conversation = 1;
                    }
                }
                ROLE_TOOL_RESULT => {
                    tool_result_count += 1;
                    if is_pre {
                        pre_tr += 1;
                    }
                    if has_u {
                        add_usage(is_pre);
                    }
                }
                ROLE_ASSISTANT => {
                    assistant_msg_count += 1;
                    total_tool_calls += rec.tool_call_count as u32;
                    if is_pre {
                        pre_asst += 1;
                        pre_tc += rec.tool_call_count as u32;
                        has_pre_tail_conversation = 1;
                    }
                    if has_u {
                        add_usage(is_pre);
                    }
                }
                _ => {}
            }
        }
    }

    let hash_cap = ((records.len() * 10 / 7).max(16)).next_power_of_two() as u32;
    let hash_mask = (hash_cap - 1) as usize;
    let mut hash_table = vec![HashSlot { hash32: 0, record_idx: NO_IDX }; hash_cap as usize];
    for (i, rec) in records.iter().enumerate() {
        let id_slice = &string_pool[rec.id_off as usize..rec.id_off as usize + rec.id_len as usize];
        let h = fnv1a_fmix32(id_slice);
        let mut slot = (h as usize) & hash_mask;
        loop {
            if hash_table[slot].record_idx == NO_IDX {
                hash_table[slot] = HashSlot { hash32: h, record_idx: i as u32 };
                break;
            }
            slot = (slot + 1) & hash_mask;
        }
    }
    let link_ms = t_link.elapsed().as_secs_f64() * 1000.0;

    let t_write = Instant::now();
    if file.metadata()?.len() < file_size {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "session jsonl shrank during index build",
        ));
    }
    let after_crcs = compute_boundary_crcs(&file, file_size)?;
    if after_crcs != before_crcs {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "session jsonl modified during index build",
        ));
    }
    let (head_crc32, mid_crc32, tail_crc32) = after_crcs;

    let records_offset = IDX_HEADER_SIZE as u64;
    let records_bytes = (records.len() * IDX_RECORD_STRIDE) as u64;
    let hash_offset = align_up(records_offset + records_bytes, 8);
    let hash_bytes = (hash_table.len() * IDX_HASH_SLOT_SIZE) as u64;
    let intern_offset = align_up(hash_offset + hash_bytes, 8);
    let intern_bytes = (intern_slots.len() * IDX_INTERN_SLOT_SIZE) as u64;
    let label_offset = align_up(intern_offset + intern_bytes, 8);
    let label_bytes = (label_slots.len() * IDX_LABEL_SLOT_SIZE) as u64;
    let sparse_special_offset = align_up(label_offset + label_bytes, 8);
    let sparse_bytes = (sparse_slots.len() * IDX_SPARSE_SLOT_SIZE) as u64;
    let string_pool_offset = align_up(sparse_special_offset + sparse_bytes, 8);

    let mut header_flags = HFLAG_HAS_SPARSE_SPECIAL;
    if compaction_count > 0 {
        header_flags |= HFLAG_HAS_COMPACTION;
    }
    if !label_slots.is_empty() {
        header_flags |= HFLAG_HAS_LABELS;
    }
    if branch_point_count > 0 {
        header_flags |= HFLAG_HAS_SIDE_BRANCHES;
    }
    if has_thinking_entry {
        header_flags |= HFLAG_HAS_THINKING_ENTRY;
    }
    let (session_name_str_off, session_name_str_len) = match last_session_name {
        Some((o, l)) => {
            header_flags |= HFLAG_HAS_SESSION_NAME;
            (o, l)
        }
        None => (0, 0),
    };

    let mut header = IdxHeader {
        magic: IDX_MAGIC,
        version: IDX_VERSION,
        header_size: IDX_HEADER_SIZE as u16,
        record_stride: IDX_RECORD_STRIDE as u16,
        flags: header_flags,
        record_count,
        indexed_bytes: file_size,
        jsonl_mtime_ns: mtime_ns,
        head_crc32,
        mid_crc32,
        tail_crc32,
        header_crc32: 0,
        records_offset,
        hash_offset,
        hash_cap,
        intern_count: intern_slots.len() as u32,
        intern_offset,
        label_offset,
        label_count: label_slots.len() as u32,
        string_pool_len: string_pool.len() as u32,
        string_pool_offset,
        root_first_idx,
        leaf_idx,
        latest_compaction_idx,
        hot_tail_start_idx,
        hot_tail_count,
        compaction_count,
        branch_point_count,
        oversized_count,
        session_header_str_off: session_header_off,
        session_header_str_len: session_header_len,
        session_name_str_off,
        session_name_str_len,
        active_model_intern_id,
        active_thinking_level,
        has_pre_tail_conversation,
        total_tool_calls,
        user_msg_count,
        assistant_msg_count,
        tool_result_count,
        total_msg_count,
        rollup_input_tokens: rollup_in,
        rollup_output_tokens: rollup_out,
        rollup_cache_read_tokens: rollup_cr,
        rollup_cache_write_tokens: rollup_cw,
        rollup_cost_total: rollup_cost,
        pre_tail_input_tokens: pre_in,
        pre_tail_output_tokens: pre_out,
        pre_tail_cache_read_tokens: pre_cr,
        pre_tail_cache_write_tokens: pre_cw,
        pre_tail_cost_total: pre_cost,
        pre_tail_user_msgs: pre_user,
        pre_tail_assistant_msgs: pre_asst,
        pre_tail_tool_results: pre_tr,
        pre_tail_total_msgs: pre_total_msg,
        pre_tail_tool_calls: pre_tc,
        active_branch_len,
        sparse_special_offset,
        sparse_special_count: sparse_slots.len() as u32,
        format_minor: IDX_FORMAT_MINOR_V1_1,
    };

    let mut hdr_arr = header.encode();
    header.header_crc32 = compute_header_crc32(&hdr_arr);
    hdr_arr[44..48].copy_from_slice(&header.header_crc32.to_le_bytes());

    let mut written = 0u64;
    writer.write_all(&hdr_arr)?;
    written += IDX_HEADER_SIZE as u64;

    write_pad(writer, &mut written, records_offset)?;
    for rec in &records {
        writer.write_all(&rec.encode())?;
    }
    written += records_bytes;

    write_pad(writer, &mut written, hash_offset)?;
    for slot in &hash_table {
        writer.write_all(&slot.encode())?;
    }
    written += hash_bytes;

    write_pad(writer, &mut written, intern_offset)?;
    for slot in &intern_slots {
        writer.write_all(&slot.encode())?;
    }
    written += intern_bytes;

    write_pad(writer, &mut written, label_offset)?;
    for slot in &label_slots {
        writer.write_all(&slot.encode())?;
    }
    written += label_bytes;

    write_pad(writer, &mut written, sparse_special_offset)?;
    for slot in &sparse_slots {
        writer.write_all(&slot.encode())?;
    }
    written += sparse_bytes;

    write_pad(writer, &mut written, string_pool_offset)?;
    writer.write_all(&string_pool)?;
    written += string_pool.len() as u64;

    let write_ms = t_write.elapsed().as_secs_f64() * 1000.0;
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    Ok(BuildStats {
        jsonl_bytes: file_size,
        idx_bytes: written,
        record_count,
        hot_tail_start_idx,
        hot_tail_count,
        compaction_count,
        branch_point_count,
        oversized_count,
        label_count: label_slots.len() as u32,
        sparse_special_count: sparse_slots.len() as u32,
        intern_count: intern_slots.len() as u32,
        hash_cap,
        string_pool_len: string_pool.len() as u32,
        active_branch_len,
        threads: effective_threads,
        scan_ms,
        link_ms,
        write_ms,
        total_ms,
    })
}
