#!/usr/bin/env python3
"""Reproducible 4-arm Recall ablation runner for metis_session_recall (Hybrid & Fleet-Reranker-19M Enhanced)."""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import sqlite3
import subprocess
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_WORK_DIR = REPO_ROOT / ".work/session-recall-tool-summary"
DEFAULT_RERANKER_DIR = REPO_ROOT / "src/pi-session-recall/assets/models/fleet-reranker-19m"
DEFAULT_WORKER_BIN = REPO_ROOT / ".work/cargo-target/release/metis_session_recall"

ARMS = ("baseline_text_only", "commands_only", "summary_plus_command", "codemode_grouped")
ENHANCED_HDR_RE = re.compile(r"^\[.+? \| ([^|\n]+) \| (e\d+) \| block \d+ \| \d+:\d+\]$", re.MULTILINE)


def ensure_private_dir(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    os.chmod(path, 0o700)


def call_worker(worker_bin: Path, payload: dict[str, Any], timeout: int = 180) -> dict[str, Any]:
    proc = subprocess.run(
        [str(worker_bin)],
        input=json.dumps(payload, ensure_ascii=False),
        text=True,
        capture_output=True,
        timeout=timeout,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"worker exit={proc.returncode} stderr={proc.stderr.strip()}")
    return json.loads(proc.stdout)


def load_turn_maps(jsonl_path: Path) -> tuple[dict[str, int], dict[str, set[int]]]:
    single_map: dict[str, int] = {}
    multi_map: dict[str, set[int]] = {}
    with jsonl_path.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            obj = json.loads(line)
            if obj.get("type") == "message" and "id" in obj and "sourceTurn" in obj:
                eid = obj["id"]
                t = int(obj["sourceTurn"])
                single_map[eid] = t
                turns = obj.get("sourceTurns")
                multi_map[eid] = {int(x) for x in turns} if isinstance(turns, list) and turns else {t}
    return single_map, multi_map


def refresh_root(
    worker_bin: Path,
    root: Path,
    cache_base: Path,
    bekko_dir: Path,
    blink_dir: Path | None,
    reranker_dir: Path | None,
    with_reranker: bool,
) -> None:
    ensure_private_dir(cache_base)
    req: dict[str, Any] = {
        "protocol": 1,
        "root": str(root),
        "cacheBase": str(cache_base),
        "modelDir": str(bekko_dir),
        "operation": {"type": "refresh"},
    }
    resp: dict[str, Any] = {}
    for _ in range(40):
        resp = call_worker(worker_bin, req, timeout=300)
        if resp.get("coverage", {}).get("complete", False):
            break
    else:
        raise RuntimeError(f"incomplete index for {root}: {resp}")

    if with_reranker:
        assert blink_dir is not None and reranker_dir is not None
        warm_req: dict[str, Any] = {
            "protocol": 1,
            "root": str(root),
            "cacheBase": str(cache_base),
            "modelDir": str(bekko_dir),
            "reranker": {
                "blinkDir": str(blink_dir),
                "modelDir": str(reranker_dir),
                "threads": 2,
            },
            "operation": {
                "type": "search",
                "query": "warmup",
                "scope": {"kind": "all"},
                "refreshMillis": 2000,
            },
        }
        for _ in range(60):
            wresp = call_worker(worker_bin, warm_req, timeout=300)
            if wresp.get("enhanced") is not None:
                return
            if wresp.get("enhancedReason") not in (None, "index_pending"):
                raise RuntimeError(f"blink warmup failed for {root}: {wresp}")
        raise RuntimeError(f"blink warmup did not finish for {root}")


def run_search(
    worker_bin: Path,
    root: Path,
    cache_base: Path,
    bekko_dir: Path,
    blink_dir: Path | None,
    reranker_dir: Path | None,
    query: str,
    use_reranker: bool,
) -> dict[str, Any]:
    req: dict[str, Any] = {
        "protocol": 1,
        "root": str(root),
        "cacheBase": str(cache_base),
        "modelDir": str(bekko_dir),
        "operation": {
            "type": "search",
            "query": query,
            "scope": {"kind": "all"},
            "refreshMillis": 0,
        },
    }
    if use_reranker:
        assert blink_dir is not None and reranker_dir is not None
        req["reranker"] = {
            "blinkDir": str(blink_dir),
            "modelDir": str(reranker_dir),
            "threads": 2,
        }
    return call_worker(worker_bin, req, timeout=180)


def parse_enhanced_hits(evidence: str) -> list[tuple[str, str]]:
    return [(m.group(1).strip(), m.group(2).strip()) for m in ENHANCED_HDR_RE.finditer(evidence)]


def _is_han(ch: str) -> bool:
    cp = ord(ch)
    return 0x3400 <= cp <= 0x4DBF or 0x4E00 <= cp <= 0x9FFF or 0xF900 <= cp <= 0xFAFF or 0x20000 <= cp <= 0x323AF


def _fts_query(text: str) -> str:
    tokens: list[str] = []
    start, cls = 0, 0
    for i in range(len(text) + 1):
        new_cls = 0 if i == len(text) else (1 if _is_han(text[i]) else (2 if text[i].isalnum() or text[i] == "_" else 0))
        if new_cls == cls:
            continue
        run = text[start:i]
        if cls == 1:
            if len(run) == 1:
                tokens.append(run)
            for j in range(len(run) - 1):
                tokens.append(run[j : j + 2])
        elif cls == 2:
            prev, sub_start = "_", 0
            for j, ch in enumerate(run):
                camel = prev.islower() and ch.isupper()
                if ch == "_" or camel:
                    if sub_start < j:
                        tokens.append(run[sub_start:j].lower())
                    sub_start = j if camel else j + 1
                prev = ch
            if sub_start != 0 and sub_start < len(run):
                tokens.append(run[sub_start:].lower())
            if any(c.isalnum() for c in run):
                tokens.append(run.lower())
        start, cls = i, new_cls
    return " OR ".join(f'"{t}"' for t in sorted(set(tokens)))


def _find_index_sqlite(cache_base: Path) -> Path:
    dbs = sorted(cache_base.glob("v*/index.sqlite3"), reverse=True)
    if not dbs:
        raise FileNotFoundError(f"No index.sqlite3 found under {cache_base}")
    return dbs[0]


def run_pure_bm25(
    cache_base: Path,
    query: str,
    weights: tuple[float, float, float],
    hits_cap: int,
    lane_cap: int,
) -> dict[str, Any]:
    expr = _fts_query(query)
    if not expr:
        return {"results": {"sessions": []}}
    w0, w1, w2 = weights
    con = sqlite3.connect(f"file:{_find_index_sqlite(cache_base)}?mode=ro", uri=True)
    try:
        rows = con.execute(
            f"SELECT c.id, s.session_id, c.entry, -bm25(chunks_fts, {w0:.4f}, {w1:.4f}, {w2:.4f}) AS sc "
            f"FROM chunks_fts JOIN chunks c ON c.id=chunks_fts.rowid JOIN sources s ON s.id=c.source "
            f"WHERE chunks_fts MATCH ? ORDER BY bm25(chunks_fts, {w0:.4f}, {w1:.4f}, {w2:.4f}), c.id",
            (expr,),
        )
        sessions: dict[str, list[dict[str, Any]]] = {}
        seen_entries: dict[str, set[str]] = {}
        lane_counts: dict[str, int] = {}
        total_lane = 0
        for _, sid, eid, sc in rows:
            if lane_counts.get(sid, 0) >= lane_cap:
                continue
            lane_counts[sid] = lane_counts.get(sid, 0) + 1
            total_lane += 1
            if sid not in sessions:
                if len(sessions) >= 10:
                    if total_lane >= 200:
                        break
                    continue
                sessions[sid] = []
                seen_entries[sid] = set()
            if len(sessions[sid]) < hits_cap and eid not in seen_entries[sid]:
                seen_entries[sid].add(eid)
                sessions[sid].append({"entryId": eid, "score": float(sc)})
            if total_lane >= 200:
                break
        return {"results": {"sessions": [{"sessionId": sid, "hits": hs} for sid, hs in sessions.items()]}}
    finally:
        con.close()


def eval_codememo(
    worker_bin: Path,
    snapshots_dir: Path,
    cache_root: Path,
    codememo_dir: Path,
    bekko_dir: Path,
    blink_dir: Path | None,
    reranker_dir: Path | None,
    scope_name: str,
    arm: str,
    workers: int,
    mode: str,
    bm25_cfg: tuple[tuple[float, float, float], int, int],
) -> dict[str, Any]:
    use_reranker = mode == "enhanced"
    projects = (
        ["project_01_cli_tool"]
        if scope_name == "pilot"
        else ["project_01_cli_tool", "project_02_multi_repo_tool", "project_03_memory_system"]
    )
    single_maps: dict[tuple[str, str], dict[str, int]] = {}
    multi_maps: dict[tuple[str, str], dict[str, set[int]]] = {}
    tasks: list[tuple[str, dict[str, Any], Path, Path]] = []

    for proj in projects:
        proj_root = snapshots_dir / scope_name / arm / "codememo" / proj
        if not proj_root.exists():
            continue
        cache_base = cache_root / scope_name / arm / "codememo" / proj
        refresh_root(worker_bin, proj_root, cache_base, bekko_dir, blink_dir, reranker_dir, use_reranker)
        for jf in proj_root.glob("*.jsonl"):
            sm, mm = load_turn_maps(jf)
            single_maps[(proj, jf.stem)] = sm
            multi_maps[(proj, jf.stem)] = mm
        qs = json.loads((codememo_dir / proj / "questions.json").read_text(encoding="utf-8"))
        for q in qs:
            tasks.append((proj, q, proj_root, cache_base))

    def _run_one(item: tuple[str, dict[str, Any], Path, Path]) -> dict[str, Any]:
        proj, q, proj_root, cache_base = item
        if mode == "bm25":
            resp = run_pure_bm25(cache_base, q["question"], *bm25_cfg)
        else:
            resp = run_search(
                worker_bin, proj_root, cache_base, bekko_dir, blink_dir, reranker_dir, q["question"], use_reranker
            )
        gold_turns = {(ev["session_id"], int(ev["turn_index"])) for ev in q["evidence"]}
        gold_sessions = {ev["session_id"] for ev in q["evidence"]}

        ranked_sessions: list[str] = []
        ranked_entries: list[tuple[str, str, float]] = []
        enh_used = False

        if use_reranker and resp.get("enhanced") is not None:
            enh_used = True
            pairs = parse_enhanced_hits(resp["enhanced"].get("evidence", ""))
            seen_s: set[str] = set()
            for idx, (sid, eid) in enumerate(pairs):
                if sid not in seen_s:
                    seen_s.add(sid)
                    ranked_sessions.append(sid)
                ranked_entries.append((sid, eid, float(len(pairs) - idx)))
        else:
            res = resp.get("results") or {}
            for s in res.get("sessions", []):
                sid = s["sessionId"]
                ranked_sessions.append(sid)
                for h in s.get("hits", []):
                    ranked_entries.append((sid, h["entryId"], float(h["score"])))
            ranked_entries.sort(key=lambda x: x[2], reverse=True)

        single_hits = [
            (sid, single_maps[(proj, sid)][eid])
            for sid, eid, _ in ranked_entries
            if eid in single_maps.get((proj, sid), {})
        ]
        multi_sets = [
            {(sid, x) for x in multi_maps[(proj, sid)][eid]}
            for sid, eid, _ in ranked_entries
            if eid in multi_maps.get((proj, sid), {})
        ]

        def _union(k: int | None) -> set[tuple[str, int]]:
            u: set[tuple[str, int]] = set()
            for st in (multi_sets[:k] if k is not None else multi_sets):
                u |= st
            return u

        uall = _union(None)
        return {
            "project": proj,
            "enh_used": enh_used,
            "sess@1": any(s in gold_sessions for s in ranked_sessions[:1]),
            "sess@3": any(s in gold_sessions for s in ranked_sessions[:3]),
            "turn@5": any(ht in gold_turns for ht in single_hits[:5]),
            "turn@10": any(ht in gold_turns for ht in single_hits[:10]),
            "turn@all": any(ht in gold_turns for ht in single_hits),
            "turn_cov": len(gold_turns.intersection(single_hits)) / max(1, len(gold_turns)),
            "m_turn@all": bool(gold_turns & uall),
            "m_turn_cov": len(gold_turns & uall) / max(1, len(gold_turns)),
            "num_hits": len(ranked_entries),
        }

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        rows = list(ex.map(_run_one, tasks))

    def _agg(sub: list[dict[str, Any]]) -> dict[str, Any]:
        m = max(1, len(sub))
        return {
            "n": len(sub),
            "sess@1": sum(r["sess@1"] for r in sub) / m,
            "sess@3": sum(r["sess@3"] for r in sub) / m,
            "turn@5": sum(r["turn@5"] for r in sub) / m,
            "turn@10": sum(r["turn@10"] for r in sub) / m,
            "turn@all": sum(r["turn@all"] for r in sub) / m,
            "turn_cov": sum(r["turn_cov"] for r in sub) / m,
            "m_turn@all": sum(r["m_turn@all"] for r in sub) / m,
            "m_turn_cov": sum(r["m_turn_cov"] for r in sub) / m,
            "avg_hits": sum(r["num_hits"] for r in sub) / m,
            "enh_rate": sum(r["enh_used"] for r in sub) / m,
        }

    return {"overall": _agg(rows), "by_project": {p: _agg([r for r in rows if r["project"] == p]) for p in projects}}


def eval_dev_audit(
    worker_bin: Path,
    snapshots_dir: Path,
    cache_root: Path,
    queries_path: Path,
    evidence_path: Path,
    bekko_dir: Path,
    blink_dir: Path | None,
    reranker_dir: Path | None,
    scope_name: str,
    arm: str,
    workers: int,
    mode: str,
    bm25_cfg: tuple[tuple[float, float, float], int, int],
) -> dict[str, Any]:
    use_reranker = mode == "enhanced"
    qs = [json.loads(l) for l in queries_path.open(encoding="utf-8") if '"dev-audit"' in l]
    qs.sort(key=lambda q: q["selection_order"])
    ev_by_qid: dict[str, list[dict[str, Any]]] = {}
    with evidence_path.open("r", encoding="utf-8") as f:
        for line in f:
            if '"dev-audit"' not in line:
                continue
            obj = json.loads(line)
            if obj.get("split") == "dev-audit":
                ev_by_qid[obj["query_id"]] = obj.get("supports", [])

    dev_root_base = snapshots_dir / scope_name / arm / "dev-audit"
    tasks: list[tuple[dict[str, Any], Path, Path]] = []
    roots_seen: dict[Path, Path] = {}
    single_maps: dict[Path, dict[str, int]] = {}
    multi_maps: dict[Path, dict[str, set[int]]] = {}

    for q in qs:
        if not ev_by_qid.get(q["query_id"]):
            continue
        repo_dir = q["source"]["repo"].replace("/", "__")
        tid = q["source"]["trajectory_id"].replace("/", "__")
        src_file = dev_root_base / repo_dir / f"{tid}.jsonl"
        if not src_file.exists():
            continue
        as_of = int(q["as_of"])
        slice_root = cache_root / "slices" / scope_name / arm / f"{tid}__asof_{as_of}"
        slice_root.mkdir(parents=True, exist_ok=True)
        target_file = slice_root / f"{tid}.jsonl"
        if not target_file.exists():
            with src_file.open("r", encoding="utf-8") as fin, target_file.open("w", encoding="utf-8") as fout:
                for line in fin:
                    obj = json.loads(line)
                    if obj.get("type") == "session":
                        fout.write(line)
                        continue
                    turns = obj.get("sourceTurns")
                    if isinstance(turns, list) and turns:
                        if max(int(x) for x in turns) < as_of:
                            fout.write(line)
                    elif int(obj.get("sourceTurn", -1)) < as_of:
                        fout.write(line)
        sm, mm = load_turn_maps(target_file)
        single_maps[target_file] = sm
        multi_maps[target_file] = mm
        cbase = cache_root / scope_name / arm / "dev-audit-idx" / slice_root.name
        roots_seen[slice_root] = cbase
        tasks.append((q, slice_root, target_file))

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [
            ex.submit(refresh_root, worker_bin, r, c, bekko_dir, blink_dir, reranker_dir, use_reranker)
            for r, c in roots_seen.items()
        ]
        for fut in futs:
            fut.result()

    def _run_one(item: tuple[dict[str, Any], Path, Path]) -> dict[str, Any]:
        q, root_dir, sess_file = item
        if mode == "bm25":
            resp = run_pure_bm25(roots_seen[root_dir], q["query"], *bm25_cfg)
        else:
            resp = run_search(
                worker_bin, root_dir, roots_seen[root_dir], bekko_dir, blink_dir, reranker_dir, q["query"], use_reranker
            )
        sm, mm = single_maps[sess_file], multi_maps[sess_file]
        ranked_entries: list[tuple[str, float]] = []
        enh_used = False
        if use_reranker and resp.get("enhanced") is not None:
            enh_used = True
            pairs = parse_enhanced_hits(resp["enhanced"].get("evidence", ""))
            for idx, (_, eid) in enumerate(pairs):
                ranked_entries.append((eid, float(len(pairs) - idx)))
        else:
            for s in (resp.get("results") or {}).get("sessions", []):
                for h in s.get("hits", []):
                    ranked_entries.append((h["entryId"], float(h["score"])))
            ranked_entries.sort(key=lambda x: x[1], reverse=True)

        single_turns = [sm[eid] for eid, _ in ranked_entries if eid in sm]
        multi_sets = [mm[eid] for eid, _ in ranked_entries if eid in mm]
        supports = ev_by_qid[q["query_id"]]
        support_sets = [{int(sp["event_index"]) for sp in sup.get("spans", [])} for sup in supports]
        all_gold = set().union(*support_sets)

        def _mu(k: int | None) -> set[int]:
            u: set[int] = set()
            for st in (multi_sets[:k] if k is not None else multi_sets):
                u |= st
            return u

        return {
            "enh_used": enh_used,
            "any@3": bool(all_gold & set(single_turns[:3])),
            "any@all": bool(all_gold & set(single_turns)),
            "m_any@3": bool(all_gold & _mu(3)),
            "m_any@all": bool(all_gold & _mu(None)),
            "num_hits": len(ranked_entries),
        }

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        rows = list(ex.map(_run_one, tasks))

    n = max(1, len(rows))
    return {
        "overall": {
            "n": len(rows),
            "any@3": sum(r["any@3"] for r in rows) / n,
            "any@all": sum(r["any@all"] for r in rows) / n,
            "m_any@3": sum(r["m_any@3"] for r in rows) / n,
            "m_any@all": sum(r["m_any@all"] for r in rows) / n,
            "avg_hits": sum(r["num_hits"] for r in rows) / n,
            "enh_rate": sum(r["enh_used"] for r in rows) / n,
        }
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Evaluate 4-arm recall ablation with metis_session_recall.")
    parser.add_argument("--scope", choices=["pilot", "full"], default="full")
    parser.add_argument("--mode", choices=["bm25", "hybrid", "enhanced", "both", "all"], default="both")
    parser.add_argument("--bm25-weights", default="1.0,0.5,0.5", help="FTS5 prose,summary,command weights for --mode bm25")
    parser.add_argument("--bm25-hits", type=int, default=3, help="Per-session hit cap for --mode bm25")
    parser.add_argument("--bm25-lane", type=int, default=8, help="Per-session lane cap for --mode bm25")
    parser.add_argument("--arms", default=",".join(ARMS))
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR))
    parser.add_argument("--worker-bin", default=os.environ.get("RECALL_WORKER_BIN", str(DEFAULT_WORKER_BIN)))
    parser.add_argument("--bekko-dir", default=os.environ.get("BEKKO_DIR", ""))
    parser.add_argument("--blink-dir", default=os.environ.get("BLINK_DIR", ""))
    parser.add_argument("--reranker-dir", default=os.environ.get("RERANKER_DIR", str(DEFAULT_RERANKER_DIR)))
    parser.add_argument("--codememo-dir", default=os.environ.get("CODEMEMO_DIR", ""))
    parser.add_argument("--dev-audit-queries", default=os.environ.get("DEV_AUDIT_QUERIES", ""))
    parser.add_argument("--dev-audit-evidence", default=os.environ.get("DEV_AUDIT_EVIDENCE", ""))
    args = parser.parse_args()

    if not args.bekko_dir:
        raise SystemExit("Missing --bekko-dir (or BEKKO_DIR env var)")
    mode_map = {"both": ["hybrid", "enhanced"], "all": ["bm25", "hybrid", "enhanced"]}
    modes = mode_map.get(args.mode, [args.mode])
    if "enhanced" in modes and not args.blink_dir:
        raise SystemExit("Missing --blink-dir (or BLINK_DIR env var) required for enhanced mode")

    w_parts = [float(x) for x in args.bm25_weights.split(",")]
    if len(w_parts) != 3:
        raise SystemExit("--bm25-weights must be 3 comma-separated floats (prose,summary,command)")
    bm25_cfg = ((w_parts[0], w_parts[1], w_parts[2]), args.bm25_hits, args.bm25_lane)

    work_dir = Path(args.work_dir).resolve()
    snapshots_dir = work_dir / "snapshots"
    cache_root = work_dir / "recall-cache"
    results_dir = work_dir / "results"
    results_dir.mkdir(parents=True, exist_ok=True)

    worker_bin = Path(args.worker_bin).resolve()
    bekko_dir = Path(args.bekko_dir).resolve()
    blink_dir = Path(args.blink_dir).resolve() if args.blink_dir else None
    reranker_dir = Path(args.reranker_dir).resolve() if args.reranker_dir else None
    arms = [a.strip() for a in args.arms.split(",") if a.strip()]

    for mode in modes:
        t0 = time.time()
        summary: dict[str, Any] = {"scope": args.scope, "mode": mode, "codememo": {}, "dev_audit": {}}
        print(f"\n========== mode={mode} scope={args.scope} ==========", flush=True)
        for arm in arms:
            if args.codememo_dir:
                cm = eval_codememo(
                    worker_bin, snapshots_dir, cache_root, Path(args.codememo_dir).resolve(),
                    bekko_dir, blink_dir, reranker_dir, args.scope, arm, args.workers, mode, bm25_cfg,
                )
                summary["codememo"][arm] = cm
                ov = cm["overall"]
                print(
                    f"  [CM:{arm:20s}] n={ov['n']} s@1={ov['sess@1']:.4f} s@3={ov['sess@3']:.4f} "
                    f"t@5={ov['turn@5']:.4f} t@10={ov['turn@10']:.4f} t@all={ov['turn@all']:.4f} "
                    f"m_cov={ov['m_turn_cov']:.4f} enh={ov['enh_rate']:.2f}",
                    flush=True,
                )
            if args.dev_audit_queries and args.dev_audit_evidence:
                da = eval_dev_audit(
                    worker_bin, snapshots_dir, cache_root,
                    Path(args.dev_audit_queries).resolve(), Path(args.dev_audit_evidence).resolve(),
                    bekko_dir, blink_dir, reranker_dir, args.scope, arm, args.workers, mode, bm25_cfg,
                )
                summary["dev_audit"][arm] = da
                dov = da["overall"]
                print(
                    f"  [DA:{arm:20s}] n={dov['n']} a@3={dov['any@3']:.4f} a@all={dov['any@all']:.4f} "
                    f"m_a@3={dov['m_any@3']:.4f} m_a@all={dov['m_any@all']:.4f} "
                    f"hits={dov['avg_hits']:.1f} enh={dov['enh_rate']:.2f}",
                    flush=True,
                )
        summary["elapsed_s"] = round(time.time() - t0, 2)
        out_path = results_dir / f"ablation-{args.scope}-{mode}.json"
        out_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print(f"[DONE] wrote {out_path}", flush=True)


if __name__ == "__main__":
    main()
