use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Error, ErrorKind};
use std::path::Path;
use std::time::Instant;

use serde::Serialize;

use crate::builder::{build_index_bytes, compute_boundary_crcs};
use crate::format::{
    ETYPE_BRANCH_SUMMARY, ETYPE_COMPACTION, ETYPE_CUSTOM, ETYPE_CUSTOM_MESSAGE, ETYPE_MESSAGE,
    HFLAG_HAS_SESSION_NAME, HFLAG_HAS_SPARSE_SPECIAL, HFLAG_HAS_THINKING_ENTRY, HashSlot,
    IDX_HASH_SLOT_SIZE, IDX_HEADER_SIZE, IDX_INTERN_SLOT_SIZE, IDX_LABEL_SLOT_SIZE, IDX_MAGIC,
    IDX_RECORD_STRIDE, IDX_SPARSE_SLOT_SIZE, IDX_VERSION, IdxHeader, InternSlot, LabelSlot, NO_IDX,
    OVERSIZED_LINE_BYTES, RFLAG_DISPLAY_FALSE, RFLAG_HAS_LABEL, RFLAG_ON_ACTIVE_BRANCH,
    ROLE_SYSTEM, Record64, SparseSlot, compute_header_crc32, entry_type_str, fnv1a_fmix32,
    format_iso8601_ms, role_str, thinking_str,
};
use crate::io_ext::read_exact_at;

enum IdxBacking {
    File { file: File, len: u64 },
    Bytes(Vec<u8>),
}

impl std::fmt::Debug for IdxBacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { len, .. } => f.debug_struct("File").field("len", len).finish(),
            Self::Bytes(b) => f.debug_struct("Bytes").field("len", &b.len()).finish(),
        }
    }
}

impl IdxBacking {
    fn len(&self) -> u64 {
        match self {
            Self::File { len, .. } => *len,
            Self::Bytes(b) => b.len() as u64,
        }
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Self::File { file, .. } => read_exact_at(file, buf, offset),
            Self::Bytes(data) => {
                let start = offset as usize;
                let end = start
                    .checked_add(buf.len())
                    .ok_or_else(|| Error::new(ErrorKind::UnexpectedEof, "offset overflow"))?;
                if end > data.len() {
                    return Err(Error::new(ErrorKind::UnexpectedEof, "in-memory idx EOF"));
                }
                buf.copy_from_slice(&data[start..end]);
                Ok(())
            }
        }
    }
}

#[derive(Debug)]
pub struct SessionIndex {
    backing: IdxBacking,
    header: IdxHeader,
    jsonl_file: File,
    pub jsonl_size: u64,
    pub tail_unindexed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeWindowItem {
    pub entry_id: String,
    pub parent_id: Option<String>,
    pub entry_type: &'static str,
    pub role: Option<&'static str>,
    pub timestamp: String,
    pub label: Option<String>,
    pub preview: Option<String>,
    pub child_count: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeWindowResult {
    pub items: Vec<TreeWindowItem>,
    pub branch_len: usize,
    pub total_entries: u32,
    pub pread_calls: usize,
    pub pread_bytes: usize,
    pub walk_ms: f64,
    pub pread_preview_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeChildrenPage {
    pub items: Vec<TreeWindowItem>,
    pub has_more: bool,
    pub next_cursor: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawLineSliceResult {
    pub entry_id: String,
    pub byte_offset: usize,
    pub total_bytes: u32,
    pub returned_bytes: usize,
    pub eof: bool,
    pub text: String,
}

impl SessionIndex {
    pub fn open(jsonl_path: &Path, idx_path: &Path) -> io::Result<Self> {
        let idx_file = File::open(idx_path)?;
        let len = idx_file.metadata()?.len();
        Self::from_backing(jsonl_path, IdxBacking::File { file: idx_file, len })
    }

    pub fn from_jsonl_in_memory(jsonl_path: &Path) -> io::Result<Self> {
        let (bytes, _) = build_index_bytes(jsonl_path, 1)?;
        Self::from_backing(jsonl_path, IdxBacking::Bytes(bytes))
    }

    fn from_backing(jsonl_path: &Path, backing: IdxBacking) -> io::Result<Self> {
        let idx_len = backing.len();
        if idx_len < IDX_HEADER_SIZE as u64 {
            return Err(Error::new(ErrorKind::InvalidData, "idx truncated header"));
        }
        let mut hdr_arr = [0u8; IDX_HEADER_SIZE];
        backing.read_exact_at(&mut hdr_arr, 0)?;
        let hdr = IdxHeader::decode(&hdr_arr);
        if hdr.magic != IDX_MAGIC
            || hdr.version != IDX_VERSION
            || hdr.header_size as usize != IDX_HEADER_SIZE
            || hdr.record_stride as usize != IDX_RECORD_STRIDE
        {
            return Err(Error::new(ErrorKind::InvalidData, "idx magic/version mismatch"));
        }
        if compute_header_crc32(&hdr_arr) != hdr.header_crc32 {
            return Err(Error::new(ErrorKind::InvalidData, "idx header crc mismatch"));
        }

        let need_end = |off: u64, bytes: u64| -> io::Result<()> {
            let end = off
                .checked_add(bytes)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "section overflow"))?;
            if end > idx_len {
                return Err(Error::new(ErrorKind::InvalidData, "idx section out of bounds"));
            }
            Ok(())
        };
        need_end(hdr.records_offset, hdr.record_count as u64 * IDX_RECORD_STRIDE as u64)?;
        need_end(hdr.hash_offset, hdr.hash_cap as u64 * IDX_HASH_SLOT_SIZE as u64)?;
        need_end(hdr.intern_offset, hdr.intern_count as u64 * IDX_INTERN_SLOT_SIZE as u64)?;
        need_end(hdr.label_offset, hdr.label_count as u64 * IDX_LABEL_SLOT_SIZE as u64)?;
        if hdr.format_minor >= 1 || (hdr.flags & HFLAG_HAS_SPARSE_SPECIAL) != 0 {
            need_end(
                hdr.sparse_special_offset,
                hdr.sparse_special_count as u64 * IDX_SPARSE_SLOT_SIZE as u64,
            )?;
        }
        need_end(hdr.string_pool_offset, hdr.string_pool_len as u64)?;

        let jsonl_file = File::open(jsonl_path)?;
        let jsonl_size = jsonl_file.metadata()?.len();
        if jsonl_size < hdr.indexed_bytes {
            return Err(Error::new(ErrorKind::InvalidData, "jsonl shrank below indexed_bytes"));
        }
        let (h, m, t) = compute_boundary_crcs(&jsonl_file, hdr.indexed_bytes)?;
        if h != hdr.head_crc32 || m != hdr.mid_crc32 || t != hdr.tail_crc32 {
            return Err(Error::new(ErrorKind::InvalidData, "jsonl boundary crc mismatch"));
        }

        Ok(Self {
            tail_unindexed_bytes: jsonl_size - hdr.indexed_bytes,
            backing,
            header: hdr,
            jsonl_file,
            jsonl_size,
        })
    }

    #[inline]
    pub fn header(&self) -> &IdxHeader {
        &self.header
    }

    pub fn read_record(&self, idx: u32) -> io::Result<Record64> {
        if idx >= self.header.record_count {
            return Err(Error::new(ErrorKind::InvalidInput, "record idx out of bounds"));
        }
        let mut buf = [0u8; IDX_RECORD_STRIDE];
        let off = self.header.records_offset + idx as u64 * IDX_RECORD_STRIDE as u64;
        self.backing.read_exact_at(&mut buf, off)?;
        Ok(Record64::decode(&buf))
    }

    pub fn read_records_range(&self, start: u32, count: u32) -> io::Result<Vec<Record64>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let end = start
            .checked_add(count)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "record range overflow"))?;
        if end > self.header.record_count {
            return Err(Error::new(ErrorKind::InvalidInput, "record range out of bounds"));
        }
        let mut raw = vec![0u8; count as usize * IDX_RECORD_STRIDE];
        let off = self.header.records_offset + start as u64 * IDX_RECORD_STRIDE as u64;
        self.backing.read_exact_at(&mut raw, off)?;
        let mut out = Vec::with_capacity(count as usize);
        for chunk in raw.chunks_exact(IDX_RECORD_STRIDE) {
            out.push(Record64::decode(chunk));
        }
        Ok(out)
    }

    pub fn read_string_bytes(&self, off: u32, len: u32) -> io::Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = off
            .checked_add(len)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "string pool overflow"))?;
        if end > self.header.string_pool_len {
            return Err(Error::new(ErrorKind::InvalidData, "string pool slice out of bounds"));
        }
        let mut buf = vec![0u8; len as usize];
        self.backing
            .read_exact_at(&mut buf, self.header.string_pool_offset + off as u64)?;
        Ok(buf)
    }

    pub fn read_string(&self, off: u32, len: u32) -> io::Result<String> {
        let bytes = self.read_string_bytes(off, len)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn read_record_id(&self, rec: &Record64) -> io::Result<String> {
        self.read_string(rec.id_off, u32::from(rec.id_len))
    }

    pub fn read_record_id_at(&self, idx: u32) -> io::Result<String> {
        let rec = self.read_record(idx)?;
        self.read_record_id(&rec)
    }

    pub fn read_session_header_raw(&self) -> io::Result<Option<Vec<u8>>> {
        if self.header.session_header_str_len == 0 {
            return Ok(None);
        }
        Ok(Some(self.read_string_bytes(
            self.header.session_header_str_off,
            self.header.session_header_str_len,
        )?))
    }

    pub fn read_session_name(&self) -> io::Result<Option<String>> {
        if (self.header.flags & HFLAG_HAS_SESSION_NAME) == 0 || self.header.session_name_str_len == 0 {
            return Ok(None);
        }
        let name = self.read_string(self.header.session_name_str_off, self.header.session_name_str_len)?;
        Ok((!name.is_empty()).then_some(name))
    }

    pub fn read_intern_bytes(&self, intern_id: u16) -> io::Result<Option<Vec<u8>>> {
        if intern_id == 0 || u32::from(intern_id) >= self.header.intern_count {
            return Ok(None);
        }
        let mut raw = [0u8; IDX_INTERN_SLOT_SIZE];
        let off = self.header.intern_offset + u64::from(intern_id) * IDX_INTERN_SLOT_SIZE as u64;
        self.backing.read_exact_at(&mut raw, off)?;
        let slot = InternSlot::decode(&raw);
        if slot.str_len == 0 {
            return Ok(None);
        }
        Ok(Some(self.read_string_bytes(slot.str_off, slot.str_len)?))
    }

    pub fn read_active_provider_model(&self) -> io::Result<(Option<String>, Option<String>)> {
        let Some(bytes) = self.read_intern_bytes(self.header.active_model_intern_id)? else {
            return Ok((None, None));
        };
        if let Some(nul) = bytes.iter().position(|&b| b == 0) {
            let p = &bytes[..nul];
            let m = &bytes[nul + 1..];
            let prov = (!p.is_empty()).then(|| String::from_utf8_lossy(p).into_owned());
            let model = (!m.is_empty()).then(|| String::from_utf8_lossy(m).into_owned());
            Ok((prov, model))
        } else {
            let prov = (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned());
            Ok((prov, None))
        }
    }

    pub fn active_thinking_level(&self) -> Option<&'static str> {
        if (self.header.flags & HFLAG_HAS_THINKING_ENTRY) != 0 {
            Some(thinking_str(self.header.active_thinking_level))
        } else {
            None
        }
    }

    pub fn read_sparse_specials(&self) -> io::Result<Vec<SparseSlot>> {
        if self.header.sparse_special_count == 0
            || (self.header.format_minor < 1 && (self.header.flags & HFLAG_HAS_SPARSE_SPECIAL) == 0)
        {
            return Ok(Vec::new());
        }
        let count = self.header.sparse_special_count as usize;
        let mut raw = vec![0u8; count * IDX_SPARSE_SLOT_SIZE];
        self.backing
            .read_exact_at(&mut raw, self.header.sparse_special_offset)?;
        let mut out = Vec::with_capacity(count);
        for chunk in raw.chunks_exact(IDX_SPARSE_SLOT_SIZE) {
            out.push(SparseSlot::decode(chunk));
        }
        Ok(out)
    }

    pub fn lookup_id(&self, id: &str) -> io::Result<Option<u32>> {
        let cap = self.header.hash_cap as usize;
        if cap == 0 || !cap.is_power_of_two() {
            return Ok(None);
        }
        let id_bytes = id.as_bytes();
        let mask = cap - 1;
        let h = fnv1a_fmix32(id_bytes);
        let mut pos = (h as usize) & mask;
        let mut probed = 0usize;
        const WINDOW_SLOTS: usize = 64;
        let mut win_buf = [0u8; WINDOW_SLOTS * IDX_HASH_SLOT_SIZE];

        while probed < cap {
            let batch = WINDOW_SLOTS.min(cap - pos).min(cap - probed);
            let byte_len = batch * IDX_HASH_SLOT_SIZE;
            let off = self.header.hash_offset + pos as u64 * IDX_HASH_SLOT_SIZE as u64;
            self.backing.read_exact_at(&mut win_buf[..byte_len], off)?;
            for i in 0..batch {
                let slot = HashSlot::decode(&win_buf[i * IDX_HASH_SLOT_SIZE..(i + 1) * IDX_HASH_SLOT_SIZE]);
                if slot.record_idx == NO_IDX {
                    return Ok(None);
                }
                if slot.hash32 == h {
                    let rec = self.read_record(slot.record_idx)?;
                    if usize::from(rec.id_len) == id_bytes.len() {
                        let cand = self.read_string_bytes(rec.id_off, u32::from(rec.id_len))?;
                        if cand == id_bytes {
                            return Ok(Some(slot.record_idx));
                        }
                    }
                }
            }
            probed += batch;
            pos = (pos + batch) & mask;
        }
        Ok(None)
    }

    pub fn read_raw_line(&self, rec: &Record64) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; rec.line_len as usize];
        read_exact_at(&self.jsonl_file, &mut buf, rec.file_offset)?;
        Ok(buf)
    }

    pub fn read_raw_line_prefix(&self, rec: &Record64, max_bytes: usize) -> io::Result<Vec<u8>> {
        let n = (rec.line_len as usize).min(max_bytes);
        let mut buf = vec![0u8; n];
        read_exact_at(&self.jsonl_file, &mut buf, rec.file_offset)?;
        Ok(buf)
    }

    pub fn read_raw_line_slice(
        &self,
        entry_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> io::Result<Option<RawLineSliceResult>> {
        let Some(idx) = self.lookup_id(entry_id)? else {
            return Ok(None);
        };
        let rec = self.read_record(idx)?;
        let total = rec.line_len as usize;
        let start = byte_offset.min(total);
        let limit = max_bytes.min(total - start);
        if limit == 0 {
            return Ok(Some(RawLineSliceResult {
                entry_id: entry_id.to_string(),
                byte_offset: start,
                total_bytes: rec.line_len,
                returned_bytes: 0,
                eof: start >= total,
                text: String::new(),
            }));
        }
        let mut raw = vec![0u8; limit];
        read_exact_at(&self.jsonl_file, &mut raw, rec.file_offset + start as u64)?;
        let raw_eof = start + limit >= total;
        let trimmed = trim_incomplete_utf8_tail(&raw, raw_eof);
        let eof = start + trimmed.len() >= total;
        let text = String::from_utf8_lossy(trimmed).into_owned();
        Ok(Some(RawLineSliceResult {
            entry_id: entry_id.to_string(),
            byte_offset: start,
            total_bytes: rec.line_len,
            returned_bytes: trimmed.len(),
            eof,
            text,
        }))
    }

    pub fn select_compaction_aware_fast(&self, leaf_idx: u32) -> io::Result<Vec<(u32, Record64)>> {
        if leaf_idx == NO_IDX || leaf_idx >= self.header.record_count {
            return Ok(Vec::new());
        }
        let hot_start = self.header.hot_tail_start_idx;
        let hot_records = if leaf_idx >= hot_start && self.header.hot_tail_count <= 8192 {
            Some(self.read_records_range(hot_start, self.header.hot_tail_count)?)
        } else {
            None
        };
        let get_rec = |idx: u32| -> io::Result<Record64> {
            if let Some(ref hot) = hot_records
                && idx >= hot_start
                && (idx - hot_start) < hot.len() as u32
            {
                return Ok(hot[(idx - hot_start) as usize]);
            }
            self.read_record(idx)
        };

        let mut after_comp: Vec<(u32, Record64)> = Vec::with_capacity(256);
        let mut cur = leaf_idx;
        let mut guard = 0u32;
        let mut comp: Option<(u32, Record64)> = None;
        while cur != NO_IDX && guard < self.header.record_count {
            let rec = get_rec(cur)?;
            if rec.entry_type == ETYPE_COMPACTION {
                comp = Some((cur, rec));
                break;
            }
            after_comp.push((cur, rec));
            cur = rec.parent_idx;
            guard += 1;
        }
        after_comp.reverse();
        let Some((comp_idx, comp_rec)) = comp else {
            return Ok(after_comp);
        };

        let first_kept = comp_rec.aux0;
        let mut kept: Vec<(u32, Record64)> = Vec::with_capacity(256);
        if first_kept != NO_IDX && first_kept != comp_idx {
            let mut p = comp_rec.parent_idx;
            let mut found = false;
            while p != NO_IDX && guard < self.header.record_count {
                let rec = get_rec(p)?;
                if !(rec.entry_type == ETYPE_MESSAGE && rec.role == ROLE_SYSTEM) {
                    kept.push((p, rec));
                }
                if p == first_kept {
                    found = true;
                    break;
                }
                p = rec.parent_idx;
                guard += 1;
            }
            if found {
                kept.reverse();
            } else {
                kept.clear();
            }
        }
        let mut out = Vec::with_capacity(1 + kept.len() + after_comp.len());
        out.push((comp_idx, comp_rec));
        out.extend(kept);
        out.extend(after_comp);
        Ok(out)
    }

    fn load_all_records(&self) -> io::Result<Vec<Record64>> {
        self.read_records_range(0, self.header.record_count)
    }

    fn load_all_labels(&self) -> io::Result<Vec<LabelSlot>> {
        let count = self.header.label_count as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut raw = vec![0u8; count * IDX_LABEL_SLOT_SIZE];
        self.backing.read_exact_at(&mut raw, self.header.label_offset)?;
        let mut out = Vec::with_capacity(count);
        for chunk in raw.chunks_exact(IDX_LABEL_SLOT_SIZE) {
            out.push(LabelSlot::decode(chunk));
        }
        Ok(out)
    }

    fn load_string_pool(&self) -> io::Result<Vec<u8>> {
        let len = self.header.string_pool_len as usize;
        let mut raw = vec![0u8; len];
        if len > 0 {
            self.backing.read_exact_at(&mut raw, self.header.string_pool_offset)?;
        }
        Ok(raw)
    }

    pub fn build_tree_window(&self, leaf_id: Option<&str>, max_items: usize) -> io::Result<TreeWindowResult> {
        let t_walk = Instant::now();
        let limit = max_items.clamp(1, 512);
        let target_leaf = match leaf_id {
            Some(id) => self.lookup_id(id)?.unwrap_or(NO_IDX),
            None => self.header.leaf_idx,
        };
        let records = self.load_all_records()?;
        let labels = self.load_all_labels()?;
        let pool = self.load_string_pool()?;
        let use_active_flag = target_leaf == self.header.leaf_idx;

        let mut branch = Vec::new();
        if target_leaf != NO_IDX && (target_leaf as usize) < records.len() {
            let mut cur = target_leaf;
            let mut guard = 0usize;
            while cur != NO_IDX && guard < records.len() {
                branch.push(cur);
                cur = records[cur as usize].parent_idx;
                guard += 1;
            }
            branch.reverse();
        }

        if branch.is_empty() {
            let walk_ms = t_walk.elapsed().as_secs_f64() * 1000.0;
            let t_pr = Instant::now();
            let mut items = Vec::new();
            let mut pread_calls = 0usize;
            let mut pread_bytes = 0usize;
            let mut cur = self.header.root_first_idx;
            while cur != NO_IDX && items.len() < limit {
                items.push(self.to_tree_item_from_tables(
                    cur,
                    &records,
                    &labels,
                    &pool,
                    &mut pread_calls,
                    &mut pread_bytes,
                )?);
                cur = records[cur as usize].next_sibling_idx;
            }
            return Ok(TreeWindowResult {
                items,
                branch_len: 0,
                total_entries: self.header.record_count,
                pread_calls,
                pread_bytes,
                walk_ms,
                pread_preview_ms: t_pr.elapsed().as_secs_f64() * 1000.0,
            });
        }

        let branch_set: Option<HashSet<u32>> = if use_active_flag {
            None
        } else {
            Some(branch.iter().copied().collect())
        };
        let is_on_branch = |idx: u32| -> bool {
            match &branch_set {
                None => (records[idx as usize].flags & RFLAG_ON_ACTIVE_BRANCH) != 0,
                Some(set) => set.contains(&idx),
            }
        };

        let mut picked: HashSet<u32> = HashSet::with_capacity(limit * 2);
        let tail_budget = branch
            .len()
            .min(limit.min(((limit as f64 * 0.7).floor() as usize).max(1)));
        let tail_start = branch.len() - tail_budget;
        for &idx in &branch[tail_start..] {
            picked.insert(idx);
        }

        for i in (0..branch.len()).rev() {
            if picked.len() >= limit {
                break;
            }
            let idx = branch[i];
            let rec = &records[idx as usize];
            let is_bp = rec.child_count > 1;
            if i < tail_start {
                if !is_bp && (rec.flags & RFLAG_HAS_LABEL) == 0 {
                    continue;
                }
                picked.insert(idx);
            }
            if is_bp {
                let mut child = rec.first_child_idx;
                while child != NO_IDX && picked.len() < limit {
                    if !is_on_branch(child) {
                        picked.insert(child);
                    }
                    child = records[child as usize].next_sibling_idx;
                }
            }
        }
        if picked.len() < limit {
            picked.insert(branch[0]);
        }

        let mut ordered = Vec::with_capacity(picked.len());
        for &idx in &branch {
            if !picked.contains(&idx) {
                continue;
            }
            ordered.push(idx);
            let rec = &records[idx as usize];
            if rec.child_count <= 1 {
                continue;
            }
            let mut child = rec.first_child_idx;
            while child != NO_IDX {
                if !is_on_branch(child) && picked.contains(&child) {
                    ordered.push(child);
                }
                child = records[child as usize].next_sibling_idx;
            }
        }
        let walk_ms = t_walk.elapsed().as_secs_f64() * 1000.0;

        let t_pr = Instant::now();
        let mut pread_calls = 0usize;
        let mut pread_bytes = 0usize;
        let mut items = Vec::with_capacity(ordered.len());
        for idx in ordered {
            items.push(self.to_tree_item_from_tables(
                idx,
                &records,
                &labels,
                &pool,
                &mut pread_calls,
                &mut pread_bytes,
            )?);
        }
        let pread_preview_ms = t_pr.elapsed().as_secs_f64() * 1000.0;

        Ok(TreeWindowResult {
            items,
            branch_len: branch.len(),
            total_entries: self.header.record_count,
            pread_calls,
            pread_bytes,
            walk_ms,
            pread_preview_ms,
        })
    }

    pub fn read_tree_children(
        &self,
        parent_id: Option<&str>,
        cursor: usize,
        max_items: usize,
    ) -> io::Result<TreeChildrenPage> {
        let limit = max_items.clamp(1, 512);
        let first_idx = match parent_id {
            Some(pid) => {
                let Some(pidx) = self.lookup_id(pid)? else {
                    return Ok(TreeChildrenPage {
                        items: Vec::new(),
                        has_more: false,
                        next_cursor: None,
                    });
                };
                self.read_record(pidx)?.first_child_idx
            }
            None => self.header.root_first_idx,
        };
        let labels = self.load_all_labels()?;
        let mut cur = first_idx;
        let mut skipped = 0usize;
        while cur != NO_IDX && skipped < cursor {
            cur = self.read_record(cur)?.next_sibling_idx;
            skipped += 1;
        }
        let mut items = Vec::new();
        while cur != NO_IDX && items.len() < limit {
            let rec = self.read_record(cur)?;
            items.push(self.to_tree_item_single(cur, &rec, &labels)?);
            cur = rec.next_sibling_idx;
        }
        let has_more = cur != NO_IDX;
        let next_cursor = has_more.then_some(cursor + items.len());
        Ok(TreeChildrenPage {
            items,
            has_more,
            next_cursor,
        })
    }

    fn to_tree_item_single(
        &self,
        idx: u32,
        rec: &Record64,
        labels: &[LabelSlot],
    ) -> io::Result<TreeWindowItem> {
        let preview = if rec.line_len <= OVERSIZED_LINE_BYTES {
            let raw = self.read_raw_line(rec)?;
            extract_tree_preview_from_json(&raw, 160)
        } else {
            None
        };
        let parent_id = if rec.parent_idx == NO_IDX {
            None
        } else {
            Some(self.read_record_id_at(rec.parent_idx)?)
        };
        let label = if (rec.flags & RFLAG_HAS_LABEL) != 0 {
            labels
                .binary_search_by_key(&idx, |s| s.target_idx)
                .ok()
                .and_then(|pos| {
                    let s = &labels[pos];
                    self.read_string(s.label_str_off, s.label_str_len).ok()
                })
        } else {
            None
        };
        Ok(TreeWindowItem {
            entry_id: self.read_record_id(rec)?,
            parent_id,
            entry_type: entry_type_str(rec.entry_type),
            role: role_str(rec.role),
            timestamp: format_iso8601_ms(rec.timestamp_ms),
            label,
            preview,
            child_count: rec.child_count,
        })
    }

    fn to_tree_item_from_tables(
        &self,
        idx: u32,
        records: &[Record64],
        labels: &[LabelSlot],
        pool: &[u8],
        pread_calls: &mut usize,
        pread_bytes: &mut usize,
    ) -> io::Result<TreeWindowItem> {
        let rec = &records[idx as usize];
        let mut preview = None;
        if rec.line_len <= OVERSIZED_LINE_BYTES {
            let raw = self.read_raw_line(rec)?;
            *pread_calls += 1;
            *pread_bytes += raw.len();
            preview = extract_tree_preview_from_json(&raw, 160);
        }
        let str_at = |off: u32, len: u32| -> String {
            let s = off as usize;
            let e = s.saturating_add(len as usize).min(pool.len());
            String::from_utf8_lossy(&pool[s.min(pool.len())..e]).into_owned()
        };
        let parent_id = if rec.parent_idx == NO_IDX {
            None
        } else {
            let prec = &records[rec.parent_idx as usize];
            Some(str_at(prec.id_off, u32::from(prec.id_len)))
        };
        let label = if (rec.flags & RFLAG_HAS_LABEL) != 0 {
            labels.binary_search_by_key(&idx, |s| s.target_idx).ok().map(|pos| {
                let s = &labels[pos];
                str_at(s.label_str_off, s.label_str_len)
            })
        } else {
            None
        };
        Ok(TreeWindowItem {
            entry_id: str_at(rec.id_off, u32::from(rec.id_len)),
            parent_id,
            entry_type: entry_type_str(rec.entry_type),
            role: role_str(rec.role),
            timestamp: format_iso8601_ms(rec.timestamp_ms),
            label,
            preview,
            child_count: rec.child_count,
        })
    }
}

pub fn is_chat_visible_record(rec: &Record64, seq_index: usize) -> bool {
    match rec.entry_type {
        ETYPE_MESSAGE => rec.role != ROLE_SYSTEM,
        ETYPE_COMPACTION => seq_index == 0,
        ETYPE_BRANCH_SUMMARY => true,
        ETYPE_CUSTOM_MESSAGE => (rec.flags & RFLAG_DISPLAY_FALSE) == 0,
        ETYPE_CUSTOM => false,
        _ => false,
    }
}

pub fn trim_incomplete_utf8_tail(buf: &[u8], raw_eof: bool) -> &[u8] {
    if raw_eof || buf.is_empty() {
        return buf;
    }
    let mut i = buf.len() - 1;
    let mut cont = 0usize;
    while (buf[i] & 0xc0) == 0x80 && cont < 3 {
        if i == 0 {
            return buf;
        }
        i -= 1;
        cont += 1;
    }
    let lead = buf[i];
    let expected = if (lead & 0x80) == 0x00 {
        1
    } else if (lead & 0xe0) == 0xc0 {
        2
    } else if (lead & 0xf0) == 0xe0 {
        3
    } else if (lead & 0xf8) == 0xf0 {
        4
    } else {
        return if i > 0 { &buf[..i] } else { buf };
    };
    if buf.len() - i < expected {
        if i > 0 { &buf[..i] } else { buf }
    } else {
        buf
    }
}

pub fn extract_tree_preview_from_json(raw: &[u8], max_chars: usize) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let etype = val.get("type")?.as_str()?;
    let raw_text = match etype {
        "message" => {
            let msg = val.get("message")?;
            if msg.get("role").and_then(|r| r.as_str()) == Some("bashExecution") {
                let cmd = msg.get("command").and_then(|s| s.as_str()).unwrap_or("");
                let out = msg.get("output").and_then(|s| s.as_str()).unwrap_or("");
                if !cmd.is_empty() {
                    if !out.is_empty() {
                        format!("$ {cmd}\n{out}")
                    } else {
                        format!("$ {cmd}")
                    }
                } else {
                    out.to_string()
                }
            } else if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                s.to_string()
            } else if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
                let mut texts = Vec::new();
                let mut tools = Vec::new();
                let mut thinking = Vec::new();
                for blk in arr {
                    match blk.get("type").and_then(|t| t.as_str()) {
                        Some("text") => {
                            if let Some(t) = blk.get("text").and_then(|s| s.as_str())
                                && !t.trim().is_empty()
                            {
                                texts.push(t);
                            }
                        }
                        Some("toolCall") => {
                            let name = blk.get("name").and_then(|s| s.as_str()).unwrap_or("unknown");
                            tools.push(format!("[tool:{name}]"));
                        }
                        Some("thinking") => {
                            if let Some(t) = blk.get("thinking").and_then(|s| s.as_str())
                                && !t.trim().is_empty()
                            {
                                thinking.push(t);
                            }
                        }
                        _ => {}
                    }
                }
                if !texts.is_empty() {
                    texts.join(" ")
                } else if !tools.is_empty() {
                    tools.join(" ")
                } else if let Some(err) = msg.get("errorMessage").and_then(|s| s.as_str())
                    && !err.trim().is_empty()
                {
                    err.to_string()
                } else {
                    thinking.join(" ")
                }
            } else {
                String::new()
            }
        }
        "compaction" | "branch_summary" => val
            .get("summary")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        "custom_message" => val
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    let compact: String = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    let char_count = compact.chars().count();
    if char_count > max_chars {
        let mut s: String = compact.chars().take(max_chars).collect();
        s.push('…');
        Some(s)
    } else {
        Some(compact)
    }
}
