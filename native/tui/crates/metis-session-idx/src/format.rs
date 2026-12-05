use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const IDX_MAGIC: [u8; 4] = *b"MTSX";
pub const IDX_VERSION: u16 = 1;
pub const IDX_FORMAT_MINOR_V1_1: u16 = 1;
pub const IDX_HEADER_SIZE: usize = 320;
pub const IDX_RECORD_STRIDE: usize = 64;
pub const IDX_HASH_SLOT_SIZE: usize = 8;
pub const IDX_INTERN_SLOT_SIZE: usize = 8;
pub const IDX_LABEL_SLOT_SIZE: usize = 16;
pub const IDX_SPARSE_SLOT_SIZE: usize = 8;
pub const BOUNDARY_SAMPLE_BYTES: usize = 4096;
pub const OVERSIZED_LINE_BYTES: u32 = 64 * 1024;
pub const NO_IDX: u32 = u32::MAX;

pub const HFLAG_HAS_COMPACTION: u16 = 1 << 0;
pub const HFLAG_HAS_LABELS: u16 = 1 << 1;
pub const HFLAG_HAS_SIDE_BRANCHES: u16 = 1 << 2;
pub const HFLAG_HAS_SESSION_NAME: u16 = 1 << 3;
pub const HFLAG_HAS_SPARSE_SPECIAL: u16 = 1 << 4;
pub const HFLAG_HAS_THINKING_ENTRY: u16 = 1 << 5;

pub const ETYPE_UNKNOWN: u8 = 0;
pub const ETYPE_MESSAGE: u8 = 1;
pub const ETYPE_THINKING_LEVEL_CHANGE: u8 = 2;
pub const ETYPE_MODEL_CHANGE: u8 = 3;
pub const ETYPE_USAGE: u8 = 4;
pub const ETYPE_COMPACTION: u8 = 5;
pub const ETYPE_BRANCH_SUMMARY: u8 = 6;
pub const ETYPE_CUSTOM: u8 = 7;
pub const ETYPE_CUSTOM_MESSAGE: u8 = 8;
pub const ETYPE_CONTEXT_EDIT: u8 = 9;
pub const ETYPE_LABEL: u8 = 10;
pub const ETYPE_SESSION_INFO: u8 = 11;

pub const ROLE_NONE: u8 = 0;
pub const ROLE_USER: u8 = 1;
pub const ROLE_ASSISTANT: u8 = 2;
pub const ROLE_TOOL_RESULT: u8 = 3;
pub const ROLE_SYSTEM: u8 = 4;
pub const ROLE_BASH_EXECUTION: u8 = 5;
pub const ROLE_CUSTOM: u8 = 6;
pub const ROLE_OTHER: u8 = 7;

pub const RFLAG_OVERSIZED: u16 = 1 << 0;
pub const RFLAG_HAS_LABEL: u16 = 1 << 1;
pub const RFLAG_BRANCH_POINT: u16 = 1 << 2;
pub const RFLAG_DISPLAY_FALSE: u16 = 1 << 3;
pub const RFLAG_FROM_HOOK: u16 = 1 << 4;
pub const RFLAG_HAS_USAGE: u16 = 1 << 5;
pub const RFLAG_ON_ACTIVE_BRANCH: u16 = 1 << 6;
pub const RFLAG_THINKING_SHIFT: u16 = 7;
pub const RFLAG_THINKING_MASK: u16 = 0b111 << RFLAG_THINKING_SHIFT;
pub const RFLAG_STOP_REASON_SHIFT: u16 = 10;
pub const RFLAG_STOP_REASON_MASK: u16 = 0b111 << RFLAG_STOP_REASON_SHIFT;

pub const THINK_OFF: u8 = 0;
pub const THINK_MINIMAL: u8 = 1;
pub const THINK_LOW: u8 = 2;
pub const THINK_MEDIUM: u8 = 3;
pub const THINK_HIGH: u8 = 4;
pub const THINK_XHIGH: u8 = 5;
pub const THINK_MAX: u8 = 6;

pub const STOP_NONE: u8 = 0;
pub const STOP_STOP: u8 = 1;
pub const STOP_LENGTH: u8 = 2;
pub const STOP_TOOL_USE: u8 = 3;
pub const STOP_ERROR: u8 = 4;
pub const STOP_ABORTED: u8 = 5;

pub const SPECIAL_SYSTEM_MSG: u8 = 1;
pub const SPECIAL_CUSTOM: u8 = 2;
pub const SPECIAL_CUSTOM_MESSAGE: u8 = 3;
pub const SPECIAL_MODEL_CHANGE: u8 = 4;
pub const SPECIAL_THINKING_LEVEL_CHANGE: u8 = 5;
pub const SPECIAL_COMPACTION: u8 = 6;
pub const SFLAG_ON_ACTIVE_BRANCH: u8 = 0x01;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdxHeader {
    pub magic: [u8; 4],
    pub version: u16,
    pub header_size: u16,
    pub record_stride: u16,
    pub flags: u16,
    pub record_count: u32,
    pub indexed_bytes: u64,
    pub jsonl_mtime_ns: u64,
    pub head_crc32: u32,
    pub mid_crc32: u32,
    pub tail_crc32: u32,
    pub header_crc32: u32,
    pub records_offset: u64,
    pub hash_offset: u64,
    pub hash_cap: u32,
    pub intern_count: u32,
    pub intern_offset: u64,
    pub label_offset: u64,
    pub label_count: u32,
    pub string_pool_len: u32,
    pub string_pool_offset: u64,
    pub root_first_idx: u32,
    pub leaf_idx: u32,
    pub latest_compaction_idx: u32,
    pub hot_tail_start_idx: u32,
    pub hot_tail_count: u32,
    pub compaction_count: u32,
    pub branch_point_count: u32,
    pub oversized_count: u32,
    pub session_header_str_off: u32,
    pub session_header_str_len: u32,
    pub session_name_str_off: u32,
    pub session_name_str_len: u32,
    pub active_model_intern_id: u16,
    pub active_thinking_level: u8,
    pub has_pre_tail_conversation: u8,
    pub total_tool_calls: u32,
    pub user_msg_count: u32,
    pub assistant_msg_count: u32,
    pub tool_result_count: u32,
    pub total_msg_count: u32,
    pub rollup_input_tokens: u64,
    pub rollup_output_tokens: u64,
    pub rollup_cache_read_tokens: u64,
    pub rollup_cache_write_tokens: u64,
    pub rollup_cost_total: f64,
    pub pre_tail_input_tokens: u64,
    pub pre_tail_output_tokens: u64,
    pub pre_tail_cache_read_tokens: u64,
    pub pre_tail_cache_write_tokens: u64,
    pub pre_tail_cost_total: f64,
    pub pre_tail_user_msgs: u32,
    pub pre_tail_assistant_msgs: u32,
    pub pre_tail_tool_results: u32,
    pub pre_tail_total_msgs: u32,
    pub pre_tail_tool_calls: u32,
    pub active_branch_len: u32,
    pub sparse_special_offset: u64,
    pub sparse_special_count: u32,
    pub format_minor: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record64 {
    pub file_offset: u64,
    pub line_len: u32,
    pub parent_idx: u32,
    pub first_child_idx: u32,
    pub next_sibling_idx: u32,
    pub timestamp_ms: i64,
    pub id_off: u32,
    pub id_len: u16,
    pub child_count: u16,
    pub entry_type: u8,
    pub role: u8,
    pub flags: u16,
    pub aux0: u32,
    pub aux1: u32,
    pub aux2: u32,
    pub aux3: u32,
    pub intern_id: u16,
    pub tool_call_count: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashSlot {
    pub hash32: u32,
    pub record_idx: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InternSlot {
    pub str_off: u32,
    pub str_len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LabelSlot {
    pub target_idx: u32,
    pub label_entry_idx: u32,
    pub label_str_off: u32,
    pub label_str_len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparseSlot {
    pub record_idx: u32,
    pub special_kind: u8,
    pub slot_flags: u8,
    pub intern_id: u16,
}

#[inline]
fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_i64(buf: &mut [u8], off: usize, v: i64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_f64(buf: &mut [u8], off: usize, v: f64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn get_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn get_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[inline]
fn get_i64(buf: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[inline]
fn get_f64(buf: &[u8], off: usize) -> f64 {
    f64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

impl IdxHeader {
    pub fn encode(&self) -> [u8; IDX_HEADER_SIZE] {
        let mut b = [0u8; IDX_HEADER_SIZE];
        b[0..4].copy_from_slice(&self.magic);
        put_u16(&mut b, 4, self.version);
        put_u16(&mut b, 6, self.header_size);
        put_u16(&mut b, 8, self.record_stride);
        put_u16(&mut b, 10, self.flags);
        put_u32(&mut b, 12, self.record_count);
        put_u64(&mut b, 16, self.indexed_bytes);
        put_u64(&mut b, 24, self.jsonl_mtime_ns);
        put_u32(&mut b, 32, self.head_crc32);
        put_u32(&mut b, 36, self.mid_crc32);
        put_u32(&mut b, 40, self.tail_crc32);
        put_u32(&mut b, 44, self.header_crc32);
        put_u64(&mut b, 48, self.records_offset);
        put_u64(&mut b, 56, self.hash_offset);
        put_u32(&mut b, 64, self.hash_cap);
        put_u32(&mut b, 68, self.intern_count);
        put_u64(&mut b, 72, self.intern_offset);
        put_u64(&mut b, 80, self.label_offset);
        put_u32(&mut b, 88, self.label_count);
        put_u32(&mut b, 92, self.string_pool_len);
        put_u64(&mut b, 96, self.string_pool_offset);
        put_u32(&mut b, 104, self.root_first_idx);
        put_u32(&mut b, 108, self.leaf_idx);
        put_u32(&mut b, 112, self.latest_compaction_idx);
        put_u32(&mut b, 116, self.hot_tail_start_idx);
        put_u32(&mut b, 120, self.hot_tail_count);
        put_u32(&mut b, 124, self.compaction_count);
        put_u32(&mut b, 128, self.branch_point_count);
        put_u32(&mut b, 132, self.oversized_count);
        put_u32(&mut b, 136, self.session_header_str_off);
        put_u32(&mut b, 140, self.session_header_str_len);
        put_u32(&mut b, 144, self.session_name_str_off);
        put_u32(&mut b, 148, self.session_name_str_len);
        put_u16(&mut b, 152, self.active_model_intern_id);
        b[154] = self.active_thinking_level;
        b[155] = self.has_pre_tail_conversation;
        put_u32(&mut b, 156, self.total_tool_calls);
        put_u32(&mut b, 160, self.user_msg_count);
        put_u32(&mut b, 164, self.assistant_msg_count);
        put_u32(&mut b, 168, self.tool_result_count);
        put_u32(&mut b, 172, self.total_msg_count);
        put_u64(&mut b, 176, self.rollup_input_tokens);
        put_u64(&mut b, 184, self.rollup_output_tokens);
        put_u64(&mut b, 192, self.rollup_cache_read_tokens);
        put_u64(&mut b, 200, self.rollup_cache_write_tokens);
        put_f64(&mut b, 208, self.rollup_cost_total);
        put_u64(&mut b, 216, self.pre_tail_input_tokens);
        put_u64(&mut b, 224, self.pre_tail_output_tokens);
        put_u64(&mut b, 232, self.pre_tail_cache_read_tokens);
        put_u64(&mut b, 240, self.pre_tail_cache_write_tokens);
        put_f64(&mut b, 248, self.pre_tail_cost_total);
        put_u32(&mut b, 256, self.pre_tail_user_msgs);
        put_u32(&mut b, 260, self.pre_tail_assistant_msgs);
        put_u32(&mut b, 264, self.pre_tail_tool_results);
        put_u32(&mut b, 268, self.pre_tail_total_msgs);
        put_u32(&mut b, 272, self.pre_tail_tool_calls);
        put_u32(&mut b, 276, self.active_branch_len);
        put_u64(&mut b, 280, self.sparse_special_offset);
        put_u32(&mut b, 288, self.sparse_special_count);
        put_u16(&mut b, 292, self.format_minor);
        b
    }

    pub fn decode(b: &[u8; IDX_HEADER_SIZE]) -> Self {
        Self {
            magic: [b[0], b[1], b[2], b[3]],
            version: get_u16(b, 4),
            header_size: get_u16(b, 6),
            record_stride: get_u16(b, 8),
            flags: get_u16(b, 10),
            record_count: get_u32(b, 12),
            indexed_bytes: get_u64(b, 16),
            jsonl_mtime_ns: get_u64(b, 24),
            head_crc32: get_u32(b, 32),
            mid_crc32: get_u32(b, 36),
            tail_crc32: get_u32(b, 40),
            header_crc32: get_u32(b, 44),
            records_offset: get_u64(b, 48),
            hash_offset: get_u64(b, 56),
            hash_cap: get_u32(b, 64),
            intern_count: get_u32(b, 68),
            intern_offset: get_u64(b, 72),
            label_offset: get_u64(b, 80),
            label_count: get_u32(b, 88),
            string_pool_len: get_u32(b, 92),
            string_pool_offset: get_u64(b, 96),
            root_first_idx: get_u32(b, 104),
            leaf_idx: get_u32(b, 108),
            latest_compaction_idx: get_u32(b, 112),
            hot_tail_start_idx: get_u32(b, 116),
            hot_tail_count: get_u32(b, 120),
            compaction_count: get_u32(b, 124),
            branch_point_count: get_u32(b, 128),
            oversized_count: get_u32(b, 132),
            session_header_str_off: get_u32(b, 136),
            session_header_str_len: get_u32(b, 140),
            session_name_str_off: get_u32(b, 144),
            session_name_str_len: get_u32(b, 148),
            active_model_intern_id: get_u16(b, 152),
            active_thinking_level: b[154],
            has_pre_tail_conversation: b[155],
            total_tool_calls: get_u32(b, 156),
            user_msg_count: get_u32(b, 160),
            assistant_msg_count: get_u32(b, 164),
            tool_result_count: get_u32(b, 168),
            total_msg_count: get_u32(b, 172),
            rollup_input_tokens: get_u64(b, 176),
            rollup_output_tokens: get_u64(b, 184),
            rollup_cache_read_tokens: get_u64(b, 192),
            rollup_cache_write_tokens: get_u64(b, 200),
            rollup_cost_total: get_f64(b, 208),
            pre_tail_input_tokens: get_u64(b, 216),
            pre_tail_output_tokens: get_u64(b, 224),
            pre_tail_cache_read_tokens: get_u64(b, 232),
            pre_tail_cache_write_tokens: get_u64(b, 240),
            pre_tail_cost_total: get_f64(b, 248),
            pre_tail_user_msgs: get_u32(b, 256),
            pre_tail_assistant_msgs: get_u32(b, 260),
            pre_tail_tool_results: get_u32(b, 264),
            pre_tail_total_msgs: get_u32(b, 268),
            pre_tail_tool_calls: get_u32(b, 272),
            active_branch_len: get_u32(b, 276),
            sparse_special_offset: get_u64(b, 280),
            sparse_special_count: get_u32(b, 288),
            format_minor: get_u16(b, 292),
        }
    }
}

impl Record64 {
    pub fn encode(&self) -> [u8; IDX_RECORD_STRIDE] {
        let mut b = [0u8; IDX_RECORD_STRIDE];
        put_u64(&mut b, 0, self.file_offset);
        put_u32(&mut b, 8, self.line_len);
        put_u32(&mut b, 12, self.parent_idx);
        put_u32(&mut b, 16, self.first_child_idx);
        put_u32(&mut b, 20, self.next_sibling_idx);
        put_i64(&mut b, 24, self.timestamp_ms);
        put_u32(&mut b, 32, self.id_off);
        put_u16(&mut b, 36, self.id_len);
        put_u16(&mut b, 38, self.child_count);
        b[40] = self.entry_type;
        b[41] = self.role;
        put_u16(&mut b, 42, self.flags);
        put_u32(&mut b, 44, self.aux0);
        put_u32(&mut b, 48, self.aux1);
        put_u32(&mut b, 52, self.aux2);
        put_u32(&mut b, 56, self.aux3);
        put_u16(&mut b, 60, self.intern_id);
        put_u16(&mut b, 62, self.tool_call_count);
        b
    }

    pub fn decode(b: &[u8]) -> Self {
        Self {
            file_offset: get_u64(b, 0),
            line_len: get_u32(b, 8),
            parent_idx: get_u32(b, 12),
            first_child_idx: get_u32(b, 16),
            next_sibling_idx: get_u32(b, 20),
            timestamp_ms: get_i64(b, 24),
            id_off: get_u32(b, 32),
            id_len: get_u16(b, 36),
            child_count: get_u16(b, 38),
            entry_type: b[40],
            role: b[41],
            flags: get_u16(b, 42),
            aux0: get_u32(b, 44),
            aux1: get_u32(b, 48),
            aux2: get_u32(b, 52),
            aux3: get_u32(b, 56),
            intern_id: get_u16(b, 60),
            tool_call_count: get_u16(b, 62),
        }
    }
}

impl HashSlot {
    pub fn encode(&self) -> [u8; IDX_HASH_SLOT_SIZE] {
        let mut b = [0u8; IDX_HASH_SLOT_SIZE];
        put_u32(&mut b, 0, self.hash32);
        put_u32(&mut b, 4, self.record_idx);
        b
    }

    pub fn decode(b: &[u8]) -> Self {
        Self {
            hash32: get_u32(b, 0),
            record_idx: get_u32(b, 4),
        }
    }
}

impl InternSlot {
    pub fn encode(&self) -> [u8; IDX_INTERN_SLOT_SIZE] {
        let mut b = [0u8; IDX_INTERN_SLOT_SIZE];
        put_u32(&mut b, 0, self.str_off);
        put_u32(&mut b, 4, self.str_len);
        b
    }

    pub fn decode(b: &[u8]) -> Self {
        Self {
            str_off: get_u32(b, 0),
            str_len: get_u32(b, 4),
        }
    }
}

impl LabelSlot {
    pub fn encode(&self) -> [u8; IDX_LABEL_SLOT_SIZE] {
        let mut b = [0u8; IDX_LABEL_SLOT_SIZE];
        put_u32(&mut b, 0, self.target_idx);
        put_u32(&mut b, 4, self.label_entry_idx);
        put_u32(&mut b, 8, self.label_str_off);
        put_u32(&mut b, 12, self.label_str_len);
        b
    }

    pub fn decode(b: &[u8]) -> Self {
        Self {
            target_idx: get_u32(b, 0),
            label_entry_idx: get_u32(b, 4),
            label_str_off: get_u32(b, 8),
            label_str_len: get_u32(b, 12),
        }
    }
}

impl SparseSlot {
    pub fn encode(&self) -> [u8; IDX_SPARSE_SLOT_SIZE] {
        let mut b = [0u8; IDX_SPARSE_SLOT_SIZE];
        put_u32(&mut b, 0, self.record_idx);
        b[4] = self.special_kind;
        b[5] = self.slot_flags;
        put_u16(&mut b, 6, self.intern_id);
        b
    }

    pub fn decode(b: &[u8]) -> Self {
        Self {
            record_idx: get_u32(b, 0),
            special_kind: b[4],
            slot_flags: b[5],
            intern_id: get_u16(b, 6),
        }
    }
}

#[inline]
pub fn fnv1a_fmix32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

pub fn canonical_key_for_platform(raw: &str, is_windows: bool) -> String {
    if !is_windows {
        return raw.to_string();
    }
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    };
    stripped.replace('/', r"\").to_lowercase()
}

pub fn canonical_session_key(jsonl_path: &Path) -> String {
    let resolved = std::fs::canonicalize(jsonl_path).unwrap_or_else(|_| {
        if jsonl_path.is_absolute() {
            jsonl_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(jsonl_path))
                .unwrap_or_else(|_| jsonl_path.to_path_buf())
        }
    });
    canonical_key_for_platform(&resolved.to_string_lossy(), cfg!(windows))
}

pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn cache_path_for_session(agent_dir: &Path, jsonl_path: &Path) -> PathBuf {
    let key = canonical_session_key(jsonl_path);
    let hex = sha256_hex(&key);
    agent_dir
        .join("cache")
        .join("session-index")
        .join(format!("{hex}.v1.idx"))
}

pub fn entry_type_from_bytes(b: &[u8]) -> u8 {
    match b {
        b"message" => ETYPE_MESSAGE,
        b"thinking_level_change" => ETYPE_THINKING_LEVEL_CHANGE,
        b"model_change" => ETYPE_MODEL_CHANGE,
        b"usage" => ETYPE_USAGE,
        b"compaction" => ETYPE_COMPACTION,
        b"branch_summary" => ETYPE_BRANCH_SUMMARY,
        b"custom" => ETYPE_CUSTOM,
        b"custom_message" => ETYPE_CUSTOM_MESSAGE,
        b"context_edit" => ETYPE_CONTEXT_EDIT,
        b"label" => ETYPE_LABEL,
        b"session_info" => ETYPE_SESSION_INFO,
        _ => ETYPE_UNKNOWN,
    }
}

pub fn entry_type_str(t: u8) -> &'static str {
    match t {
        ETYPE_MESSAGE => "message",
        ETYPE_THINKING_LEVEL_CHANGE => "thinking_level_change",
        ETYPE_MODEL_CHANGE => "model_change",
        ETYPE_USAGE => "usage",
        ETYPE_COMPACTION => "compaction",
        ETYPE_BRANCH_SUMMARY => "branch_summary",
        ETYPE_CUSTOM => "custom",
        ETYPE_CUSTOM_MESSAGE => "custom_message",
        ETYPE_CONTEXT_EDIT => "context_edit",
        ETYPE_LABEL => "label",
        ETYPE_SESSION_INFO => "session_info",
        _ => "unknown",
    }
}

pub fn role_from_bytes(b: &[u8]) -> u8 {
    match b {
        b"user" => ROLE_USER,
        b"assistant" => ROLE_ASSISTANT,
        b"toolResult" => ROLE_TOOL_RESULT,
        b"system" => ROLE_SYSTEM,
        b"bashExecution" => ROLE_BASH_EXECUTION,
        b"custom" => ROLE_CUSTOM,
        _ => ROLE_OTHER,
    }
}

pub fn role_str(r: u8) -> Option<&'static str> {
    match r {
        ROLE_USER => Some("user"),
        ROLE_ASSISTANT => Some("assistant"),
        ROLE_TOOL_RESULT => Some("toolResult"),
        ROLE_SYSTEM => Some("system"),
        ROLE_BASH_EXECUTION => Some("bashExecution"),
        ROLE_CUSTOM => Some("custom"),
        _ => None,
    }
}

pub fn thinking_from_bytes(b: &[u8]) -> u8 {
    match b {
        b"minimal" => THINK_MINIMAL,
        b"low" => THINK_LOW,
        b"medium" => THINK_MEDIUM,
        b"high" => THINK_HIGH,
        b"xhigh" => THINK_XHIGH,
        b"max" => THINK_MAX,
        _ => THINK_OFF,
    }
}

pub fn thinking_str(level: u8) -> &'static str {
    match level {
        THINK_MINIMAL => "minimal",
        THINK_LOW => "low",
        THINK_MEDIUM => "medium",
        THINK_HIGH => "high",
        THINK_XHIGH => "xhigh",
        THINK_MAX => "max",
        _ => "off",
    }
}

pub fn stop_reason_from_bytes(b: &[u8]) -> u8 {
    match b {
        b"stop" => STOP_STOP,
        b"length" => STOP_LENGTH,
        b"toolUse" => STOP_TOOL_USE,
        b"error" => STOP_ERROR,
        b"aborted" => STOP_ABORTED,
        _ => STOP_NONE,
    }
}

pub fn stop_reason_str(sr: u8) -> Option<&'static str> {
    match sr {
        STOP_STOP => Some("stop"),
        STOP_LENGTH => Some("length"),
        STOP_TOOL_USE => Some("toolUse"),
        STOP_ERROR => Some("error"),
        STOP_ABORTED => Some("aborted"),
        _ => None,
    }
}

pub fn special_kind_for_record(entry_type: u8, role: u8) -> Option<u8> {
    match entry_type {
        ETYPE_MESSAGE if role == ROLE_SYSTEM => Some(SPECIAL_SYSTEM_MSG),
        ETYPE_CUSTOM => Some(SPECIAL_CUSTOM),
        ETYPE_CUSTOM_MESSAGE => Some(SPECIAL_CUSTOM_MESSAGE),
        ETYPE_MODEL_CHANGE => Some(SPECIAL_MODEL_CHANGE),
        ETYPE_THINKING_LEVEL_CHANGE => Some(SPECIAL_THINKING_LEVEL_CHANGE),
        ETYPE_COMPACTION => Some(SPECIAL_COMPACTION),
        _ => None,
    }
}

#[inline]
fn parse_2d(b: &[u8], i: usize) -> Option<i64> {
    let d0 = b[i].wrapping_sub(b'0');
    let d1 = b[i + 1].wrapping_sub(b'0');
    if d0 <= 9 && d1 <= 9 {
        Some((d0 as i64) * 10 + (d1 as i64))
    } else {
        None
    }
}

#[inline]
fn parse_4d(b: &[u8], i: usize) -> Option<i64> {
    let a = parse_2d(b, i)?;
    let c = parse_2d(b, i + 2)?;
    Some(a * 100 + c)
}

#[inline]
pub fn parse_iso8601_ms(b: &[u8]) -> Option<i64> {
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let y = parse_4d(b, 0)?;
    let m = parse_2d(b, 5)?;
    let d = parse_2d(b, 8)?;
    let hh = parse_2d(b, 11)?;
    let mm = parse_2d(b, 14)?;
    let ss = parse_2d(b, 17)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let mut pos = 19;
    let mut ms: i64 = 0;
    if pos < b.len() && b[pos] == b'.' {
        pos += 1;
        let mut scale = 100i64;
        while pos < b.len() && b[pos].is_ascii_digit() {
            if scale > 0 {
                ms += ((b[pos] - b'0') as i64) * scale;
                scale /= 10;
            }
            pos += 1;
        }
    }
    let mut tz_offset_ms: i64 = 0;
    if pos < b.len() {
        match b[pos] {
            b'Z' | b'z' => {}
            b'+' | b'-' if pos + 6 <= b.len() && b[pos + 3] == b':' => {
                let sign = if b[pos] == b'+' { 1 } else { -1 };
                let th = parse_2d(b, pos + 1)?;
                let tm = parse_2d(b, pos + 4)?;
                tz_offset_ms = sign * (th * 3600 + tm * 60) * 1000;
            }
            _ => return None,
        }
    }
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3_600 + mm * 60 + ss;
    Some(secs * 1000 + ms - tz_offset_ms)
}

pub fn format_iso8601_ms(ts_ms: i64) -> String {
    if ts_ms == i64::MIN {
        return String::new();
    }
    let secs = ts_ms.div_euclid(1000);
    let ms = ts_ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hh = rem / 3_600;
    let mm = (rem % 3_600) / 60;
    let ss = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

pub fn compute_header_crc32(hdr_bytes: &[u8; IDX_HEADER_SIZE]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&hdr_bytes[0..44]);
    hasher.update(&hdr_bytes[48..IDX_HEADER_SIZE]);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_iso8601() {
        for s in [
            "2026-11-01T00:00:00.000Z",
            "2026-12-05T19:17:55.703Z",
            "1970-01-01T00:00:00.000Z",
            "2024-02-29T23:59:59.999Z",
        ] {
            let ms = parse_iso8601_ms(s.as_bytes()).unwrap();
            assert_eq!(format_iso8601_ms(ms), s);
        }
    }

    #[test]
    fn canonical_key_matches_platform_spec() {
        assert_eq!(
            canonical_key_for_platform("/home/xu/Sessions/A.jsonl", false),
            "/home/xu/Sessions/A.jsonl"
        );
        assert_eq!(
            canonical_key_for_platform(r"\\?\C:\Users\Xu/Sessions/A.jsonl", true),
            r"c:\users\xu\sessions\a.jsonl"
        );
        assert_eq!(
            canonical_key_for_platform(r"\\?\UNC\Server\Share/Dir/A.jsonl", true),
            r"\\server\share\dir\a.jsonl"
        );
    }

    #[test]
    fn header_and_sparse_slot_byte_offsets_match_mtsx_v1_1_spec() {
        let mut hdr = IdxHeader::decode(&[0u8; IDX_HEADER_SIZE]);
        hdr.magic = IDX_MAGIC;
        hdr.version = IDX_VERSION;
        hdr.header_size = IDX_HEADER_SIZE as u16;
        hdr.record_stride = IDX_RECORD_STRIDE as u16;
        hdr.flags = HFLAG_HAS_SPARSE_SPECIAL | HFLAG_HAS_THINKING_ENTRY;
        hdr.rollup_cost_total = 12.3456;
        hdr.pre_tail_cost_total = 9.8765;
        hdr.sparse_special_offset = 4096;
        hdr.sparse_special_count = 7;
        hdr.format_minor = IDX_FORMAT_MINOR_V1_1;
        let mut raw = hdr.encode();
        let crc = compute_header_crc32(&raw);
        hdr.header_crc32 = crc;
        raw[44..48].copy_from_slice(&crc.to_le_bytes());

        assert_eq!(&raw[0..4], b"MTSX");
        assert_eq!(u64::from_le_bytes(raw[280..288].try_into().unwrap()), 4096);
        assert_eq!(u32::from_le_bytes(raw[288..292].try_into().unwrap()), 7);
        assert_eq!(u16::from_le_bytes(raw[292..294].try_into().unwrap()), 1);
        assert_eq!(&raw[294..320], &[0u8; 26]);
        assert_eq!(IdxHeader::decode(&raw), hdr);

        let slot = SparseSlot {
            record_idx: 42,
            special_kind: SPECIAL_CUSTOM,
            slot_flags: SFLAG_ON_ACTIVE_BRANCH,
            intern_id: 9,
        };
        let sraw = slot.encode();
        assert_eq!(u32::from_le_bytes(sraw[0..4].try_into().unwrap()), 42);
        assert_eq!(sraw[4], 2);
        assert_eq!(sraw[5], 1);
        assert_eq!(u16::from_le_bytes(sraw[6..8].try_into().unwrap()), 9);
        assert_eq!(SparseSlot::decode(&sraw), slot);
    }
}
