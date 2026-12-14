"""Zero-LLM deterministic partial-progress summary for non-completed subagent runs."""
from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from .common import atomic_write

RECOVERY_TERMINAL_STATES = frozenset({"failed", "timed_out", "interrupted", "crashed"})

MAX_SUMMARY_CHARS = 6_000
UNRESOLVED_LIMIT = 2
UNRESOLVED_BUDGET = 600
FILES_LIMIT = 6
FILES_BUDGET = 900
ASSISTANT_LIMIT = 2
ASSISTANT_BUDGET = 1_300
RECEIPTS_LIMIT = 4
RECEIPTS_BUDGET = 2_800


def _clip(text: str, max_chars: int) -> str:
    if max_chars <= 0:
        return ""
    if len(text) <= max_chars:
        return text
    sep = "\n...[truncated]...\n"
    if max_chars <= len(sep) + 4:
        return text[:max_chars]
    body = max_chars - len(sep)
    head = (body * 55 + 99) // 100
    tail = body - head
    return text[:head] + sep + (text[-tail:] if tail > 0 else "")


def _single_line(text: str, max_chars: int) -> str:
    flat = " ".join(text.split()).strip()
    if len(flat) <= max_chars:
        return flat
    return flat[: max(1, max_chars - 1)] + "…"


def _extract_target(name: str, args: Any) -> str:
    if not isinstance(args, dict):
        return ""
    if isinstance(args.get("command"), str) and args["command"].strip():
        return f"cmd={_single_line(args['command'], 160)}"
    if isinstance(args.get("path"), str) and args["path"].strip():
        return f"path={_single_line(args['path'], 140)}"
    if name == "codemode":
        summary = args.get("toolSummary")
        if isinstance(summary, str) and summary.strip():
            return f"summary={_single_line(summary, 140)}"
        return "script"
    parts = []
    for key, val in args.items():
        if key in {"content", "oldText", "newText", "patch", "diff", "code", "script"}:
            continue
        if isinstance(val, (str, int, float, bool)):
            parts.append(f"{key}={_single_line(str(val), 60)}")
        if len(parts) >= 3:
            break
    return ", ".join(parts)


def _extract_result_text(result: Any) -> str:
    if isinstance(result, str):
        return result
    if not isinstance(result, dict):
        return ""
    content = result.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        chunks = [
            block["text"]
            for block in content
            if isinstance(block, dict) and block.get("type") == "text" and isinstance(block.get("text"), str)
        ]
        return "\n".join(chunks)
    if isinstance(result.get("error"), str):
        return result["error"]
    return ""


def _record_write_path(name: Any, args: Any, mutated: list[str]) -> None:
    if name not in {"write", "edit"} or not isinstance(args, dict):
        return
    path = args.get("path")
    if isinstance(path, str) and path.strip():
        p = path.strip()
        if p in mutated:
            mutated.remove(p)
        mutated.append(p)


def _record_file_mutations(name: str, args: Any, result: Any, mutated: list[str]) -> None:
    _record_write_path(name, args, mutated)
    if not isinstance(result, dict):
        return
    details = result.get("details")
    nested = details.get("nestedCalls") if isinstance(details, dict) else result.get("nestedCalls")
    calls = nested.get("calls") if isinstance(nested, dict) else nested
    if isinstance(calls, list):
        for call in calls:
            if isinstance(call, dict) and call.get("isError") is not True:
                _record_write_path(call.get("name") or call.get("toolName"), call.get("arguments") or call.get("args"), mutated)


def _format_section(title: str, items: list[str], budget: int) -> str:
    if not items:
        return ""
    body = f"{title}\n" + "\n".join(items)
    return _clip(body, budget)


def build_recovery_summary(
    store: Any,
    agent_id: str,
    run_id: str,
    active_tools: dict[str, str] | None = None,
    max_chars: int = MAX_SUMMARY_CHARS,
) -> str:
    rows = store.all(
        "SELECT type, payload FROM events WHERE agent_id=? AND run_id=? ORDER BY seq",
        (agent_id, run_id),
    )
    in_flight: dict[str, tuple[str, str]] = {}
    started_args: dict[str, Any] = {}
    mutated_files: list[str] = []
    assistant_texts: list[str] = []
    tool_receipts: list[str] = []

    for row in rows:
        kind = row["type"]
        try:
            payload = json.loads(row["payload"]) if isinstance(row["payload"], str) else {}
        except ValueError:
            continue
        if not isinstance(payload, dict):
            continue

        if kind == "tool_execution_start":
            name = str(payload.get("toolName") or "unknown")
            call_id = str(payload.get("toolCallId") or name)
            args = payload.get("args")
            started_args[call_id] = args
            in_flight[call_id] = (name, _extract_target(name, args))
        elif kind == "tool_execution_end":
            name = str(payload.get("toolName") or "unknown")
            call_id = str(payload.get("toolCallId") or name)
            in_flight.pop(call_id, None)
            args = payload.get("args") if "args" in payload else started_args.get(call_id)
            result = payload.get("result")
            is_error = payload.get("isError") is True
            if not is_error:
                _record_file_mutations(name, args, result, mutated_files)
            target = _extract_target(name, args)
            status = "error" if is_error else "ok"
            header = f"- {name} [{status}]" + (f" ({target})" if target else "")
            excerpt = _extract_result_text(result).strip()
            if excerpt:
                header += "\n  " + _clip(excerpt, 520).replace("\n", "\n  ")
            tool_receipts.append(header)
        elif kind == "message":
            if payload.get("role") == "assistant":
                text = str(payload.get("text") or "").strip()
                if text:
                    assistant_texts.append(_clip(text, 600))

    if active_tools:
        for call_id, name in active_tools.items():
            cid = str(call_id)
            if cid not in in_flight:
                in_flight[cid] = (str(name or "unknown"), _extract_target(str(name or ""), started_args.get(cid)))

    sections: list[str] = []

    unresolved_items = [
        f"- {name} (call={_single_line(cid, 48)}"
        + (f", {target}" if target else "")
        + ") — outcome unknown; verify workspace state before repeating"
        for cid, (name, target) in list(in_flight.items())[-UNRESOLVED_LIMIT:]
    ]
    if unresolved_items:
        sections.append(_format_section("Unresolved tool calls:", unresolved_items, UNRESOLVED_BUDGET))

    file_items = [f"- {path}" for path in mutated_files[-FILES_LIMIT:]]
    if file_items:
        sections.append(_format_section("Confirmed file changes:", file_items, FILES_BUDGET))

    assistant_items = [f"- {text}" for text in assistant_texts[-ASSISTANT_LIMIT:]]
    if assistant_items:
        sections.append(_format_section("Recent assistant excerpts:", assistant_items, ASSISTANT_BUDGET))

    receipt_items = tool_receipts[-RECEIPTS_LIMIT:]
    if receipt_items:
        sections.append(_format_section("Recent tool receipts:", receipt_items, RECEIPTS_BUDGET))

    if not sections:
        return ""
    return _clip("\n\n".join(sections), max_chars)


def recovery_summary_path(result_path: str | Path) -> Path:
    p = Path(result_path)
    return p.with_suffix(".recovery.txt")


def persist_recovery_summary(
    store: Any,
    agent_id: str,
    run_id: str,
    state: str,
    active_tools: dict[str, str] | None = None,
) -> str:
    if state not in RECOVERY_TERMINAL_STATES:
        return ""
    summary = build_recovery_summary(store, agent_id, run_id, active_tools=active_tools)
    if not summary:
        return ""
    path = store.home / "results" / f"{run_id}.recovery.txt"
    atomic_write(path, summary.encode("utf-8"))
    return summary


def read_recovery_summary(result_path: str | Path) -> str | None:
    path = recovery_summary_path(result_path)
    try:
        if not path.is_file() or path.is_symlink():
            return None
        text = path.read_text(encoding="utf-8", errors="replace").strip()
        return text or None
    except OSError:
        return None
