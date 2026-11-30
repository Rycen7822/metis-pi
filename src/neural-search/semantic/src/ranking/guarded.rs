mod priors;
mod source;

use crate::{Chunk, Result};
use priors::QueryPriors;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

pub(super) const POOL: usize = 50;
const HEAD: usize = 10;
const LOCKED: usize = 2;
const MAX_ADMISSIONS: usize = 4;
const NEAR: f64 = 0.90;

pub(super) fn order(chunks: &[Chunk], query: &str, root: &Path) -> Result<Vec<usize>> {
    let mut proofs = source::ExcerptProofs::new(root);
    let mut priors = QueryPriors::new(query)?;
    let pool = &chunks[..chunks.len().min(POOL)];
    let mut paths = HashMap::new();
    let mut scores = Vec::with_capacity(pool.len());
    for (i, chunk) in pool.iter().enumerate() {
        let path = paths
            .entry(chunk.path.as_str())
            .or_insert_with(|| priors.path_prior(&chunk.path));
        scores.push(priors.score(i, &chunk.content, path)?);
    }
    let mut ranked: Vec<_> = (0..pool.len()).collect();
    ranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
    let head = &ranked[..ranked.len().min(HEAD)];
    if head
        .iter()
        .any(|&i| pool[i].start == 0 || pool[i].end < pool[i].start)
    {
        return Ok((0..chunks.len()).collect());
    }
    let locked = &head[..head.len().min(LOCKED)];
    let mut seen = HashSet::new();
    let mut reserved: HashSet<_> = head
        .iter()
        .copied()
        .filter(|&i| seen.insert(&pool[i].path))
        .collect();
    reserved.extend(locked);
    let mut anchored = HashSet::new();
    for &i in locked.iter().filter(|&&i| anchored.insert(&pool[i].path)) {
        let anchor = &pool[i];
        if let Some(j) = head.iter().copied().find(|&j| {
            let sibling = &pool[j];
            sibling.path == anchor.path
                && (sibling.end < anchor.start || sibling.start > anchor.end)
                && scores[j] >= NEAR * scores[i]
        }) {
            reserved.insert(j);
        }
    }
    let nominees = ranked[head.len()..]
        .iter()
        .copied()
        .filter(|&i| seen.insert(&pool[i].path));
    let victims = head
        .iter()
        .rev()
        .copied()
        .filter(|i| !reserved.contains(i))
        .filter(|&i| {
            head.iter()
                .any(|j| reserved.contains(j) && proofs.covered(&pool[i], &pool[*j]))
        });
    let mut chosen: HashSet<_> = head.iter().copied().collect();
    for (nominee, victim) in nominees.zip(victims).take(MAX_ADMISSIONS) {
        if scores[nominee] < NEAR * scores[victim] {
            break;
        }
        chosen.remove(&victim);
        chosen.insert(nominee);
    }

    let mut result = locked.to_vec();
    let mut emitted: HashSet<_> = locked.iter().map(|&i| &pool[i].path).collect();
    let mut pending: Vec<_> = ranked
        .iter()
        .copied()
        .filter(|i| chosen.contains(i) && !locked.contains(i))
        .collect();
    while let Some(&best) = pending.first() {
        let at = pending
            .iter()
            .position(|&i| !emitted.contains(&pool[i].path) && scores[i] >= NEAR * scores[best])
            .unwrap_or(0);
        let picked = pending.remove(at);
        result.push(picked);
        emitted.insert(&pool[picked].path);
    }
    result.extend((0..chunks.len()).filter(|i| !chosen.contains(i)));
    crate::request::check()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(path: &str, start: usize, end: usize, content: &str) -> Chunk {
        Chunk {
            path: path.into(),
            start,
            end,
            content: content.into(),
            counts: HashMap::new(),
            scores: None,
        }
    }

    #[test]
    fn file_diversity_can_replace_proven_overlap_but_not_distinct_or_unproven_evidence()
    -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let source = fixture.path().join("anchor.rs");
        std::fs::write(&source, "first\nsecond\nthird\nfourth\n")?;
        let mut candidates = vec![chunk("anchor.rs", 2, 3, "second\nthird\n")];
        candidates.extend((1..9).map(|n| chunk(&format!("item{n}.rs"), 1, 1, "other\n")));

        candidates.push(chunk("anchor.rs", 3, 4, "third\nfourth\n"));
        candidates.push(chunk("novel.rs", 1, 1, "novel\n"));
        let order_at = |cards: &[Chunk]| order(cards, "zzzz", fixture.path());
        let distinct = order_at(&candidates)?;
        assert_eq!(&distinct[..2], &[0, 1]);
        assert!(distinct[..10].contains(&9) && !distinct[..10].contains(&10));

        candidates[9] = chunk("anchor.rs", 3, 3, "third\n");
        assert!(order_at(&candidates)?[..10].contains(&10));

        std::fs::write(source, "first\r\nsecond\r\nthird\r\nfourth\r\n")?;
        assert!(order_at(&candidates)?[..10].contains(&9));
        Ok(())
    }

    #[test]
    fn definition_boost_requires_a_complete_case_sensitive_symbol() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let late = format!("{}\nfn FindUser(", "use FindUser; ".repeat(128));
        for (content, boosted) in [
            ("abstract class\u{00a0}Outer::FindUser(", true),
            ("def def FindUser(", true),
            ("  fn Outer::FindUser::Method(", true),
            ("fn FindUser.other", false),
            ("fn FindUsers(", false),
            ("fn finduser(", false),
            ("obj.def FindUser(", false),
            ("let f = FindUser;", false),
            (late.as_str(), true),
        ] {
            let candidates = [
                chunk("src/first.rs", 1, 1, "helper()"),
                chunk("src/second.rs", 1, 1, content),
            ];
            assert_eq!(
                order(&candidates, "FindUser", fixture.path())?[0],
                usize::from(boosted),
                "{content}"
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_intent_cancels_only_the_test_path_penalty() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let candidates = [
            chunk("checks/validate_test.go", 1, 1, "validate empty fields"),
            chunk("source/validate.go", 1, 1, "validate empty fields"),
            chunk("compat/validate_test.go", 1, 1, "validate empty fields"),
        ];
        let top = |query| -> Result<usize> { Ok(order(&candidates, query, fixture.path())?[0]) };
        assert_eq!(top("How do we test for empty fields?")?, 1);
        assert_eq!(top("Which regression tests validate empty fields?")?, 0);
        let ordered = order(
            &candidates,
            "Show me tests for empty fields",
            fixture.path(),
        )?;
        assert_eq!(ordered[2], 2);
        Ok(())
    }
}
