"""Prepare clean causal session timelines, Mode A bash targets, and Mode B codemode bursts.

Never reads questions.json or evidence.jsonl to guarantee zero benchmark leakage.
Strips original Claude Code Bash.description from prepared inputs (saved separately for offline audit only).
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_WORK_DIR = REPO_ROOT / ".work/session-recall-tool-summary"

CODEMEMO_ROOT = Path(os.environ.get("CODEMEMO_DIR", ""))
NEBIUS_PARQUET = Path(os.environ.get("NEBIUS_PARQUET", ""))
DEV_AUDIT_QUERIES = Path(os.environ.get("DEV_AUDIT_QUERIES", ""))
PREPARED_DIR = DEFAULT_WORK_DIR / "prepared"

MAX_BURST_CALLS = 16
META_TOOLS = {"think", "finish", "task_tracker"}


def clip_text(text: str, head: int, tail: int) -> str:
    text = text.replace("\r\n", "\n").strip()
    if len(text) <= head + tail + 32:
        return text
    omitted = len(text) - head - tail
    return f"{text[:head]}\n... [{omitted} chars omitted] ...\n{text[-tail:]}"


def compact_tool_args(name: str, args: dict[str, Any]) -> dict[str, Any]:
    """Keep informative arguments for history context while stripping descriptions and huge file dumps."""
    lower = name.lower()
    cleaned: dict[str, Any] = {}
    for k, v in args.items():
        if lower in ("bash", "execute_bash") and k == "description":
            continue  # Strip original description so labeler never copies it
        if isinstance(v, str):
            if k in ("command", "cmd"):
                cleaned[k] = clip_text(v, 900, 300)
            elif k in ("content", "file_text", "new_str", "old_str", "new_string", "old_string"):
                cleaned[k] = clip_text(v, 220, 120)
            else:
                cleaned[k] = clip_text(v, 240, 80)
        elif isinstance(v, (int, float, bool)) or v is None:
            cleaned[k] = v
        else:
            cleaned[k] = clip_text(json.dumps(v, ensure_ascii=False), 240, 80)
    return cleaned


def extract_tool_result_text(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = []
        for b in content:
            if isinstance(b, dict) and isinstance(b.get("text"), str):
                parts.append(b["text"])
            elif isinstance(b, str):
                parts.append(b)
        return "\n".join(parts)
    if content is None:
        return ""
    return json.dumps(content, ensure_ascii=False)


def build_bursts(events: list[dict[str, Any]], session_key: str) -> list[dict[str, Any]]:
    """Find contiguous runs of >=2 non-meta tool calls without intervening user text turns."""
    bursts: list[dict[str, Any]] = []
    cur: list[dict[str, Any]] = []
    burst_seq = 0

    def flush() -> None:
        nonlocal cur, burst_seq
        while len(cur) >= 2:
            chunk = cur[:MAX_BURST_CALLS]
            cur = cur[MAX_BURST_CALLS:]
            burst_seq += 1
            bursts.append(
                {
                    "burst_id": f"{session_key}#b{burst_seq:04d}",
                    "start_event_idx": chunk[0]["event_idx"],
                    "end_event_idx": chunk[-1]["event_idx"],
                    "call_ids": [c["id"] for c in chunk],
                    "calls": chunk,
                }
            )
        cur = []

    for ev in events:
        kind = ev["kind"]
        if kind == "user_text":
            flush()
        elif kind == "tool_call":
            if ev["tool_name"].lower() in META_TOOLS:
                continue
            cur.append(
                {
                    "id": ev["tool_call_id"],
                    "event_idx": ev["event_idx"],
                    "source_turn": ev["source_turn"],
                    "tool_name": ev["tool_name"],
                    "args": ev["args"],
                }
            )
    flush()
    return bursts


def prepare_codememo_project(project: str, out_dir: Path) -> dict[str, Any]:
    sess_dir = CODEMEMO_ROOT / project / "sessions"
    suite_dir = out_dir / "codememo" / project
    suite_dir.mkdir(parents=True, exist_ok=True)
    orig_descs: dict[str, str] = {}
    summary_rows: list[dict[str, Any]] = []

    for path in sorted(sess_dir.glob("session_*.jsonl")):
        session_id = path.stem
        session_key = f"codememo/{project}/{session_id}"
        events: list[dict[str, Any]] = []
        bash_targets: list[dict[str, Any]] = []

        with path.open("rb") as f:
            for turn_idx, raw in enumerate(f):
                row = json.loads(raw)
                rtype = row.get("type")
                if rtype not in ("user", "assistant"):
                    continue
                content = (row.get("message") or {}).get("content")
                if isinstance(content, str):
                    if content.strip():
                        events.append(
                            {
                                "event_idx": len(events),
                                "source_turn": turn_idx,
                                "kind": "user_text" if rtype == "user" else "assistant_text",
                                "text": clip_text(content, 2000, 600),
                            }
                        )
                elif isinstance(content, list):
                    for bi, b in enumerate(content):
                        bt = b.get("type")
                        if bt == "text":
                            txt = (b.get("text") or "").strip()
                            if txt:
                                events.append(
                                    {
                                        "event_idx": len(events),
                                        "source_turn": turn_idx,
                                        "kind": "user_text" if rtype == "user" else "assistant_text",
                                        "text": clip_text(txt, 2000, 600),
                                    }
                                )
                        elif bt == "tool_use" and rtype == "assistant":
                            tname = str(b.get("name") or "tool")
                            tid = str(b.get("id") or f"{session_id}_t{turn_idx}_b{bi}")
                            raw_inp = b.get("input") if isinstance(b.get("input"), dict) else {}
                            if tname == "Bash":
                                orig_d = raw_inp.get("description")
                                if isinstance(orig_d, str) and orig_d.strip():
                                    orig_descs[f"{session_key}:{tid}"] = orig_d.strip()
                            cleaned_args = compact_tool_args(tname, raw_inp)
                            ev_idx = len(events)
                            events.append(
                                {
                                    "event_idx": ev_idx,
                                    "source_turn": turn_idx,
                                    "block_idx": bi,
                                    "kind": "tool_call",
                                    "tool_call_id": tid,
                                    "tool_name": tname,
                                    "args": cleaned_args,
                                }
                            )
                            if tname == "Bash":
                                bash_targets.append(
                                    {
                                        "id": tid,
                                        "event_idx": ev_idx,
                                        "source_turn": turn_idx,
                                        "tool_name": "Bash",
                                        "command": str(raw_inp.get("command") or ""),
                                    }
                                )
                        elif bt == "tool_result":
                            rtxt = extract_tool_result_text(b.get("content"))
                            is_err = bool(b.get("is_error"))
                            events.append(
                                {
                                    "event_idx": len(events),
                                    "source_turn": turn_idx,
                                    "kind": "tool_result",
                                    "tool_call_id": str(b.get("tool_use_id") or ""),
                                    "is_error": is_err,
                                    "text": clip_text(rtxt, 250, 150),
                                }
                            )

        bursts = build_bursts(events, session_key)
        doc = {
            "suite": "codememo",
            "project": project,
            "session_id": session_id,
            "session_key": session_key,
            "source_path": str(path),
            "events": events,
            "bash_targets": bash_targets,
            "codemode_bursts": bursts,
        }
        out_path = suite_dir / f"{session_id}.json"
        out_path.write_text(json.dumps(doc, ensure_ascii=False), encoding="utf-8")
        summary_rows.append(
            {
                "session_key": session_key,
                "prepared_path": str(out_path),
                "events": len(events),
                "bash_targets": len(bash_targets),
                "codemode_bursts": len(bursts),
                "burst_calls_total": sum(len(b["call_ids"]) for b in bursts),
            }
        )

    (suite_dir / "_original_descriptions_offline_only.json").write_text(
        json.dumps(orig_descs, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    return {
        "suite": f"codememo/{project}",
        "sessions": len(summary_rows),
        "bash_targets": sum(r["bash_targets"] for r in summary_rows),
        "codemode_bursts": sum(r["codemode_bursts"] for r in summary_rows),
        "rows": summary_rows,
    }


def prepare_dev_audit(limit_trajectories: int | None, out_dir: Path) -> dict[str, Any]:
    import pyarrow.parquet as pq

    qs = [json.loads(l) for l in DEV_AUDIT_QUERIES.open() if json.loads(l)["split"] == "dev-audit"]
    qs.sort(key=lambda q: q["selection_order"])

    # Deduplicate trajectories and take max(as_of) across queries sharing the same trajectory
    by_row: dict[int, dict[str, Any]] = {}
    order: list[int] = []
    for q in qs:
        src = q["source"]
        ridx = int(src["row_index"])
        as_of = int(q["as_of"])
        if ridx not in by_row:
            if limit_trajectories is not None and len(order) >= limit_trajectories:
                continue
            by_row[ridx] = {
                "row_index": ridx,
                "trajectory_id": src["trajectory_id"],
                "repo": src["repo"],
                "max_as_of": as_of,
            }
            order.append(ridx)
        else:
            by_row[ridx]["max_as_of"] = max(by_row[ridx]["max_as_of"], as_of)

    suite_dir = out_dir / "dev-audit"
    suite_dir.mkdir(parents=True, exist_ok=True)
    pf = pq.ParquetFile(NEBIUS_PARQUET)
    wanted_set = set(order)
    summary_rows: list[dict[str, Any]] = []

    offset = 0
    for rg in range(pf.num_row_groups):
        n = pf.metadata.row_group(rg).num_rows
        rg_hits = [idx for idx in order if offset <= idx < offset + n]
        if rg_hits:
            tbl = pf.read_row_group(rg, columns=["trajectory_id", "repo", "trajectory"])
            for ridx in rg_hits:
                meta = by_row[ridx]
                rel = ridx - offset
                tid_val = tbl.column("trajectory_id")[rel].as_py()
                assert tid_val == meta["trajectory_id"], f"row {ridx} mismatch"
                traj = tbl.column("trajectory")[rel].as_py()
                closed_msgs = traj[: meta["max_as_of"]]
                session_id = tid_val
                session_key = f"dev-audit/{session_id}"
                events: list[dict[str, Any]] = []
                bash_targets: list[dict[str, Any]] = []

                for mi, m in enumerate(closed_msgs):
                    role = m.get("role")
                    content = m.get("content") or ""
                    if role == "user":
                        if content.strip():
                            events.append(
                                {
                                    "event_idx": len(events),
                                    "source_turn": mi,
                                    "kind": "user_text",
                                    "text": clip_text(str(content), 2500, 600),
                                }
                            )
                    elif role == "assistant":
                        if str(content).strip():
                            events.append(
                                {
                                    "event_idx": len(events),
                                    "source_turn": mi,
                                    "kind": "assistant_text",
                                    "text": clip_text(str(content), 2000, 600),
                                }
                            )
                        for tci, tc in enumerate(m.get("tool_calls") or []):
                            fn = tc.get("function") or {}
                            tname = str(fn.get("name") or "tool")
                            call_id = str(tc.get("id") or f"{session_id}_m{mi}_tc{tci}")
                            raw_args_str = fn.get("arguments")
                            try:
                                raw_args = json.loads(raw_args_str) if isinstance(raw_args_str, str) else (raw_args_str or {})
                                if not isinstance(raw_args, dict):
                                    raw_args = {"raw": str(raw_args)}
                            except json.JSONDecodeError:
                                raw_args = {"raw": str(raw_args_str)}
                            cleaned_args = compact_tool_args(tname, raw_args)
                            ev_idx = len(events)
                            events.append(
                                {
                                    "event_idx": ev_idx,
                                    "source_turn": mi,
                                    "block_idx": tci,
                                    "kind": "tool_call",
                                    "tool_call_id": call_id,
                                    "tool_name": tname,
                                    "args": cleaned_args,
                                }
                            )
                            if tname == "execute_bash":
                                bash_targets.append(
                                    {
                                        "id": call_id,
                                        "event_idx": ev_idx,
                                        "source_turn": mi,
                                        "tool_name": "execute_bash",
                                        "command": str(raw_args.get("command") or ""),
                                    }
                                )
                    elif role == "tool":
                        events.append(
                            {
                                "event_idx": len(events),
                                "source_turn": mi,
                                "kind": "tool_result",
                                "tool_call_id": str(m.get("tool_call_id") or ""),
                                "is_error": "exit code: 0" not in str(content) and "exit code:" in str(content),
                                "text": clip_text(str(content), 250, 150),
                            }
                        )

                bursts = build_bursts(events, session_key)
                doc = {
                    "suite": "dev-audit",
                    "project": meta["repo"],
                    "session_id": session_id,
                    "session_key": session_key,
                    "row_index": ridx,
                    "max_as_of": meta["max_as_of"],
                    "events": events,
                    "bash_targets": bash_targets,
                    "codemode_bursts": bursts,
                }
                out_path = suite_dir / f"{session_id}.json"
                out_path.write_text(json.dumps(doc, ensure_ascii=False), encoding="utf-8")
                summary_rows.append(
                    {
                        "session_key": session_key,
                        "prepared_path": str(out_path),
                        "events": len(events),
                        "bash_targets": len(bash_targets),
                        "codemode_bursts": len(bursts),
                        "burst_calls_total": sum(len(b["call_ids"]) for b in bursts),
                    }
                )
        offset += n
        if len(summary_rows) >= len(wanted_set):
            break

    return {
        "suite": "dev-audit",
        "sessions": len(summary_rows),
        "bash_targets": sum(r["bash_targets"] for r in summary_rows),
        "codemode_bursts": sum(r["codemode_bursts"] for r in summary_rows),
        "rows": summary_rows,
    }


def main() -> None:
    global CODEMEMO_ROOT, NEBIUS_PARQUET, DEV_AUDIT_QUERIES, PREPARED_DIR
    parser = argparse.ArgumentParser(
        description="Prepare causal session timelines, Mode A bash targets, and Mode B codemode bursts."
    )
    parser.add_argument("--scope", choices=["pilot", "full"], default="full")
    parser.add_argument("--suites", default="codememo,dev-audit", help="Comma-separated: codememo,dev-audit")
    parser.add_argument("--dev-audit-pilot-limit", type=int, default=3)
    parser.add_argument("--codememo-dir", default=os.environ.get("CODEMEMO_DIR", ""), help="Path to codememo-benchmark root")
    parser.add_argument("--nebius-parquet", default=os.environ.get("NEBIUS_PARQUET", ""), help="Path to SWE-rebench trajectories.parquet")
    parser.add_argument("--dev-audit-queries", default=os.environ.get("DEV_AUDIT_QUERIES", ""), help="Path to dev-audit queries.jsonl")
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR), help="Output workspace (default: .work/session-recall-tool-summary)")
    args = parser.parse_args()

    work_dir = Path(args.work_dir).resolve()
    PREPARED_DIR = work_dir / "prepared"
    PREPARED_DIR.mkdir(parents=True, exist_ok=True)
    suites = {s.strip() for s in args.suites.split(",") if s.strip()}

    manifests: list[dict[str, Any]] = []
    if "codememo" in suites:
        if not args.codememo_dir:
            raise SystemExit("Missing --codememo-dir (or CODEMEMO_DIR env var) for codememo suite")
        CODEMEMO_ROOT = Path(args.codememo_dir).resolve()
        projs = ("project_01_cli_tool",) if args.scope == "pilot" else (
            "project_01_cli_tool",
            "project_02_multi_repo_tool",
            "project_03_memory_system",
        )
        for proj in projs:
            manifests.append(prepare_codememo_project(proj, PREPARED_DIR))
    if "dev-audit" in suites:
        if not args.nebius_parquet or not args.dev_audit_queries:
            raise SystemExit("Missing --nebius-parquet / --dev-audit-queries for dev-audit suite")
        NEBIUS_PARQUET = Path(args.nebius_parquet).resolve()
        DEV_AUDIT_QUERIES = Path(args.dev_audit_queries).resolve()
        manifests.append(prepare_dev_audit(args.dev_audit_pilot_limit if args.scope == "pilot" else None, PREPARED_DIR))

    manifest_path = PREPARED_DIR / f"manifest-{args.scope}.json"
    manifest_path.write_text(json.dumps({"scope": args.scope, "suites": manifests}, ensure_ascii=False, indent=2), encoding="utf-8")
    for m in manifests:
        print(
            f"[prepared] {m['suite']}: sessions={m['sessions']}, "
            f"bash_targets={m['bash_targets']}, codemode_bursts={m['codemode_bursts']}"
        )


if __name__ == "__main__":
    main()
