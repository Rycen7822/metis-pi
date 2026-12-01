mod exact;

pub(crate) use exact::{
    ExactIdentifierMatcher, exact_identifier_pattern, has_unicode_boundary_hazard,
};

use foldhash::fast::RandomState as FastHash;
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};

static CAMEL_CASE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").unwrap());
static LEXICAL_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]+").unwrap());

const RETAINED_SCRATCH_BYTES: usize = 64 * 1024;
const LINEAR_QUERY_TERMS_MAX: usize = 12;

// 0 = delimiter, 1 = ASCII lowercase or digit, 2 = ASCII uppercase.
const ASCII_CLASS: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        table[b] = if (b >= b'a' as usize && b <= b'z' as usize)
            || (b >= b'0' as usize && b <= b'9' as usize)
        {
            1
        } else if b >= b'A' as usize && b <= b'Z' as usize {
            2
        } else {
            0
        };
        b += 1;
    }
    table
};

#[inline]
fn is_stop_word(word: &str) -> bool {
    match word.len() {
        1 => matches!(word, "a" | "i"),
        2 => matches!(
            word,
            "an" | "as"
                | "at"
                | "be"
                | "by"
                | "do"
                | "if"
                | "in"
                | "is"
                | "it"
                | "me"
                | "of"
                | "on"
                | "or"
                | "so"
                | "to"
                | "we"
        ),
        3 => matches!(
            word,
            "and"
                | "are"
                | "but"
                | "can"
                | "for"
                | "had"
                | "has"
                | "how"
                | "its"
                | "not"
                | "our"
                | "the"
                | "use"
                | "was"
                | "who"
                | "you"
        ),
        4 => matches!(
            word,
            "been"
                | "does"
                | "from"
                | "have"
                | "into"
                | "that"
                | "them"
                | "they"
                | "this"
                | "what"
                | "when"
                | "will"
                | "with"
                | "your"
        ),
        5 => matches!(
            word,
            "input" | "their" | "there" | "these" | "using" | "where" | "which" | "would"
        ),
        6 => matches!(word, "output" | "should"),
        7 => word == "purpose",
        8 => word == "function",
        11 => word == "description",
        _ => false,
    }
}

#[inline(always)]
fn for_each_ascii_span(bytes: &[u8], mut on_span: impl FnMut(usize, usize, bool)) {
    let mut start = 0;
    let mut has_upper = false;
    let mut after_lower_or_digit = false;
    for (end, &byte) in bytes.iter().enumerate() {
        let class = ASCII_CLASS[byte as usize];
        let delimiter = class == 0;
        let upper = class == 2;
        if delimiter || (after_lower_or_digit && upper) {
            if end - start >= 2 {
                on_span(start, end, has_upper);
            }
            start = if delimiter { end + 1 } else { end };
            has_upper = upper;
        } else if upper {
            has_upper = true;
        }
        after_lower_or_digit = class == 1;
    }
    if bytes.len() - start >= 2 {
        on_span(start, bytes.len(), has_upper);
    }
}

fn visit_terms(text: &str, mut visit: impl FnMut(&str)) {
    if !text.is_ascii() {
        let text = CAMEL_CASE_BOUNDARY
            .replace_all(text, "${1} ${2}")
            .to_lowercase();
        for word in LEXICAL_WORD.find_iter(&text) {
            let word = word.as_str();
            if word.chars().nth(1).is_some() && !is_stop_word(word) {
                visit(word);
            }
        }
        return;
    }
    let mut stack = [0u8; 64];
    for_each_ascii_span(text.as_bytes(), |start, end, has_upper| {
        let slice = &text[start..end];
        if !has_upper {
            if !is_stop_word(slice) {
                visit(slice);
            }
        } else if slice.len() <= stack.len() {
            let len = slice.len();
            for (dst, &src) in stack[..len].iter_mut().zip(slice.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            let word = std::str::from_utf8(&stack[..len]).expect("ascii");
            if !is_stop_word(word) {
                visit(word);
            }
        } else {
            let owned = slice.to_ascii_lowercase();
            if !is_stop_word(&owned) {
                visit(&owned);
            }
        }
    });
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

enum TermLookup<'a> {
    Linear(&'a [String]),
    Map(HashMap<&'a str, usize, FastHash>),
}

pub(crate) struct QueryMatcher<'a> {
    len_mask: u64,
    first_byte: [u64; 4],
    lookup: TermLookup<'a>,
    counts: Vec<usize>,
}
impl<'a> QueryMatcher<'a> {
    pub(crate) fn new(terms: &'a [String]) -> Self {
        let mut len_mask = 0u64;
        let mut first_byte = [0u64; 4];
        for term in terms {
            if let Some(&b0) = term.as_bytes().first() {
                len_mask |= 1u64 << term.len().min(63);
                first_byte[(b0 >> 6) as usize] |= 1u64 << (b0 & 63);
            }
        }
        let lookup = if terms.len() <= LINEAR_QUERY_TERMS_MAX {
            TermLookup::Linear(terms)
        } else {
            let mut map = HashMap::with_capacity_and_hasher(terms.len(), FastHash::default());
            for (id, term) in terms.iter().enumerate() {
                map.entry(term.as_str()).or_insert(id);
            }
            TermLookup::Map(map)
        };
        Self {
            len_mask,
            first_byte,
            lookup,
            counts: vec![0; terms.len()],
        }
    }

    pub(crate) fn match_document(
        &mut self,
        path: &str,
        content: &str,
    ) -> (usize, Vec<(usize, usize)>) {
        let mut length = 0usize;
        let mut matched = false;
        let (len_mask, first_byte, lookup, counts) = (
            self.len_mask,
            self.first_byte,
            &self.lookup,
            &mut self.counts,
        );
        for text in [content, path] {
            visit_terms(text, |word| {
                length += 1;
                let bytes = word.as_bytes();
                let b0 = bytes[0];
                if (len_mask & (1u64 << bytes.len().min(63))) != 0
                    && (first_byte[(b0 >> 6) as usize] & (1u64 << (b0 & 63))) != 0
                {
                    let found = match lookup {
                        TermLookup::Linear(terms) => terms.iter().position(|t| t == word),
                        TermLookup::Map(map) => map.get(word).copied(),
                    };
                    if let Some(id) = found {
                        counts[id] += 1;
                        matched = true;
                    }
                }
            });
        }
        if !matched {
            return (length, Vec::new());
        }
        let matches = counts
            .iter_mut()
            .enumerate()
            .filter_map(|(id, slot)| {
                let count = std::mem::take(slot);
                (count > 0).then_some((id, count))
            })
            .collect();
        (length, matches)
    }
}

pub(crate) type FastCounts<'a> = HashMap<&'a str, usize, FastHash>;

fn push_lower(scratch: &mut String, text: &str) -> (usize, bool) {
    let start = scratch.len();
    let ascii = text.is_ascii();
    if ascii {
        scratch.push_str(text);
        scratch[start..].make_ascii_lowercase();
    } else {
        scratch.push_str(
            &CAMEL_CASE_BOUNDARY
                .replace_all(text, "${1} ${2}")
                .to_lowercase(),
        );
    }
    (scratch.len(), ascii)
}

fn count_terms<'a>(
    original: &str,
    lower: &'a str,
    ascii: bool,
    counts: &mut FastCounts<'a>,
    total: &mut usize,
) {
    if ascii {
        for_each_ascii_span(original.as_bytes(), |start, end, _| {
            let word = &lower[start..end];
            if !is_stop_word(word) {
                *total += 1;
                *counts.entry(word).or_insert(0) += 1;
            }
        });
    } else {
        for word in LEXICAL_WORD.find_iter(lower) {
            let word = word.as_str();
            if word.chars().nth(1).is_some() && !is_stop_word(word) {
                *total += 1;
                *counts.entry(word).or_insert(0) += 1;
            }
        }
    }
}

pub(crate) fn with_borrowed_term_counts<T>(
    path: &str,
    content: &str,
    scratch: &mut String,
    consume: impl FnOnce(&FastCounts<'_>, usize) -> T,
) -> T {
    if scratch.capacity() > RETAINED_SCRATCH_BYTES {
        *scratch = String::new();
    }
    scratch.clear();
    let (content_end, content_ascii) = push_lower(scratch, content);
    let (_, path_ascii) = push_lower(scratch, path);
    let estimated = ((content.len() + path.len()) / 16).clamp(16, 1024);
    let mut counts = HashMap::with_capacity_and_hasher(estimated, FastHash::default());
    let mut total = 0usize;
    count_terms(
        content,
        &scratch[..content_end],
        content_ascii,
        &mut counts,
        &mut total,
    );
    count_terms(
        path,
        &scratch[content_end..],
        path_ascii,
        &mut counts,
        &mut total,
    );
    consume(&counts, total)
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

    #[test]
    fn stop_word_matcher_matches_exact_word_list() {
        let expected: std::collections::HashSet<&str> = concat!(
            "a an and are as at be been but by can do does for from had has have how i if in into is it its me not of on or our ",
            "should so that the their them there these they this to use using was we what when where which who will with would ",
            "you your function description purpose input output"
        )
        .split_whitespace()
        .collect();
        for &word in &expected {
            assert!(is_stop_word(word), "missing stop word {word}");
        }
        for word in [
            "",
            "x",
            "ab",
            "foo",
            "func",
            "functions",
            "descriptions",
            "inputs",
            "outputs",
            "purposes",
            "get",
            "http",
            "the1",
            "and_",
            "The",
        ] {
            assert_eq!(is_stop_word(word), expected.contains(word), "{word}");
        }
    }

    #[test]
    fn query_term_matches_and_borrowed_counts_match_term_counts() {
        let long_upper = "SuperLongCamelCaseIdentifierWithMoreThanSixtyFourCharactersTotalValue123";
        let cases = [
            ("getHTTP/display.rs", "getHTTP CAFÉ ΟΣ İD the and of"),
            ("src/a_b.rs", "HTTPServer x1Z A_b AB_cd getHTTP"),
            ("path/ONLY_UPPER.py", long_upper),
            ("plain.rs", "only stop words the and for with in on to"),
            ("src/mix.rs", "caféBar getHTTP2026_test fooBarBaz"),
        ];
        let small: Vec<String> = [
            "café",
            "get",
            "http",
            "rs",
            &long_upper.to_ascii_lowercase(),
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let mut wide: Vec<String> = (0..20).map(|i| format!("term{i}")).collect();
        wide.extend(small.iter().cloned());
        wide.sort();
        wide.dedup();

        let mut scratch = String::new();
        for terms in [&small, &wide] {
            let mut matcher = QueryMatcher::new(terms);
            for (path, content) in cases {
                let reference = term_counts(path, content);
                let ref_len: usize = reference.values().sum();
                let ref_matches: Vec<(usize, usize)> = terms
                    .iter()
                    .enumerate()
                    .filter_map(|(id, term)| reference.get(term).map(|&c| (id, c)))
                    .collect();
                assert_eq!(
                    matcher.match_document(path, content),
                    (ref_len, ref_matches)
                );
                with_borrowed_term_counts(path, content, &mut scratch, |counts, total| {
                    assert_eq!(total, ref_len);
                    let owned: HashMap<String, usize> =
                        counts.iter().map(|(&k, &v)| (k.to_owned(), v)).collect();
                    assert_eq!(owned, reference);
                });
            }
        }
    }
}
