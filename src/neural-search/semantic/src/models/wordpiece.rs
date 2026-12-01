use crate::Result;
use tokenizers::{
    Model, Tokenizer,
    models::ModelWrapper,
    normalizers::NormalizerWrapper,
    pre_tokenizers::PreTokenizerWrapper,
    utils::truncation::{TruncationDirection, TruncationStrategy},
};

pub(super) struct AsciiWordPiece {
    limit: usize,
    added: Vec<String>,
}

impl AsciiWordPiece {
    pub(super) fn for_tokenizer(tokenizer: &Tokenizer) -> Option<Self> {
        let Some(NormalizerWrapper::BertNormalizer(normalizer)) = tokenizer.get_normalizer() else {
            return None;
        };
        let ModelWrapper::WordPiece(model) = tokenizer.get_model() else {
            return None;
        };
        if !normalizer.clean_text
            || !normalizer.lowercase
            || !matches!(
                tokenizer.get_pre_tokenizer(),
                Some(PreTokenizerWrapper::BertPreTokenizer(_))
            )
            || tokenizer.get_post_processor().is_some()
            || tokenizer.get_padding().is_some()
            || model.token_to_id(&model.unk_token).is_none()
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
            added.push(token.content);
        }
        Some(Self { limit, added })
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
            if !text
                .bytes()
                .all(|b| matches!(b, b' '..=b'~' | b'\t' | b'\r' | b'\n'))
                || text
                    .match_indices('[')
                    .any(|(at, _)| self.added.iter().any(|token| text[at..].starts_with(token)))
            {
                return Ok(None);
            }
            total_bytes += text.len();
        }
        let ModelWrapper::WordPiece(model) = tokenizer.get_model() else {
            return Ok(None);
        };
        let mut ids = Vec::with_capacity(self.limit.min(total_bytes / 3).min(8192));
        let mut stack = [0u8; 128];
        for &text in segments {
            let bytes = text.as_bytes();
            let mut start = 0;
            while start < bytes.len() && ids.len() < self.limit {
                let b = bytes[start];
                if b.is_ascii_whitespace() {
                    start += 1;
                    continue;
                }
                let mut end = start + 1;
                let mut has_upper = b.is_ascii_uppercase();
                if !b.is_ascii_punctuation() {
                    while let Some(&next) = bytes.get(end) {
                        if next.is_ascii_whitespace() || next.is_ascii_punctuation() {
                            break;
                        }
                        has_upper |= next.is_ascii_uppercase();
                        end += 1;
                    }
                }
                let len = end - start;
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
                if word.len() <= model.max_input_chars_per_word
                    && let Some(id) = model.token_to_id(word)
                {
                    ids.push(id);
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
}
