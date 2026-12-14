from __future__ import annotations

from metis_subagent.recovery_summary import (
    MAX_SUMMARY_CHARS,
    build_recovery_summary,
    persist_recovery_summary,
    read_recovery_summary,
)
from metis_subagent.store import Store


def _seed_store(tmp_path):
    store = Store(tmp_path)
    store.execute("INSERT INTO scopes VALUES('sc1','/tmp','lbl',1.0,NULL,NULL)")
    store.execute(
        "INSERT INTO agents VALUES('ag1','sc1','worker','/tmp','running',1,'/tmp/s.jsonl','{}',1.0,1.0,'run1',NULL,NULL,'verified')"
    )
    store.execute(
        "INSERT INTO runs VALUES('run1','ag1','sc1','running','task',1.0,1.0,NULL,60,NULL,NULL,NULL,'{}')"
    )
    return store


def test_build_recovery_summary_extracts_all_four_sections_within_budget(tmp_path):
    store = _seed_store(tmp_path)
    store.event(
        "ag1", "run1", 1, "tool_execution_start",
        {"toolCallId": "t1", "toolName": "write", "args": {"path": "src/a.ts", "content": "HUGE_BODY " * 500}},
    )
    store.event(
        "ag1", "run1", 1, "tool_execution_end",
        {"toolCallId": "t1", "toolName": "write", "isError": False, "result": {"content": [{"type": "text", "text": "wrote src/a.ts"}]}},
    )
    store.event(
        "ag1", "run1", 1, "tool_execution_start",
        {"toolCallId": "t2", "toolName": "bash", "args": {"command": "npm test"}},
    )
    store.event(
        "ag1", "run1", 1, "tool_execution_end",
        {"toolCallId": "t2", "toolName": "bash", "isError": True, "result": {"content": [{"type": "text", "text": "FAIL test/a.test.ts"}]}},
    )
    store.event(
        "ag1", "run1", 1, "tool_execution_start",
        {"toolCallId": "t3", "toolName": "bash", "args": {"command": "cargo build --release"}},
    )
    store.event(
        "ag1", "run1", 1, "message",
        {"role": "assistant", "text": "Investigated failure in src/a.ts and started cargo build."},
    )

    summary = build_recovery_summary(store, "ag1", "run1")
    assert len(summary) <= MAX_SUMMARY_CHARS
    assert "Unresolved tool calls:" in summary
    assert "cargo build --release" in summary
    assert "Confirmed file changes:" in summary
    assert "src/a.ts" in summary
    assert "HUGE_BODY" not in summary
    assert "Recent assistant excerpts:" in summary
    assert "Recent tool receipts:" in summary
    assert "FAIL test/a.test.ts" in summary


def test_persist_recovery_summary_skips_completed_and_writes_sidecar_for_failures(tmp_path):
    store = _seed_store(tmp_path)
    store.event(
        "ag1", "run1", 1, "tool_execution_start",
        {"toolCallId": "t1", "toolName": "edit", "args": {"path": "src/b.ts", "oldText": "a", "newText": "b"}},
    )
    store.event(
        "ag1", "run1", 1, "tool_execution_end",
        {"toolCallId": "t1", "toolName": "edit", "isError": False, "result": {"content": [{"type": "text", "text": "edited"}]}},
    )

    assert persist_recovery_summary(store, "ag1", "run1", "completed") == ""
    assert read_recovery_summary(tmp_path / "results" / "run1.txt") is None

    summary = persist_recovery_summary(store, "ag1", "run1", "timed_out")
    assert "src/b.ts" in summary
    assert read_recovery_summary(tmp_path / "results" / "run1.txt") == summary
