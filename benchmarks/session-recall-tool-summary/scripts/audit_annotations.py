"""Audit toolSummary annotation coverage, anti-generic & outcome-leak compliance, and sample outputs."""
from __future__ import annotations

import argparse
import gzip
import json
from pathlib import Path
from typing import Any

from labeler_prompts import has_outcome_leak, is_generic_summary

REPO_ROOT = Path(__file__).resolve().parents[3]
BENCH_DIR = Path(__file__).resolve().parents[1]
DEFAULT_WORK_DIR = REPO_ROOT / ".work/session-recall-tool-summary"
DEFAULT_DATA_DIR = BENCH_DIR / "data"


def load_packed_annotations(gz_path: Path) -> dict[tuple[str, str, str], dict[str, Any]]:
    out: dict[tuple[str, str, str], dict[str, Any]] = {}
    if not gz_path.exists():
        return out
    with gzip.open(gz_path, "rt", encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            rec = json.loads(line)
            out[(rec["suite"], rec["project"], rec["session_id"])] = rec.get("results") or {}
    return out


def load_ledger_full(path: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    items: dict[str, Any] = {}
    metas: list[dict[str, Any]] = []
    if not path.exists():
        return items, metas
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        rec = json.loads(line)
        items.update(rec.get("results") or {})
        if rec.get("meta"):
            metas.append(rec["meta"])
    return items, metas


def main() -> None:
    parser = argparse.ArgumentParser(description="Audit toolSummary annotations for quality and compliance.")
    parser.add_argument("--scope", default="full")
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR))
    parser.add_argument("--data-dir", default=str(DEFAULT_DATA_DIR))
    parser.add_argument("--annotations-dir", default="", help="Optional per-session ledger dir overriding packed .jsonl.gz")
    args = parser.parse_args()

    work_dir = Path(args.work_dir).resolve()
    prepared_dir = work_dir / "prepared"
    data_dir = Path(args.data_dir).resolve()
    ann_dir = Path(args.annotations_dir).resolve() if args.annotations_dir else None

    packed_bash = {} if ann_dir else load_packed_annotations(data_dir / "annotations-bash.jsonl.gz")
    packed_cm = {} if ann_dir else load_packed_annotations(data_dir / "annotations-codemode.jsonl.gz")

    manifest = json.loads((prepared_dir / f"manifest-{args.scope}.json").read_text(encoding="utf-8"))

    bash_total = bash_done = bash_generic = bash_leak = 0
    cm_total = cm_done = cm_groups_total = cm_empty_groups = cm_generic = 0
    bash_lens: list[int] = []
    bash_ms: list[int] = []
    cm_ms: list[int] = []
    bash_retries = cm_retries = 0
    tokens = {"in": 0, "out": 0, "cache_read": 0, "cache_write": 0}

    bash_samples: list[dict[str, Any]] = []
    cm_samples: list[dict[str, Any]] = []

    for suite in manifest["suites"]:
        for row in suite["rows"]:
            doc = json.loads(Path(row["prepared_path"]).read_text(encoding="utf-8"))
            s_dir = doc["suite"]
            proj = doc["project"].replace("/", "__")
            sid = doc["session_id"].replace("/", "__")

            if ann_dir:
                b_items, b_metas = load_ledger_full(ann_dir / "bash" / s_dir / proj / f"{sid}.jsonl")
            else:
                b_items, b_metas = packed_bash.get((s_dir, proj, sid), {}), []
            bash_total += len(doc["bash_targets"])
            bash_done += len(b_items)
            for m in b_metas:
                bash_ms.append(int(m.get("elapsed_ms") or 0))
                bash_retries += int(m.get("retries") or 0)
                u = m.get("usage") or {}
                tokens["in"] += int(u.get("input") or 0)
                tokens["out"] += int(u.get("output") or 0)
                tokens["cache_read"] += int(u.get("cacheRead") or 0)
                tokens["cache_write"] += int(u.get("cacheWrite") or 0)

            for t in doc["bash_targets"]:
                s = b_items.get(t["id"])
                if not s:
                    continue
                bash_lens.append(len(s))
                if is_generic_summary(s):
                    bash_generic += 1
                if has_outcome_leak(s):
                    bash_leak += 1
                bash_samples.append(
                    {
                        "suite": doc["suite"],
                        "session": doc["session_id"],
                        "id": t["id"],
                        "command": t["command"].replace("\n", " \\n ")[:120],
                        "toolSummary": s,
                    }
                )

            if ann_dir:
                c_items, c_metas = load_ledger_full(ann_dir / "codemode" / s_dir / proj / f"{sid}.jsonl")
            else:
                c_items, c_metas = packed_cm.get((s_dir, proj, sid), {}), []
            cm_total += len(doc["codemode_bursts"])
            cm_done += len(c_items)
            for m in c_metas:
                cm_ms.append(int(m.get("elapsed_ms") or 0))
                cm_retries += int(m.get("retries") or 0)
                u = m.get("usage") or {}
                tokens["in"] += int(u.get("input") or 0)
                tokens["out"] += int(u.get("output") or 0)
                tokens["cache_read"] += int(u.get("cacheRead") or 0)
                tokens["cache_write"] += int(u.get("cacheWrite") or 0)

            for b in doc["codemode_bursts"]:
                val = c_items.get(b["burst_id"])
                if not val:
                    continue
                gs = val.get("groups") or []
                cm_groups_total += len(gs)
                if not gs:
                    cm_empty_groups += 1
                if is_generic_summary(val.get("toolSummary", "")) or any(
                    is_generic_summary(g.get("summary", "")) for g in gs
                ):
                    cm_generic += 1
                cm_samples.append(
                    {
                        "suite": doc["suite"],
                        "session": doc["session_id"],
                        "burst_id": b["burst_id"],
                        "n_calls": len(b["call_ids"]),
                        "tools": [c["tool_name"] for c in b["calls"]],
                        "toolSummary": val["toolSummary"],
                        "groups": [{"summary": g["summary"], "n": len(g["call_ids"])} for g in gs],
                    }
                )

    print(f"=== ANNOTATION AUDIT ({args.scope}) ===")
    print(
        f"Mode A (bash): {bash_done}/{bash_total} annotated | retries={bash_retries} | "
        f"generic={bash_generic} | leak={bash_leak} | "
        f"len avg={sum(bash_lens)/max(len(bash_lens),1):.1f} min={min(bash_lens, default=0)} max={max(bash_lens, default=0)} | "
        f"batch_ms avg={sum(bash_ms)/max(len(bash_ms),1):.0f} max={max(bash_ms, default=0)}"
    )
    print(
        f"Mode B (codemode): {cm_done}/{cm_total} bursts | groups={cm_groups_total} (empty_2call={cm_empty_groups}) | "
        f"retries={cm_retries} | generic={cm_generic} | "
        f"batch_ms avg={sum(cm_ms)/max(len(cm_ms),1):.0f} max={max(cm_ms, default=0)}"
    )
    print(
        f"Tokens: input={tokens['in']:,} output={tokens['out']:,} "
        f"cacheRead={tokens['cache_read']:,} cacheWrite={tokens['cache_write']:,}"
    )

    print("\n--- Sample Mode A (CodeMemo project_01, up to 10) ---")
    for s in [x for x in bash_samples if x["suite"] == "codememo"][:10]:
        print(f"  [{s['session']} {s['id']}]")
        print(f"    cmd : {s['command']}")
        print(f"    sum : {s['toolSummary']}")

    print("\n--- Sample Mode A (dev-audit SWE-rebench, up to 10) ---")
    for s in [x for x in bash_samples if x["suite"] == "dev-audit"][:10]:
        print(f"  [{s['session'][:18]} {s['id'][-10:]}]")
        print(f"    cmd : {s['command']}")
        print(f"    sum : {s['toolSummary']}")

    print("\n--- Sample Mode B (CodeMemo project_01, up to 6) ---")
    for s in [x for x in cm_samples if x["suite"] == "codememo"][:6]:
        print(f"  [{s['burst_id']}] ({s['n_calls']} calls: {s['tools']})")
        print(f"    top : {s['toolSummary']}")
        for g in s["groups"]:
            print(f"      ⬩ ({g['n']} calls) {g['summary']}")

    print("\n--- Sample Mode B (dev-audit SWE-rebench, up to 6) ---")
    for s in [x for x in cm_samples if x["suite"] == "dev-audit"][:6]:
        print(f"  [{s['burst_id']}] ({s['n_calls']} calls: {s['tools']})")
        print(f"    top : {s['toolSummary']}")
        for g in s["groups"]:
            print(f"      ⬩ ({g['n']} calls) {g['summary']}")


if __name__ == "__main__":
    main()
