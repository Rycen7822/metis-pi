//! Hybrid retrieval. Only candidate IDs and scores are retained during a corpus scan.
#[path = "enhanced.rs"]
mod enhanced;
use super::{
    Coverage, Index,
    graph::{self, GraphPolicy},
    search::{Candidate, Filter, LexicalHit, Scope, resolve_scope},
    terms,
};
use crate::Result;
pub use enhanced::{EnhancedCenter, EnhancedResult, EnhancedSelection};
use metis_bekko::{DOCUMENT_BYTES, Document, EMBEDDING_DIMENSION};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    path::PathBuf,
};

pub(super) const LANE_LIMIT: usize = 200;
const PER_SESSION_LANE: usize = 8;
const SINGLE_SESSION_LANE: usize = 32;
const MAX_SESSIONS: usize = 10;
const PER_SESSION_HITS: usize = 3;
const SINGLE_SESSION_HITS: usize = 10;
pub(self) const TOOL_CHUNK_PRIOR: f64 = 0.80;
const CANDIDATE_BY_ID: &str =
    "SELECT c.id, s.path, s.session_id, s.cwd, e.id, e.parent, c.role, 0.0,
            s.device, s.inode, e.byte_offset, e.byte_len, e.terminated,
            e.line_digest, c.block, c.text_start, c.text_end, s.observed
     FROM chunks c JOIN sources s ON s.id=c.source
     JOIN entries e ON e.source=c.source AND e.id=c.entry WHERE c.id=?1";
const IN_SCOPE: &str = "
    (?1 IS NULL OR s.cwd=?1) AND (?2 IS NULL OR c.source=?2)
    AND (?3 IS NULL OR c.entry IN (SELECT value FROM json_each(?3)))";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HybridResult {
    pub sessions: Vec<SessionHits>,
    pub stale_candidates: usize,
    pub engine: &'static str,
    #[serde(skip)]
    pub semantic_candidates: Vec<i64>,
    #[serde(skip)]
    pub coverage: Coverage,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHits {
    pub session_path: PathBuf,
    pub session_id: String,
    pub hits: Vec<HybridHit>,
}

#[derive(Debug, Serialize)]
pub struct HybridHit {
    #[serde(flatten)]
    pub evidence: LexicalHit,
    pub semantic: f64,
    pub score: f64,
}

impl Index {
    pub fn hybrid(
        &self,
        query: &str,
        scope: Scope<'_>,
        check: impl FnMut() -> Result<()>,
    ) -> Result<HybridResult> {
        self.hybrid_with_graph(query, scope, None, check)
    }

    pub fn hybrid_with_graph(
        &self,
        query: &str,
        scope: Scope<'_>,
        policy: Option<GraphPolicy>,
        check: impl FnMut() -> Result<()>,
    ) -> Result<HybridResult> {
        self.hybrid_with_blink(query, scope, policy, None, check)
    }

    pub fn hybrid_with_blink(
        &self,
        query: &str,
        scope: Scope<'_>,
        policy: Option<GraphPolicy>,
        blink: Option<&metis_blink::Encoder>,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<HybridResult> {
        check()?;
        let whole_root = matches!(&scope, Scope::All);
        if query.trim().is_empty() || query.len() > 8192 {
            return Err("Recall hybrid query must be nonblank and at most 8192 bytes".into());
        }
        let encoder = self
            .encoder
            .as_ref()
            .ok_or("Recall hybrid requires a Bekko index")?;
        let (query_vec, _) = encoder.encode(query)?;
        let blink_query = blink.map(|m| m.encode(query).map(|v| v.0)).transpose()?;
        let expression = terms::query(query);
        let tx = self.db.unchecked_transaction()?;
        let filter = resolve_scope(&tx, scope, &mut check)?;
        let sources_in_scope: i64 = tx.query_row(
            "SELECT count(*) FROM sources s WHERE (?1 IS NULL OR s.cwd=?1) AND (?2 IS NULL OR s.id=?2)",
            params![filter.0, filter.1],
            |row| row.get(0),
        )?;
        let single_session =
            matches!(&scope, Scope::Session(_) | Scope::Branch { .. }) || sources_in_scope <= 1;
        let lane_cap = if single_session { SINGLE_SESSION_LANE } else { PER_SESSION_LANE };
        let hits_cap = if single_session { SINGLE_SESSION_HITS } else { PER_SESSION_HITS };
        let graph = if let Some(policy) = policy.filter(|_| whole_root) {
            graph_lane(&tx, &self.cache_path, policy, &query_vec, lane_cap, &mut check)?
        } else {
            None
        };
        let (dense, engine) = match graph {
            Some((mut lane, covered)) => {
                let delta = exact_lane(&tx, &filter, &query_vec, Some(&covered), lane_cap, &mut check)?;
                for item in delta.items {
                    lane.offer(item);
                }
                (lane, "hnsw")
            }
            None => (
                exact_lane(&tx, &filter, &query_vec, None, lane_cap, &mut check)?,
                "exact",
            ),
        };
        let blink_hits = match blink_query.as_ref() {
            Some(bq) => blink_lane(&tx, &filter, bq, lane_cap, &mut check)?,
            None => None,
        };
        let mut dense_ids: BTreeSet<_> = dense.items.iter().map(|item| item.id).collect();
        if let Some(ref lane) = blink_hits {
            dense_ids.extend(lane.items.iter().map(|item| item.id));
        }
        let mut lexical = Lane::new(lane_cap);
        let lex_scores = scan_lexical(
            &tx,
            &filter,
            &expression,
            dense_ids.clone(),
            &mut check,
            |item| {
                lexical.offer(item);
                lexical.items.len() < LANE_LIMIT
            },
        )?;
        let ids: BTreeSet<_> = lexical
            .items
            .iter()
            .map(|item| item.id)
            .chain(dense_ids)
            .collect();
        let mut vector = tx.prepare_cached(
            "SELECT v.payload, c.is_tool FROM vectors v JOIN chunks c ON c.id=v.chunk WHERE v.chunk=?1",
        )?;
        let use_blink = blink_hits.is_some();
        let mut blink_vec = if use_blink {
            Some(tx.prepare_cached("SELECT payload FROM blink_v1 WHERE chunk=?1")?)
        } else {
            None
        };
        let mut scores = Vec::with_capacity(ids.len());
        for id in ids {
            check()?;
            let (raw, is_tool): ([u8; DOCUMENT_BYTES], i64) =
                vector.query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let bm25 = lex_scores.get(&id).copied().unwrap_or(0.0);
            let blink_score = match (blink_query.as_ref(), blink_vec.as_mut()) {
                (Some(bq), Some(stmt)) => {
                    let braw: [u8; metis_blink::DOCUMENT_BYTES] =
                        stmt.query_row([id], |row| row.get(0))?;
                    metis_blink::similarity(&braw, bq)?
                }
                _ => 0.0,
            };
            scores.push(Score {
                id,
                bm25,
                semantic: similarity(&raw, &query_vec)?,
                blink: blink_score,
                is_tool: is_tool != 0,
                fused: 0.0,
            });
        }
        fuse(&mut scores, use_blink);
        let mut result = self.read_results(&tx, scores, filter.2.is_some(), hits_cap, &mut check)?;
        result.engine = engine;
        result.semantic_candidates = dense.items.iter().rev().map(|item| item.id).collect();
        Ok(result)
    }

    fn read_results(
        &self,
        db: &Connection,
        scores: Vec<Score>,
        branch: bool,
        hits_cap: usize,
        check: &mut impl FnMut() -> Result<()>,
    ) -> Result<HybridResult> {
        let mut lookup = db.prepare_cached(CANDIDATE_BY_ID)?;
        let mut result = HybridResult {
            sessions: Vec::new(),
            stale_candidates: 0,
            engine: "exact",
            semantic_candidates: Vec::new(),
            coverage: Self::read_coverage(db)?,
        };
        let mut sessions = HashMap::new();
        for score in scores {
            check()?;
            let mut candidate = lookup.query_row([score.id], Candidate::from_row)?;
            let path = self.root.path.join(&candidate.hit.path);
            let existing: Option<usize> = sessions.get(&path).copied();
            if let Some(at) = existing {
                let hits = &result.sessions[at].hits;
                if hits.len() == hits_cap
                    || hits
                        .iter()
                        .any(|hit| hit.evidence.entry_id == candidate.hit.entry_id)
                {
                    continue;
                }
            } else if result.sessions.len() == MAX_SESSIONS {
                continue;
            }
            let Ok(text) = self.read_candidate(&candidate, branch) else {
                result.stale_candidates += 1;
                continue;
            };
            candidate.hit.text = text;
            candidate.hit.bm25 = score.bm25;
            let at = *sessions.entry(path.clone()).or_insert_with(|| {
                result.sessions.push(SessionHits {
                    session_path: path,
                    session_id: candidate.hit.session_id.clone(),
                    hits: Vec::new(),
                });
                result.sessions.len() - 1
            });
            result.sessions[at].hits.push(HybridHit {
                evidence: candidate.hit,
                semantic: score.semantic,
                score: score.fused,
            });
        }
        Ok(result)
    }
}

pub(self) fn scan_lexical(
    db: &Connection,
    (project, source, ancestors): &Filter<'_>,
    expression: &str,
    mut needed: BTreeSet<i64>,
    mut check: impl FnMut() -> Result<()>,
    mut offer: impl FnMut(LaneItem) -> bool,
) -> Result<HashMap<i64, f64>> {
    let mut scores = HashMap::new();
    if expression.is_empty() {
        return Ok(scores);
    }
    let mut select = db.prepare(&format!(
        "SELECT c.id,c.source,-bm25(chunks_fts, 1.0, 0.70, 0.30) FROM chunks_fts
         JOIN chunks c ON c.id=chunks_fts.rowid JOIN sources s ON s.id=c.source
         WHERE {IN_SCOPE} AND chunks_fts MATCH ?4 ORDER BY bm25(chunks_fts, 1.0, 0.70, 0.30),c.id",
    ))?;
    let mut rows = select.query(params![project, source, ancestors, expression])?;
    let mut collecting = true;
    while collecting
        && let Some(row) = rows.next()?
    {
        check()?;
        let id = row.get(0)?;
        let score = row.get(2)?;
        scores.insert(id, score);
        needed.remove(&id);
        collecting = offer(LaneItem {
            id,
            source: row.get(1)?,
            score,
        });
    }
    while !needed.is_empty()
        && let Some(row) = rows.next()?
    {
        check()?;
        let id = row.get(0)?;
        if needed.remove(&id) {
            scores.insert(id, row.get(2)?);
        }
    }
    Ok(scores)
}

fn exact_lane(
    db: &Connection,
    (project, source, ancestors): &Filter<'_>,
    query: &[f32; EMBEDDING_DIMENSION],
    covered: Option<&str>,
    lane_cap: usize,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<Lane> {
    let mut select = db.prepare(&format!(
        "WITH coverage(day, through) AS MATERIALIZED (
            SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?4)
         ) SELECT c.id,c.source,v.payload FROM vectors v
         JOIN chunks c ON c.id=v.chunk JOIN sources s ON s.id=c.source
         LEFT JOIN coverage ON coverage.day=v.day
         WHERE {IN_SCOPE} AND (coverage.through IS NULL OR v.chunk>coverage.through)",
    ))?;
    let mut rows = select.query(params![project, source, ancestors, covered])?;
    let mut lane = Lane::new(lane_cap);
    while let Some(row) = rows.next()? {
        check()?;
        lane.offer(LaneItem {
            id: row.get(0)?,
            source: row.get(1)?,
            score: similarity(&row.get(2)?, query)?,
        });
    }
    Ok(lane)
}

fn graph_lane(
    db: &Connection,
    cache: &std::path::Path,
    policy: GraphPolicy,
    query: &[f32; EMBEDDING_DIMENSION],
    lane_cap: usize,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<Option<(Lane, String)>> {
    let Some(graph::GraphCandidates { ids, covered }) =
        graph::candidates(db, cache, policy, query, check)?
    else {
        return Ok(None);
    };
    let mut lookup = db.prepare_cached(
        "SELECT c.source,v.payload FROM vectors v JOIN chunks c ON c.id=v.chunk WHERE v.chunk=?1",
    )?;
    let mut lane = Lane::new(lane_cap);
    for id in ids {
        check()?;
        let Some((source, raw)) = lookup
            .query_row([id], |row| {
                Ok((row.get(0)?, row.get::<_, [u8; DOCUMENT_BYTES]>(1)?))
            })
            .optional()?
        else {
            // A deletion may have displaced a live neighbor in the immutable graph.
            return Ok(None);
        };
        lane.offer(LaneItem {
            id,
            source,
            score: similarity(&raw, query)?,
        });
    }
    Ok(Some((lane, serde_json::to_string(&covered)?)))
}

fn blink_lane(
    db: &Connection,
    (project, source, ancestors): &Filter<'_>,
    query: &metis_blink::Vector,
    lane_cap: usize,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<Option<Lane>> {
    let has_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='blink_v1')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    let mut select = db.prepare(&format!(
        "SELECT c.id,c.source,b.payload FROM vectors v
         JOIN chunks c ON c.id=v.chunk JOIN sources s ON s.id=c.source
         LEFT JOIN blink_v1 b ON b.chunk=v.chunk WHERE {IN_SCOPE}",
    ))?;
    let mut rows = select.query(params![project, source, ancestors])?;
    let mut lane = Lane::new(lane_cap);
    while let Some(row) = rows.next()? {
        check()?;
        let Some(raw) = row.get::<_, Option<[u8; metis_blink::DOCUMENT_BYTES]>>(2)? else {
            return Ok(None);
        };
        lane.offer(LaneItem {
            id: row.get(0)?,
            source: row.get(1)?,
            score: metis_blink::similarity(&raw, query)?,
        });
    }
    Ok(Some(lane))
}

fn similarity(raw: &[u8; DOCUMENT_BYTES], query: &[f32; EMBEDDING_DIMENSION]) -> Result<f64> {
    Document::score_bytes(raw, query).ok_or_else(|| "Invalid Bekko vector in Recall cache".into())
}

struct Lane {
    items: BTreeSet<LaneItem>,
    per_source: HashMap<i64, BTreeSet<LaneItem>>,
    source_limit: usize,
}

impl Default for Lane {
    fn default() -> Self {
        Self::new(PER_SESSION_LANE)
    }
}

#[derive(Clone, Copy)]
struct LaneItem {
    id: i64,
    source: i64,
    score: f64,
}

impl Ord for LaneItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialOrd for LaneItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for LaneItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for LaneItem {}

impl Lane {
    fn new(source_limit: usize) -> Self {
        Self {
            items: BTreeSet::new(),
            per_source: HashMap::new(),
            source_limit,
        }
    }

    fn offer(&mut self, candidate: LaneItem) {
        if self.items.len() == LANE_LIMIT
            && self.items.first().is_some_and(|item| *item >= candidate)
        {
            return;
        }
        let source = self.per_source.entry(candidate.source).or_default();
        if source.len() == self.source_limit {
            if source.first().is_some_and(|item| *item >= candidate) {
                return;
            }
            if let Some(old) = source.pop_first() {
                self.items.remove(&old);
            }
        }
        source.insert(candidate);
        self.items.insert(candidate);
        if self.items.len() > LANE_LIMIT
            && let Some(old) = self.items.pop_first()
            && let Some(set) = self.per_source.get_mut(&old.source)
        {
            set.remove(&old);
            if set.is_empty() {
                self.per_source.remove(&old.source);
            }
        }
    }
}

struct Score {
    id: i64,
    bm25: f64,
    semantic: f64,
    blink: f64,
    is_tool: bool,
    fused: f64,
}

fn fuse(scores: &mut [Score], with_blink: bool) {
    let range = |get: fn(&Score) -> f64| {
        scores
            .iter()
            .map(get)
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), x| {
                (min.min(x), max.max(x))
            })
    };
    let bm25 = range(|x| x.bm25);
    let semantic = range(|x| x.semantic);
    let blink = range(|x| x.blink);
    let relative = |x: f64, (min, max)| {
        if min < max {
            (x - min) / (max - min)
        } else {
            0.0
        }
    };
    let (w_lex, w_bekko, w_blink) = if with_blink {
        (0.40, 0.40, 0.20)
    } else {
        (0.25, 0.75, 0.0)
    };
    for row in scores.iter_mut() {
        let base = w_lex * relative(row.bm25, bm25)
            + w_bekko * relative(row.semantic, semantic)
            + w_blink * relative(row.blink, blink);
        row.fused = if row.is_tool {
            base * TOOL_CHUNK_PRIOR
        } else {
            base
        };
    }
    scores.sort_unstable_by(|a, b| {
        b.fused
            .total_cmp(&a.fused)
            .then_with(|| b.bm25.total_cmp(&a.bm25))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_oracle_prefers_semantic_only_match_over_lexical_only_match() {
        let score = |id, bm25, semantic, blink| Score {
            id,
            bm25,
            semantic,
            blink,
            is_tool: false,
            fused: 0.0,
        };
        let mut scores = [
            score(1, 9.0, -0.5, 0.0),
            score(2, 0.0, 0.5, 0.0),
            score(3, 9.0, 0.0, 0.0),
        ];
        fuse(&mut scores, false);
        assert_eq!(
            scores.map(|s| (s.id, s.fused)),
            [(2, 0.75), (3, 0.625), (1, 0.25)]
        );
        let mut three_lane = [
            score(1, 9.0, 0.0, 0.0),
            score(2, 0.0, 1.0, 0.0),
            score(3, 0.0, 0.0, 1.0),
            score(4, 9.0, 0.0, 1.0),
        ];
        fuse(&mut three_lane, true);
        assert!((three_lane[0].fused - 0.60).abs() < 1e-12);
        assert_eq!(
            three_lane.map(|s| s.id),
            [4, 1, 2, 3],
            "3-lane fallback weights lexical+blink above any single lane"
        );
        let mut scores = [score(2, 0.0, 0.0, 0.0), score(1, 0.0, 0.0, 0.0)];
        fuse(&mut scores, false);
        assert_eq!(scores.map(|s| (s.id, s.fused)), [(1, 0.0), (2, 0.0)]);
    }

    #[test]
    fn tool_chunk_prior_prevents_equal_match_tool_chunk_from_outranking_prose() {
        let mut scores = [
            Score { id: 1, bm25: 5.0, semantic: 0.8, blink: 0.0, is_tool: true, fused: 0.0 },
            Score { id: 2, bm25: 5.0, semantic: 0.8, blink: 0.0, is_tool: false, fused: 0.0 },
            Score { id: 3, bm25: 0.0, semantic: 0.1, blink: 0.0, is_tool: false, fused: 0.0 },
        ];
        fuse(&mut scores, false);
        assert_eq!(scores[0].id, 2);
        assert_eq!(scores[1].id, 1);
        assert!((scores[1].fused - scores[0].fused * TOOL_CHUNK_PRIOR).abs() < 1e-12);
    }
}
