/// Result of matching a single fuzzy query token against a candidate string.
/// Lower `score` means a better match (exact match gets `-100.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

#[derive(Debug, Default, Clone)]
pub struct FuzzyScratch {
    t_lower_bytes: Vec<u8>,
    q_chars: Vec<char>,
    s_chars: Vec<char>,
    t_chars: Vec<char>,
    positions: Vec<usize>,
    text_buf: String,
}

fn is_word_boundary_prev(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '-' | '_' | '.' | '/' | ':')
}

fn is_word_boundary_prev_byte(b: u8) -> bool {
    (b as char).is_whitespace() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':')
}

fn score_positions(text_chars: &[char], positions: &[usize]) -> f64 {
    let mut score = 0.0f64;
    let mut last_idx: Option<usize> = None;
    let mut consecutive = 0usize;

    for &i in positions {
        if last_idx == Some(i.wrapping_sub(1)) && i > 0 {
            consecutive += 1;
            score -= (consecutive as f64) * 5.0;
        } else {
            consecutive = 0;
            if let Some(prev) = last_idx {
                score += ((i - prev - 1) as f64) * 2.0;
            }
        }
        if i == 0 || is_word_boundary_prev(text_chars[i - 1]) {
            score -= 10.0;
        }
        score += (i as f64) * 0.1;
        last_idx = Some(i);
    }
    score
}

fn score_positions_bytes(text_bytes: &[u8], positions: &[usize]) -> f64 {
    let mut score = 0.0f64;
    let mut last_idx: Option<usize> = None;
    let mut consecutive = 0usize;

    for &i in positions {
        if last_idx == Some(i.wrapping_sub(1)) && i > 0 {
            consecutive += 1;
            score -= (consecutive as f64) * 5.0;
        } else {
            consecutive = 0;
            if let Some(prev) = last_idx {
                score += ((i - prev - 1) as f64) * 2.0;
            }
        }
        if i == 0 || is_word_boundary_prev_byte(text_bytes[i - 1]) {
            score -= 10.0;
        }
        score += (i as f64) * 0.1;
        last_idx = Some(i);
    }
    score
}

fn match_query_chars(query: &[char], text: &[char], positions: &mut Vec<usize>) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch { matches: true, score: 0.0 };
    }
    if query.len() > text.len() {
        return FuzzyMatch { matches: false, score: 0.0 };
    }

    positions.clear();
    let mut search_from = 0usize;
    for &qc in query {
        let Some(rel) = text[search_from..].iter().position(|&tc| tc == qc) else {
            return FuzzyMatch { matches: false, score: 0.0 };
        };
        let pos = search_from + rel;
        positions.push(pos);
        search_from = pos + 1;
    }

    let mut score = score_positions(text, positions);

    let qlen = query.len();
    let first = query[0];
    let mut start = 0usize;
    while start + qlen <= text.len() {
        let Some(rel) = text[start..=text.len() - qlen].iter().position(|&tc| tc == first) else {
            break;
        };
        let s = start + rel;
        if &text[s..s + qlen] == query {
            for (k, slot) in positions.iter_mut().enumerate() {
                *slot = s + k;
            }
            score = score.min(score_positions(text, positions));
        }
        start = s + 1;
    }

    if query == text {
        score -= 100.0;
    }
    FuzzyMatch { matches: true, score }
}

fn match_query_bytes(query: &[u8], text: &[u8], positions: &mut Vec<usize>) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch { matches: true, score: 0.0 };
    }
    if query.len() > text.len() {
        return FuzzyMatch { matches: false, score: 0.0 };
    }

    positions.clear();
    let mut search_from = 0usize;
    for &qc in query {
        let Some(rel) = text[search_from..].iter().position(|&tc| tc == qc) else {
            return FuzzyMatch { matches: false, score: 0.0 };
        };
        let pos = search_from + rel;
        positions.push(pos);
        search_from = pos + 1;
    }

    let mut score = score_positions_bytes(text, positions);

    let qlen = query.len();
    let first = query[0];
    let mut start = 0usize;
    while start + qlen <= text.len() {
        let Some(rel) = text[start..=text.len() - qlen].iter().position(|&tc| tc == first) else {
            break;
        };
        let s = start + rel;
        if &text[s..s + qlen] == query {
            for (k, slot) in positions.iter_mut().enumerate() {
                *slot = s + k;
            }
            score = score.min(score_positions_bytes(text, positions));
        }
        start = s + 1;
    }

    if query == text {
        score -= 100.0;
    }
    FuzzyMatch { matches: true, score }
}

fn match_query_bytes_stack(query: &[u8], text: &[u8]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch { matches: true, score: 0.0 };
    }
    if query.len() > text.len() {
        return FuzzyMatch { matches: false, score: 0.0 };
    }
    let mut pos_buf = [0usize; 64];
    let positions = &mut pos_buf[..query.len()];
    let mut search_from = 0usize;
    for (idx, &qc) in query.iter().enumerate() {
        let Some(rel) = text[search_from..].iter().position(|&tc| tc == qc) else {
            return FuzzyMatch { matches: false, score: 0.0 };
        };
        let pos = search_from + rel;
        positions[idx] = pos;
        search_from = pos + 1;
    }

    let mut score = score_positions_bytes(text, positions);

    let qlen = query.len();
    let first = query[0];
    let mut start = 0usize;
    while start + qlen <= text.len() {
        let Some(rel) = text[start..=text.len() - qlen].iter().position(|&tc| tc == first) else {
            break;
        };
        let s = start + rel;
        if &text[s..s + qlen] == query {
            for (k, slot) in positions.iter_mut().enumerate() {
                *slot = s + k;
            }
            score = score.min(score_positions_bytes(text, positions));
        }
        start = s + 1;
    }

    if query == text {
        score -= 100.0;
    }
    FuzzyMatch { matches: true, score }
}

fn swap_alpha_digits_bytes(bytes: &[u8], out: &mut [u8]) -> bool {
    if bytes.is_empty() || out.len() < bytes.len() {
        return false;
    }
    let split = if bytes[0].is_ascii_lowercase() {
        let Some(s) = bytes.iter().position(|b| !b.is_ascii_lowercase()) else {
            return false;
        };
        if s >= bytes.len() || !bytes[s..].iter().all(u8::is_ascii_digit) {
            return false;
        }
        s
    } else if bytes[0].is_ascii_digit() {
        let Some(s) = bytes.iter().position(|b| !b.is_ascii_digit()) else {
            return false;
        };
        if s >= bytes.len() || !bytes[s..].iter().all(u8::is_ascii_lowercase) {
            return false;
        }
        s
    } else {
        return false;
    };
    let tail_len = bytes.len() - split;
    out[..tail_len].copy_from_slice(&bytes[split..]);
    out[tail_len..bytes.len()].copy_from_slice(&bytes[..split]);
    true
}

fn swap_alpha_digits_vec(lower: &str) -> Option<Vec<u8>> {
    let bytes = lower.as_bytes();
    let mut out = vec![0u8; bytes.len()];
    if swap_alpha_digits_bytes(bytes, &mut out) {
        Some(out)
    } else {
        None
    }
}

/// Fuzzy-match `query` against `text` with greedy + contiguous + alpha/digit swap (`4o`<->`o4`).
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    if query.is_ascii() && text.is_ascii() && query.len() <= 64 && text.len() <= 256 {
        let mut q_buf = [0u8; 64];
        let mut t_buf = [0u8; 256];
        for (dst, &src) in q_buf.iter_mut().zip(query.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        for (dst, &src) in t_buf.iter_mut().zip(text.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        let q_lower = &q_buf[..query.len()];
        let t_lower = &t_buf[..text.len()];
        let primary = match_query_bytes_stack(q_lower, t_lower);
        if primary.matches {
            return primary;
        }
        let mut s_buf = [0u8; 64];
        if !swap_alpha_digits_bytes(q_lower, &mut s_buf) {
            return primary;
        }
        let swapped = match_query_bytes_stack(&s_buf[..q_lower.len()], t_lower);
        if !swapped.matches {
            return primary;
        }
        return FuzzyMatch {
            matches: true,
            score: swapped.score + 5.0,
        };
    }

    let mut scratch = FuzzyScratch::default();
    fuzzy_match_with_scratch(query, text, &mut scratch)
}

pub fn fuzzy_match_with_scratch(query: &str, text: &str, scratch: &mut FuzzyScratch) -> FuzzyMatch {
    if query.is_ascii() && text.is_ascii() {
        scratch.t_lower_bytes.clear();
        scratch.t_lower_bytes.extend(text.bytes().map(|b| b.to_ascii_lowercase()));
        let mut q_bytes: Vec<u8> = query.bytes().map(|b| b.to_ascii_lowercase()).collect();
        let primary = match_query_bytes(&q_bytes, &scratch.t_lower_bytes, &mut scratch.positions);
        if primary.matches {
            return primary;
        }
        let mut swapped = vec![0u8; q_bytes.len()];
        if !swap_alpha_digits_bytes(&q_bytes, &mut swapped) {
            return primary;
        }
        std::mem::swap(&mut q_bytes, &mut swapped);
        let swapped_match = match_query_bytes(&q_bytes, &scratch.t_lower_bytes, &mut scratch.positions);
        if !swapped_match.matches {
            return primary;
        }
        return FuzzyMatch {
            matches: true,
            score: swapped_match.score + 5.0,
        };
    }

    let q_lower = query.to_lowercase();
    let t_lower = text.to_lowercase();
    scratch.q_chars.clear();
    scratch.q_chars.extend(q_lower.chars());
    scratch.t_chars.clear();
    scratch.t_chars.extend(t_lower.chars());

    let primary = match_query_chars(&scratch.q_chars, &scratch.t_chars, &mut scratch.positions);
    if primary.matches {
        return primary;
    }
    let Some(swapped) = swap_alpha_digits_vec(&q_lower) else {
        return primary;
    };
    scratch.s_chars.clear();
    scratch.s_chars.extend(swapped.iter().map(|&b| b as char));
    let swapped_match = match_query_chars(&scratch.s_chars, &scratch.t_chars, &mut scratch.positions);
    if !swapped_match.matches {
        return primary;
    }
    FuzzyMatch {
        matches: true,
        score: swapped_match.score + 5.0,
    }
}

struct PreparedToken {
    is_ascii: bool,
    lower_bytes: Vec<u8>,
    swapped_bytes: Option<Vec<u8>>,
    lower_chars: Vec<char>,
    swapped_chars: Option<Vec<char>>,
}

impl PreparedToken {
    fn new(token: &str) -> Self {
        if token.is_ascii() {
            let lower_bytes: Vec<u8> = token.bytes().map(|b| b.to_ascii_lowercase()).collect();
            let mut s_buf = vec![0u8; lower_bytes.len()];
            let swapped_bytes = if swap_alpha_digits_bytes(&lower_bytes, &mut s_buf) {
                Some(s_buf)
            } else {
                None
            };
            let lower_chars: Vec<char> = lower_bytes.iter().map(|&b| b as char).collect();
            let swapped_chars = swapped_bytes
                .as_ref()
                .map(|sb| sb.iter().map(|&b| b as char).collect());
            Self {
                is_ascii: true,
                lower_bytes,
                swapped_bytes,
                lower_chars,
                swapped_chars,
            }
        } else {
            let q_lower = token.to_lowercase();
            let lower_chars: Vec<char> = q_lower.chars().collect();
            let swapped_chars = swap_alpha_digits_vec(&q_lower)
                .map(|sb| sb.into_iter().map(|b| b as char).collect());
            Self {
                is_ascii: false,
                lower_bytes: Vec::new(),
                swapped_bytes: None,
                lower_chars,
                swapped_chars,
            }
        }
    }

    fn match_ascii(&self, text_bytes: &[u8], positions: &mut Vec<usize>) -> FuzzyMatch {
        let primary = match_query_bytes(&self.lower_bytes, text_bytes, positions);
        if primary.matches {
            return primary;
        }
        let Some(swapped) = &self.swapped_bytes else {
            return primary;
        };
        let swapped_match = match_query_bytes(swapped, text_bytes, positions);
        if !swapped_match.matches {
            return primary;
        }
        FuzzyMatch {
            matches: true,
            score: swapped_match.score + 5.0,
        }
    }

    fn match_chars(&self, text_chars: &[char], positions: &mut Vec<usize>) -> FuzzyMatch {
        let primary = match_query_chars(&self.lower_chars, text_chars, positions);
        if primary.matches {
            return primary;
        }
        let Some(swapped) = &self.swapped_chars else {
            return primary;
        };
        let swapped_match = match_query_chars(swapped, text_chars, positions);
        if !swapped_match.matches {
            return primary;
        }
        FuzzyMatch {
            matches: true,
            score: swapped_match.score + 5.0,
        }
    }
}

pub fn fuzzy_filter_indices_into<T>(
    items: &[T],
    query: &str,
    mut write_text: impl FnMut(&T, &mut String),
) -> Vec<usize> {
    let mut scratch = FuzzyScratch::default();
    fuzzy_filter_indices_with_scratch(items, query, &mut scratch, |item, buf| write_text(item, buf))
}

pub fn fuzzy_filter_indices_into_with_penalty<T>(
    items: &[T],
    query: &str,
    mut write_text: impl FnMut(&T, &mut String),
    mut get_penalty: impl FnMut(&T) -> f64,
) -> Vec<usize> {
    let mut scratch = FuzzyScratch::default();
    fuzzy_filter_indices_with_scratch_and_penalty(
        items,
        query,
        &mut scratch,
        |item, buf| write_text(item, buf),
        |item| get_penalty(item),
    )
}

pub fn fuzzy_filter_indices_with_scratch<T>(
    items: &[T],
    query: &str,
    scratch: &mut FuzzyScratch,
    mut write_text: impl FnMut(&T, &mut String),
) -> Vec<usize> {
    fuzzy_filter_indices_with_scratch_and_penalty(items, query, scratch, |item, buf| write_text(item, buf), |_| 0.0)
}

pub fn fuzzy_filter_indices_with_scratch_and_penalty<T>(
    items: &[T],
    query: &str,
    scratch: &mut FuzzyScratch,
    mut write_text: impl FnMut(&T, &mut String),
    mut get_penalty: impl FnMut(&T) -> f64,
) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..items.len()).collect();
    }
    let tokens: Vec<PreparedToken> = trimmed
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .map(PreparedToken::new)
        .collect();
    if tokens.is_empty() {
        return (0..items.len()).collect();
    }

    let all_tokens_ascii = tokens.iter().all(|t| t.is_ascii);
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        scratch.text_buf.clear();
        write_text(item, &mut scratch.text_buf);
        let text_is_ascii = scratch.text_buf.is_ascii();
        let mut total = 0.0f64;
        let mut all_ok = true;
        if text_is_ascii && all_tokens_ascii {
            scratch.t_lower_bytes.clear();
            scratch
                .t_lower_bytes
                .extend(scratch.text_buf.bytes().map(|b| b.to_ascii_lowercase()));
            for token in &tokens {
                let m = token.match_ascii(&scratch.t_lower_bytes, &mut scratch.positions);
                if m.matches {
                    total += m.score;
                } else {
                    all_ok = false;
                    break;
                }
            }
        } else {
            scratch.t_chars.clear();
            if text_is_ascii {
                scratch
                    .t_chars
                    .extend(scratch.text_buf.bytes().map(|b| b.to_ascii_lowercase() as char));
            } else {
                let t_lower = scratch.text_buf.to_lowercase();
                scratch.t_chars.extend(t_lower.chars());
            }
            for token in &tokens {
                let m = token.match_chars(&scratch.t_chars, &mut scratch.positions);
                if m.matches {
                    total += m.score;
                } else {
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok {
            scored.push((idx, total + get_penalty(item)));
        }
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

/// Filter and rank item indices by multi-token (whitespace or `/`) fuzzy quality (best first).
pub fn fuzzy_filter_indices<T>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<usize> {
    fuzzy_filter_indices_into(items, query, |item, buf| {
        buf.push_str(&get_text(item));
    })
}

pub fn fuzzy_filter<T: Clone>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<T> {
    fuzzy_filter_indices(items, query, get_text)
        .into_iter()
        .map(|i| items[i].clone())
        .collect()
}
