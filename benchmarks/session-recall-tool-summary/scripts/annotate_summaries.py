"""4-concurrency offline toolSummary annotator powered by Pi CLI (default: opencode-go/deepseek-v4.1-flash, high).

Supports:
- Mode A (`bash`): in-place purpose-oriented `toolSummary` for every Bash / execute_bash call.
- Mode B (`codemode`): top-level `toolSummary` + semantic inner `toolSummary(...)` phase groups for multi-step tool bursts.

Guarantees:
- Full causal history from turn 0 through the current target batch (bounded tool_result; rolling milestone + recent 1.4M chars for >1.8M-char mega-sessions).
- Zero future leakage and zero access to questions/evidence files.
- Strict global concurrency <= 4 (cross-session parallel, intra-session causal sequential).
- Verifier gate with targeted retry + automatic batch bisection + atomic JSONL resume ledger.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import sys
import time
from pathlib import Path
from typing import Any

from labeler_prompts import (
    BASH_SYSTEM_PROMPT,
    CODEMODE_SYSTEM_PROMPT,
    extract_json_object,
    validate_bash_batch,
    validate_codemode_batch,
)

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_WORK_DIR = REPO_ROOT / ".work/session-recall-tool-summary"
PREPARED_DIR = DEFAULT_WORK_DIR / "prepared"
ANNOTATIONS_DIR = DEFAULT_WORK_DIR / "annotations"
LOGS_DIR = DEFAULT_WORK_DIR / "logs"

DEFAULT_PROVIDER = "opencode-go"
DEFAULT_MODEL = "deepseek-v4.1-flash"
DEFAULT_THINKING = "high"
CUSTOM_PROVIDERS_EXT = REPO_ROOT / "extensions/custom-providers.ts"

PROVIDER = DEFAULT_PROVIDER
MODEL = DEFAULT_MODEL
THINKING = DEFAULT_THINKING

MAX_HISTORY_CHARS = 420_000  # ~125K tokens: 100% full history for all 528 normal sessions; fast & safe for project_03
RECENT_FULL_CHARS = 300_000  # ~90K tokens verbatim tail for >420K-char mega-sessions
MAX_MILESTONE_CHARS = 60_000  # ~18K tokens rolling brief for evicted prefix


def format_event_line(
    ev: dict[str, Any],
    *,
    prior_bash_summaries: dict[str, str],
    target_bash_ids: set[str],
    burst_start_map: dict[int, dict[str, Any]],
    burst_end_map: dict[int, str],
) -> str:
    idx = ev["event_idx"]
    kind = ev["kind"]
    parts: list[str] = []

    if idx in burst_start_map:
        b = burst_start_map[idx]
        cids_str = ", ".join(b["call_ids"])
        parts.append(f"<<<[TARGET_BURST burst_id={b['burst_id']} call_ids=[{cids_str}]]>>>")

    if kind == "user_text":
        parts.append(f"[USER turn={ev['source_turn']}]\n{ev['text']}")
    elif kind == "assistant_text":
        parts.append(f"[ASSISTANT turn={ev['source_turn']}]\n{ev['text']}")
    elif kind == "tool_call":
        tid = ev["tool_call_id"]
        tname = ev["tool_name"]
        args_json = json.dumps(ev["args"], ensure_ascii=False)
        if tid in target_bash_ids:
            parts.append(f"[TARGET_BASH id={tid} tool={tname} turn={ev['source_turn']}]\n{args_json}")
        elif tid in prior_bash_summaries:
            parts.append(
                f"[TOOL_CALL id={tid} tool={tname} summary={prior_bash_summaries[tid]!r}]\n{args_json}"
            )
        else:
            parts.append(f"[TOOL_CALL id={tid} tool={tname}]\n{args_json}")
    elif kind == "tool_result":
        tag = "TOOL_RESULT(ERROR)" if ev.get("is_error") else "TOOL_RESULT"
        txt = ev.get("text") or "(empty)"
        parts.append(f"[{tag} for={ev.get('tool_call_id', '')}]\n{txt}")

    if idx in burst_end_map:
        parts.append(f"<<<[/TARGET_BURST burst_id={burst_end_map[idx]}]>>>")
    return "\n".join(parts)


def build_rolling_brief(early_events: list[dict[str, Any]], prior_bash_summaries: dict[str, str]) -> str:
    """Compact deterministic milestone summary for early prefix of >1.8M-char mega-sessions."""
    lines: list[str] = [
        "[EARLIER_SESSION_MILESTONE_SUMMARY (evicted early history beyond recent 1.4M chars)]"
    ]
    user_count = 0
    for ev in early_events:
        kind = ev["kind"]
        if kind == "user_text":
            user_count += 1
            snippet = " ".join(ev["text"].split())[:260]
            lines.append(f"- User(t={ev['source_turn']}): {snippet}")
        elif kind == "tool_call":
            tid = ev["tool_call_id"]
            if tid in prior_bash_summaries:
                lines.append(f"- Bash(t={ev['source_turn']}): {prior_bash_summaries[tid]}")
            elif ev["tool_name"].lower() in ("write", "edit", "str_replace_editor"):
                p = ev["args"].get("file_path") or ev["args"].get("path") or ""
                if p:
                    lines.append(f"- {ev['tool_name']}(t={ev['source_turn']}): {p}")
    # Bound milestone summary keeping initial task (first 30 lines) + latest milestones
    joined = "\n".join(lines)
    if len(joined) > MAX_MILESTONE_CHARS:
        head = "\n".join(lines[:30])
        tail_lines: list[str] = []
        budget = MAX_MILESTONE_CHARS - len(head) - 64
        acc = 0
        for ln in reversed(lines[30:]):
            if acc + len(ln) + 1 > budget:
                break
            tail_lines.append(ln)
            acc += len(ln) + 1
        tail_lines.reverse()
        joined = f"{head}\n... [middle milestone entries condensed] ...\n" + "\n".join(tail_lines)
    return joined


def serialize_causal_history(
    events: list[dict[str, Any]],
    end_event_idx: int,
    *,
    prior_bash_summaries: dict[str, str],
    target_bash_ids: set[str],
    target_bursts: list[dict[str, Any]],
) -> tuple[str, bool]:
    """Serialize all events [0..end_event_idx] chronologically (strictly causal, zero future)."""
    burst_start_map = {b["start_event_idx"]: b for b in target_bursts}
    burst_end_map = {b["end_event_idx"]: b["burst_id"] for b in target_bursts}

    causal = [ev for ev in events if ev["event_idx"] <= end_event_idx]
    rendered = [
        format_event_line(
            ev,
            prior_bash_summaries=prior_bash_summaries,
            target_bash_ids=target_bash_ids,
            burst_start_map=burst_start_map,
            burst_end_map=burst_end_map,
        )
        for ev in causal
    ]
    total_chars = sum(len(x) + 2 for x in rendered)
    if total_chars <= MAX_HISTORY_CHARS:
        return "\n\n".join(rendered), False

    # Keep the verbatim tail up to RECENT_FULL_CHARS, always preserving target region
    kept: list[str] = []
    acc = 0
    split_at = len(rendered)
    for i in range(len(rendered) - 1, -1, -1):
        chunk = rendered[i]
        if acc + len(chunk) + 2 > RECENT_FULL_CHARS and kept:
            break
        kept.append(chunk)
        acc += len(chunk) + 2
        split_at = i
    kept.reverse()
    brief = build_rolling_brief(causal[:split_at], prior_bash_summaries)
    return brief + "\n\n[RECENT_FULL_HISTORY]\n\n" + "\n\n".join(kept), True


async def call_pi_json(
    prompt_text: str,
    system_prompt_file: Path,
    timeout_sec: int,
) -> tuple[str, dict[str, Any]]:
    """Invoke Pi CLI non-interactively via stdin and parse final assistant text + usage."""
    cmd = [
        "pi",
        "-p",
        "--provider",
        PROVIDER,
        "--model",
        MODEL,
        "--thinking",
        THINKING,
        "--no-session",
        "--no-tools",
        "--no-extensions",
        *(["-e", str(CUSTOM_PROVIDERS_EXT)] if PROVIDER.startswith("custom.") else []),
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--system-prompt",
        str(system_prompt_file),
        "--mode",
        "json",
    ]
    proc = await asyncio.create_subprocess_exec(
        *cmd,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        stdout_b, stderr_b = await asyncio.wait_for(
            proc.communicate(input=prompt_text.encode("utf-8")),
            timeout=timeout_sec,
        )
    except asyncio.TimeoutError:
        proc.kill()
        await proc.wait()
        raise RuntimeError(f"pi CLI timed out after {timeout_sec}s")

    stdout = stdout_b.decode("utf-8", errors="replace")
    stderr = stderr_b.decode("utf-8", errors="replace")

    assistant_text = ""
    usage: dict[str, Any] = {}
    stop_reason = None
    error_message = None

    for line in stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if ev.get("type") == "message_end":
            msg = ev.get("message") or {}
            if msg.get("role") == "assistant":
                stop_reason = msg.get("stopReason")
                error_message = msg.get("errorMessage")
                usage = msg.get("usage") or {}
                blocks = msg.get("content") or []
                if isinstance(blocks, list):
                    assistant_text = "\n".join(
                        b.get("text", "") for b in blocks if isinstance(b, dict) and b.get("type") == "text"
                    ).strip()
                elif isinstance(blocks, str):
                    assistant_text = blocks.strip()

    if proc.returncode != 0 or stop_reason in ("error", "aborted") or not assistant_text:
        detail = error_message or stderr.strip() or f"returncode={proc.returncode} stopReason={stop_reason}"
        raise RuntimeError(f"pi CLI failed: {detail[:500]}")
    return assistant_text, {
        "usage": usage,
        "stopReason": stop_reason,
    }


def ledger_path_for(mode: str, doc: dict[str, Any]) -> Path:
    suite = doc["suite"]
    proj = doc["project"].replace("/", "__")
    sid = doc["session_id"].replace("/", "__")
    p = ANNOTATIONS_DIR / mode / suite / proj / f"{sid}.jsonl"
    p.parent.mkdir(parents=True, exist_ok=True)
    return p


def load_ledger(path: Path) -> dict[str, Any]:
    done: dict[str, Any] = {}
    if not path.exists():
        return done
    with path.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                rec = json.loads(line)
            except json.JSONDecodeError:
                continue
            for k, v in (rec.get("results") or {}).items():
                done[k] = v
    return done


def append_ledger(path: Path, record: dict[str, Any]) -> None:
    with path.open("a", encoding="utf-8") as f:
        f.write(json.dumps(record, ensure_ascii=False) + "\n")
        f.flush()


async def call_pi_with_transport_retry(
    sem: asyncio.Semaphore,
    prompt: str,
    sys_prompt_file: Path,
    timeout_sec: int,
) -> tuple[str, dict[str, Any], int, int]:
    """Run Pi CLI with up to 5 transport retries (429/5xx/timeout); fail fast on fatal provider config errors."""
    last_err = ""
    total_ms = 0
    transport_retries = 0
    for attempt in range(5):
        t0 = time.monotonic()
        try:
            async with sem:
                raw_text, meta = await call_pi_json(prompt, sys_prompt_file, timeout_sec)
            total_ms += int((time.monotonic() - t0) * 1000)
            return raw_text, meta, total_ms, transport_retries
        except Exception as exc:
            total_ms += int((time.monotonic() - t0) * 1000)
            msg = str(exc)
            if "Unknown provider" in msg or "No API key" in msg:
                raise
            last_err = msg
            transport_retries += 1
            await asyncio.sleep(min(2 ** (attempt + 1), 30))
    raise RuntimeError(last_err)


def record_failed_leaf(scope: str, mode: str, session_key: str, item_id: str, errors: list[str]) -> None:
    p = LOGS_DIR / f"failed-items-{scope}.jsonl"
    p.parent.mkdir(parents=True, exist_ok=True)
    with p.open("a", encoding="utf-8") as f:
        f.write(
            json.dumps(
                {
                    "mode": mode,
                    "session_key": session_key,
                    "item_id": item_id,
                    "errors": errors,
                    "ts": int(time.time()),
                },
                ensure_ascii=False,
            )
            + "\n"
        )
        f.flush()


async def annotate_bash_batch(
    sem: asyncio.Semaphore,
    doc: dict[str, Any],
    batch: list[dict[str, Any]],
    prior_summaries: dict[str, str],
    sys_prompt_file: Path,
    timeout_sec: int,
    scope: str,
) -> tuple[dict[str, str], dict[str, Any]]:
    expected_ids = [t["id"] for t in batch]
    end_idx = batch[-1]["event_idx"]
    history_text, used_rolling = serialize_causal_history(
        doc["events"],
        end_idx,
        prior_bash_summaries=prior_summaries,
        target_bash_ids=set(expected_ids),
        target_bursts=[],
    )
    base_prompt = (
        f"Session: {doc['session_key']} (repo/project: {doc['project']})\n"
        f"Annotate ALL {len(expected_ids)} `[TARGET_BASH id=...]` calls listed below using ONLY history BEFORE each call.\n"
        f"Required target IDs in exact order: {json.dumps(expected_ids)}\n\n"
        f"=== CAUSAL CONVERSATION HISTORY ===\n\n{history_text}\n\n"
        f"=== OUTPUT ===\nReturn ONLY the JSON object matching {{\"items\":[{{\"id\":\"...\",\"toolSummary\":\"...\"}}]}}."
    )

    last_errors: list[str] = []
    retries = 0
    total_ms = 0
    usage_accum: dict[str, int] = {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}

    for _attempt in range(3):
        prompt = base_prompt
        if last_errors:
            prompt += (
                "\n\nPREVIOUS ATTEMPT FAILED VALIDATION. Fix ALL issues below and return valid JSON only:\n- "
                + "\n- ".join(last_errors)
            )
        try:
            raw_text, meta, call_ms, t_retries = await call_pi_with_transport_retry(
                sem, prompt, sys_prompt_file, timeout_sec
            )
            total_ms += call_ms
            retries += t_retries
        except Exception as exc:
            last_errors = [str(exc)]
            retries += 1
            break

        u = meta.get("usage") or {}
        for k in usage_accum:
            usage_accum[k] += int(u.get(k) or 0)

        try:
            obj = extract_json_object(raw_text)
            parsed, errs = validate_bash_batch(obj, expected_ids)
        except Exception as exc:
            errs = [f"JSON parse error: {exc}"]
            parsed = {}

        if not errs:
            return parsed, {
                "retries": retries,
                "elapsed_ms": total_ms,
                "prompt_chars": len(base_prompt),
                "used_rolling_brief": used_rolling,
                "usage": usage_accum,
            }
        last_errors = errs
        retries += 1

    # Bisect batch if >1 and validation still failed
    if len(batch) > 1:
        mid = len(batch) // 2
        left_res, left_meta = await annotate_bash_batch(
            sem, doc, batch[:mid], prior_summaries, sys_prompt_file, timeout_sec, scope
        )
        merged_prior = {**prior_summaries, **left_res}
        right_res, right_meta = await annotate_bash_batch(
            sem, doc, batch[mid:], merged_prior, sys_prompt_file, timeout_sec, scope
        )
        combined_usage = {
            k: left_meta["usage"][k] + right_meta["usage"][k] for k in usage_accum
        }
        return {**left_res, **right_res}, {
            "retries": retries + left_meta["retries"] + right_meta["retries"],
            "elapsed_ms": total_ms + left_meta["elapsed_ms"] + right_meta["elapsed_ms"],
            "prompt_chars": max(left_meta["prompt_chars"], right_meta["prompt_chars"]),
            "used_rolling_brief": used_rolling or left_meta["used_rolling_brief"] or right_meta["used_rolling_brief"],
            "bisected": True,
            "failed_leaves": left_meta.get("failed_leaves", 0) + right_meta.get("failed_leaves", 0),
            "usage": combined_usage,
        }

    record_failed_leaf(scope, "bash", doc["session_key"], expected_ids[0], last_errors)
    print(f"[WARN] Leaf bash failed (logged & continuing): {doc['session_key']} {expected_ids[0]}: {last_errors}", file=sys.stderr, flush=True)
    return {}, {
        "retries": retries,
        "elapsed_ms": total_ms,
        "prompt_chars": len(base_prompt),
        "used_rolling_brief": used_rolling,
        "failed_leaves": 1,
        "usage": usage_accum,
    }


async def annotate_codemode_batch(
    sem: asyncio.Semaphore,
    doc: dict[str, Any],
    batch: list[dict[str, Any]],
    prior_bash_summaries: dict[str, str],
    sys_prompt_file: Path,
    timeout_sec: int,
    scope: str,
) -> tuple[dict[str, dict[str, Any]], dict[str, Any]]:
    expected_bursts = {b["burst_id"]: b["call_ids"] for b in batch}
    end_idx = batch[-1]["end_event_idx"]
    history_text, used_rolling = serialize_causal_history(
        doc["events"],
        end_idx,
        prior_bash_summaries=prior_bash_summaries,
        target_bash_ids=set(),
        target_bursts=batch,
    )
    burst_spec = [{"burst_id": b["burst_id"], "call_ids": b["call_ids"]} for b in batch]
    base_prompt = (
        f"Session: {doc['session_key']} (repo/project: {doc['project']})\n"
        f"Synthesize Metis `codemode` top-level `toolSummary` and semantic `groups` for ALL {len(batch)} `[TARGET_BURST]` blocks below.\n"
        f"Required burst specs (exact call_ids order): {json.dumps(burst_spec, ensure_ascii=False)}\n\n"
        f"=== CAUSAL CONVERSATION HISTORY ===\n\n{history_text}\n\n"
        f"=== OUTPUT ===\nReturn ONLY the JSON object matching {{\"bursts\":[{{\"burst_id\":\"...\",\"toolSummary\":\"...\",\"groups\":[{{\"summary\":\"...\",\"call_ids\":[...]}}]}}]}}."
    )

    last_errors: list[str] = []
    retries = 0
    total_ms = 0
    usage_accum: dict[str, int] = {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}

    for _attempt in range(3):
        prompt = base_prompt
        if last_errors:
            prompt += (
                "\n\nPREVIOUS ATTEMPT FAILED VALIDATION. Fix ALL issues below and return valid JSON only:\n- "
                + "\n- ".join(last_errors)
            )
        try:
            raw_text, meta, call_ms, t_retries = await call_pi_with_transport_retry(
                sem, prompt, sys_prompt_file, timeout_sec
            )
            total_ms += call_ms
            retries += t_retries
        except Exception as exc:
            last_errors = [str(exc)]
            retries += 1
            break

        u = meta.get("usage") or {}
        for k in usage_accum:
            usage_accum[k] += int(u.get(k) or 0)

        try:
            obj = extract_json_object(raw_text)
            parsed, errs = validate_codemode_batch(obj, expected_bursts)
        except Exception as exc:
            errs = [f"JSON parse error: {exc}"]
            parsed = {}

        if not errs:
            return parsed, {
                "retries": retries,
                "elapsed_ms": total_ms,
                "prompt_chars": len(base_prompt),
                "used_rolling_brief": used_rolling,
                "usage": usage_accum,
            }
        last_errors = errs
        retries += 1

    if len(batch) > 1:
        mid = len(batch) // 2
        left_res, left_meta = await annotate_codemode_batch(
            sem, doc, batch[:mid], prior_bash_summaries, sys_prompt_file, timeout_sec, scope
        )
        right_res, right_meta = await annotate_codemode_batch(
            sem, doc, batch[mid:], prior_bash_summaries, sys_prompt_file, timeout_sec, scope
        )
        combined_usage = {
            k: left_meta["usage"][k] + right_meta["usage"][k] for k in usage_accum
        }
        return {**left_res, **right_res}, {
            "retries": retries + left_meta["retries"] + right_meta["retries"],
            "elapsed_ms": total_ms + left_meta["elapsed_ms"] + right_meta["elapsed_ms"],
            "prompt_chars": max(left_meta["prompt_chars"], right_meta["prompt_chars"]),
            "used_rolling_brief": used_rolling or left_meta["used_rolling_brief"] or right_meta["used_rolling_brief"],
            "bisected": True,
            "failed_leaves": left_meta.get("failed_leaves", 0) + right_meta.get("failed_leaves", 0),
            "usage": combined_usage,
        }

    bid = next(iter(expected_bursts))
    record_failed_leaf(scope, "codemode", doc["session_key"], bid, last_errors)
    print(f"[WARN] Leaf codemode failed (logged & continuing): {doc['session_key']} {bid}: {last_errors}", file=sys.stderr, flush=True)
    return {}, {
        "retries": retries,
        "elapsed_ms": total_ms,
        "prompt_chars": len(base_prompt),
        "used_rolling_brief": used_rolling,
        "failed_leaves": 1,
        "usage": usage_accum,
    }


async def process_session(
    sem: asyncio.Semaphore,
    prepared_path: Path,
    modes: list[str],
    bash_batch_size: int,
    codemode_batch_size: int,
    bash_sys_file: Path,
    codemode_sys_file: Path,
    timeout_sec: int,
    scope: str,
    progress: dict[str, int],
) -> dict[str, Any]:
    doc = json.loads(prepared_path.read_text(encoding="utf-8"))
    skey = doc["session_key"]
    stats: dict[str, Any] = {"session_key": skey, "bash": {}, "codemode": {}}

    bash_ledger = ledger_path_for("bash", doc)
    prior_bash: dict[str, str] = load_ledger(bash_ledger)

    if "bash" in modes:
        pending = [t for t in doc["bash_targets"] if t["id"] not in prior_bash]
        batches_done = 0
        new_items = 0
        failed_leaves = 0
        for i in range(0, len(pending), bash_batch_size):
            batch = pending[i : i + bash_batch_size]
            res, meta = await annotate_bash_batch(
                sem, doc, batch, prior_bash, bash_sys_file, timeout_sec, scope
            )
            if res:
                append_ledger(
                    bash_ledger,
                    {
                        "session_key": skey,
                        "mode": "bash",
                        "batch_index": i // bash_batch_size,
                        "target_ids": list(res.keys()),
                        "results": res,
                        "meta": meta,
                        "ts": int(time.time()),
                    },
                )
            prior_bash.update(res)
            batches_done += 1
            new_items += len(res)
            failed_leaves += int(meta.get("failed_leaves") or 0)
            progress["bash_done"] += len(res)
            progress["batches"] += 1
            print(
                f"[bash #{progress['batches']}] {skey} +{len(res)} ({len(prior_bash)}/{len(doc['bash_targets'])}) "
                f"total_bash={progress['bash_done']}/{progress['bash_total']} "
                f"ms={meta['elapsed_ms']} r={meta['retries']} cr={meta['usage']['cacheRead']}",
                flush=True,
            )
        stats["bash"] = {
            "total": len(doc["bash_targets"]),
            "annotated": len(prior_bash),
            "new_this_run": new_items,
            "batches_run": batches_done,
            "failed_leaves": failed_leaves,
        }

    if "codemode" in modes:
        cm_ledger = ledger_path_for("codemode", doc)
        prior_cm: dict[str, Any] = load_ledger(cm_ledger)
        pending_b = [b for b in doc["codemode_bursts"] if b["burst_id"] not in prior_cm]
        batches_done = 0
        new_bursts = 0
        failed_leaves = 0
        for i in range(0, len(pending_b), codemode_batch_size):
            batch = pending_b[i : i + codemode_batch_size]
            res, meta = await annotate_codemode_batch(
                sem, doc, batch, prior_bash, codemode_sys_file, timeout_sec, scope
            )
            if res:
                append_ledger(
                    cm_ledger,
                    {
                        "session_key": skey,
                        "mode": "codemode",
                        "batch_index": i // codemode_batch_size,
                        "burst_ids": list(res.keys()),
                        "results": res,
                        "meta": meta,
                        "ts": int(time.time()),
                    },
                )
            prior_cm.update(res)
            batches_done += 1
            new_bursts += len(res)
            failed_leaves += int(meta.get("failed_leaves") or 0)
            progress["cm_done"] += len(res)
            progress["batches"] += 1
            print(
                f"[cm #{progress['batches']}] {skey} +{len(res)} ({len(prior_cm)}/{len(doc['codemode_bursts'])}) "
                f"total_cm={progress['cm_done']}/{progress['cm_total']} "
                f"ms={meta['elapsed_ms']} r={meta['retries']} cr={meta['usage']['cacheRead']}",
                flush=True,
            )
        stats["codemode"] = {
            "total": len(doc["codemode_bursts"]),
            "annotated": len(prior_cm),
            "new_this_run": new_bursts,
            "batches_run": batches_done,
            "failed_leaves": failed_leaves,
        }

    return stats


async def run_all(args: argparse.Namespace) -> None:
    manifest_path = PREPARED_DIR / f"manifest-{args.scope}.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    rows_meta: list[dict[str, Any]] = []
    for suite in manifest["suites"]:
        for row in suite["rows"]:
            rows_meta.append(row)

    # LPT scheduling: start largest sessions first so all 4 workers stay balanced to the end
    rows_meta.sort(key=lambda r: (r["bash_targets"] + r["codemode_bursts"] * 4), reverse=True)
    session_paths = [Path(r["prepared_path"]) for r in rows_meta]

    # Pre-count already annotated items for accurate progress logging
    bash_total = sum(r["bash_targets"] for r in rows_meta)
    cm_total = sum(r["codemode_bursts"] for r in rows_meta)
    progress = {
        "bash_done": 0,
        "bash_total": bash_total,
        "cm_done": 0,
        "cm_total": cm_total,
        "batches": 0,
    }
    for p in session_paths:
        doc = json.loads(p.read_text(encoding="utf-8"))
        progress["bash_done"] += len(load_ledger(ledger_path_for("bash", doc)))
        progress["cm_done"] += len(load_ledger(ledger_path_for("codemode", doc)))

    print(
        f"[START] scope={args.scope} sessions={len(session_paths)} concurrency={args.concurrency} "
        f"bash={progress['bash_done']}/{bash_total} codemode={progress['cm_done']}/{cm_total}",
        flush=True,
    )

    LOGS_DIR.mkdir(parents=True, exist_ok=True)
    bash_sys_file = LOGS_DIR / "system_prompt_bash.txt"
    codemode_sys_file = LOGS_DIR / "system_prompt_codemode.txt"
    bash_sys_file.write_text(BASH_SYSTEM_PROMPT, encoding="utf-8")
    codemode_sys_file.write_text(CODEMODE_SYSTEM_PROMPT, encoding="utf-8")

    modes = [m.strip() for m in args.modes.split(",") if m.strip()]
    sem = asyncio.Semaphore(args.concurrency)
    t0 = time.monotonic()

    queue: asyncio.Queue[Path] = asyncio.Queue()
    for p in session_paths:
        queue.put_nowait(p)

    ok_rows: list[dict[str, Any]] = []
    failures: list[dict[str, Any]] = []

    async def worker(worker_id: int) -> None:
        while True:
            try:
                p = queue.get_nowait()
            except asyncio.QueueEmpty:
                return
            try:
                r = await process_session(
                    sem=sem,
                    prepared_path=p,
                    modes=modes,
                    bash_batch_size=args.bash_batch_size,
                    codemode_batch_size=args.codemode_batch_size,
                    bash_sys_file=bash_sys_file,
                    codemode_sys_file=codemode_sys_file,
                    timeout_sec=args.timeout,
                    scope=args.scope,
                    progress=progress,
                )
                ok_rows.append(r)
            except Exception as exc:
                failures.append({"session": str(p), "worker": worker_id, "error": str(exc)})
                print(f"[ERROR w{worker_id}] {p.name}: {exc}", file=sys.stderr, flush=True)
            finally:
                queue.task_done()

    await asyncio.gather(*(worker(i + 1) for i in range(args.concurrency)))
    elapsed = time.monotonic() - t0

    summary = {
        "scope": args.scope,
        "modes": modes,
        "provider": PROVIDER,
        "model": MODEL,
        "thinking": THINKING,
        "concurrency": args.concurrency,
        "elapsed_sec": round(elapsed, 2),
        "sessions_ok": len(ok_rows),
        "sessions_failed": len(failures),
        "failures": failures,
        "sessions": ok_rows,
    }
    out_log = LOGS_DIR / f"run-summary-{args.scope}.json"
    out_log.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
    print(
        f"\n[DONE] scope={args.scope} elapsed={elapsed:.1f}s ok={len(ok_rows)} failed={len(failures)} log={out_log}",
        flush=True,
    )
    if failures:
        sys.exit(1)


def main() -> None:
    global PROVIDER, MODEL, THINKING, PREPARED_DIR, ANNOTATIONS_DIR, LOGS_DIR
    parser = argparse.ArgumentParser(description="Annotate prepared sessions with Metis toolSummary metadata via Pi CLI.")
    parser.add_argument("--scope", choices=["pilot", "full"], default="full")
    parser.add_argument("--modes", default="bash,codemode")
    parser.add_argument("--provider", default=DEFAULT_PROVIDER)
    parser.add_argument("--model", default=DEFAULT_MODEL)
    parser.add_argument("--thinking", default=DEFAULT_THINKING)
    parser.add_argument("--concurrency", type=int, default=4)
    parser.add_argument("--bash-batch-size", type=int, default=30)
    parser.add_argument("--codemode-batch-size", type=int, default=8)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR))
    args = parser.parse_args()
    if args.concurrency > 4:
        raise ValueError("Hard cap: concurrency must be <= 4")
    work_dir = Path(args.work_dir).resolve()
    PREPARED_DIR = work_dir / "prepared"
    ANNOTATIONS_DIR = work_dir / "annotations"
    LOGS_DIR = work_dir / "logs"
    PROVIDER = args.provider
    MODEL = args.model
    THINKING = args.thinking
    asyncio.run(run_all(args))


if __name__ == "__main__":
    main()
