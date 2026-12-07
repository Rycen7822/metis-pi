//! Zero-copy mmap WordPiece fast path with strict header allowlist and lazy HF fallback.
use crate::{Result, mmap::map_bounded};
use memmap2::Mmap;
use serde::Deserialize;
use std::{path::Path, sync::OnceLock};

// Fixed WordPiece dispatch avoids ModelWrapper's intermediate JSON tree when fallback is needed.
type FixedTokenizer = tokenizers::TokenizerImpl<
    tokenizers::models::wordpiece::WordPiece,
    tokenizers::normalizers::NormalizerWrapper,
    tokenizers::pre_tokenizers::PreTokenizerWrapper,
    tokenizers::processors::PostProcessorWrapper,
    tokenizers::decoders::DecoderWrapper,
>;

// Compact 8-byte open-addressed hash slot referencing mmap json or escape_arena bytes:
//   bit 31      : 0 = mmap json slice, 1 = escape_arena slice
//   bits 23..30 : byte length (1..=255), 0 = empty slot
//   bits 0..22  : byte offset (< 8 MiB)
#[derive(Clone, Copy)]
struct Slot {
    meta: u32,
    id: u32,
}

const ESCAPE_BIT: u32 = 1 << 31;
const LEN_MASK: u32 = 0x7F80_0000;
const OFF_MASK: u32 = (1 << 23) - 1;
const MAX_FAST_JSON_BYTES: usize = 1 << 23;

#[derive(Deserialize)]
struct TokenizerMeta {
    normalizer: Option<NormalizerMeta>,
    pre_tokenizer: Option<PreTokenizerMeta>,
    post_processor: Option<PostProcessorMeta>,
    truncation: Option<TruncationMeta>,
    #[serde(default)]
    added_tokens: Vec<AddedTokenMeta>,
    model: ModelMeta,
}

#[derive(Deserialize)]
struct NormalizerMeta {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    clean_text: bool,
    #[serde(default)]
    handle_chinese_chars: bool,
    strip_accents: Option<bool>,
    #[serde(default)]
    lowercase: bool,
}

#[derive(Deserialize)]
struct PreTokenizerMeta {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct PostProcessorMeta {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct TruncationMeta {
    direction: String,
    max_length: usize,
    strategy: String,
    stride: usize,
}

#[derive(Deserialize)]
struct AddedTokenMeta {
    content: String,
    #[serde(default)]
    normalized: bool,
    #[serde(default)]
    single_word: bool,
    #[serde(default)]
    lstrip: bool,
    #[serde(default)]
    rstrip: bool,
}

#[derive(Deserialize)]
struct ModelMeta {
    #[serde(rename = "type")]
    kind: String,
    unk_token: String,
    continuing_subword_prefix: String,
    max_input_chars_per_word: usize,
}

struct FastTable {
    escape_arena: Vec<u8>,
    slots: Vec<Slot>,
    mask: usize,
    unk_id: u32,
    single_ascii: [u32; 128],
    max_input_chars: usize,
    limit: usize,
    added_tokens: Vec<String>,
    added_first_mask: u128,
}

pub struct WordPieceTokenizer {
    json: Mmap,
    disable_truncation: bool,
    fast: Option<FastTable>,
    fallback: OnceLock<FixedTokenizer>,
}

impl WordPieceTokenizer {
    pub fn open(path: &Path, max_bytes: usize, disable_truncation: bool) -> Result<Self> {
        let json = map_bounded(path, 1, max_bytes, "Unsupported WordPiece tokenizer artifact")?;
        let fast = build_fast_table(&json, disable_truncation);
        let fallback = OnceLock::new();
        if fast.is_none() {
            let tok = parse_fallback(&json, disable_truncation)?;
            let _ = fallback.set(tok);
        }
        Ok(Self {
            json,
            disable_truncation,
            fast,
            fallback,
        })
    }

    pub fn token_to_id(&self, token: &str) -> Option<u32> {
        if let Some(fast) = &self.fast {
            return fast.get(&self.json, token.as_bytes());
        }
        self.fallback.get().and_then(|tok| tok.token_to_id(token))
    }

    /// Encodes `text` with `add_special_tokens = false`, bit-exact with HF `encode_fast`.
    pub fn encode(&self, text: &str) -> Result<Vec<u32>> {
        if let Some(fast) = &self.fast
            && let Some(ids) = fast.encode_segments(&self.json, &[text])
        {
            return Ok(ids);
        }
        let tok = self.fallback_tokenizer()?;
        Ok(tok.encode_fast(text, false)?.get_ids().to_vec())
    }

    /// Encodes `"{path}\n{content}"` without intermediate allocation on the fast path.
    pub fn encode_pair(&self, path: &str, content: &str) -> Result<Vec<u32>> {
        if let Some(fast) = &self.fast
            && let Some(ids) = fast.encode_segments(&self.json, &[path, content])
        {
            return Ok(ids);
        }
        let text = format!("{path}\n{content}");
        let tok = self.fallback_tokenizer()?;
        Ok(tok.encode_fast(text, false)?.get_ids().to_vec())
    }

    fn fallback_tokenizer(&self) -> Result<&FixedTokenizer> {
        if let Some(tok) = self.fallback.get() {
            return Ok(tok);
        }
        let tok = parse_fallback(&self.json, self.disable_truncation)?;
        let _ = self.fallback.set(tok);
        Ok(self.fallback.get().expect("initialized fallback tokenizer"))
    }
}

fn parse_fallback(json: &[u8], disable_truncation: bool) -> Result<FixedTokenizer> {
    let mut tok: FixedTokenizer = std::str::from_utf8(json)?.parse()?;
    if disable_truncation {
        tok.with_truncation(None)?;
    }
    tok.with_padding(None);
    Ok(tok)
}

#[inline(always)]
fn fast_hash(bytes: &[u8]) -> u64 {
    let mut h = (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut chunks = bytes.chunks_exact(4);
    for c in &mut chunks {
        let v = u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) as u64;
        h = (h ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    for &b in chunks.remainder() {
        h = (h ^ (b as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    h ^ (h >> 32)
}

fn find_vocab_bounds(bytes: &[u8]) -> Option<(usize, usize)> {
    let needle = b"\"vocab\"";
    let pos = bytes.windows(needle.len()).position(|w| w == needle)?;
    let mut open = pos + needle.len();
    while open < bytes.len() && bytes[open] != b'{' {
        open += 1;
    }
    if open >= bytes.len() {
        return None;
    }
    let mut i = open + 1;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == b'}' {
            return Some((open, i));
        }
        i += 1;
    }
    None
}

fn build_fast_table(bytes: &[u8], disable_truncation: bool) -> Option<FastTable> {
    if bytes.len() >= MAX_FAST_JSON_BYTES {
        return None;
    }
    let (vocab_open, vocab_close) = find_vocab_bounds(bytes)?;

    // Parse everything except the vocab body (~1 KiB) to strictly verify the pipeline allowlist.
    let mut stripped = Vec::with_capacity(bytes.len() - (vocab_close - vocab_open) + 2);
    stripped.extend_from_slice(&bytes[..vocab_open + 1]);
    stripped.extend_from_slice(&bytes[vocab_close..]);
    let meta: TokenizerMeta = serde_json::from_slice(&stripped).ok()?;

    let norm = meta.normalizer?;
    let pre = meta.pre_tokenizer?;
    if norm.kind != "BertNormalizer"
        || !norm.clean_text
        || !norm.handle_chinese_chars
        || !norm.lowercase
        || norm.strip_accents == Some(false)
        || pre.kind != "BertPreTokenizer"
        || meta
            .post_processor
            .as_ref()
            .is_some_and(|p| p.kind != "TemplateProcessing")
        || meta.model.kind != "WordPiece"
        || meta.model.continuing_subword_prefix != "##"
        || meta.model.max_input_chars_per_word == 0
        || meta.model.max_input_chars_per_word > 100
    {
        return None;
    }
    let limit = if disable_truncation {
        usize::MAX
    } else {
        match meta.truncation {
            None => usize::MAX,
            Some(t)
                if t.direction == "Right"
                    && t.strategy == "LongestFirst"
                    && t.stride == 0
                    && t.max_length > 0 =>
            {
                t.max_length
            }
            Some(_) => return None,
        }
    };

    let mut added_tokens = Vec::with_capacity(meta.added_tokens.len());
    let mut added_first_mask = 0u128;
    for token in meta.added_tokens {
        if token.content.is_empty()
            || token.content.contains('\n')
            || token.normalized
            || token.single_word
            || token.lstrip
            || token.rstrip
        {
            return None;
        }
        let first = *token.content.as_bytes().first()?;
        if first >= 128 {
            return None;
        }
        added_first_mask |= 1u128 << first;
        added_tokens.push(token.content);
    }

    let est_entries = ((vocab_close - vocab_open) / 22).max(256);
    let mut cap = (est_entries * 2).next_power_of_two();
    let mut slots = vec![Slot { meta: 0, id: 0 }; cap];
    let mut mask = cap - 1;
    let mut escape_arena = Vec::with_capacity(4096);
    let mut unk_id = u32::MAX;
    let unk_bytes = meta.model.unk_token.as_bytes();
    let mut count = 0usize;

    let mut i = vocab_open + 1;
    while i < vocab_close {
        while i < vocab_close && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= vocab_close {
            break;
        }
        if bytes[i] != b'"' {
            return None;
        }
        i += 1;
        let start = i;
        let mut has_escape = false;
        while i < vocab_close && bytes[i] != b'"' {
            if bytes[i] == b'\\' {
                has_escape = true;
                i += 2;
            } else {
                i += 1;
            }
        }
        if i >= vocab_close {
            return None;
        }
        let end = i;
        i += 1;
        while i < vocab_close && bytes[i] != b':' {
            i += 1;
        }
        if i >= vocab_close {
            return None;
        }
        i += 1;
        while i < vocab_close && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let id_start = i;
        let mut id = 0u32;
        while i < vocab_close && bytes[i].is_ascii_digit() {
            id = id.checked_mul(10)?.checked_add((bytes[i] - b'0') as u32)?;
            i += 1;
        }
        if i == id_start {
            return None;
        }

        let (key_slice, slot_meta): (&[u8], u32) = if !has_escape {
            let slice = &bytes[start..end];
            if slice.is_empty() || slice.len() > 255 {
                return None;
            }
            (slice, ((slice.len() as u32) << 23) | (start as u32))
        } else {
            let decoded: String = serde_json::from_slice(&bytes[start - 1..=end]).ok()?;
            let sb = decoded.as_bytes();
            if sb.is_empty()
                || sb.len() > 255
                || escape_arena.len() + sb.len() >= MAX_FAST_JSON_BYTES
            {
                return None;
            }
            let off = escape_arena.len();
            escape_arena.extend_from_slice(sb);
            (
                &escape_arena[off..off + sb.len()],
                ESCAPE_BIT | ((sb.len() as u32) << 23) | (off as u32),
            )
        };

        if key_slice == unk_bytes {
            unk_id = id;
        }
        count += 1;
        if count * 2 >= cap {
            cap *= 2;
            mask = cap - 1;
            let mut next = vec![Slot { meta: 0, id: 0 }; cap];
            for old in slots {
                if old.meta != 0 {
                    insert_slot(
                        &mut next,
                        mask,
                        slot_slice(bytes, &escape_arena, old.meta),
                        old,
                    );
                }
            }
            slots = next;
        }
        insert_slot(&mut slots, mask, key_slice, Slot { meta: slot_meta, id });
    }
    if unk_id == u32::MAX {
        return None;
    }

    let mut table = FastTable {
        escape_arena,
        slots,
        mask,
        unk_id,
        single_ascii: [unk_id; 128],
        max_input_chars: meta.model.max_input_chars_per_word,
        limit,
        added_tokens,
        added_first_mask,
    };
    for b in b'!'..=b'~' {
        let lb = [b.to_ascii_lowercase()];
        table.single_ascii[b as usize] = table.get(bytes, &lb).unwrap_or(unk_id);
    }
    Some(table)
}

#[inline(always)]
fn insert_slot(slots: &mut [Slot], mask: usize, key: &[u8], slot: Slot) {
    let mut dst = (fast_hash(key) as usize) & mask;
    while slots[dst].meta != 0 {
        dst = (dst + 1) & mask;
    }
    slots[dst] = slot;
}

#[inline(always)]
fn slot_slice<'a>(json: &'a [u8], arena: &'a [u8], meta: u32) -> &'a [u8] {
    let len = ((meta & LEN_MASK) >> 23) as usize;
    let off = (meta & OFF_MASK) as usize;
    if (meta & ESCAPE_BIT) == 0 {
        &json[off..off + len]
    } else {
        &arena[off..off + len]
    }
}

impl FastTable {
    #[inline(always)]
    fn get(&self, json: &[u8], key: &[u8]) -> Option<u32> {
        let len = key.len();
        if len == 0 || len > 255 {
            return None;
        }
        let len_shifted = (len as u32) << 23;
        let mut idx = (fast_hash(key) as usize) & self.mask;
        loop {
            let slot = self.slots[idx];
            if slot.meta == 0 {
                return None;
            }
            if (slot.meta & LEN_MASK) == len_shifted
                && slot_slice(json, &self.escape_arena, slot.meta) == key
            {
                return Some(slot.id);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn encode_segments(&self, json: &[u8], segments: &[&str]) -> Option<Vec<u32>> {
        let mut total_bytes = 0usize;
        for &text in segments {
            let bytes = text.as_bytes();
            if !self.added_tokens.is_empty() {
                for (at, &b) in bytes.iter().enumerate() {
                    if b < 128
                        && (self.added_first_mask & (1u128 << b)) != 0
                        && self.added_tokens.iter().any(|t| text[at..].starts_with(t))
                    {
                        return None;
                    }
                }
            }
            total_bytes += bytes.len();
        }

        let mut ids = Vec::with_capacity(self.limit.min(total_bytes / 3 + 4).min(8192));
        let mut word = [0u8; 104];
        let mut sub_buf = [0u8; 106];
        sub_buf[0] = b'#';
        sub_buf[1] = b'#';

        for &text in segments {
            let bytes = text.as_bytes();
            let mut wlen = 0usize;
            let mut wchars = 0usize;
            let mut i = 0usize;
            while i < bytes.len() && ids.len() < self.limit {
                let b = bytes[i];
                if b < 128 {
                    if b == 0 || b == 0x7f || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) {
                        return None;
                    }
                    if b.is_ascii_whitespace() || b.is_ascii_punctuation() {
                        if wchars > 0 {
                            self.flush_word(json, &word[..wlen], wchars, &mut ids, &mut sub_buf);
                            wlen = 0;
                            wchars = 0;
                        }
                        if b.is_ascii_punctuation() && ids.len() < self.limit {
                            ids.push(self.single_ascii[b as usize]);
                        }
                    } else {
                        if wlen < word.len() {
                            word[wlen] = b.to_ascii_lowercase();
                            wlen += 1;
                        }
                        wchars += 1;
                    }
                    i += 1;
                } else {
                    let ch = text[i..].chars().next()?;
                    let clen = ch.len_utf8();
                    if !is_safe_single_unicode(ch as u32) {
                        return None;
                    }
                    if wchars > 0 {
                        self.flush_word(json, &word[..wlen], wchars, &mut ids, &mut sub_buf);
                        wlen = 0;
                        wchars = 0;
                    }
                    if ids.len() < self.limit {
                        ids.push(self.get(json, &bytes[i..i + clen]).unwrap_or(self.unk_id));
                    }
                    i += clen;
                }
            }
            if wchars > 0 && ids.len() < self.limit {
                self.flush_word(json, &word[..wlen], wchars, &mut ids, &mut sub_buf);
            }
            if ids.len() >= self.limit {
                break;
            }
        }
        Some(ids)
    }

    #[inline]
    fn flush_word(
        &self,
        json: &[u8],
        w: &[u8],
        wchars: usize,
        out: &mut Vec<u32>,
        sub_buf: &mut [u8; 106],
    ) {
        if w.is_empty() || out.len() >= self.limit {
            return;
        }
        if wchars > self.max_input_chars {
            out.push(self.unk_id);
            return;
        }
        if w.len() == 1 {
            out.push(self.single_ascii[w[0] as usize]);
            return;
        }
        if let Some(id) = self.get(json, w) {
            out.push(id);
            return;
        }
        let mut start = 0usize;
        let mut sub_ids = [0u32; 104];
        let mut sub_n = 0usize;
        while start < w.len() {
            let mut end = w.len();
            let mut found = None;
            if start == 0 {
                end -= 1;
                while end > 0 {
                    if let Some(id) = self.get(json, &w[..end]) {
                        found = Some(id);
                        break;
                    }
                    end -= 1;
                }
            } else {
                let tail = &w[start..];
                sub_buf[2..2 + tail.len()].copy_from_slice(tail);
                while end > start {
                    if let Some(id) = self.get(json, &sub_buf[..2 + (end - start)]) {
                        found = Some(id);
                        break;
                    }
                    end -= 1;
                }
            }
            if let Some(id) = found {
                sub_ids[sub_n] = id;
                sub_n += 1;
                start = end;
            } else {
                out.push(self.unk_id);
                return;
            }
        }
        let take = (self.limit - out.len()).min(sub_n);
        out.extend_from_slice(&sub_ids[..take]);
    }
}

#[inline(always)]
fn is_safe_single_unicode(cp: u32) -> bool {
    // Safe CJK ideographs (excluding NFD-decomposing Compatibility blocks 0xF900..=0xFAFF / 0x2F800..=0x2FA1F)
    // and common CJK punctuation with identity NFD and lowercase.
    matches!(
        cp,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x3001
            | 0x3002
            | 0xFF0C
            | 0xFF1A
            | 0xFF1B
            | 0xFF1F
            | 0xFF01
            | 0xFF08
            | 0xFF09
            | 0x300A
            | 0x300B
            | 0x300C
            | 0x300D
            | 0x3010
            | 0x3011
            | 0x201C
            | 0x201D
            | 0x2018
            | 0x2019
            | 0x2014
            | 0x2026
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs::File, io::Write};

    fn write_spec(spec: &serde_json::Value) -> (WordPieceTokenizer, FixedTokenizer) {
        let path = std::env::temp_dir().join(format!(
            "metis-wp-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        File::create(&path)
            .unwrap()
            .write_all(&serde_json::to_vec(spec).unwrap())
            .unwrap();
        let wp = WordPieceTokenizer::open(&path, 1 << 20, false).unwrap();
        let hf = parse_fallback(&wp.json, false).unwrap();
        let _ = std::fs::remove_file(&path);
        (wp, hf)
    }

    #[test]
    fn fast_wordpiece_matches_hf_on_ascii_cjk_pairs_added_tokens_and_fallbacks() {
        let spec = json!({
            "version": "1.0",
            "normalizer": {
                "type": "BertNormalizer", "clean_text": true,
                "handle_chinese_chars": true, "strip_accents": true, "lowercase": true
            },
            "pre_tokenizer": {"type": "BertPreTokenizer"},
            "truncation": {
                "max_length": 12, "stride": 0,
                "strategy": "LongestFirst", "direction": "Right"
            },
            "added_tokens": [{
                "id": 1, "content": "[CLS]", "normalized": false, "special": true,
                "single_word": false, "lstrip": false, "rstrip": false
            }],
            "model": {
                "type": "WordPiece", "unk_token": "[UNK]", "continuing_subword_prefix": "##",
                "max_input_chars_per_word": 24,
                "vocab": {
                    "[UNK]": 0, "[CLS]": 1, "cache": 2, "##s": 3, "-": 4, "x": 5,
                    "中": 6, "文": 7, "，": 8, "\"": 9, "\\": 10,
                    "set": 11, "##active": 12, "##cell": 13, "hssf": 14, "##sheet": 15,
                    "(": 16, ")": 17, ".": 18, "_": 19, "a": 20, "[": 21, "]": 22, "i": 23
                }
            }
        });
        let (wp, hf) = write_spec(&spec);

        assert!(wp.fast.is_some());
        assert_eq!(wp.token_to_id("\""), Some(9));
        assert_eq!(wp.token_to_id("\\"), Some(10));
        for sample in [
            "CACHEs-x 中文，\"\\",
            "HSSFSheet.setActiveCell(a[i])",
            "x[CLS]cache",
            "café 中文",
            "x\u{0000}cache",
            "aaaaaaaaaaaaaaaaaaaaaaaaa setActiveCell",
            "setActiveCell setActiveCell setActiveCell setActiveCell setActiveCell",
            "",
        ] {
            assert_eq!(
                wp.encode(sample).unwrap(),
                hf.encode_fast(sample, false).unwrap().get_ids(),
                "mismatch on {sample:?}"
            );
        }
        for (path, content) in [
            ("src/HSSFSheet.java", "setActiveCell(a[i])"),
            ("src/中文.rs", "cache\ncafé"),
            ("a/b", "x[CLS]cache"),
        ] {
            let joined = format!("{path}\n{content}");
            assert_eq!(
                wp.encode_pair(path, content).unwrap(),
                hf.encode_fast(joined, false).unwrap().get_ids(),
                "pair mismatch on {path:?}"
            );
        }

        let mut left_trunc = spec;
        left_trunc["truncation"]["direction"] = json!("Left");
        let (fallback_wp, fallback_hf) = write_spec(&left_trunc);
        assert!(fallback_wp.fast.is_none());
        assert_eq!(
            fallback_wp.encode("setActiveCell cache cache cache cache cache").unwrap(),
            fallback_hf
                .encode_fast("setActiveCell cache cache cache cache cache", false)
                .unwrap()
                .get_ids()
        );
    }
}
