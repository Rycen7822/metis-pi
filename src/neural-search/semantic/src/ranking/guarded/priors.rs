//! Query/path priors adapted from Semble (MIT); see ../../../notices/Semble-MIT.txt.

use crate::Result;
use aho_corasick::{AhoCorasick, MatchKind};
use regex::Regex;
use std::{borrow::Cow, collections::HashSet, path::Path, sync::LazyLock};

const STRONG_PENALTY: f64 = 0.3;
const RANK_OFFSET: usize = 61;

pub(super) struct PathPrior {
    stem_boost: f64,
    definition_boost: f64,
    weight: f64,
    lift_test_penalty: bool,
}

static TEST_DIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|/)(?:tests?|__tests__|spec|testing)(?:/|$)").unwrap());
static TEST_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|/)(?:test_[^/]*\.(?:py|cpp|c|lua)|[^/]*_test\.(?:py|go|rb|cpp|c|dart|lua)",
        r"|[^/]*Tests?\.(?:java|kt|swift|cs)|[^/]*Test\.(?:php|scala)",
        r"|[^/]*_spec\.(?:rb|lua)|[^/]*\.(?:test|spec)\.[jt]sx?",
        r"|[^/]*Spec\.(?:kt|swift|scala)|[^/]*Suite\.scala|test_helpers?[^/]*\.\w+)\z"
    ))
    .unwrap()
});
static TEST_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^\s*(?:please\s+)?(?:find|locate|show(?: me)?|list|identify|which|what|where (?:is|are|can i find))\s+",
        r"(?:(?:the|any|existing|relevant|unit|integration|regression|functional)\s+){0,5}",
        r"(?:tests\b|test (?:cases?|files?|fixtures?)\b|test(?:\s+(?:for|of|covers?|that)\b|\s*[?!.]?\s*\z))",
        r"|^\s*(?:unit |integration |regression )?tests\s+(?:for|covering|of)\b"
    )).unwrap()
});
static PATH_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w.\-/\\]+").unwrap());
static IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-zA-Z_][a-zA-Z0-9_]*").unwrap());
static SYMBOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:[A-Za-z_][A-Za-z0-9_]*(?:(?:::|\\|->|\.)[A-Za-z_][A-Za-z0-9_]*)+",
        r"|_[A-Za-z0-9_]*|[A-Za-z][A-Za-z0-9]*[A-Z_][A-Za-z0-9_]*|[A-Z][A-Za-z0-9]*)\z"
    ))
    .unwrap()
});
static EMBEDDED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:[A-Z][a-z][a-zA-Z0-9]*[A-Z][a-zA-Z0-9]*|[a-z][a-zA-Z0-9]*[A-Z][a-zA-Z0-9]+)\b",
    )
    .unwrap()
});
static STOP_WORDS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    concat!(
        "a an and are as at be by do does for from has have how if in is it not of on or the to was ",
        "what when where which who why with"
    ).split_whitespace().collect()
});

fn is_test_path(normalized: &str) -> bool {
    TEST_DIR.is_match(normalized) || TEST_FILE.is_match(normalized)
}

fn normalize_slashes(path: &str) -> Cow<'_, str> {
    if path.contains('\\') {
        Cow::Owned(path.replace('\\', "/"))
    } else {
        Cow::Borrowed(path)
    }
}

fn asks_for_tests(query: &str) -> bool {
    TEST_REQUEST.is_match(query)
        || PATH_TOKEN.find_iter(query).any(|token| {
            let token = token.as_str();
            token.contains(['.', '/', '\\']) && is_test_path(&normalize_slashes(token))
        })
}

fn path_weights(path: &str) -> (f64, bool) {
    let normalized = normalize_slashes(path);
    let mut weight = 1.0;
    let test = is_test_path(&normalized);
    if test {
        weight *= STRONG_PENALTY;
    }
    if matches!(
        Path::new(path).file_name().and_then(|s| s.to_str()),
        Some("__init__.py" | "package-info.java")
    ) {
        weight *= 0.5;
    }
    let (mut has_compat, mut has_example) = (false, false);
    for part in normalized.split('/') {
        match part {
            "compat" | "_compat" | "legacy" => has_compat = true,
            "example" | "examples" | "_example" | "_examples" | "doc_src" | "docs_src" => {
                has_example = true;
            }
            _ => {}
        }
    }
    if has_compat {
        weight *= STRONG_PENALTY;
    }
    if has_example {
        weight *= STRONG_PENALTY;
    }
    if normalized.ends_with(".d.ts") {
        weight *= 0.7;
    }
    (weight, test)
}

fn identifier_parts(token: &str, parts: &mut HashSet<String>) {
    parts.insert(token.to_lowercase());
    let mut words = Vec::new();
    if token.contains('_') {
        words.extend(token.split('_').filter(|word| !word.is_empty()));
    } else {
        let bytes = token.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            let start = at;
            let first = bytes[at];
            at += 1;
            if first.is_ascii_digit() {
                while at < bytes.len() && bytes[at].is_ascii_digit() {
                    at += 1;
                }
            } else if first.is_ascii_alphabetic() {
                if first.is_ascii_uppercase() && bytes.get(at).is_some_and(u8::is_ascii_uppercase) {
                    while at < bytes.len() && bytes[at].is_ascii_uppercase() {
                        at += 1;
                    }
                    if bytes.get(at).is_some_and(u8::is_ascii_lowercase) {
                        at -= 1;
                    }
                } else {
                    while at < bytes.len() && bytes[at].is_ascii_lowercase() {
                        at += 1;
                    }
                }
            } else {
                continue;
            }
            words.push(&token[start..at]);
        }
    }
    if words.len() >= 2 {
        parts.extend(words.into_iter().map(str::to_lowercase));
    }
}

fn char_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

fn path_matches(path: &Path, keywords: &HashSet<String>) -> usize {
    let mut parts = HashSet::new();
    for name in [path.file_stem(), path.parent().and_then(Path::file_name)]
        .into_iter()
        .flatten()
    {
        if let Some(name) = name.to_str() {
            identifier_parts(name, &mut parts);
        }
    }
    let parts: Vec<(String, usize)> = parts
        .into_iter()
        .map(|part| {
            let count = char_len(&part);
            (part, count)
        })
        .collect();
    keywords
        .iter()
        .filter(|keyword| {
            let keyword_chars = char_len(keyword);
            parts.iter().any(|(part, part_chars)| {
                if part == *keyword {
                    return true;
                }
                let (short, short_chars, long) = if *part_chars < keyword.len() {
                    (part.as_str(), *part_chars, keyword.as_str())
                } else {
                    (keyword.as_str(), keyword_chars, part.as_str())
                };
                short_chars >= 3 && long.starts_with(short)
            })
        })
        .count()
}

const DEFINITIONS: &str = concat!(
    "class|module|defmodule|def|interface|struct|enum|trait|type|func|function|object|abstract class|data class",
    "|fn|fun|package|namespace|protocol|record|typedef|(?i:CREATE (?:TABLE|VIEW|PROCEDURE|FUNCTION))"
);

const MAX_FAST_DEFINITION_NAME_BYTES: usize = 64;
const MAX_FAST_DEFINITION_NAMES: usize = 16;
const MAX_FAST_DEFINITION_EXCERPT_BYTES: usize = 4 * 1024;
const FAST_DEFINITION_CHECKS_PER_QUERY: usize = 96;
const DEFINITION_HEAD_WINDOW_BYTES: usize = 4 * (DEFINITIONS.len() + 1);
static DEFINITION_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?:\A|\s)(?:{DEFINITIONS})\z")).unwrap());

enum Definition<'q> {
    NoSymbol,
    Single {
        name: &'q str,
        finder: memchr::memmem::Finder<'q>,
        checks_left: usize,
    },
    Multi {
        names: Vec<&'q str>,
        searcher: AhoCorasick,
        has_colon_prefix: bool,
        checks_left: usize,
    },
    Pattern(Regex),
}

impl<'q> Definition<'q> {
    fn new(names: &[&'q str]) -> Result<Self> {
        let reduced = reduce_definition_names(names);
        if reduced.is_empty() {
            return Ok(Self::NoSymbol);
        }
        if let [name] = reduced.as_slice() {
            let name = *name;
            if is_fast_definition_name(name) {
                return Ok(Self::Single {
                    name,
                    finder: memchr::memmem::Finder::new(name),
                    checks_left: FAST_DEFINITION_CHECKS_PER_QUERY,
                });
            }
        }
        if reduced.len() <= MAX_FAST_DEFINITION_NAMES
            && reduced.iter().all(|name| is_fast_definition_name(name))
            && let Ok(searcher) = AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&reduced)
        {
            let has_colon_prefix = has_colon_prefix_pair(&reduced);
            return Ok(Self::Multi {
                names: reduced,
                searcher,
                has_colon_prefix,
                checks_left: FAST_DEFINITION_CHECKS_PER_QUERY,
            });
        }
        Ok(Self::Pattern(definition_pattern(&reduced)?))
    }

    fn matches(&mut self, content: &str) -> Result<bool> {
        match self {
            Self::NoSymbol => Ok(false),
            Self::Pattern(pattern) => Ok(pattern.is_match(content)),
            Self::Single {
                name,
                finder,
                checks_left,
            } => {
                if let Some(found) = defines_single(content, name, finder, checks_left) {
                    return Ok(found);
                }
                let pattern = definition_pattern(&[name])?;
                let found = pattern.is_match(content);
                *self = Self::Pattern(pattern);
                Ok(found)
            }
            Self::Multi {
                names,
                searcher,
                has_colon_prefix,
                checks_left,
            } => {
                if let Some(found) =
                    defines_multi(content, names, searcher, *has_colon_prefix, checks_left)
                {
                    return Ok(found);
                }
                let pattern = definition_pattern(names)?;
                let found = pattern.is_match(content);
                *self = Self::Pattern(pattern);
                Ok(found)
            }
        }
    }
}

fn is_fast_definition_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FAST_DEFINITION_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.'))
}

fn has_colon_prefix_pair(names: &[&str]) -> bool {
    names.iter().any(|longer| {
        longer.contains(':')
            && names
                .iter()
                .any(|shorter| shorter.len() < longer.len() && longer.starts_with(shorter))
    })
}

fn is_qualifier_prefix(mut prefix: &str) -> bool {
    while !prefix.is_empty() {
        let Some(next) = after_qualifier(prefix) else {
            return false;
        };
        prefix = next;
    }
    true
}

fn reduce_definition_names<'q>(names: &[&'q str]) -> Vec<&'q str> {
    let mut unique: Vec<&'q str> = Vec::with_capacity(names.len());
    for &name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    if unique.len() <= 1 {
        return unique;
    }
    unique
        .iter()
        .copied()
        .filter(|&name| {
            !unique.iter().any(|&short| {
                short.len() < name.len()
                    && name.strip_suffix(short).is_some_and(is_qualifier_prefix)
            })
        })
        .collect()
}

fn definition_pattern(names: &[&str]) -> Result<Regex> {
    let alternatives = names
        .iter()
        .map(|name| regex::escape(name))
        .collect::<Vec<_>>()
        .join("|");
    Ok(Regex::new(&format!(
        r"(?:\A|\s)(?:{DEFINITIONS})\s+(?:[A-Za-z_][A-Za-z0-9_]*(?:\.|::))*(?:{alternatives})(?:\s|[<({{:\[;]|\z)"
    ))?)
}

fn after_qualifier(suffix: &str) -> Option<&str> {
    let first = *suffix.as_bytes().first()?;
    if !first.is_ascii_alphabetic() && first != b'_' {
        return None;
    }
    let len = suffix
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    let rest = &suffix[len..];
    rest.strip_prefix("::").or_else(|| rest.strip_prefix('.'))
}

fn definition_boundary(rest: &str) -> bool {
    rest.chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '<' | '(' | '{' | ':' | '[' | ';'))
}

fn matches_definition_token(mut token: &str, names: &[&str]) -> bool {
    loop {
        if names
            .iter()
            .any(|name| token.strip_prefix(name).is_some_and(definition_boundary))
        {
            return true;
        }
        let Some(next) = after_qualifier(token) else {
            return false;
        };
        token = next;
    }
}

fn matches_definition_head(content: &str, hit: usize, names: &[&str]) -> bool {
    let Some(space) = content[..hit].rfind(char::is_whitespace) else {
        return false;
    };
    let head = content[..space].trim_end_matches(char::is_whitespace);
    let mut start = head.len().saturating_sub(DEFINITION_HEAD_WINDOW_BYTES);
    while !head.is_char_boundary(start) {
        start -= 1;
    }
    DEFINITION_TAIL.find_at(head, start).is_some()
        && matches_definition_token(
            content[space..].trim_start_matches(char::is_whitespace),
            names,
        )
}

fn defines_fast(
    content: &str,
    names: &[&str],
    checks_left: &mut usize,
    mut next_hit: impl FnMut(&str) -> Option<(usize, usize, bool)>,
) -> Option<bool> {
    if content.len() > MAX_FAST_DEFINITION_EXCERPT_BYTES {
        return None;
    }
    let mut cursor = 0;
    while let Some((rel_start, rel_end, has_boundary)) = next_hit(&content[cursor..]) {
        let hit = cursor + rel_start;
        let end = cursor + rel_end;
        if !has_boundary {
            cursor = hit + 1;
            continue;
        }
        *checks_left = checks_left.checked_sub(1)?;
        if matches_definition_head(content, hit, names) {
            return Some(true);
        }
        let Some(next_space) = content[end..].find(char::is_whitespace) else {
            break;
        };
        cursor = end + next_space;
    }
    Some(false)
}

fn defines_single(
    content: &str,
    name: &str,
    finder: &memchr::memmem::Finder<'_>,
    checks_left: &mut usize,
) -> Option<bool> {
    defines_fast(content, &[name], checks_left, |slice| {
        let start = finder.find(slice.as_bytes())?;
        let end = start + name.len();
        Some((start, end, definition_boundary(&slice[end..])))
    })
}

fn defines_multi(
    content: &str,
    names: &[&str],
    searcher: &AhoCorasick,
    has_colon_prefix: bool,
    checks_left: &mut usize,
) -> Option<bool> {
    defines_fast(content, names, checks_left, |slice| {
        let found = searcher.find(slice.as_bytes())?;
        let (start, end) = (found.start(), found.end());
        let tail = &slice[start..];
        let has_boundary = definition_boundary(&tail[end - start..])
            || (has_colon_prefix
                && names.iter().any(|name| {
                    name.len() < end - start
                        && tail.starts_with(name)
                        && definition_boundary(&tail[name.len()..])
                }));
        Some((start, end, has_boundary))
    })
}

pub(super) struct QueryPriors<'q> {
    keywords: HashSet<String>,
    definition: Definition<'q>,
    definition_names: Vec<String>,
    definition_unit: f64,
    test_intent: bool,
}

impl<'q> QueryPriors<'q> {
    pub(super) fn new(query: &'q str) -> Result<Self> {
        let trimmed = query.trim();
        let bare = SYMBOL.is_match(trimmed);
        let names = if bare {
            let short = ["::", "\\", "->", "."]
                .iter()
                .find_map(|separator| trimmed.rsplit_once(separator).map(|(_, short)| short));
            match short {
                Some(short) => vec![short, trimmed],
                None => vec![trimmed],
            }
        } else {
            EMBEDDED
                .find_iter(query)
                .map(|found| found.as_str())
                .collect()
        };
        let definition = Definition::new(&names)?;
        let keywords = if bare {
            HashSet::new()
        } else {
            IDENTIFIER
                .find_iter(query)
                .map(|found| found.as_str().to_ascii_lowercase())
                .filter(|word| word.len() > 2 && !STOP_WORDS.contains(word.as_str()))
                .collect()
        };
        Ok(Self {
            keywords,
            definition,
            definition_names: names.into_iter().map(str::to_lowercase).collect(),
            definition_unit: (1.0 / RANK_OFFSET as f64) * 3.0 * if bare { 1.0 } else { 0.5 },
            test_intent: asks_for_tests(query),
        })
    }

    pub(super) fn path_prior(&self, path: &str) -> PathPrior {
        let (weight, test_path) = path_weights(path);
        let path = Path::new(path);
        let mut stem_boost = 0.0;
        if !self.keywords.is_empty() {
            let ratio = path_matches(path, &self.keywords) as f64 / self.keywords.len() as f64;
            if ratio >= 0.10 {
                stem_boost = (1.0 / RANK_OFFSET as f64) * ratio;
            }
        }
        let mut definition_boost = self.definition_unit;
        if !self.definition_names.is_empty() {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_lowercase();
            let plain = stem.replace('_', "");
            let stems = [
                stem.as_str(),
                &plain,
                stem.trim_end_matches('s'),
                plain.trim_end_matches('s'),
            ];
            if self
                .definition_names
                .iter()
                .any(|name| stems.contains(&name.as_str()))
            {
                definition_boost *= 1.5;
            }
        }
        PathPrior {
            stem_boost,
            definition_boost,
            weight,
            lift_test_penalty: self.test_intent && test_path,
        }
    }

    pub(super) fn score(
        &mut self,
        native_rank: usize,
        content: &str,
        path: &PathPrior,
    ) -> Result<f64> {
        let mut score = 1.0 / (RANK_OFFSET + native_rank) as f64 + path.stem_boost;
        if self.definition.matches(content)? {
            score += path.definition_boost;
        }
        score *= path.weight;
        Ok(if path.lift_test_penalty {
            score / STRONG_PENALTY
        } else {
            score
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn multi_unreduced<'q>(names: &[&'q str]) -> Definition<'q> {
        let searcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(names)
            .unwrap();
        Definition::Multi {
            names: names.to_vec(),
            searcher,
            has_colon_prefix: has_colon_prefix_pair(names),
            checks_left: FAST_DEFINITION_CHECKS_PER_QUERY,
        }
    }

    #[test]
    fn fast_definition_matches_regex_across_single_multi_qualified_and_overlapping() -> Result<()> {
        let utf8_pad = "界".repeat(300);
        let over_4k = format!("{} fn RequestContext(", "x ".repeat(2200));
        let budget_exhaust = format!("{} def LocalProxy(", "LocalProxy; ".repeat(120));
        let cases: &[(&[&str], &[&str])] = &[
            (
                &["Blueprint"],
                &[
                    "class Blueprint:",
                    "class flask::Blueprint(",
                    "class flask.Blueprint(",
                    "abstract class\u{00a0}Outer::Blueprint{",
                    "CREATE TABLE Blueprint(",
                    "create view foo.Blueprint;",
                    "fn Blueprints(",
                    "fn Blueprint.other",
                    "not_a_def Blueprint(",
                    &format!("{utf8_pad} fn Blueprint("),
                ],
            ),
            (
                &["Blueprint", "flask::Blueprint"],
                &[
                    "class Blueprint:",
                    "class flask::Blueprint(",
                    "class other::flask::Blueprint(",
                    "class xflask::Blueprint(",
                    "class flask.Blueprint(",
                    "let x = flask::Blueprint;",
                ],
            ),
            (
                &["LocalProxy", "RequestContext"],
                &[
                    "class LocalProxy(",
                    "def RequestContext:",
                    "fn pkg::RequestContext<T>",
                    "class\u{00a0}werkzeug.LocalProxy:",
                    "class\u{2003}LocalProxy;",
                    "fn LocalProxyHelper(",
                    "compare LocalProxy and RequestContext",
                    over_4k.as_str(),
                    budget_exhaust.as_str(),
                ],
            ),
            (
                &["setActiveCell", "getActiveCell"],
                &[
                    "public void setActiveCell(CellAddress address)",
                    "fn Sheet.setActiveCell(",
                    "def getActiveCell(",
                    "fn HSSF::Sheet.getActiveCell[",
                    "Sheet.setActiveCell() and getActiveCell()",
                ],
            ),
            (
                &["Match", "RealMatch"],
                &[
                    "fn NotMatch::RealMatch(",
                    "fn NotMatch::Match(",
                    "fn NotMatch::Other(",
                    "fn RealMatch(",
                    "fn Match(",
                ],
            ),
            (
                &["foo::Bar", "Bar"],
                &[
                    "fn xfoo::Bar(",
                    "fn foo::Bar(",
                    "fn Bar(",
                    "fn xfoo::BarBaz(",
                    "fn 123::Bar(",
                ],
            ),
            (
                &["ab", "ab::cx"],
                &[
                    "fn ab::cxy(",
                    "fn ab::cx(",
                    "fn x::ab::cxy(",
                    "fn ab.cxy(",
                    "fn abx(",
                ],
            ),
            (
                &["ab", "ab.cd"],
                &[
                    "fn ab.cd(",
                    "fn ab.cdx(",
                    "fn x.ab.cd(",
                    "fn ab(",
                    "fn ab.other(",
                ],
            ),
            (
                &["a::b", "b::c"],
                &["fn xa::b::c(", "fn a::b::c(", "fn x::b::c(", "fn xa::b("],
            ),
            (
                &["Foo", "FooBar"],
                &["fn Foo(", "fn FooBar(", "fn FooBarBaz(", "fn x::FooBar("],
            ),
            (&["a.a"], &["fn a.a.a(", "fn a.a(", "fn a.ab(", "fn x.a.a("]),
            (
                &["Bar", r"Foo\Bar"],
                &[r"class Foo\Bar{", "class Bar{", r"class x\Bar{"],
            ),
        ];

        for &(names, contents) in cases {
            let regex = definition_pattern(names)?;
            for &content in contents {
                let expected = regex.is_match(content);
                let mut fast = Definition::new(names)?;
                assert_eq!(
                    fast.matches(content)?,
                    expected,
                    "Definition::new mismatch for {names:?} on {content:?}"
                );
                if names.len() >= 2 && names.iter().all(|n| is_fast_definition_name(n)) {
                    let mut direct = multi_unreduced(names);
                    assert_eq!(
                        direct.matches(content)?,
                        expected,
                        "Definition::Multi mismatch for {names:?} on {content:?}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn adversarial_repeated_qualifiers_stay_linear_and_exact() -> Result<()> {
        let repeated = format!("not_a_definition {}Tail", "Foo::".repeat(1024));
        let invalid_prefix = format!("fn 1x::{}Tail(", "Foo::".repeat(500));
        let valid_tail = format!("fn {}Tail(", "Foo::".repeat(500));
        let suffix_noise = format!("fn {}End(", "a::NotFoo::".repeat(250));

        for (names, content) in [
            (&["Foo", "Bar"][..], repeated.as_str()),
            (&["Foo", "Tail"][..], repeated.as_str()),
            (&["Foo", "Tail"][..], invalid_prefix.as_str()),
            (&["Tail", "Bar"][..], valid_tail.as_str()),
            (&["Foo", "Bar"][..], suffix_noise.as_str()),
        ] {
            let expected = definition_pattern(names)?.is_match(content);
            let mut def = Definition::new(names)?;
            assert_eq!(def.matches(content)?, expected);
            if content.len() <= MAX_FAST_DEFINITION_EXCERPT_BYTES {
                if let Definition::Multi { checks_left, .. } = def {
                    assert!(
                        checks_left >= FAST_DEFINITION_CHECKS_PER_QUERY - 2,
                        "unexpected check burn: {checks_left} left on len {}",
                        content.len()
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn qualified_bare_queries_reduce_to_single_and_multi_uses_aho_corasick() -> Result<()> {
        assert!(matches!(
            QueryPriors::new("flask::Blueprint")?.definition,
            Definition::Single {
                name: "Blueprint",
                ..
            }
        ));
        assert!(matches!(
            QueryPriors::new("werkzeug.LocalProxy")?.definition,
            Definition::Single {
                name: "LocalProxy",
                ..
            }
        ));
        assert!(matches!(
            QueryPriors::new("compare LocalProxy and RequestContext")?.definition,
            Definition::Multi { .. }
        ));
        assert!(matches!(
            QueryPriors::new("Sheet.setActiveCell() and getActiveCell()")?.definition,
            Definition::Multi { .. }
        ));
        let many: Vec<String> = (0..17).map(|i| format!("Sym{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(matches!(Definition::new(&refs)?, Definition::Pattern(_)));
        Ok(())
    }
}
