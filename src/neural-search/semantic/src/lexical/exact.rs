//! Boundary-exact identifier matching with ASCII SIMD fast paths.
use super::CAMEL_CASE_BOUNDARY;
use crate::Result;
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use memchr::memmem::Finder;
use regex::Regex;
use std::sync::LazyLock;

static IDENTIFIER_CHAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{M}\p{N}_$]").unwrap());

pub(crate) enum ExactIdentifierMatcher {
    AsciiSingle(Finder<'static>),
    AsciiMulti(AhoCorasick),
    Unicode(Regex),
}

#[inline]
fn is_ascii_identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

#[inline]
fn has_identifier_boundaries(text: &str, start: usize, end: usize) -> bool {
    let bytes = text.as_bytes();
    if start > 0 {
        let prev = bytes[start - 1];
        let blocked = if prev.is_ascii() {
            is_ascii_identifier(prev)
        } else {
            let ch = text[..start].chars().next_back().expect("utf8 prefix");
            IDENTIFIER_CHAR.is_match(&text[start - ch.len_utf8()..start])
        };
        if blocked {
            return false;
        }
    }
    if end < bytes.len() {
        let next = bytes[end];
        let blocked = if next.is_ascii() {
            is_ascii_identifier(next)
        } else {
            IDENTIFIER_CHAR.is_match(&text[end..])
        };
        if blocked {
            return false;
        }
    }
    true
}

impl ExactIdentifierMatcher {
    pub(crate) fn is_match(&self, text: &str) -> bool {
        match self {
            Self::AsciiSingle(finder) => {
                let len = finder.needle().len();
                finder
                    .find_iter(text.as_bytes())
                    .any(|start| has_identifier_boundaries(text, start, start + len))
            }
            Self::AsciiMulti(ac) => ac
                .find_iter(text)
                .any(|mat| has_identifier_boundaries(text, mat.start(), mat.end())),
            Self::Unicode(pattern) => pattern.is_match(text),
        }
    }
}

pub(crate) fn exact_identifier_pattern(query: &str) -> Result<Option<ExactIdentifierMatcher>> {
    static IDENTIFIER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{L}_$][\p{L}\p{M}\p{N}_$]*").unwrap());
    let query = query.trim();
    let mut literals = Vec::new();
    for word in IDENTIFIER
        .find_iter(query)
        .map(|m| m.as_str())
        .filter(|word| {
            *word == query
                || word.contains(['_', '$'])
                || CAMEL_CASE_BOUNDARY.is_match(word)
                || word.chars().any(char::is_numeric)
        })
    {
        if !literals.contains(&word) {
            literals.push(word);
        }
    }
    if literals.is_empty() {
        return Ok(None);
    }
    if literals.iter().all(|s| s.is_ascii()) {
        if literals.len() == 1 {
            return Ok(Some(ExactIdentifierMatcher::AsciiSingle(
                Finder::new(literals[0].as_bytes()).into_owned(),
            )));
        }
        let ac = AhoCorasickBuilder::new()
            .match_kind(MatchKind::LeftmostLongest)
            .build(&literals)?;
        return Ok(Some(ExactIdentifierMatcher::AsciiMulti(ac)));
    }
    let alternatives = literals
        .iter()
        .map(|s| regex::escape(s))
        .collect::<Vec<_>>()
        .join("|");
    let pattern = Regex::new(&format!(
        r"(?:^|[^\p{{L}}\p{{M}}\p{{N}}_$])(?:{alternatives})(?:$|[^\p{{L}}\p{{M}}\p{{N}}_$])"
    ))?;
    Ok(Some(ExactIdentifierMatcher::Unicode(pattern)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_identifier_matcher_matches_reference_regex() -> Result<()> {
        for byte in 0u8..=127u8 {
            assert_eq!(
                is_ascii_identifier(byte),
                IDENTIFIER_CHAR.is_match(std::str::from_utf8(&[byte]).unwrap()),
            );
        }
        let identifier = Regex::new(r"[\p{L}_$][\p{L}\p{M}\p{N}_$]*").unwrap();
        let queries = [
            "how are routes registered",
            "Blueprint",
            "Where do Sheet.setActiveCell() and getActiveCell() delegate?",
            "foo_bar and foo_bar",
            "foo_bar and foo_bar_baz",
            "foo_bar_baz and foo_bar",
            "a_a",
            "v2 x1$y _init",
            "café_1 and getActiveCell",
            "αβ_2",
        ];
        let haystacks = [
            "",
            "Blueprint",
            " Blueprint ",
            "(Blueprint)",
            "Blueprint\n",
            "\nBlueprint",
            "MyBlueprint",
            "Blueprint2",
            "Blueprint_",
            "_Blueprint",
            "$Blueprint",
            "Blueprint$",
            "sheet.setActiveCell(addr);",
            "sheet.getActiveCell();",
            "presetActiveCell getActiveCellEx",
            "foo_bar_baz",
            "foo_bar_baz foo_bar",
            "xfoo_bar foo_bar_baz",
            "a_a_a",
            "a_a_a a_a",
            "Blueprint\u{0301}",
            "Blueprint\u{0301} Blueprint",
            "\u{0301}Blueprint",
            "éBlueprint",
            "Blueprinté",
            "αBlueprint",
            "Blueprint٢",
            "中Blueprint",
            "（Blueprint）",
            "—setActiveCell—",
            "getActiveCell\u{0301} setActiveCell",
            "café_1",
            "café_1x",
            "αβ_2()",
            "v2 x1$y _init",
        ];
        for query in queries {
            let trimmed = query.trim();
            let lits: Vec<_> = identifier
                .find_iter(trimmed)
                .map(|m| m.as_str())
                .filter(|w| {
                    *w == trimmed
                        || w.contains(['_', '$'])
                        || CAMEL_CASE_BOUNDARY.is_match(w)
                        || w.chars().any(char::is_numeric)
                })
                .collect();
            let reference = (!lits.is_empty())
                .then(|| {
                    let alt = lits
                        .iter()
                        .map(|s| regex::escape(s))
                        .collect::<Vec<_>>()
                        .join("|");
                    Regex::new(&format!(
                        r"(?:^|[^\p{{L}}\p{{M}}\p{{N}}_$])(?:{alt})(?:$|[^\p{{L}}\p{{M}}\p{{N}}_$])"
                    ))
                })
                .transpose()?;
            let matcher = exact_identifier_pattern(query)?;
            assert_eq!(matcher.is_some(), reference.is_some(), "{query:?}");
            if let (Some(matcher), Some(reference)) = (matcher, reference) {
                for hay in haystacks {
                    assert_eq!(
                        matcher.is_match(hay),
                        reference.is_match(hay),
                        "{query:?}/{hay:?}"
                    );
                }
            }
        }
        Ok(())
    }
}
