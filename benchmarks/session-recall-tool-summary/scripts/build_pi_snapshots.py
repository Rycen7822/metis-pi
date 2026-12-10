"""Build 4-arm Pi v3 JSONL snapshots from annotated sessions for metis_session_recall ablation.

Produces:
  - baseline_text_only/      : plain text messages only (historical baseline)
  - commands_only/           : text + toolCall blocks with raw commands, NO toolSummary
  - summary_plus_command/    : text + toolCall blocks with annotated Mode A toolSummary
  - codemode_grouped/        : derived sessions collapsing multi-step bursts into Metis codemode
                               scripts with top-level toolSummary + inner `await toolSummary(...)`
"""
from __future__ import annotations

import argparse
import gzip
import json
from pathlib import Path
from typing import Any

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
            key = (rec["suite"], rec["project"], rec["session_id"])
            out[key] = rec.get("results") or {}
    return out


def load_ledger(path: Path) -> dict[str, Any]:
    done: dict[str, Any] = {}
    if not path.exists():
        return done
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        rec = json.loads(line)
        done.update(rec.get("results") or {})
    return done


def encode_jsonl(row: dict[str, Any]) -> str:
    return json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n"


def synthesize_codemode_js(burst: dict[str, Any], annotation: dict[str, Any]) -> str:
    """Render valid Metis codemode JS with `await toolSummary("...", async (s) => { ... })`."""
    call_by_id = {c["id"]: c for c in burst["calls"]}
    groups = annotation.get("groups") or []

    def render_call(c: dict[str, Any], target_obj: str) -> str:
        tname = c["tool_name"].lower()
        args = c["args"]
        if tname in ("bash", "execute_bash"):
            cmd = str(args.get("command") or args.get("cmd") or "")
            return f"await {target_obj}.bash({json.dumps({'command': cmd}, ensure_ascii=False)});"
        if tname in ("read", "edit", "write", "grep", "glob", "str_replace_editor"):
            return f"await {target_obj}.{tname}({json.dumps(args, ensure_ascii=False)});"
        safe_name = "".join(ch if ch.isalnum() or ch == "_" else "_" for ch in tname) or "tool"
        return f"await {target_obj}.{safe_name}({json.dumps(args, ensure_ascii=False)});"

    if not groups:
        return "\n".join(render_call(c, "tools") for c in burst["calls"])

    lines: list[str] = []
    for g in groups:
        label = json.dumps(g["summary"], ensure_ascii=False)
        lines.append(f"await toolSummary({label}, async (s) => {{")
        for cid in g["call_ids"]:
            c = call_by_id.get(cid)
            if c is not None:
                lines.append("  " + render_call(c, "s"))
        lines.append("});")
    return "\n".join(lines)


def write_session_arm(
    doc: dict[str, Any],
    arm: str,
    bash_map: dict[str, str],
    codemode_map: dict[str, dict[str, Any]],
    out_file: Path,
) -> dict[str, int]:
    """Write a single Pi v3 JSONL session file preserving source_turn grouping."""
    out_file.parent.mkdir(parents=True, exist_ok=True)
    events = doc["events"]

    burst_by_start: dict[int, dict[str, Any]] = {}
    burst_member_events: set[int] = set()
    if arm == "codemode_grouped":
        for b in doc["codemode_bursts"]:
            if b["burst_id"] in codemode_map:
                burst_by_start[b["start_event_idx"]] = b
                for c in b["calls"]:
                    burst_member_events.add(c["event_idx"])

    header = {
        "type": "session",
        "version": 3,
        "id": doc["session_id"],
        "cwd": f"/bench-recall/{doc['suite']}/{doc['project']}",
    }

    # Group events by source_turn so turn coordinates stay clean and deterministic
    event_turn: dict[int, int] = {int(ev["event_idx"]): int(ev["source_turn"]) for ev in events}
    turns_ordered: list[int] = []
    by_turn: dict[int, list[dict[str, Any]]] = {}
    for ev in events:
        t = int(ev["source_turn"])
        if t not in by_turn:
            by_turn[t] = []
            turns_ordered.append(t)
        by_turn[t].append(ev)

    entry_seq = 0
    parent_id: str | None = None
    tool_calls_written = 0
    summaries_written = 0
    codemode_written = 0

    with out_file.open("w", encoding="utf-8") as f:
        f.write(encode_jsonl(header))
        for t in turns_ordered:
            evs = by_turn[t]
            user_texts = [e["text"] for e in evs if e["kind"] == "user_text" and e["text"].strip()]
            if user_texts:
                eid = f"e{entry_seq:06d}"
                entry_seq += 1
                row = {
                    "type": "message",
                    "id": eid,
                    "parentId": parent_id,
                    "sourceTurn": t,
                    "message": {"role": "user", "content": "\n".join(user_texts)},
                }
                f.write(encode_jsonl(row))
                parent_id = eid

            asst_blocks: list[dict[str, Any]] = []
            covered_turns: set[int] = {t}
            for e in evs:
                if e["kind"] == "assistant_text" and e["text"].strip():
                    asst_blocks.append({"type": "text", "text": e["text"]})
                elif e["kind"] == "tool_call" and arm != "baseline_text_only":
                    eidx = e["event_idx"]
                    if arm == "codemode_grouped" and eidx in burst_member_events:
                        if eidx in burst_by_start:
                            b = burst_by_start[eidx]
                            ann = codemode_map[b["burst_id"]]
                            code = synthesize_codemode_js(b, ann)
                            for c in b["calls"]:
                                ct = event_turn.get(int(c["event_idx"]))
                                if ct is not None:
                                    covered_turns.add(ct)
                            asst_blocks.append(
                                {
                                    "type": "toolCall",
                                    "id": b["burst_id"],
                                    "name": "codemode",
                                    "arguments": {
                                        "toolSummary": ann["toolSummary"],
                                        "code": code,
                                    },
                                }
                            )
                            tool_calls_written += 1
                            summaries_written += 1
                            codemode_written += 1
                        continue

                    tname = e["tool_name"]
                    lower = tname.lower()
                    args = dict(e["args"])
                    if lower in ("bash", "execute_bash"):
                        norm_name = "bash"
                        if arm in ("summary_plus_command", "codemode_grouped"):
                            ts = bash_map.get(e["tool_call_id"])
                            if ts:
                                args["toolSummary"] = ts
                                summaries_written += 1
                    else:
                        norm_name = lower
                    asst_blocks.append(
                        {
                            "type": "toolCall",
                            "id": e["tool_call_id"],
                            "name": norm_name,
                            "arguments": args,
                        }
                    )
                    tool_calls_written += 1

            if asst_blocks:
                eid = f"e{entry_seq:06d}"
                entry_seq += 1
                row = {
                    "type": "message",
                    "id": eid,
                    "parentId": parent_id,
                    "sourceTurn": t,
                    "sourceTurns": sorted(covered_turns),
                    "message": {"role": "assistant", "content": asst_blocks},
                }
                f.write(encode_jsonl(row))
                parent_id = eid

    return {
        "entries": entry_seq,
        "tool_calls": tool_calls_written,
        "summaries": summaries_written,
        "codemode": codemode_written,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Build 4-arm Pi v3 JSONL snapshots from prepared sessions and annotations.")
    parser.add_argument("--scope", choices=["pilot", "full"], default="full")
    parser.add_argument("--arms", default="baseline_text_only,commands_only,summary_plus_command,codemode_grouped")
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR))
    parser.add_argument("--data-dir", default=str(DEFAULT_DATA_DIR), help="Directory containing packed annotations-*.jsonl.gz")
    parser.add_argument("--annotations-dir", default="", help="Optional per-session ledger dir overriding packed .jsonl.gz")
    args = parser.parse_args()

    work_dir = Path(args.work_dir).resolve()
    prepared_dir = work_dir / "prepared"
    snapshots_dir = work_dir / "snapshots"
    data_dir = Path(args.data_dir).resolve()
    ann_dir = Path(args.annotations_dir).resolve() if args.annotations_dir else None

    packed_bash = {} if ann_dir else load_packed_annotations(data_dir / "annotations-bash.jsonl.gz")
    packed_cm = {} if ann_dir else load_packed_annotations(data_dir / "annotations-codemode.jsonl.gz")

    manifest = json.loads((prepared_dir / f"manifest-{args.scope}.json").read_text(encoding="utf-8"))
    arms = tuple(a.strip() for a in args.arms.split(",") if a.strip())
    totals = {a: {"files": 0, "entries": 0, "tool_calls": 0, "summaries": 0, "codemode": 0} for a in arms}

    for suite in manifest["suites"]:
        for row in suite["rows"]:
            doc = json.loads(Path(row["prepared_path"]).read_text(encoding="utf-8"))
            s_dir = doc["suite"]
            proj = doc["project"].replace("/", "__")
            sid = doc["session_id"].replace("/", "__")
            if ann_dir:
                bash_map = load_ledger(ann_dir / "bash" / s_dir / proj / f"{sid}.jsonl")
                cm_map = load_ledger(ann_dir / "codemode" / s_dir / proj / f"{sid}.jsonl")
            else:
                bash_map = packed_bash.get((s_dir, proj, sid), {})
                cm_map = packed_cm.get((s_dir, proj, sid), {})

            for arm in arms:
                out_file = snapshots_dir / args.scope / arm / s_dir / proj / f"{sid}.jsonl"
                st = write_session_arm(doc, arm, bash_map, cm_map, out_file)
                totals[arm]["files"] += 1
                for k, v in st.items():
                    totals[arm][k] += v

    for arm, st in totals.items():
        print(
            f"[snapshot:{arm}] files={st['files']} entries={st['entries']} "
            f"tool_calls={st['tool_calls']} summaries={st['summaries']} codemode={st['codemode']}"
        )


if __name__ == "__main__":
    main()
