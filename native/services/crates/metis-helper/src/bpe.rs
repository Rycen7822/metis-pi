use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use fancy_regex::Regex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct RawEncoderFile {
    bpe_ranks: String,
    #[serde(default)]
    #[allow(dead_code)]
    special_tokens: HashMap<String, u32>,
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

pub struct BpeEncoder {
    ranks: FxHashMap<Box<[u8]>, u32>,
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
            if self.ranks.contains_key(piece) {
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

struct CachedEncoder {
    encoder: BpeEncoder,
    message_cache: FxHashMap<[u8; 32], usize>,
}

pub struct BpeService {
    encoders: HashMap<PathBuf, CachedEncoder>,
}

impl BpeService {
    pub fn new() -> Self {
        Self {
            encoders: HashMap::new(),
        }
    }

    fn get_or_load(&mut self, encoder_path: &str) -> Result<&mut CachedEncoder> {
        let path = PathBuf::from(encoder_path);
        if !self.encoders.contains_key(&path) {
            let encoder = BpeEncoder::from_file(&path)?;
            self.encoders.insert(
                path.clone(),
                CachedEncoder {
                    encoder,
                    message_cache: FxHashMap::default(),
                },
            );
        }
        Ok(self.encoders.get_mut(&path).expect("encoder was just inserted"))
    }

    pub fn token_compare(&mut self, req: TokenCompareRequest) -> Result<TokenCompareResponse> {
        let entry = self.get_or_load(&req.encoder_path)?;
        let mut used: HashSet<[u8; 32]> = HashSet::with_capacity(req.before.len() + req.after.len());

        let response = if req.absolute {
            let before = count_messages_cached(
                &entry.encoder,
                &mut entry.message_cache,
                &req.before,
                &mut used,
            )?;
            let after = count_messages_cached(
                &entry.encoder,
                &mut entry.message_cache,
                &req.after,
                &mut used,
            )?;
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
                used.insert(key);
                remaining
                    .entry(key)
                    .and_modify(|(_, copies)| *copies += 1)
                    .or_insert((text.as_str(), 1));
            }
            for text in &req.after {
                let key = sha256_bytes(text.as_bytes());
                used.insert(key);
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
                let tokens = match entry.message_cache.get(&key) {
                    Some(&cached) => cached,
                    None => {
                        let counted = entry.encoder.count_ordinary(text)?;
                        entry.message_cache.insert(key, counted);
                        counted
                    }
                };
                delta += copies * (tokens as i64);
            }
            TokenCompareResponse {
                delta,
                before: None,
                after: None,
            }
        };

        entry.message_cache.retain(|k, _| used.contains(k));
        Ok(response)
    }

    pub fn token_count(&mut self, req: TokenCountRequest) -> Result<TokenCountResponse> {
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

fn count_messages_cached(
    encoder: &BpeEncoder,
    cache: &mut FxHashMap<[u8; 32], usize>,
    messages: &[String],
    used: &mut HashSet<[u8; 32]>,
) -> Result<usize> {
    let mut sum = 0usize;
    for text in messages {
        let key = sha256_bytes(text.as_bytes());
        used.insert(key);
        let tokens = match cache.get(&key) {
            Some(&cached) => cached,
            None => {
                let counted = encoder.count_ordinary(text)?;
                cache.insert(key, counted);
                counted
            }
        };
        sum += tokens;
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
fn parse_bpe_ranks(bpe_ranks: &str) -> Result<FxHashMap<Box<[u8]>, u32>> {
    let capacity = if bpe_ranks.len() > 1_500_000 {
        205_000
    } else if bpe_ranks.len() > 500_000 {
        105_000
    } else {
        4096
    };
    let mut ranks: FxHashMap<Box<[u8]>, u32> =
        FxHashMap::with_capacity_and_hasher(capacity, Default::default());
    let mut decode_buf = Vec::with_capacity(64);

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
                ranks.insert(decode_buf.as_slice().into(), rank);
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
            ranks.insert(decode_buf.as_slice().into(), rank);
        }
    }

    Ok(ranks)
}

/// Exact OpenAI tiktoken byte-pair merge algorithm, returning token count for `piece`.
fn byte_pair_count(ranks: &FxHashMap<Box<[u8]>, u32>, piece: &[u8]) -> usize {
    if piece.len() < 2 {
        return piece.len();
    }

    let mut parts: Vec<(usize, u32)> = Vec::with_capacity(piece.len() + 1);
    let mut min_rank: (u32, usize) = (u32::MAX, usize::MAX);

    for i in 0..piece.len() - 1 {
        let rank = ranks.get(&piece[i..i + 2]).copied().unwrap_or(u32::MAX);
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
                .copied()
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
        assert_eq!(ranks.get(b"a".as_slice()), Some(&0));
        assert_eq!(ranks.get(b"b".as_slice()), Some(&1));
        assert_eq!(ranks.get(b"ab".as_slice()), Some(&2));

        let compressed = "! 0 YQ== Yg==\n! 10 YWI=\n";
        let ranks2 = parse_bpe_ranks(compressed).unwrap();
        assert_eq!(ranks2.get(b"a".as_slice()), Some(&0));
        assert_eq!(ranks2.get(b"b".as_slice()), Some(&1));
        assert_eq!(ranks2.get(b"ab".as_slice()), Some(&10));
    }

    #[test]
    fn byte_pair_merges_lowest_rank_first() {
        let enc = synthetic_encoder();
        // "abcd": pairs ab(5), bc(6), cd(8) -> merge ab(5) -> pairs abc(7), cd(8) -> merge abc(7) -> ["abc", "d"] = 2 tokens
        assert_eq!(enc.count_ordinary("abcd").unwrap(), 2);
        // "ab cd": "ab"(1) + " "(1) + "cd"(1) = 3 tokens
        assert_eq!(enc.count_ordinary("ab cd").unwrap(), 3);
        assert_eq!(enc.count_ordinary("").unwrap(), 0);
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
    fn token_compare_cancels_identical_messages_and_evicts_unused_cache() {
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

        let mut svc = BpeService::new();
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

        // Absolute mode populates before & after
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

        // Unused message hashes were evicted from message_cache
        let entry = svc.encoders.get(&enc_path).unwrap();
        assert_eq!(entry.message_cache.len(), 2);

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
