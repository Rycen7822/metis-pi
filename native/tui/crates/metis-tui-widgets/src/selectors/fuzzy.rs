//! Unified fuzzy matcher (`pi-tui/src/fuzzy.ts` exact scoring & alpha/digit swap parity).

/// Result of matching a single fuzzy query token against a candidate string.
/// Lower `score` means a better match (exact match gets `-100.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

fn is_word_boundary_prev(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '-' | '_' | '.' | '/' | ':')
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

fn match_query_chars(query: &[char], text: &[char]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch { matches: true, score: 0.0 };
    }
    if query.len() > text.len() {
        return FuzzyMatch { matches: false, score: 0.0 };
    }

    let mut positions = Vec::with_capacity(query.len());
    let mut search_from = 0usize;
    for &qc in query {
        let Some(rel) = text[search_from..].iter().position(|&tc| tc == qc) else {
            return FuzzyMatch { matches: false, score: 0.0 };
        };
        let pos = search_from + rel;
        positions.push(pos);
        search_from = pos + 1;
    }

    let mut score = score_positions(text, &positions);

    // Also evaluate every contiguous occurrence so a greedy match across an earlier
    // prefix (e.g. "opus" in "openrouter/anthropic/claude-opus") never loses to a contiguous hit.
    let qlen = query.len();
    for start in 0..=text.len() - qlen {
        if &text[start..start + qlen] == query {
            for (k, slot) in positions.iter_mut().enumerate() {
                *slot = start + k;
            }
            score = score.min(score_positions(text, &positions));
        }
    }

    if query == text {
        score -= 100.0;
    }
    FuzzyMatch { matches: true, score }
}

fn swap_alpha_digits(lower: &str) -> Option<String> {
    let bytes = lower.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0].is_ascii_lowercase() {
        let split = bytes.iter().position(|b| !b.is_ascii_lowercase())?;
        if split < bytes.len() && bytes[split..].iter().all(u8::is_ascii_digit) {
            return Some(format!("{}{}", &lower[split..], &lower[..split]));
        }
    } else if bytes[0].is_ascii_digit() {
        let split = bytes.iter().position(|b| !b.is_ascii_digit())?;
        if split < bytes.len() && bytes[split..].iter().all(u8::is_ascii_lowercase) {
            return Some(format!("{}{}", &lower[split..], &lower[..split]));
        }
    }
    None
}

/// Fuzzy-match `query` against `text` with greedy + contiguous + alpha/digit swap (`4o`<->`o4`).
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let q_lower = query.to_lowercase();
    let t_lower = text.to_lowercase();
    let q_chars: Vec<char> = q_lower.chars().collect();
    let t_chars: Vec<char> = t_lower.chars().collect();

    let primary = match_query_chars(&q_chars, &t_chars);
    if primary.matches {
        return primary;
    }
    let Some(swapped) = swap_alpha_digits(&q_lower) else {
        return primary;
    };
    let s_chars: Vec<char> = swapped.chars().collect();
    let swapped_match = match_query_chars(&s_chars, &t_chars);
    if !swapped_match.matches {
        return primary;
    }
    FuzzyMatch {
        matches: true,
        score: swapped_match.score + 5.0,
    }
}

/// Filter and rank item indices by multi-token (whitespace or `/`) fuzzy quality (best first).
pub fn fuzzy_filter_indices<T>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..items.len()).collect();
    }
    let tokens: Vec<&str> = trimmed
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return (0..items.len()).collect();
    }

    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let text = get_text(item);
        let mut total = 0.0f64;
        let mut all_ok = true;
        for token in &tokens {
            let m = fuzzy_match(token, &text);
            if m.matches {
                total += m.score;
            } else {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            scored.push((idx, total));
        }
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

/// Filter and clone items sorted by fuzzy match quality.
pub fn fuzzy_filter<T: Clone>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<T> {
    fuzzy_filter_indices(items, query, get_text)
        .into_iter()
        .map(|i| items[i].clone())
        .collect()
}
