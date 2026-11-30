use crate::Result;
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

static CAMEL_CASE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").unwrap());
static LEXICAL_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]+").unwrap());
static STOP_WORDS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    concat!(
        "a an and are as at be been but by can do does for from had has have how i if in into is it its me not of on or our ",
        "should so that the their them there these they this to use using was we what when where which who will with would ",
        "you your function description purpose input output"
    ).split_whitespace().collect()
});

pub(crate) fn exact_identifier_pattern(query: &str) -> Result<Option<Regex>> {
    static IDENTIFIER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{L}_$][\p{L}\p{M}\p{N}_$]*").unwrap());
    let query = query.trim();
    let literals: Vec<_> = IDENTIFIER
        .find_iter(query)
        .map(|m| m.as_str())
        .filter(|word| {
            *word == query
                || word.contains(['_', '$'])
                || CAMEL_CASE_BOUNDARY.is_match(word)
                || word.chars().any(char::is_numeric)
        })
        .collect();
    if literals.is_empty() {
        return Ok(None);
    }
    let alternatives = literals
        .iter()
        .map(|s| regex::escape(s))
        .collect::<Vec<_>>()
        .join("|");
    let pattern = Regex::new(&format!(
        r"(?:^|[^\p{{L}}\p{{M}}\p{{N}}_$])(?:{alternatives})(?:$|[^\p{{L}}\p{{M}}\p{{N}}_$])"
    ))?;
    Ok(Some(pattern))
}

fn visit_terms(text: &str, mut visit: impl FnMut(&str)) {
    let mut accept = |word: &str| {
        if word.chars().nth(1).is_some() && !STOP_WORDS.contains(word) {
            visit(word);
        }
    };
    if !text.is_ascii() {
        let text = CAMEL_CASE_BOUNDARY
            .replace_all(text, "${1} ${2}")
            .to_lowercase();
        for word in LEXICAL_WORD.find_iter(&text) {
            accept(word.as_str());
        }
        return;
    }

    let lower = text.to_ascii_lowercase();
    let mut start = 0;
    let mut after_lower_or_digit = false;
    for (end, byte) in text.bytes().enumerate() {
        let delimiter = !byte.is_ascii_alphanumeric();
        if delimiter || (after_lower_or_digit && byte.is_ascii_uppercase()) {
            accept(&lower[start..end]);
            start = if delimiter { end + 1 } else { end };
        }
        after_lower_or_digit = byte.is_ascii_lowercase() || byte.is_ascii_digit();
    }
    accept(&lower[start..]);
}

pub(crate) fn lexical_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    visit_terms(text, |word| terms.push(word.to_owned()));
    terms
}

pub(crate) fn term_counts(path: &str, content: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for text in [content, path] {
        visit_terms(text, |word| {
            if let Some(count) = counts.get_mut(word) {
                *count += 1;
            } else {
                counts.insert(word.to_owned(), 1);
            }
        });
    }
    counts
}

pub(crate) fn inverse_document_frequency(corpus_len: usize, frequency: usize) -> f64 {
    if frequency == 0 {
        0.0
    } else {
        let df = frequency as f64;
        (1.0 + (corpus_len as f64 - df + 0.5) / (df + 0.5)).ln()
    }
}

// BM25 k1=1.5 and b=0.75; keep the existing evaluation order.
// idf is inverse document frequency; count is the document's term frequency.
pub(crate) fn bm25_term_score(idf: f64, count: usize, length: usize, average: f64) -> f64 {
    let count = count as f64;
    idf * count * 2.5 / (count + 1.5 * (0.25 + 0.75 * length as f64 / average))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_terms_preserve_ascii_boundaries_and_unicode_counts() {
        assert_eq!(
            lexical_terms("getHTTP x1Z HTTPServer\x0Cthe 123"),
            ["get", "http", "x1", "httpserver", "123"],
        );
        assert_eq!(
            term_counts("getHTTP/display.rs", "getHTTP CAFÉ ΟΣ İD"),
            HashMap::from([
                ("get".into(), 2),
                ("http".into(), 2),
                ("display".into(), 1),
                ("rs".into(), 1),
                ("café".into(), 1),
                ("ος".into(), 1),
            ]),
        );
    }
}
