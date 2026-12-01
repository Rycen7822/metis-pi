use crate::Result;
use std::{
    cell::RefCell,
    sync::atomic::{AtomicU64, Ordering},
};
use tokenizers::{
    Model, Tokenizer,
    models::ModelWrapper,
    normalizers::NormalizerWrapper,
    pre_tokenizers::PreTokenizerWrapper,
    utils::truncation::{TruncationDirection, TruncationStrategy},
};

const WORD_CACHE_SLOTS: usize = 1024;
const WORD_CACHE_MAX_LEN: usize = 28;
const WORD_CACHE_MAX_IDS: usize = 6;

static NEXT_WP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
struct WordCacheEntry {
    wp_id: u64,
    ids: [u32; WORD_CACHE_MAX_IDS],
    word: [u8; WORD_CACHE_MAX_LEN],
    word_len: u8,
    id_len: u8,
}

impl WordCacheEntry {
    const EMPTY: Self = Self {
        wp_id: 0,
        ids: [0; WORD_CACHE_MAX_IDS],
        word: [0; WORD_CACHE_MAX_LEN],
        word_len: 0,
        id_len: 0,
    };

    #[inline]
    fn store(&mut self, wp_id: u64, word_bytes: &[u8], ids: &[u32]) {
        self.wp_id = wp_id;
        self.word_len = word_bytes.len() as u8;
        self.word[..word_bytes.len()].copy_from_slice(word_bytes);
        self.ids[..ids.len()].copy_from_slice(ids);
        self.id_len = ids.len() as u8;
    }
}

thread_local! {
    static WORD_CACHE: RefCell<Vec<WordCacheEntry>> = const { RefCell::new(Vec::new()) };
}

#[inline]
fn word_cache_slot(wp_id: u64, bytes: &[u8]) -> usize {
    let mut h = wp_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (bytes.len() as u64);
    let mut chunks = bytes.chunks_exact(4);
    for c in &mut chunks {
        let v = u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) as u64;
        h = (h ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    for &b in chunks.remainder() {
        h = (h ^ (b as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    ((h ^ (h >> 32)) as usize) & (WORD_CACHE_SLOTS - 1)
}

pub(super) struct AsciiWordPiece {
    id: u64,
    limit: usize,
    unk_id: u32,
    single: [u32; 128],
    added: Vec<String>,
    added_second_mask: u128,
}

impl AsciiWordPiece {
    pub(super) fn for_tokenizer(tokenizer: &Tokenizer) -> Option<Self> {
        let Some(NormalizerWrapper::BertNormalizer(normalizer)) = tokenizer.get_normalizer() else {
            return None;
        };
        let ModelWrapper::WordPiece(model) = tokenizer.get_model() else {
            return None;
        };
        let unk_id = model.token_to_id(&model.unk_token)?;
        if !normalizer.clean_text
            || !normalizer.lowercase
            || !model.continuing_subword_prefix.is_ascii()
            || !matches!(
                tokenizer.get_pre_tokenizer(),
                Some(PreTokenizerWrapper::BertPreTokenizer(_))
            )
            || tokenizer.get_post_processor().is_some()
            || tokenizer.get_padding().is_some()
        {
            return None;
        }
        let limit = match tokenizer.get_truncation() {
            None => usize::MAX,
            Some(t)
                if t.direction == TruncationDirection::Right
                    && t.strategy == TruncationStrategy::LongestFirst
                    && t.stride == 0
                    && t.max_length != 0 =>
            {
                t.max_length
            }
            Some(_) => return None,
        };
        let mut added = Vec::new();
        let mut added_second_mask = 0u128;
        for (_, token) in tokenizer.get_added_tokens_decoder() {
            if !token.content.starts_with('[')
                || token.content.contains('\n')
                || token.normalized
                || token.single_word
                || token.lstrip
                || token.rstrip
            {
                return None;
            }
            if let Some(&second) = token.content.as_bytes().get(1) {
                if second < 128 {
                    added_second_mask |= 1u128 << second;
                } else {
                    added_second_mask = u128::MAX;
                }
            } else {
                added_second_mask = u128::MAX;
            }
            added.push(token.content);
        }
        let mut single = [unk_id; 128];
        if model.max_input_chars_per_word >= 1 {
            for b in b'!'..=b'~' {
                let lower = b.to_ascii_lowercase();
                let buf = [lower];
                let s = std::str::from_utf8(&buf).expect("ascii");
                single[b as usize] = model.token_to_id(s).unwrap_or(unk_id);
            }
        }
        let id = NEXT_WP_ID.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            id,
            limit,
            unk_id,
            single,
            added,
            added_second_mask,
        })
    }

    pub(super) fn encode(&self, tokenizer: &Tokenizer, text: &str) -> Result<Option<Vec<u32>>> {
        self.encode_segments(tokenizer, &[text])
    }

    pub(super) fn encode_pair(
        &self,
        tokenizer: &Tokenizer,
        path: &str,
        content: &str,
    ) -> Result<Option<Vec<u32>>> {
        self.encode_segments(tokenizer, &[path, content])
    }

    fn encode_segments(
        &self,
        tokenizer: &Tokenizer,
        segments: &[&str],
    ) -> Result<Option<Vec<u32>>> {
        let mut total_bytes = 0usize;
        for &text in segments {
            let bytes = text.as_bytes();
            if !bytes
                .iter()
                .all(|&b| matches!(b, b' '..=b'~' | b'\t' | b'\r' | b'\n'))
            {
                return Ok(None);
            }
            if !self.added.is_empty() {
                for at in memchr::memchr_iter(b'[', bytes) {
                    let check = match bytes.get(at + 1) {
                        Some(&next) => (self.added_second_mask & (1u128 << next)) != 0,
                        None => self.added_second_mask == u128::MAX,
                    };
                    if check && self.added.iter().any(|token| text[at..].starts_with(token)) {
                        return Ok(None);
                    }
                }
            }
            total_bytes += bytes.len();
        }
        let ModelWrapper::WordPiece(model) = tokenizer.get_model() else {
            return Ok(None);
        };
        let prefix = model.continuing_subword_prefix.as_bytes();
        let mut ids = Vec::with_capacity(self.limit.min(total_bytes / 3).min(8192));
        let mut stack = [0u8; 128];
        let mut sub_buf = [0u8; 130];
        let mut sub_ids = [0u32; 128];
        if prefix.len() <= sub_buf.len() {
            sub_buf[..prefix.len()].copy_from_slice(prefix);
        }
        WORD_CACHE.with(|cell| -> Result<()> {
            let mut cache = cell.borrow_mut();
            if cache.is_empty() {
                cache.resize(WORD_CACHE_SLOTS, WordCacheEntry::EMPTY);
            }
            for &text in segments {
                let bytes = text.as_bytes();
                let mut start = 0;
                while start < bytes.len() && ids.len() < self.limit {
                    let b = bytes[start];
                    if b.is_ascii_whitespace() {
                        start += 1;
                        continue;
                    }
                    if b.is_ascii_punctuation() {
                        ids.push(self.single[b as usize]);
                        start += 1;
                        continue;
                    }
                    let mut end = start + 1;
                    let mut has_upper = b.is_ascii_uppercase();
                    while let Some(&next) = bytes.get(end) {
                        if next.is_ascii_whitespace() || next.is_ascii_punctuation() {
                            break;
                        }
                        has_upper |= next.is_ascii_uppercase();
                        end += 1;
                    }
                    let len = end - start;
                    if len == 1 {
                        ids.push(self.single[b as usize]);
                        start = end;
                        continue;
                    }
                    let owned;
                    let word = if !has_upper {
                        &text[start..end]
                    } else if len <= stack.len() {
                        for (dst, &src) in stack[..len].iter_mut().zip(&bytes[start..end]) {
                            *dst = src.to_ascii_lowercase();
                        }
                        std::str::from_utf8(&stack[..len]).expect("ascii")
                    } else {
                        owned = text[start..end].to_ascii_lowercase();
                        &owned
                    };
                    let word_bytes = word.as_bytes();
                    if word_bytes.len() > model.max_input_chars_per_word {
                        ids.push(self.unk_id);
                        start = end;
                        continue;
                    }
                    let cache_slot = if word_bytes.len() <= WORD_CACHE_MAX_LEN {
                        let slot = word_cache_slot(self.id, word_bytes);
                        let entry = &cache[slot];
                        if entry.wp_id == self.id
                            && entry.word_len as usize == word_bytes.len()
                            && &entry.word[..word_bytes.len()] == word_bytes
                        {
                            let take = (self.limit - ids.len()).min(entry.id_len as usize);
                            ids.extend_from_slice(&entry.ids[..take]);
                            start = end;
                            continue;
                        }
                        Some(slot)
                    } else {
                        None
                    };
                    if let Some(id) = model.token_to_id(word) {
                        if let Some(slot) = cache_slot {
                            cache[slot].store(self.id, word_bytes, &[id]);
                        }
                        ids.push(id);
                    } else if word_bytes.len() <= sub_ids.len()
                        && prefix.len() + word_bytes.len() <= sub_buf.len()
                    {
                        let mut sub_start = 0usize;
                        let mut sub_len = 0usize;
                        let mut is_bad = false;
                        while sub_start < word_bytes.len() {
                            let mut sub_end = word_bytes.len();
                            let mut found = None;
                            if sub_start == 0 {
                                sub_end -= 1;
                                while sub_end > 0 {
                                    if let Some(id) = model.token_to_id(&word[..sub_end]) {
                                        found = Some(id);
                                        break;
                                    }
                                    sub_end -= 1;
                                }
                            } else {
                                let tail = &word_bytes[sub_start..];
                                let full_len = prefix.len() + tail.len();
                                sub_buf[prefix.len()..full_len].copy_from_slice(tail);
                                let full =
                                    std::str::from_utf8(&sub_buf[..full_len]).expect("ascii");
                                while sub_end > sub_start {
                                    let probe_len = prefix.len() + (sub_end - sub_start);
                                    if let Some(id) = model.token_to_id(&full[..probe_len]) {
                                        found = Some(id);
                                        break;
                                    }
                                    sub_end -= 1;
                                }
                            }
                            if let Some(id) = found {
                                sub_ids[sub_len] = id;
                                sub_len += 1;
                                sub_start = sub_end;
                            } else {
                                is_bad = true;
                                break;
                            }
                        }
                        if is_bad {
                            if let Some(slot) = cache_slot {
                                cache[slot].store(self.id, word_bytes, &[self.unk_id]);
                            }
                            ids.push(self.unk_id);
                        } else {
                            if let Some(slot) = cache_slot
                                && sub_len <= WORD_CACHE_MAX_IDS
                            {
                                cache[slot].store(self.id, word_bytes, &sub_ids[..sub_len]);
                            }
                            let take = (self.limit - ids.len()).min(sub_len);
                            ids.extend_from_slice(&sub_ids[..take]);
                        }
                    } else {
                        ids.extend(
                            model
                                .tokenize(word)?
                                .into_iter()
                                .take(self.limit - ids.len())
                                .map(|t| t.id),
                        );
                    }
                    start = end;
                }
                if ids.len() >= self.limit {
                    break;
                }
            }
            Ok(())
        })?;
        Ok(Some(ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokenizers::utils::truncation::TruncationParams;

    fn tokenizer() -> Tokenizer {
        let asset = json!({
            "version": "1.0",
            "normalizer": {"type": "BertNormalizer", "clean_text": true, "handle_chinese_chars": true,
                           "strip_accents": true, "lowercase": true},
            "pre_tokenizer": {"type": "BertPreTokenizer"},
            "truncation": {"max_length": 4, "stride": 0, "strategy": "LongestFirst", "direction": "Right"},
            "added_tokens": [{"id": 1, "content": "[CLS]", "normalized": false, "special": true,
                              "single_word": false, "lstrip": false, "rstrip": false}],
            "model": {"type": "WordPiece", "unk_token": "[UNK]", "continuing_subword_prefix": "##",
                      "max_input_chars_per_word": 8,
                      "vocab": {"[UNK]": 0, "[CLS]": 1, "cache": 2, "##s": 3, "-": 4, "x": 5}}
        });
        Tokenizer::from_bytes(serde_json::to_vec(&asset).unwrap()).unwrap()
    }

    #[test]
    fn ascii_wordpiece_keeps_case_punctuation_unknowns_and_right_truncation() {
        let tokenizer = tokenizer();
        let fast = AsciiWordPiece::for_tokenizer(&tokenizer).unwrap();
        for (input, expected) in [
            ("CACHEs-x cache", &[2, 3, 4, 5][..]),
            ("caches X\r\ncache", &[2, 3, 5, 2][..]),
            ("cacheeeee x", &[0, 5][..]),
            ("cachex x", &[0, 5][..]),
            ("", &[][..]),
        ] {
            assert_eq!(fast.encode(&tokenizer, input).unwrap().unwrap(), expected);
            assert_eq!(
                tokenizer.encode_fast(input, false).unwrap().get_ids(),
                expected
            );
        }
    }

    #[test]
    fn ascii_wordpiece_leaves_special_unicode_and_unrecognized_setup_to_tokenizers() {
        let mut tokenizer = tokenizer();
        let fast = AsciiWordPiece::for_tokenizer(&tokenizer).unwrap();
        for text in ["x[CLS]cache", "café cache", "x\u{0000}cache"] {
            assert!(fast.encode(&tokenizer, text).unwrap().is_none());
        }
        assert_eq!(
            tokenizer
                .encode_fast("x[CLS]cache", false)
                .unwrap()
                .get_ids(),
            &[5, 1, 2]
        );
        tokenizer
            .with_truncation(Some(TruncationParams {
                direction: TruncationDirection::Left,
                max_length: 4,
                ..Default::default()
            }))
            .unwrap();
        assert!(AsciiWordPiece::for_tokenizer(&tokenizer).is_none());
    }

    #[test]
    fn ascii_wordpiece_subword_stack_matcher_and_cache_match_hf_exactly() {
        let asset = json!({
            "version": "1.0",
            "normalizer": {"type": "BertNormalizer", "clean_text": true, "handle_chinese_chars": true,
                           "strip_accents": true, "lowercase": true},
            "pre_tokenizer": {"type": "BertPreTokenizer"},
            "truncation": {"max_length": 12, "stride": 0, "strategy": "LongestFirst", "direction": "Right"},
            "added_tokens": [{"id": 1, "content": "[CLS]", "normalized": false, "special": true,
                              "single_word": false, "lstrip": false, "rstrip": false}],
            "model": {"type": "WordPiece", "unk_token": "[UNK]", "continuing_subword_prefix": "##",
                      "max_input_chars_per_word": 24,
                      "vocab": {
                          "[UNK]": 0, "[CLS]": 1, "set": 2, "##active": 3, "##cell": 4,
                          "hssf": 5, "##sheet": 6, "(": 7, ")": 8, ".": 9, "_": 10,
                          "a": 11, "##b": 12, "x": 13, "[": 14, "]": 15, "i": 16
                      }}
        });
        let tokenizer = Tokenizer::from_bytes(serde_json::to_vec(&asset).unwrap()).unwrap();
        let fast = AsciiWordPiece::for_tokenizer(&tokenizer).unwrap();
        let samples = [
            "HSSFSheet.setActiveCell(a[i])",
            "setActiveCell setActiveCell HSSFSheet HSSFSheet",
            "setActiveCellZ a[i] setActiveCell",
            "z q [0] a_b setActiveCell",
            "aaaaaaaaaaaaaaaaaaaaaaaaa setActiveCell",
            "setActiveCell setActiveCell setActiveCell setActiveCell setActiveCell",
            "abababababab setActiveCell",
            "setActiveCell setActiveCell setActiveCell setActiveCellZ",
        ];
        for sample in samples {
            for _ in 0..2 {
                let got = fast.encode(&tokenizer, sample).unwrap().unwrap();
                let expected = tokenizer.encode_fast(sample, false).unwrap();
                assert_eq!(got.as_slice(), expected.get_ids(), "mismatch for {sample:?}");
            }
        }
        let pair_got = fast
            .encode_pair(&tokenizer, "src/HSSFSheet.java", "setActiveCell(a[i])")
            .unwrap()
            .unwrap();
        let pair_expected = tokenizer
            .encode_fast("src/HSSFSheet.java\nsetActiveCell(a[i])", false)
            .unwrap();
        assert_eq!(pair_got.as_slice(), pair_expected.get_ids());
    }
}
