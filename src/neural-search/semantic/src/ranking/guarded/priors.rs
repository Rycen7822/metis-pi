//! Query/path priors adapted from Semble (MIT); see ../../../notices/Semble-MIT.txt.

use crate::Result;
use regex::Regex;
use std::{collections::HashSet, path::Path, sync::LazyLock};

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

fn asks_for_tests(query: &str) -> bool {
    TEST_REQUEST.is_match(query)
        || PATH_TOKEN.find_iter(query).any(|token| {
            let token = token.as_str();
            token.contains(['.', '/', '\\']) && is_test_path(&token.replace('\\', "/"))
        })
}

fn path_weights(path: &str) -> (f64, bool) {
    let normalized = path.replace('\\', "/");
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
    if normalized
        .split('/')
        .any(|part| matches!(part, "compat" | "_compat" | "legacy"))
    {
        weight *= STRONG_PENALTY;
    }
    if normalized.split('/').any(|part| {
        matches!(
            part,
            "example" | "examples" | "_example" | "_examples" | "doc_src" | "docs_src"
        )
    }) {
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
    keywords
        .iter()
        .filter(|keyword| {
            parts.iter().any(|part| {
                if part == *keyword {
                    return true;
                }
                let (short, long) = if part.chars().count() < keyword.len() {
                    (part.as_str(), keyword.as_str())
                } else {
                    (keyword.as_str(), part.as_str())
                };
                short.chars().count() >= 3 && long.starts_with(short)
            })
        })
        .count()
}

const DEFINITIONS: &str = concat!(
    "class|module|defmodule|def|interface|struct|enum|trait|type|func|function|object|abstract class|data class",
    "|fn|fun|package|namespace|protocol|record|typedef|(?i:CREATE (?:TABLE|VIEW|PROCEDURE|FUNCTION))"
);

pub(super) struct QueryPriors {
    keywords: HashSet<String>,
    definition: Option<Regex>,
    definition_names: Vec<String>,
    definition_unit: f64,
    test_intent: bool,
}

impl QueryPriors {
    pub(super) fn new(query: &str) -> Result<Self> {
        let bare = SYMBOL.is_match(query.trim());
        let names = if bare {
            let full = query.trim();
            let short = ["::", "\\", "->", "."]
                .iter()
                .find_map(|separator| full.rsplit_once(separator).map(|(_, short)| short))
                .unwrap_or(full);
            if short == full {
                vec![short]
            } else {
                vec![short, full]
            }
        } else {
            EMBEDDED
                .find_iter(query)
                .map(|found| found.as_str())
                .collect()
        };
        let definition = if names.is_empty() {
            None
        } else {
            let alternatives = names
                .iter()
                .map(|name| regex::escape(name))
                .collect::<Vec<_>>()
                .join("|");
            Some(Regex::new(&format!(
                r"(?:\A|\s)(?:{DEFINITIONS})\s+(?:[A-Za-z_][A-Za-z0-9_]*(?:\.|::))*(?:{alternatives})(?:\s|[<({{:\[;]|\z)"
            ))?)
        };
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
        if self.definition.is_some() {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_lowercase();
            let plain = stem.replace('_', "");
            let matches = self.definition_names.iter().any(|name| {
                [
                    stem.as_str(),
                    &plain,
                    stem.trim_end_matches('s'),
                    plain.trim_end_matches('s'),
                ]
                .contains(&name.as_str())
            });
            if matches {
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

    pub(super) fn score(&self, native_rank: usize, content: &str, path: &PathPrior) -> f64 {
        let base = 1.0 / (RANK_OFFSET + native_rank) as f64 + path.stem_boost;
        let score = if self
            .definition
            .as_ref()
            .is_some_and(|pattern| pattern.is_match(content))
        {
            base + path.definition_boost
        } else {
            base
        } * path.weight;
        if path.lift_test_penalty {
            score / STRONG_PENALTY
        } else {
            score
        }
    }
}
