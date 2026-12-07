use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use fancy_regex::Regex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MESSAGE_CACHE_GEN_CAP: usize = 2048;
const HEAP_MERGE_THRESHOLD: usize = 64;

#[derive(Deserialize)]
struct RawEncoderFile {
    bpe_ranks: String,
    pat_str: String,
}

#[derive(Deserialize)]
pub struct TokenCompareRequest {
    pub encoder_path: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
    #[serde(default)]
    pub absolute: bool,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct TokenCompareResponse {
    pub delta: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<usize>,
}

#[derive(Deserialize)]
pub struct TokenCountRequest {
    pub encoder_path: String,
    pub texts: Vec<String>,
    #[serde(default)]
    pub stop_after: Option<f64>,
    #[serde(default)]
    pub max_bpe_run: Option<usize>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct TokenCountResponse {
    pub total: usize,
    pub counts: Vec<usize>,
}

#[derive(Clone, Copy)]
struct RankSlot {
    offset: u32,
    len: u16,
    rank: u32,
}

/// Flat contiguous byte arena + open-addressed table (~2 allocations instead of ~200k `Box<[u8]>`).
pub(crate) struct BpeRanks {
    arena: Vec<u8>,
    slots: Vec<RankSlot>,
    mask: usize,
}

#[inline]
fn hash_token_bytes(bytes: &[u8]) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51afd7ed558ccd);
    h ^= h >> 33;
    h as usize
}

impl BpeRanks {
    fn from_entries(entries: Vec<(u32, u16, u32)>, arena: Vec<u8>) -> Self {
        let min_slots = (entries.len().saturating_mul(2)).max(16);
        let size = min_slots.next_power_of_two();
        let mask = size - 1;
        let mut slots = vec![
            RankSlot {
                offset: 0,
                len: 0,
                rank: 0,
            };
            size
        ];
        for (offset, len, rank) in entries {
            let key = &arena[offset as usize..offset as usize + len as usize];
            let mut idx = hash_token_bytes(key) & mask;
            loop {
                let s = &mut slots[idx];
                if s.len == 0 {
                    *s = RankSlot { offset, len, rank };
                    break;
                }
                if s.len == len
                    && &arena[s.offset as usize..s.offset as usize + s.len as usize] == key
                {
                    s.rank = rank;
                    break;
                }
                idx = (idx + 1) & mask;
            }
        }
        Self { arena, slots, mask }
    }

    #[inline]
    pub(crate) fn get(&self, key: &[u8]) -> Option<u32> {
        let len = key.len();
        if len == 0 || len > u16::MAX as usize {
            return None;
        }
        let len_u16 = len as u16;
        let mut idx = hash_token_bytes(key) & self.mask;
        loop {
            let s = self.slots[idx];
            if s.len == 0 {
                return None;
            }
            if s.len == len_u16 {
                let start = s.offset as usize;
                if &self.arena[start..start + len] == key {
                    return Some(s.rank);
                }
            }
            idx = (idx + 1) & self.mask;
        }
    }
}

pub struct BpeEncoder {
    ranks: BpeRanks,
    regex: Regex,
}

impl BpeEncoder {
    pub fn from_file(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read tiktoken encoder {}", path.display()))?;
        Self::from_json_str(&content)
    }

    pub fn from_json_str(content: &str) -> Result<Self> {
        let raw: RawEncoderFile =
            serde_json::from_str(content).context("failed to parse tiktoken encoder JSON")?;
        let ranks = parse_bpe_ranks(&raw.bpe_ranks)?;
        let regex = Regex::new(&raw.pat_str).context("failed to compile tiktoken pat_str regex")?;
        Ok(Self { ranks, regex })
    }

    /// Exact OpenAI tiktoken ordinary encoding token count (matches `encode_ordinary`
    /// and `encode(text, [], [])`).
    pub fn count_ordinary(&self, text: &str) -> Result<usize> {
        if text.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        for matched in self.regex.find_iter(text) {
            let piece = matched
                .context("regex split failed during BPE tokenization")?
                .as_str()
                .as_bytes();
            if self.ranks.get(piece).is_some() {
                total += 1;
            } else {
                total += byte_pair_count(&self.ranks, piece);
            }
        }
        Ok(total)
    }

    /// Same as `count_ordinary`, with optional `max_bpe_run` upper-bound guard:
    /// if any whitespace or non-whitespace run exceeds `max_bpe_run` UTF-16 code units,
    /// return UTF-8 byte length (matching `src/pi-session-recall/input-budget.ts`).
    pub fn count_ordinary_bounded(&self, text: &str, max_bpe_run: Option<usize>) -> Result<usize> {
        if let Some(limit) = max_bpe_run {
            if has_run_exceeding_utf16(text, limit) {
                return Ok(text.len());
            }
        }
        self.count_ordinary(text)
    }
}

/// Bounded two-generation cache (max 2 * MESSAGE_CACHE_GEN_CAP entries) that avoids
/// cross-session and delta-diff cache wipes while keeping daemon RAM strictly capped.
struct BoundedMessageCache {
    hot: FxHashMap<[u8; 32], usize>,
    cold: FxHashMap<[u8; 32], usize>,
}

impl BoundedMessageCache {
    fn new() -> Self {
        Self {
            hot: FxHashMap::default(),
            cold: FxHashMap::default(),
        }
    }

    fn get(&mut self, key: &[u8; 32]) -> Option<usize> {
        if let Some(&v) = self.hot.get(key) {
            return Some(v);
        }
        if let Some(&v) = self.cold.get(key) {
            self.insert(*key, v);
            return Some(v);
        }
        None
    }

    fn insert(&mut self, key: [u8; 32], val: usize) {
        if self.hot.len() >= MESSAGE_CACHE_GEN_CAP && !self.hot.contains_key(&key) {
            self.cold = std::mem::take(&mut self.hot);
        }
        self.hot.insert(key, val);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        let mut count = self.hot.len();
        for k in self.cold.keys() {
            if !self.hot.contains_key(k) {
                count += 1;
            }
        }
        count
    }
}

struct CachedEncoder {
    encoder: Arc<BpeEncoder>,
    message_cache: Mutex<BoundedMessageCache>,
}

impl CachedEncoder {
    fn count_cached(&self, key: [u8; 32], text: &str) -> Result<usize> {
        {
            let mut cache = self.message_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&key) {
                return Ok(cached);
            }
        }
        // Run BPE completely outside the mutex so concurrent daemon threads scale in parallel.
        let counted = self.encoder.count_ordinary(text)?;
        {
            let mut cache = self.message_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(key, counted);
        }
        Ok(counted)
    }
}

pub struct BpeService {
    encoders: Mutex<HashMap<PathBuf, Arc<CachedEncoder>>>,
}

impl BpeService {
    pub fn new() -> Self {
        Self {
            encoders: Mutex::new(HashMap::new()),
        }
    }

    fn get_or_load(&self, encoder_path: &str) -> Result<Arc<CachedEncoder>> {
        let path = PathBuf::from(encoder_path);
        {
            let guard = self.encoders.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&path) {
                return Ok(Arc::clone(existing));
            }
        }
        let loaded = Arc::new(CachedEncoder {
            encoder: Arc::new(BpeEncoder::from_file(&path)?),
            message_cache: Mutex::new(BoundedMessageCache::new()),
        });
        let mut guard = self.encoders.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(path).or_insert_with(|| Arc::clone(&loaded));
        Ok(Arc::clone(entry))
    }

    pub fn token_compare(&self, req: TokenCompareRequest) -> Result<TokenCompareResponse> {
        let entry = self.get_or_load(&req.encoder_path)?;

        let response = if req.absolute {
            let before = count_messages_cached(&entry, &req.before)?;
            let after = count_messages_cached(&entry, &req.after)?;
            let delta = (before as i64) - (after as i64);
            TokenCompareResponse {
                delta,
                before: Some(before),
                after: Some(after),
            }
        } else {
            let mut remaining: FxHashMap<[u8; 32], (&str, i64)> =
                FxHashMap::with_capacity_and_hasher(
                    req.before.len() + req.after.len(),
                    Default::default(),
                );
            for text in &req.before {
                let key = sha256_bytes(text.as_bytes());
                remaining
                    .entry(key)
                    .and_modify(|(_, copies)| *copies += 1)
                    .or_insert((text.as_str(), 1));
            }
            for text in &req.after {
                let key = sha256_bytes(text.as_bytes());
                remaining
                    .entry(key)
                    .and_modify(|(_, copies)| *copies -= 1)
                    .or_insert((text.as_str(), -1));
            }
            let mut delta = 0i64;
            for (key, (text, copies)) in remaining {
                if copies == 0 {
                    continue;
                }
                let tokens = entry.count_cached(key, text)?;
                delta += copies * (tokens as i64);
            }
            TokenCompareResponse {
                delta,
                before: None,
                after: None,
            }
        };

        Ok(response)
    }

    pub fn token_count(&self, req: TokenCountRequest) -> Result<TokenCountResponse> {
        let entry = self.get_or_load(&req.encoder_path)?;
        let mut total = 0usize;
        let mut counts = Vec::with_capacity(req.texts.len());
        for text in &req.texts {
            let count = entry
                .encoder
                .count_ordinary_bounded(text, req.max_bpe_run)?;
            total += count;
            counts.push(count);
            if let Some(stop) = req.stop_after {
                if (total as f64) > stop {
                    break;
                }
            }
        }
        Ok(TokenCountResponse { total, counts })
    }
}

fn count_messages_cached(entry: &CachedEncoder, messages: &[String]) -> Result<usize> {
    let mut sum = 0usize;
    for text in messages {
        let key = sha256_bytes(text.as_bytes());
        sum += entry.count_cached(key, text)?;
    }
    Ok(sum)
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn has_run_exceeding_utf16(text: &str, max_run: usize) -> bool {
    // UTF-8 byte length is always >= UTF-16 code unit length.
    if text.len() <= max_run {
        return false;
    }
    let mut run_len = 0usize;
    let mut prev_ws: Option<bool> = None;
    for ch in text.chars() {
        let ws = ch.is_whitespace();
        if prev_ws == Some(ws) {
            run_len += ch.len_utf16();
        } else {
            prev_ws = Some(ws);
            run_len = ch.len_utf16();
        }
        if run_len > max_run {
            return true;
        }
    }
    false
}

/// Parses both `dqbd/tiktoken` compressed format (`! <start_rank> <b64> <b64> ...`)
/// and standard `.tiktoken` line format (`<b64> <rank>`).
fn parse_bpe_ranks(bpe_ranks: &str) -> Result<BpeRanks> {
    let capacity = if bpe_ranks.len() > 1_500_000 {
        205_000
    } else if bpe_ranks.len() > 500_000 {
        105_000
    } else {
        4096
    };
    let mut entries: Vec<(u32, u16, u32)> = Vec::with_capacity(capacity);
    let mut arena: Vec<u8> = Vec::with_capacity(capacity * 8);
    let mut decode_buf = Vec::with_capacity(64);

    let mut push_token = |token: &[u8], rank: u32| -> Result<()> {
        ensure!(
            !token.is_empty() && token.len() <= u16::MAX as usize,
            "invalid bpe token length at rank {rank}"
        );
        let offset = u32::try_from(arena.len()).context("bpe arena overflow")?;
        arena.extend_from_slice(token);
        entries.push((offset, token.len() as u16, rank));
        Ok(())
    };

    for line in bpe_ranks.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_ascii_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if first == "!" {
            let start_str = parts
                .next()
                .context("compressed bpe_ranks line missing starting rank")?;
            let mut rank: u32 = start_str
                .parse()
                .with_context(|| format!("invalid bpe start rank: {start_str}"))?;
            for b64 in parts {
                decode_buf.clear();
                BASE64_STANDARD
                    .decode_vec(b64, &mut decode_buf)
                    .with_context(|| format!("invalid base64 token at rank {rank}"))?;
                push_token(&decode_buf, rank)?;
                rank = rank
                    .checked_add(1)
                    .context("bpe rank overflow in compressed line")?;
            }
        } else {
            let rank_str = parts
                .next()
                .context("bpe_ranks line missing rank value")?;
            if parts.next().is_some() {
                bail!("unexpected extra tokens on standard bpe_ranks line");
            }
            let rank: u32 = rank_str
                .parse()
                .with_context(|| format!("invalid bpe rank: {rank_str}"))?;
            decode_buf.clear();
            BASE64_STANDARD
                .decode_vec(first, &mut decode_buf)
                .with_context(|| format!("invalid base64 token at rank {rank}"))?;
            push_token(&decode_buf, rank)?;
        }
    }

    Ok(BpeRanks::from_entries(entries, arena))
}

/// Exact OpenAI tiktoken byte-pair merge algorithm, returning token count for `piece`.
fn byte_pair_count(ranks: &BpeRanks, piece: &[u8]) -> usize {
    if piece.len() < 2 {
        return piece.len();
    }
    if piece.len() > HEAP_MERGE_THRESHOLD {
        return byte_pair_count_heap(ranks, piece);
    }
    byte_pair_count_linear(ranks, piece)
}

fn byte_pair_count_linear(ranks: &BpeRanks, piece: &[u8]) -> usize {
    let mut parts: Vec<(usize, u32)> = Vec::with_capacity(piece.len() + 1);
    let mut min_rank: (u32, usize) = (u32::MAX, usize::MAX);

    for i in 0..piece.len() - 1 {
        let rank = ranks.get(&piece[i..i + 2]).unwrap_or(u32::MAX);
        if rank < min_rank.0 {
            min_rank = (rank, i);
        }
        parts.push((i, rank));
    }
    parts.push((piece.len() - 1, u32::MAX));
    parts.push((piece.len(), u32::MAX));

    let get_rank = |parts: &[(usize, u32)], i: usize| -> u32 {
        if i + 3 < parts.len() {
            ranks
                .get(&piece[parts[i].0..parts[i + 3].0])
                .unwrap_or(u32::MAX)
        } else {
            u32::MAX
        }
    };

    while min_rank.0 != u32::MAX {
        let i = min_rank.1;
        if i > 0 {
            parts[i - 1].1 = get_rank(&parts, i - 1);
        }
        parts[i].1 = get_rank(&parts, i);
        parts.remove(i + 1);

        min_rank = (u32::MAX, usize::MAX);
        for (idx, &(_, rank)) in parts[..parts.len() - 1].iter().enumerate() {
            if rank < min_rank.0 {
                min_rank = (rank, idx);
            }
        }
    }

    parts.len() - 1
}

/// O(L log L) exact BPE merge using doubly-linked node indices + min-heap with leftmost tie-breaking.
fn byte_pair_count_heap(ranks: &BpeRanks, piece: &[u8]) -> usize {
    const NONE: usize = usize::MAX;
    let n = piece.len();
    let mut prev: Vec<usize> = Vec::with_capacity(n + 1);
    let mut next: Vec<usize> = Vec::with_capacity(n + 1);
    let mut cur_rank: Vec<u32> = vec![u32::MAX; n + 1];
    let mut alive: Vec<bool> = vec![true; n + 1];
    let mut heap: BinaryHeap<Reverse<(u32, usize)>> = BinaryHeap::with_capacity(n);

    for i in 0..=n {
        prev.push(if i == 0 { NONE } else { i - 1 });
        next.push(if i == n { NONE } else { i + 1 });
    }
    for i in 0..n - 1 {
        let r = ranks.get(&piece[i..i + 2]).unwrap_or(u32::MAX);
        cur_rank[i] = r;
        if r != u32::MAX {
            heap.push(Reverse((r, i)));
        }
    }

    let mut tokens = n;
    while let Some(Reverse((r, i))) = heap.pop() {
        if !alive[i] || cur_rank[i] != r {
            continue;
        }
        let j = next[i];
        if j >= n || !alive[j] {
            continue;
        }
        let k = next[j];
        alive[j] = false;
        next[i] = k;
        prev[k] = i;
        tokens -= 1;

        let new_rank_i = if k < n {
            let after_k = next[k];
            ranks.get(&piece[i..after_k]).unwrap_or(u32::MAX)
        } else {
            u32::MAX
        };
        cur_rank[i] = new_rank_i;
        if new_rank_i != u32::MAX {
            heap.push(Reverse((new_rank_i, i)));
        }

        let p = prev[i];
        if p != NONE {
            let new_rank_p = ranks.get(&piece[p..k]).unwrap_or(u32::MAX);
            cur_rank[p] = new_rank_p;
            if new_rank_p != u32::MAX {
                heap.push(Reverse((new_rank_p, p)));
            }
        }
    }

    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_encoder() -> BpeEncoder {
        // Ranks: single bytes 'a'=0, 'b'=1, 'c'=2, 'd'=3, ' '=4; merges: "ab"=5, "bc"=6, "abc"=7, "cd"=8
        let bpe_ranks = [
            "! 0 YQ== Yg== Yw== ZA== IA== YWI= YmM= YWJj Y2Q=",
        ]
        .join("\n");
        let json = serde_json::json!({
            "bpe_ranks": bpe_ranks,
            "special_tokens": { "<|endoftext|>": 99 },
            "pat_str": r"\S+|\s+"
        })
        .to_string();
        BpeEncoder::from_json_str(&json).unwrap()
    }

    #[test]
    fn parses_compressed_and_standard_bpe_ranks() {
        let standard = "YQ== 0\nYg== 1\nYWI= 2\n";
        let ranks = parse_bpe_ranks(standard).unwrap();
        assert_eq!(ranks.get(b"a"), Some(0));
        assert_eq!(ranks.get(b"b"), Some(1));
        assert_eq!(ranks.get(b"ab"), Some(2));

        let compressed = "! 0 YQ== Yg==\n! 10 YWI=\n";
        let ranks2 = parse_bpe_ranks(compressed).unwrap();
        assert_eq!(ranks2.get(b"a"), Some(0));
        assert_eq!(ranks2.get(b"b"), Some(1));
        assert_eq!(ranks2.get(b"ab"), Some(10));
    }

    #[test]
    fn byte_pair_merges_lowest_rank_first_and_heap_matches_linear() {
        let enc = synthetic_encoder();
        // "abcd": pairs ab(5), bc(6), cd(8) -> merge ab(5) -> pairs abc(7), cd(8) -> merge abc(7) -> ["abc", "d"] = 2 tokens
        assert_eq!(enc.count_ordinary("abcd").unwrap(), 2);
        assert_eq!(enc.count_ordinary("ab cd").unwrap(), 3);
        assert_eq!(enc.count_ordinary("").unwrap(), 0);

        let patterns = [
            "abcd".repeat(30),
            "abcbcdabcd".repeat(25),
            "aaaaabbbbbcccccddddd".repeat(12),
            "ab".repeat(200),
            "cdabbcabcd".repeat(40),
        ];
        for p in &patterns {
            assert_eq!(
                byte_pair_count_heap(&enc.ranks, p.as_bytes()),
                byte_pair_count_linear(&enc.ranks, p.as_bytes()),
                "heap and linear BPE mismatch on len={}",
                p.len()
            );
        }
    }

    #[test]
    fn max_bpe_run_returns_utf8_byte_upper_bound() {
        let enc = synthetic_encoder();
        // 10-char run exceeds max_bpe_run=8 -> returns UTF-8 byte length (10)
        assert_eq!(enc.count_ordinary_bounded("aaaaaaaaaa", Some(8)).unwrap(), 10);
        // Split runs of 4 chars + space + 4 chars do not exceed 8
        assert_eq!(enc.count_ordinary_bounded("abcd abcd", Some(8)).unwrap(), 5);
    }

    #[test]
    fn token_compare_cancels_identical_messages_and_retains_bounded_cache() {
        let dir = std::env::temp_dir().join(format!(
            "metis-helper-bpe-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let enc_path = dir.join("enc.json");
        let json = serde_json::json!({
            "bpe_ranks": "! 0 YQ== Yg== Yw== ZA== IA== YWI= YmM= YWJj Y2Q=",
            "special_tokens": {},
            "pat_str": r"\S+|\s+"
        })
        .to_string();
        fs::write(&enc_path, json).unwrap();

        let svc = BpeService::new();
        let path_str = enc_path.to_string_lossy().into_owned();

        // Identical messages cancel cleanly; "abcd" = 2 tokens, "ab" = 1 token -> delta = 1
        let res = svc
            .token_compare(TokenCompareRequest {
                encoder_path: path_str.clone(),
                before: vec!["ab cd".into(), "abcd".into()],
                after: vec!["ab cd".into(), "ab".into()],
                absolute: false,
            })
            .unwrap();
        assert_eq!(
            res,
            TokenCompareResponse {
                delta: 1,
                before: None,
                after: None
            }
        );

        // Absolute mode populates before & after without wiping prior entries
        let abs = svc
            .token_compare(TokenCompareRequest {
                encoder_path: path_str.clone(),
                before: vec!["ab cd".into()],
                after: vec!["ab".into()],
                absolute: true,
            })
            .unwrap();
        assert_eq!(
            abs,
            TokenCompareResponse {
                delta: 2,
                before: Some(3),
                after: Some(1)
            }
        );

        // Bounded cache retains prior "abcd" alongside "ab cd" and "ab" (3 entries total)
        let guard = svc.encoders.lock().unwrap();
        let entry = guard.get(&enc_path).unwrap();
        assert_eq!(entry.message_cache.lock().unwrap().len(), 3);
        drop(guard);

        // stop_after stops early in token_count
        let counted = svc
            .token_count(TokenCountRequest {
                encoder_path: path_str,
                texts: vec!["ab cd".into(), "abcd".into(), "ab".into()],
                stop_after: Some(3.0),
                max_bpe_run: Some(8192),
            })
            .unwrap();
        assert_eq!(counted.total, 5);
        assert_eq!(counted.counts, vec![3, 2]);

        let _ = fs::remove_file(&enc_path);
        let _ = fs::remove_dir(&dir);
    }
}
