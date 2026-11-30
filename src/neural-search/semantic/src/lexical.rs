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

pub(crate) fn lexical_terms(text: &str) -> Vec<String> {
    let text = CAMEL_CASE_BOUNDARY
        .replace_all(text, "${1} ${2}")
        .to_lowercase();
    LEXICAL_WORD
        .find_iter(&text)
        .map(|m| m.as_str())
        .filter(|w| w.chars().count() > 1 && !STOP_WORDS.contains(w))
        .map(str::to_owned)
        .collect()
}

pub(crate) fn term_counts(path: &str, content: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for word in lexical_terms(content)
        .into_iter()
        .chain(lexical_terms(path))
    {
        *counts.entry(word).or_insert(0) += 1;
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
