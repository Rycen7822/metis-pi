"""System prompts and output validators for Metis toolSummary benchmark annotation."""
from __future__ import annotations

import re
from typing import Any

BASH_SYSTEM_PROMPT = """You are a strict offline data annotator adding Metis-Pi `toolSummary` metadata to historical coding-agent shell commands.

Follow Metis-Pi's exact `toolSummary` rules:
1. PURPOSE-ORIENTED: State the concrete intent AND the specific target (file, module, test suite, package, symbol, bug, or feature) in 4-12 English words (or matching concise CJK phrase if the conversation is in Chinese).
2. NO GENERIC LABELS: Never output vague phrases like "Run tests", "Build project", "Check files", "List directory", "Check git status", "Install dependencies", or "Inspect repo". Always anchor to the concrete task context (e.g., "Run pytest for taskctl SQLite migration and CLI add tests", "Verify OpenPNM transport solver imports after refactor").
3. STRICTLY CAUSAL (ZERO FUTURE LEAKAGE): For each `[TARGET_BASH id=...]`, infer intent ONLY from the conversation history BEFORE that call and the command itself. NEVER mention outputs, exit codes, error messages, or discoveries that appear in `[TOOL_RESULT]` AFTER that call.
4. FAITHFUL & CONCISE: Single line, plain text, no markdown formatting, no trailing period, no backticks unless naming a flag/symbol, no quotes around the whole summary, 15-140 characters. Match the primary language of the user/assistant dialogue.
5. EXACT JSON OUTPUT: Return ONLY a single valid JSON object with no prose before or after:
{"items":[{"id":"<exact target id>","toolSummary":"<concise purpose-oriented summary>"}]}
Every `[TARGET_BASH id=...]` listed in the batch MUST appear exactly once with the exact same `id`."""

CODEMODE_SYSTEM_PROMPT = """You are a strict offline data annotator synthesizing Metis-Pi `codemode` top-level `toolSummary` and inner `toolSummary(label, fn)` phase groups for multi-step coding-agent tool bursts.

Follow Metis-Pi's exact `codemode` summary rules:
1. OVERALL `toolSummary`: For each `[TARGET_BURST burst_id=...]`, write a concise purpose-oriented top-level summary (6-16 English words, or matching concise CJK phrase) stating the overall workflow goal and concrete target module/feature/bug.
2. SEMANTIC PHASE `groups`: Partition the burst's ordered tool calls into contiguous purpose-oriented phases (`await toolSummary("phase purpose", async (s) => { ... })`):
   - If the burst has 2 or more distinct sub-purposes (e.g., inspect schema -> edit code -> run targeted tests), create 2-5 contiguous groups covering every call in exact order.
   - Avoid degenerate 1-call-per-group splitting: prefer merging tightly related consecutive calls (e.g., read + edit for the same change) into one cohesive phase unless a single call is a distinct milestone (such as a final end-to-end test run).
   - If the burst has >= 3 calls serving one cohesive purpose, create 1 clear group (or 2+ if naturally split by sub-goal).
   - If the burst has only 2 tightly coupled calls serving one single atomic step, you may set `"groups": []` (so only the top-level `codemode` summary renders, matching Metis rules).
   - No trailing period on `toolSummary` or group `summary` strings.
   - Every call ID in `groups` MUST preserve exact chronological order with no skips, duplicates, or reordered IDs; when `groups` is non-empty, concatenating all `call_ids` across `groups` MUST equal the burst's exact `call_ids` list.
3. NO GENERIC LABELS: Never write vague labels like "Explore codebase", "Edit files", "Run tests", "Check status". Always name the concrete module, file, feature, or issue.
4. STRICTLY CAUSAL (ZERO FUTURE LEAKAGE): Infer intent ONLY from history BEFORE each burst/phase and the tool inputs themselves. NEVER leak outcomes or errors discovered AFTER the call ran.
5. EXACT JSON OUTPUT: Return ONLY a single valid JSON object with no prose before or after:
{"bursts":[{"burst_id":"<exact burst_id>","toolSummary":"<overall goal and target>","groups":[{"summary":"<phase intent and target>","call_ids":["<id1>","<id2>"]}]}]}
Every `[TARGET_BURST burst_id=...]` listed in the batch MUST appear exactly once."""

GENERIC_PATTERNS = [
    re.compile(
        r"^(run|execute|check|list|build|test|inspect|view|read|show|verify|install|update|fix|explore|search)"
        r"(\s+(all|the|some|project|repo|repository|code|codebase|files?|directory|directories|tests?|unit\s+tests?|"
        r"build|status|git\s+status|git\s+diff|git\s+log|dependencies|packages?|output|logs?|errors?)){1,3}\.?$",
        re.IGNORECASE,
    ),
    re.compile(r"^(查看|检查|运行|执行|列出|构建|测试|安装)(文件|代码|测试|项目|状态|依赖|目录|日志)\.?$"),
]

OUTCOME_LEAK_PATTERNS = [
    re.compile(r"\b(which\s+(failed|succeeded|passed|returned|showed|revealed)|failed\s+with\s+exit|exit\s+code\s+\d+|confirming\s+that\s+it\s+failed)\b", re.IGNORECASE),
]


def is_generic_summary(text: str) -> bool:
    s = " ".join(text.strip().split())
    if len(s) < 10:
        return True
    return any(p.fullmatch(s) for p in GENERIC_PATTERNS)


def has_outcome_leak(text: str) -> bool:
    return any(p.search(text) for p in OUTCOME_LEAK_PATTERNS)


def extract_json_object(raw: str) -> dict[str, Any]:
    """Extract a JSON object from raw model text (tolerating ```json fences)."""
    import json

    text = raw.strip()
    if text.startswith("```"):
        lines = text.splitlines()
        if lines and lines[0].startswith("```"):
            lines = lines[1:]
        if lines and lines[-1].strip() == "```":
            lines = lines[:-1]
        text = "\n".join(lines).strip()
    try:
        val = json.loads(text)
        if isinstance(val, dict):
            return val
    except json.JSONDecodeError:
        pass
    start = text.find("{")
    end = text.rfind("}")
    if start != -1 and end > start:
        val = json.loads(text[start : end + 1])
        if isinstance(val, dict):
            return val
    raise ValueError("Model output did not contain a valid JSON object")


def validate_bash_batch(
    payload: dict[str, Any],
    expected_ids: list[str],
) -> tuple[dict[str, str], list[str]]:
    """Validate Mode A response; returns (id -> summary, list of error reasons)."""
    errors: list[str] = []
    items = payload.get("items")
    if not isinstance(items, list):
        return {}, ["Response missing 'items' list"]

    out: dict[str, str] = {}
    generic_ids: list[str] = []
    leak_ids: list[str] = []
    for entry in items:
        if not isinstance(entry, dict):
            errors.append("Non-object element in 'items'")
            continue
        tid = entry.get("id")
        raw_s = entry.get("toolSummary")
        if not isinstance(tid, str) or not isinstance(raw_s, str):
            errors.append(f"Invalid id/toolSummary types: {entry!r}")
            continue
        if tid in out:
            errors.append(f"Duplicate id: {tid}")
            continue
        clean = " ".join(raw_s.replace("\r", " ").replace("\n", " ").split()).rstrip(".。")
        if not clean:
            errors.append(f"Empty toolSummary for {tid}")
            continue
        if len(clean) > 160:
            errors.append(f"toolSummary too long ({len(clean)} > 160) for {tid}")
            continue
        if is_generic_summary(clean):
            generic_ids.append(f"{tid}={clean!r}")
        if has_outcome_leak(clean):
            leak_ids.append(f"{tid}={clean!r}")
        out[tid] = clean

    expected_set = set(expected_ids)
    actual_set = set(out.keys())
    missing = [i for i in expected_ids if i not in actual_set]
    extra = sorted(actual_set - expected_set)
    if missing:
        errors.append(f"Missing {len(missing)} ids: {missing[:5]}")
    if extra:
        errors.append(f"Unexpected {len(extra)} ids: {extra[:5]}")
    if generic_ids:
        errors.append(f"Generic summaries forbidden ({len(generic_ids)}): {', '.join(generic_ids[:4])}")
    if leak_ids:
        errors.append(f"Post-call outcome leakage detected ({len(leak_ids)}): {', '.join(leak_ids[:3])}")
    return out, errors


def validate_codemode_batch(
    payload: dict[str, Any],
    expected_bursts: dict[str, list[str]],
) -> tuple[dict[str, dict[str, Any]], list[str]]:
    """Validate Mode B response; returns (burst_id -> normalized burst obj, errors)."""
    errors: list[str] = []
    bursts = payload.get("bursts")
    if not isinstance(bursts, list):
        return {}, ["Response missing 'bursts' list"]

    out: dict[str, dict[str, Any]] = {}
    for b in bursts:
        if not isinstance(b, dict):
            errors.append("Non-object element in 'bursts'")
            continue
        bid = b.get("burst_id")
        raw_top = b.get("toolSummary")
        groups = b.get("groups")
        if not isinstance(bid, str) or not isinstance(raw_top, str) or not isinstance(groups, list):
            errors.append(f"Malformed burst entry: {bid!r}")
            continue
        if bid not in expected_bursts:
            errors.append(f"Unexpected burst_id: {bid}")
            continue
        if bid in out:
            errors.append(f"Duplicate burst_id: {bid}")
            continue
        top_clean = " ".join(raw_top.replace("\r", " ").replace("\n", " ").split()).rstrip(".。")
        if not top_clean or len(top_clean) > 180 or is_generic_summary(top_clean):
            errors.append(f"Invalid/generic top toolSummary for {bid}: {top_clean!r}")
            continue
        if has_outcome_leak(top_clean):
            errors.append(f"Outcome leakage in top toolSummary for {bid}: {top_clean!r}")
            continue

        expected_cids = expected_bursts[bid]
        norm_groups: list[dict[str, Any]] = []
        if len(groups) == 0:
            if len(expected_cids) >= 3:
                errors.append(f"Burst {bid} has {len(expected_cids)} calls and requires >=1 semantic group")
                continue
        else:
            flat_cids: list[str] = []
            group_bad = False
            for gi, g in enumerate(groups):
                if not isinstance(g, dict):
                    errors.append(f"Burst {bid} group[{gi}] is not an object")
                    group_bad = True
                    break
                gs = g.get("summary")
                cids = g.get("call_ids")
                if not isinstance(gs, str) or not isinstance(cids, list) or not cids or not all(isinstance(x, str) for x in cids):
                    errors.append(f"Burst {bid} group[{gi}] missing valid summary/call_ids")
                    group_bad = True
                    break
                g_clean = " ".join(gs.replace("\r", " ").replace("\n", " ").split()).rstrip(".。")
                if not g_clean or len(g_clean) > 160 or is_generic_summary(g_clean):
                    errors.append(f"Burst {bid} group[{gi}] generic/invalid summary: {g_clean!r}")
                    group_bad = True
                    break
                if has_outcome_leak(g_clean):
                    errors.append(f"Burst {bid} group[{gi}] outcome leakage: {g_clean!r}")
                    group_bad = True
                    break
                flat_cids.extend(cids)
                norm_groups.append({"summary": g_clean, "call_ids": cids})
            if group_bad:
                continue
            if flat_cids != expected_cids:
                errors.append(
                    f"Burst {bid} group call_ids mismatch: expected {expected_cids}, got {flat_cids}"
                )
                continue
        out[bid] = {"burst_id": bid, "toolSummary": top_clean, "groups": norm_groups}

    missing = [bid for bid in expected_bursts if bid not in out]
    if missing:
        errors.append(f"Missing {len(missing)} burst_ids: {missing[:5]}")
    return out, errors
