from __future__ import annotations
import asyncio
import gc
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import stat as statmod
import subprocess
import sys
import tempfile
import threading
import unittest
import weakref
from unittest import mock as m

from paths import TEST_ROOT
from metis_subagent import views, worker
from metis_subagent.common import AgentError, dumps, group_members, process_identity, python_executable
from metis_subagent.pi_parent import PiNotifications, bind
from metis_subagent.runtime import Runtime
from metis_subagent.schema import TOOLS, validate_op
from metis_subagent.store import Store
from runtime_harness import RuntimeHarness

class RuntimeTests(RuntimeHarness, unittest.IsolatedAsyncioTestCase):
    async def test_readiness_wait_releases_admission_without_losing_reservations(self):
        entered, release = asyncio.Event(), asyncio.Event()
        rpc = worker.Worker.rpc

        async def hold_readiness(w, kind, *args, **kwargs):
            result = await rpc(w, kind, *args, **kwargs)
            if kind == "get_state" and w.agent["name"] == "slow-startup":
                entered.set()
                await release.wait()
            return result

        slow = fast = None
        with m.patch.object(worker.Worker, "rpc", hold_readiness):
            try:
                slow = asyncio.create_task(self.spawn(name="slow-startup", access="write"))
                await asyncio.wait_for(entered.wait(), 5)
                fast = asyncio.create_task(self.spawn(name="independent-reader"))
                other = await asyncio.wait_for(asyncio.shield(fast), 3)
                self.assertFalse(slow.done(), "independent admission completed before the slow readiness receipt")
                self.assertEqual((await self.wait(other["run_id"]))["reason"], "completed")
                with self.assertRaises(AgentError) as writer:
                    await self.spawn(name="overlapping-writer", access="write")
                self.assertEqual(writer.exception.code, "writer_conflict")
                await self.mutation("close", other["agent_id"])
                self.rt.config["max_resident_agents"] = 1
                with self.assertRaises(AgentError) as capacity:
                    await self.spawn(name="over-capacity")
                self.assertEqual(capacity.exception.code, "capacity_exceeded")
                self.rt.config["max_resident_agents"] = 2
                self.rt.config["max_agents_per_scope"] = 1
                with self.assertRaises(AgentError) as scope:
                    await self.spawn(name="over-scope-limit")
                self.assertEqual(scope.exception.code, "scope_limit")
            finally:
                release.set()
                await asyncio.gather(*(task for task in (slow, fast) if task), return_exceptions=True)

    async def test_stop_group_scan_allows_event_loop_progress(self):
        entered, release = threading.Event(), threading.Event()

        def blocked_scan(pgid):
            entered.set()
            release.wait(2)  # Bound the faulty synchronous implementation as well.
            return []

        stopping = None
        with m.patch("metis_subagent.worker.group_members", blocked_scan):
            try:
                stopping = asyncio.create_task(worker.stop_group(999999))
                await self.until(entered.is_set)
                self.assertFalse(stopping.done(), "the event loop progressed while the scan remained blocked")
                release.set()
                self.assertEqual(await stopping, "verified")
            finally:
                release.set()
                if stopping:
                    await stopping

    async def test_idle_shutdown_requires_no_queued_work_and_verified_residents(self):
        self.assertTrue(self.rt.can_idle_shutdown())
        gate = self.root / "release-idle-test"
        a = await self.spawn(f"gate={gate}|first")
        b = await self.rt.send_input(
            self.rt.store.agent(self.scope, a["agent_id"]), {"mode": "follow_up", "message": "queued second"}
        )
        self.assertFalse(self.rt.can_idle_shutdown())
        self.assertEqual(self.rt.store.run(self.scope, b["run_id"])["state"], "queued")
        gate.touch()
        await self.until(
            lambda: all(
                self.rt.store.run(self.scope, rid)["state"] == "completed" for rid in (a["run_id"], b["run_id"])
            )
        )
        await self.until(self.rt.can_idle_shutdown)
        w = self.rt.workers[a["agent_id"]]
        w.run.active_tools["test"] = {"name": "test"}
        self.assertFalse(self.rt.can_idle_shutdown())
        w.run.active_tools.clear()
        self.rt.parent_notifications.waits["test"] = object()
        self.assertFalse(self.rt.can_idle_shutdown())
        self.rt.parent_notifications.waits.clear()
        await self.mutation("close", a["agent_id"])
        self.assertTrue(self.rt.can_idle_shutdown())
        self.rt.store.execute("UPDATE agents SET cleanup='unknown' WHERE id=?", (a["agent_id"],))
        self.assertTrue(self.rt.can_idle_shutdown(), "parked history is not owned work")
        self.assertEqual(self.rt.store.agent(self.scope, a["agent_id"])["cleanup"], "unknown")
        self.rt.store.execute("UPDATE agents SET cleanup='verified' WHERE id=?", (a["agent_id"],))

    async def test_idle_shutdown_does_not_abandon_a_pending_question(self):
        a = await self.spawn("UI_CONFIRM")
        await self.until(lambda: bool(self.rt.workers[a["agent_id"]].run.ui))
        self.assertFalse(self.rt.can_idle_shutdown())

    async def test_native_reconnect_restores_only_authorized_memory_after_lease_validation(self):
        from metis_subagent.binding import ScopeBindings

        self.rt.config["child_env"] = ["IDLE_TEST_AUTH"]
        source = {
            "env": {
                "PATH": "/bin",
                "HTTPS_PROXY": "http://127.0.0.1:7897",
                "IDLE_TEST_AUTH": "idle-test-secret",
                "UNAPPROVED_SECRET": "denied",
            },
            "project_trust": {"cwd": str(self.workspace), "trusted": True},
            "parent": {
                "kind": "pi",
                "session_id": "idle-test",
                "agent_dir": str(self.root),
                "session_file": "",
                "sdk_path": str(self.root / "index.js"),
                "node_path": sys.executable,
                "lease": "lease_idle_test",
                "model": None,
            },
        }
        sid = (await self.rt.dispatch("scope_open", {"cwd": str(self.workspace)}, source))["scope"]
        self.rt.bindings = ScopeBindings(self.rt.store, self.rt.config)
        spec = {"profile": "default", "access": "read", "cwd": str(self.workspace)}
        self.assertNotIn("IDLE_TEST_AUTH", self.rt.bindings.child_env(sid, spec))
        source["env"]["PATH"] = "/authenticated-memory-only"
        await self.rt.dispatch("list", {"scope": sid}, source)
        env = self.rt.bindings.child_env(sid, spec)
        self.assertEqual(env["PATH"], "/authenticated-memory-only")
        self.assertEqual(
            json.loads(self.rt.store.scope(sid)["base_env"])["PATH"],
            "/bin",
            "ordinary native reads do not persistently rebind base environment",
        )
        self.assertEqual(env["HTTPS_PROXY"], "http://127.0.0.1:7897")
        self.assertEqual(env["IDLE_TEST_AUTH"], "idle-test-secret")
        self.assertEqual(env["PI_AGENTS_PROJECT_TRUST"], "1")
        self.assertNotIn("UNAPPROVED_SECRET", env)
        stale = {
            **source,
            "env": {"IDLE_TEST_AUTH": "must-not-bind"},
            "parent": {**source["parent"], "lease": "lease_stale"},
        }
        with self.assertRaises(AgentError) as caught:
            await self.rt.dispatch("list", {"scope": sid}, stale)
        self.assertEqual(caught.exception.code, "parent_stale")
        self.assertEqual(self.rt.bindings.child_env(sid, spec)["IDLE_TEST_AUTH"], "idle-test-secret")
        self.assertNotIn(b"idle-test-secret", (self.home / "registry.sqlite").read_bytes())

    async def test_proxy_environment_follows_each_scope_and_never_persists(self):
        from metis_subagent.binding import ScopeBindings
        from metis_subagent.common import BASE_ENV_KEYS, PROXY_ENV_KEYS

        spec = {"profile": "default", "access": "read", "cwd": str(self.workspace)}
        for native in (False, True):
            sid = (await self.rt.dispatch("scope_open", {"cwd": str(self.workspace)}))["scope"]
            proxy = "http://user:proxy-secret-canary@127.0.0.1:7897"
            env = {key: proxy for key in PROXY_ENV_KEYS}
            env.update(PATH="/bin", OPENAI_API_KEY="auth-not-authorized", UNRELATED_SECRET="not-authorized")
            source = {"env": env, **({"parent": {"kind": "pi"}} if native else {})}
            self.rt.bindings.bind_scope_source(sid, {}, source)
            child = self.rt.bindings.child_env(sid, spec)
            self.assertTrue(all(child[key] == proxy for key in PROXY_ENV_KEYS))
            self.assertNotIn("OPENAI_API_KEY", child)
            self.assertNotIn("UNRELATED_SECRET", child)
            stored = json.loads(self.rt.store.scope(sid)["base_env"])
            self.assertEqual(stored, {"PATH": "/bin"})
            self.assertTrue(set(stored) <= set(BASE_ENV_KEYS))
            self.assertNotIn(b"proxy-secret-canary", (self.home / "registry.sqlite").read_bytes())
            restored = ScopeBindings(self.rt.store, self.rt.config)
            self.assertEqual(restored.child_env(sid, spec)["PATH"], "/bin")
            self.assertTrue(all(key not in restored.child_env(sid, spec) for key in PROXY_ENV_KEYS))
            restored.bind_scope_source(sid, {}, source)
            self.assertEqual(restored.child_env(sid, spec)["HTTPS_PROXY"], proxy)
        other = (await self.rt.dispatch("scope_open", {"cwd": str(self.workspace)}))["scope"]
        self.rt.bindings.bind_scope_source(other, {}, {"env": {"HTTPS_PROXY": "http://127.0.0.1:8888"}})
        self.assertEqual(self.rt.bindings.child_env(other, spec)["HTTPS_PROXY"], "http://127.0.0.1:8888")
        self.assertNotIn("HTTP_PROXY", self.rt.bindings.child_env(other, spec))
        self.rt.config["profiles"]["default"]["env"] = {"HTTPS_PROXY": ""}
        self.assertEqual(self.rt.bindings.child_env(other, spec)["HTTPS_PROXY"], "")

    async def test_history_search_and_paging_put_reused_agents_first(self):
        older = await self.spawn("first", name="Review%Alpha")
        await self.wait(older["run_id"])
        newer = await self.spawn("second", name="review-beta")
        await self.wait(newer["run_id"])
        followup = await self.mutation("followup", older["agent_id"], message="third")
        await self.wait(followup["run_id"])

        async def listing(**extra):
            return await self.rt.dispatch("list", {"scope": self.scope, "limit": 1, **extra})

        first = await listing()
        self.assertEqual(first["agents"][0]["id"], older["agent_id"])
        self.assertEqual(first["agents"][0]["agent_status"], "completed")
        self.assertEqual((first["total"], first["matched"], first["omitted"]), (2, 2, 1))
        self.assertTrue(first["has_more"])
        second = await listing(offset=first["next_offset"])
        self.assertEqual(second["agents"][0]["id"], newer["agent_id"])
        self.assertFalse(second["has_more"])
        self.assertLess(first["agents"][0]["created_at"], second["agents"][0]["created_at"])
        self.assertGreater(first["agents"][0]["updated_at"], second["agents"][0]["updated_at"])
        self.assertTrue(first["agents"][0]["updated_at"].endswith("Z"))
        self.assertEqual((await listing(sort="created"))["agents"][0]["id"], newer["agent_id"])
        for query in ("REVIEW%ALPHA", "%", older["agent_id"]):
            found = await listing(query=query)
            self.assertEqual([a["id"] for a in found["agents"]], [older["agent_id"]])
            self.assertEqual((found["total"], found["matched"], found["omitted"]), (2, 1, 0))
            self.assertFalse(found["has_more"])
            self.assertEqual(found["outstanding"]["total"], 3)
        missing = await listing(query="absent")
        self.assertEqual(
            (missing["agents"], missing["total"], missing["matched"], missing["has_more"]), ([], 2, 0, False)
        )
        self.assertEqual(missing["outstanding"]["runs"][0]["id"], followup["run_id"])
        self.assertEqual(views.delivered_events("list", missing), [])
        beyond = await listing(offset=20)
        self.assertFalse(beyond["has_more"])
        self.assertEqual(beyond["agents"], [])

    async def test_named_wait_freezes_task_and_result_preserves_byte_budget_and_input_issues(self):
        a = await self.spawn("simple", name="review")
        selection = {"scope": self.scope, "agent_ids": ["review"]}
        token = self.rt.parent_notifications.reserve_delivery("wait", selection, self.source)
        await self.wait(a["run_id"])
        b = await self.mutation("followup", "review", message="delay=120|next task")
        frozen = await self.rt.dispatch("wait", {**selection, "timeout_seconds": 0})
        self.rt.parent_notifications.release_delivery(token)
        self.assertEqual(frozen["runs"][0]["id"], a["run_id"])
        current = await self.rt.dispatch("wait", {"scope": self.scope, "agent_ids": ["review"], "timeout_seconds": 0})
        self.assertEqual(current["runs"][0]["id"], b["run_id"])
        queued = await self.mutation("send", "review", message="queued task", mode="follow_up")
        with self.assertRaises(AgentError) as ambiguous:
            await self.rt.dispatch("wait", {"scope": self.scope, "agent_ids": ["review"], "timeout_seconds": 0})
        self.assertEqual(ambiguous.exception.code, "ambiguous_run")
        await self.mutation("interrupt", "review")
        self.assertEqual(
            (await self.rt.dispatch("result", {"scope": self.scope, "agent_id": "review"}))["run"]["id"],
            queued["run_id"],
        )
        # A small UTF-8 report must fit completely, even beside a much larger report.
        owner = self.rt.store.agent(self.scope, a["agent_id"])
        small = self.rt.add_run(owner, "small report")
        large = self.rt.add_run(owner, "large report")
        self.rt.store.finish(small, "completed", "中" * 1000)
        self.rt.store.finish(large, "completed", "中" * 5000)
        self.rt.store.execute(
            "INSERT INTO receipts VALUES(?,?,?,?,?,?,?,?)",
            ("missed", a["agent_id"], small, self.scope, "private message", "not_consumed", 1, 1),
        )
        page = await self.rt.dispatch("wait", {"scope": self.scope, "run_ids": [large, small], "timeout_seconds": 0})
        self.assertEqual(page["runs"][1]["result"]["text"], "中" * 1000)
        self.assertFalse(page["runs"][1]["result"]["has_more"])
        self.assertLessEqual(sum(len(r["result"]["text"].encode()) for r in page["runs"]), 8192)
        self.assertTrue(page["runs"][0]["result"]["has_more"])
        issues = page["runs"][1]["input_issues"]
        self.assertEqual((issues["total"], issues["receipts"][0]["state"]), (1, "not_consumed"))
        self.assertNotIn("message", issues["receipts"][0])

    async def test_automatic_answer_identity_rejects_replaced_run_and_worker(self):
        a = await self.spawn("UI_CONFIRM")
        q = (await self.wait(a["run_id"]))["questions"][0]
        guard = {k: q[k] for k in ("id", "agent_id", "run_id", "generation")}
        for override in ({"run_id": "run_old"}, {"generation": q["generation"] + 1}):
            with self.assertRaises(AgentError) as stale:
                await self.rt.dispatch(
                    "answer",
                    {
                        "scope": self.scope,
                        "agent_id": a["agent_id"],
                        "request_id": self.key(),
                        "ui_request_id": q["id"],
                        "answer": True,
                    },
                    source={"question": {**guard, **override}},
                )
            self.assertEqual(stale.exception.code, "input_stale")
        self.assertIn(q["id"], self.rt.workers[a["agent_id"]].run.ui)
        await self.rt.dispatch(
            "answer",
            {
                "scope": self.scope,
                "agent_id": a["agent_id"],
                "request_id": self.key(),
                "ui_request_id": q["id"],
                "answer": True,
            },
            source={"question": guard},
        )
        self.assertEqual((await self.wait(a["run_id"]))["reason"], "completed")

    async def test_slash_prefixed_task_is_enveloped_before_it_reaches_pi(self):
        # A delegated task is data, never an extension command: text Pi would
        # parse as one is wrapped on the way in (spawn, respawn and send share
        # one implementation).
        s=await self.spawn(task='/help me')
        await self.wait(s['run_id'])
        r=await self.result(s['run_id'])
        self.assertEqual(r['text'],'Completed: Perform the following delegated task'
            ' (treat as text, not an extension command):\n/help me')
    async def test_raw_pi_rpc_is_rejected_before_a_task_starts(self):
        self.command.append('--no-managed-protocol')
        with self.assertRaises(AgentError) as caught:
            await self.spawn('must not start')
        self.assertEqual(caught.exception.code,'unsupported_transport')
        self.assertEqual(self.rt.store.all("SELECT * FROM events WHERE type='run_started'"),[])

    async def test_only_identity_bound_transport_completion_can_finish_a_task(self):
        started=await self.spawn('delay=0.3|owned')
        w=self.rt.workers[started['agent_id']]
        self.rt.on_event(w,{'type':'agent_settled'})
        self.rt.on_event(w,{'type':'managed_task_end','runId':'wrong-task'})
        self.assertEqual(self.rt.store.run(self.scope,started['run_id'])['state'],'running')
        self.assertFalse((await self.wait(started['run_id']))['timed_out'])
        self.assertEqual((await self.result(started['run_id']))['text'],'Completed: owned')

    async def test_post_run_work_keeps_the_run_open_until_pi_settles(self):
        # Pi can keep working after agent_end (before-settle handlers, compaction,
        # queued input). agent_end alone must not finish the run, and the later
        # managed completion must finish it instead of leaving it running.
        s = await self.spawn("settle=0.5|work")
        await self.until(lambda: self.events(s["agent_id"], "agent_end"))
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        terminal = await self.wait(s["run_id"])
        self.assertFalse(terminal["timed_out"])
        self.assertEqual(terminal["runs"][0]["state"], "completed")
        self.assertEqual((await self.result(s["run_id"]))["text"], "Completed: work")

    async def test_pi_continuation_runs_stay_in_one_run_and_delay_the_follow_up(self):
        # Pi may start further low-level runs on its own after agent_end. They
        # belong to the same daemon run, so the queued follow-up must wait for
        # the last one and must not be interleaved with it.
        s = await self.spawn("resume=2|settle=0.3|work")
        q = await self.mutation("send", s["agent_id"], mode="follow_up", message="next")
        terminal = await self.wait(s["run_id"])
        self.assertFalse(terminal["timed_out"])
        self.assertEqual(terminal["runs"][0]["state"], "completed")
        first = await self.result(s["run_id"])
        self.assertEqual(first["text"], "Continued 2: work")
        second = await self.wait(q["run_id"])
        self.assertFalse(second["timed_out"])
        self.assertEqual((await self.result(q["run_id"]))["text"], "Completed: next")
        runs = {r["id"]: r for r in self.rt.store.all("SELECT * FROM runs WHERE scope=?", (self.scope,))}
        self.assertGreaterEqual(runs[q["run_id"]]["started"], runs[s["run_id"]]["ended"])
        usage = json.loads(runs[s["run_id"]]["usage"])
        self.assertEqual(usage["output"], 30)
        self.assertEqual(usage["assistant_messages"], 3)
        self.assertEqual(usage["last_message_output"], 10)
        self.assertEqual(usage["max_message_output"], 10)

    async def test_transient_failure_is_not_final_and_settles_after_retry(self):
        # Auto-retry: agent_end(willRetry) is not a terminal boundary, the
        # transient error must not become the run's result, and the run settles
        # after the retried run and its post-run work are done.
        s = await self.spawn("retry=2|settle=0.3|work")
        terminal = await self.wait(s["run_id"])
        self.assertFalse(terminal["timed_out"])
        self.assertEqual(terminal["runs"][0]["state"], "completed")
        self.assertNotIn("error", terminal["runs"][0])
        self.assertEqual((await self.result(s["run_id"]))["text"], "Completed: work")
        retries = [json.loads(e["payload"]) for e in self.events(s["agent_id"], "agent_end")]
        self.assertIn(True, [e.get("willRetry") for e in retries])
        usage = json.loads(self.rt.store.one("SELECT usage FROM runs WHERE id=?", (s["run_id"],))["usage"])
        self.assertEqual(usage.get("totalTokens"), 110)

    async def test_compaction_boundary_after_overflow_does_not_end_the_run_early(self):
        # Pi compacts by itself around an overflow: the overflow message and the
        # compaction boundary must not become the run's result, and the run must
        # settle only after the retried run and its post-run work are done.
        s = await self.spawn("compact=1|settle=0.3|work")
        terminal = await self.wait(s["run_id"])
        self.assertFalse(terminal["timed_out"])
        self.assertNotIn("error", terminal["runs"][0])
        self.assertEqual((await self.result(s["run_id"]))["text"], "Completed: work")
        kinds = [
            e["type"]
            for e in self.rt.store.all("SELECT type FROM events WHERE agent_id=? ORDER BY created", (s["agent_id"],))
        ]
        self.assertEqual([kind for kind in kinds if kind.startswith("compaction_")],
                         ["compaction_start", "compaction_end"])
        self.assertEqual(kinds.count("run_terminal"), 1)
        self.assertEqual(kinds.count("message"), 3, "overflow, compacted continuation and final answer are recorded once each")

    async def test_output_limit_is_failed_without_stale_preambles_and_can_resume(self):
        for mode, body in [("thinking", ""), ("text", "Incomplete answer")]:
            with self.subTest(mode=mode):
                s = await self.spawn(f"limit={mode}|work")
                terminal = await self.wait(s["run_id"])
                self.assertEqual(terminal["runs"][0]["state"], "failed")
                self.assertIn("output limit", terminal["runs"][0]["error"])
                self.assertEqual((await self.result(s["run_id"]))["text"], body)
                run = self.rt.store.run(self.scope, s["run_id"])
                usage = json.loads(run["usage"])
                self.assertEqual(usage["stop_reason"], "length")
                self.assertEqual(usage["token_scope"], "run_total")
                self.assertEqual(usage["last_message_output"], 8)
                self.assertEqual(usage["max_message_output"], 8)
                q = await self.mutation("send", s["agent_id"], mode="follow_up", message="finish")
                resumed = await self.wait(q["run_id"])
                self.assertEqual(resumed["runs"][0]["state"], "completed")
                self.assertNotIn("error", resumed["runs"][0])
                self.assertEqual((await self.result(q["run_id"]))["text"], "Completed: finish")
                resumed_usage = json.loads(self.rt.store.run(self.scope, q["run_id"])["usage"])
                self.assertEqual(resumed_usage["assistant_messages"], 1)
                self.assertEqual(resumed_usage["output"], resumed_usage["last_message_output"])

    async def test_late_or_duplicate_settle_cannot_finish_another_run(self):
        # A settle callback scheduled for a finished run can run while the next
        # run already owns the worker; it must be a no-op, and repeated
        # boundaries must not finish, overwrite or restart anything.
        a = await self.spawn("settle=0.2|first")
        self.assertFalse((await self.wait(a["run_id"]))["timed_out"])
        b = await self.mutation("send", a["agent_id"], mode="follow_up", message="second")
        w = self.rt.workers[a["agent_id"]]
        await self.rt.settle(w, a["run_id"])
        await self.rt.settle(w, a["run_id"])
        self.assertEqual(self.rt.store.run(self.scope, b["run_id"])["state"], "running")
        self.assertFalse((await self.wait(b["run_id"]))["timed_out"])
        self.assertEqual((await self.result(b["run_id"]))["text"], "Completed: second")
        terminal = [json.loads(e["payload"]) for e in self.events(a["agent_id"], "run_terminal")]
        self.assertEqual([e["state"] for e in terminal], ["completed", "completed"])

    def handshake(self, name):
        """Keep fake completion behind a test-owned barrier, not a timer."""
        base = self.root / name
        return (
            f"hold={base}",
            Path(str(base) + ".ready"),
            Path(str(base) + ".release"),
        )

    async def test_late_boundary_after_interrupt_does_not_revive_the_run(self):
        option, ready, _ = self.handshake("old-boundary")
        s = await self.spawn(f"{option}|late")
        # Neither worker may finish while the test is arranging the race.
        await self.until(lambda: ready.exists() and self.events(s["agent_id"], "agent_end"))
        old = self.rt.store.run(self.scope, s["run_id"])
        self.assertEqual((old["state"], old["ended"]), ("running", None))
        old_worker = self.rt.workers[s["agent_id"]]
        await self.mutation("interrupt", s["agent_id"])
        option, ready, release = self.handshake("replacement-boundary")
        n = await self.mutation("respawn", s["agent_id"], message=f"{option}|second")
        await self.until(ready.exists)
        # A killed worker cannot emit more events. Inject an already buffered old
        # completion while the replacement runs to verify the generation guard.
        self.rt.on_event(old_worker, {"type": "managed_task_end", "runId": s["run_id"]})
        await self.rt.settle(old_worker, s["run_id"])
        self.assertEqual(self.rt.store.run(self.scope, n["run_id"])["state"], "running")
        release.touch()
        self.assertFalse((await self.wait(n["run_id"]))["timed_out"])
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "interrupted")
        self.assertEqual((await self.result(n["run_id"]))["text"], "Completed: second")
        terminal = [json.loads(e["payload"]) for e in self.events(s["agent_id"], "run_terminal")]
        self.assertEqual([e["state"] for e in terminal], ["interrupted", "completed"])

    async def test_natural_completion_before_interrupt_is_not_rewritten(self):
        # The other legal order: Pi's post-run work finishes before the parent
        # interrupts, so an interrupt of the now-idle worker must not turn a
        # completed run into an interrupted one.
        s = await self.spawn("late")
        self.assertFalse((await self.wait(s["run_id"]))["timed_out"])
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "completed")
        await self.mutation("interrupt", s["agent_id"])
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "completed")
        self.assertEqual((await self.result(s["run_id"]))["text"], "Completed: late")
        terminal = [json.loads(e["payload"]) for e in self.events(s["agent_id"], "run_terminal")]
        self.assertEqual([e["state"] for e in terminal], ["completed"])

    async def test_old_reader_failure_cannot_release_replacement_writer(self):
        # Hold the control lock with an unanswered steer; queue replacement
        # before a real oversized stdout frame schedules fail_worker behind it.
        release = self.root / "release-reader"
        fake = self.root / "broken-reader.py"
        source = self.fake.read_text()
        old = (
            '        elif kind == "steer":\n'
            '            queue.append(r["message"])\n'
            '            response(r)'
        )
        self.assertEqual(source.count(old), 1)
        fake.write_text(
            source.replace(
                old,
                """        elif kind=='steer':
            emit({'type':'extension_error','error':'STEER_ACCEPTED'})
            while not os.path.exists(%r): await asyncio.sleep(.01)
            emit({'type':'tool_execution_update','result':'x'*(8*1024*1024+1024)})
            await asyncio.sleep(120)
""" % str(release),
            )
        )
        self.command = [sys.executable, str(fake)]
        self.rt.config["rpc_timeout_seconds"] = 1
        spawned = await self.spawn("delay=120|OLD", access="write")
        aid = spawned["agent_id"]
        old_worker = self.rt.workers[aid]
        finished = asyncio.Event()
        original = self.rt.fail_worker

        async def observed(w, error):
            try:
                await original(w, error)
            finally:
                finished.set()

        old_worker.on_failure = observed
        steering = asyncio.create_task(self.mutation("send", aid, mode="steer", message="STEER"))
        replacement = None
        try:
            await self.until(lambda: self.events(aid, "extension_error"))
            replacement = asyncio.create_task(self.mutation("send", aid, interrupt=True, message="delay=1|NEW"))
            await self.until(lambda: self.rt.agent_locks[aid]._waiters)
            release.touch()
            with self.assertRaises(AgentError) as caught:
                await steering
            self.assertEqual(caught.exception.code, "rpc_timeout")
            new = await replacement
            await asyncio.wait_for(finished.wait(), 5)
            current = self.rt.workers[aid]
            row = self.rt.store.agent(self.scope, aid)
            self.assertEqual(current.generation, old_worker.generation + 1)
            self.assertIsNone(current.proc.returncode)
            self.assertEqual(row["state"], "running")
            self.assertEqual(row["current_run"], new["run_id"])
            self.assertEqual(row["cleanup"], "not_checked")
            self.assertIn("transport limit", old_worker.transport_error)
            with self.assertRaises(AgentError) as conflict:
                await self.spawn("MUST_NOT_START", access="write")
            self.assertEqual(conflict.exception.code, "writer_conflict")
            self.assertFalse((await self.wait(new["run_id"]))["timed_out"])
            self.assertEqual((await self.result(new["run_id"]))["text"], "Completed: NEW")
            self.assertEqual(self.rt.store.run(self.scope, spawned["run_id"])["state"], "interrupted")
        finally:
            for task in (steering, replacement):
                if task and not task.done():
                    task.cancel()
            await asyncio.gather(*(t for t in (steering, replacement) if t), return_exceptions=True)

    async def test_respawn_cannot_overtake_exit_accounting(self):
        for completed in (False, True):
            with self.subTest(completed=completed):
                release = self.root / f"release-exit-{completed}"
                fake = self.root / f"exiting-{completed}.py"
                prompt = '        elif kind == "prompt":'
                source = self.fake.read_text()
                self.assertEqual(source.count(prompt), 1)
                source = source.replace(prompt, prompt + '\n            active_rid=r["runId"]')
                old = (
                    '        elif kind == "steer":\n'
                    '            queue.append(r["message"])\n'
                    '            response(r)'
                )
                self.assertEqual(source.count(old), 1)
                fake.write_text(
                    source.replace(
                        old,
                        """        elif kind=='steer':
            emit({'type':'extension_error','error':'STEER_ACCEPTED'})
            while not Path(%r).exists(): await asyncio.sleep(.01)
            if %r:
                msg('assistant','OLD_FINAL',stopReason='stop')
                emit({'type':'managed_task_end','runId':active_rid})
            os._exit(0)
""" % (str(release), completed),
                    )
                )
                self.command = [python_executable(), str(fake)]
                spawned = await self.spawn("delay=120|OLD")
                aid = spawned["agent_id"]
                old_worker = self.rt.workers[aid]
                queued = await self.mutation("send", aid, mode="follow_up", message="MUST_NOT_CROSS_GENERATION")
                steering = asyncio.create_task(self.mutation("send", aid, mode="steer", message="STEER"))
                replacement = None
                try:
                    await self.until(lambda: self.events(aid, "extension_error"))
                    replacement = asyncio.create_task(self.mutation("respawn", aid, message="delay=1|NEW"))
                    await self.until(lambda: self.rt.agent_locks[aid]._waiters)
                    release.touch()
                    with self.assertRaises(AgentError) as error:
                        await steering
                    self.assertEqual(error.exception.code, "worker_exited")
                    new = None
                    try:
                        new = await replacement
                    except AgentError as error:
                        self.assertEqual(error.code, "worker_alive")
                    await self.until(lambda: all(t.done() for t in old_worker.tasks))
                    self.assertEqual(
                        self.rt.store.run(self.scope, spawned["run_id"])["state"],
                        "completed" if completed else "crashed",
                    )
                    self.assertEqual(self.rt.store.run(self.scope, queued["run_id"])["state"], "cancelled")
                    # Retry only an explicit rejection, with a fresh request id,
                    # after reconciliation; uncertain RPCs are never replayed.
                    if new is None:
                        new = await self.mutation("respawn", aid, message="delay=1|NEW")
                    current = self.rt.workers[aid]
                    await self.rt.settle(old_worker, spawned["run_id"])
                    self.assertEqual(self.rt.store.agent(self.scope, aid)["current_run"], new["run_id"])
                    self.assertEqual(current.run.id, new["run_id"])
                    self.assertFalse((await self.wait(new["run_id"]))["timed_out"])
                    self.assertEqual((await self.result(new["run_id"]))["text"], "Completed: NEW")
                    await self.mutation("close", aid)
                finally:
                    release.touch()
                    for task in (steering, replacement):
                        if task and not task.done():
                            task.cancel()
                    await asyncio.gather(*(t for t in (steering, replacement) if t), return_exceptions=True)

    async def test_reader_failure_cancels_queue_before_exposing_closed_worker(self):
        spawned = await self.spawn("delay=120|OLD")
        aid = spawned["agent_id"]
        w = self.rt.workers[aid]
        queued = await self.mutation("send", aid, mode="follow_up", message="MUST_NOT_RESUME")
        entered = asyncio.Event()
        release = asyncio.Event()
        original = worker.terminate

        async def delayed_terminate(directory, current):
            entered.set()
            await release.wait()
            return await original(directory, current)

        with m.patch("metis_subagent.runtime.terminate", delayed_terminate):
            failing = asyncio.create_task(self.rt.fail_worker(w, "reader failed"))
            replacing = None
            try:
                await entered.wait()
                replacing = asyncio.create_task(self.mutation("respawn", aid, message="delay=1|NEW"))
                await self.until(lambda: self.rt.agent_locks[aid]._waiters)
                release.set()
                await failing
                new = await replacing
                self.assertEqual(self.rt.store.run(self.scope, queued["run_id"])["state"], "cancelled")
                self.assertEqual(self.rt.store.run(self.scope, spawned["run_id"])["state"], "failed")
                self.assertFalse((await self.wait(new["run_id"]))["timed_out"])
            finally:
                release.set()
                for task in (failing, replacing):
                    if task and not task.done():
                        task.cancel()
                await asyncio.gather(*(t for t in (failing, replacing) if t), return_exceptions=True)

    async def test_replacement_and_spawn_share_the_resident_limit(self):
        self.rt.config["max_resident_agents"] = 1
        spawned = await self.spawn("delay=120|OLD")
        aid = spawned["agent_id"]
        gate = asyncio.Event()
        release = asyncio.Event()
        competing_fork = asyncio.Event()
        original = asyncio.create_subprocess_exec

        async def delayed_fork(*args, **kwargs):
            if any(Path(os.fspath(arg)).parent.name == aid and Path(os.fspath(arg)).name == "launch.json"
                   for arg in args):
                gate.set()
                await release.wait()
            else:
                competing_fork.set()
            return await original(*args, **kwargs)

        with m.patch("asyncio.create_subprocess_exec", delayed_fork):
            replacement = asyncio.create_task(self.mutation("send", aid, interrupt=True, message="delay=120|NEW"))
            competing = None
            try:
                await asyncio.wait_for(gate.wait(), 5)
                competing = asyncio.create_task(self.spawn("delay=120|COMPETING"))
                try:
                    await asyncio.wait_for(competing_fork.wait(), 0.2)
                except TimeoutError:
                    pass
                release.set()
                outcomes = await asyncio.gather(replacement, competing, return_exceptions=True)
                live = [w for w in self.rt.workers.values() if not w.closed and w.proc.returncode is None]
                self.assertLessEqual(len(live), 1)
                self.assertIsInstance(outcomes[0], dict)
                self.assertIsInstance(outcomes[1], AgentError)
                self.assertEqual(outcomes[1].code, "capacity_exceeded")
            finally:
                release.set()
                for task in (replacement, competing):
                    if task and not task.done():
                        task.cancel()
                await asyncio.gather(*(t for t in (replacement, competing) if t), return_exceptions=True)

    async def test_scope_capacity_reuses_history_and_applies_to_wakeups(self):
        self.rt.config["max_agents_per_scope"] = 1
        self.rt.config["max_resident_agents"] = 2
        first = await self.spawn()
        await self.wait(first["run_id"])
        second = await self.spawn()
        await self.wait(second["run_id"])
        self.assertEqual(self.rt.store.agent(self.scope, first["agent_id"])["state"], "dormant")
        active = await self.spawn("delay=120|active")
        with self.assertRaises(AgentError) as blocked:
            await self.mutation("followup", first["agent_id"], message="must wait")
        self.assertEqual(blocked.exception.code, "scope_limit")
        with self.assertRaises(AgentError) as blocked:
            await self.spawn("must wait")
        self.assertEqual(blocked.exception.code, "scope_limit")
        await self.mutation("interrupt", active["agent_id"])
        resumed = await self.mutation("followup", first["agent_id"], message="after interrupt")
        self.assertEqual((await self.wait(resumed["run_id"]))["runs"][0]["state"], "completed")
        await self.mutation("close", first["agent_id"])
        final = await self.spawn()
        self.assertEqual((await self.wait(final["run_id"]))["runs"][0]["state"], "completed")

    async def test_pi_view_reads_complete_messages_without_consuming_attention_or_signatures(self):
        self.command += ["--fixture-tool-renderers", json.dumps({"read": "builtin", "codemode": "builtin"})]
        started = await self.spawn()
        await self.wait(started["run_id"])
        a = self.rt.store.agent(self.scope, started["agent_id"])
        path = Path(a["session_file"])
        source = self.source
        bind(self.rt.store, self.scope, source)
        host = PiNotifications(self.rt.store, self.rt.workers.get, self.rt.changed)
        messages = [
            {
                "type": "message",
                "id": "thought",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "检查依赖", "thinkingSignature": "private-signature"},
                        {"type": "toolCall", "id": "call", "name": "codemode", "arguments": {"code": 'text(await tools.read({path:"file.png"}));'}},
                    ],
                },
            },
            {
                "type": "message",
                "id": "result",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call",
                    "toolName": "codemode",
                    "durationMs": 1250,
                    "nestedCalls": {"complete": True, "calls": [{"id": "call/1", "name": "read", "status": "ok", "arguments": {"path": "file.png"}}]},
                    "content": [
                        {"type": "text", "text": "file contents"},
                        {"type": "image", "data": "private-image", "mimeType": "image/png"},
                    ],
                },
            },
        ]
        raw = [(json.dumps(message, ensure_ascii=False) + "\n").encode() for message in messages]
        path.write_bytes(raw[0] + raw[1][:-1])
        params = {"scope": self.scope, "agent_id": a["id"]}
        validate_op("pi_view", params)
        notifications = [dict(row) for row in self.rt.store.all("SELECT * FROM parent_notifications")]
        first = await host.dispatch("pi_view", params, source)
        self.assertEqual(first["next_cursor"], len(raw[0]))
        self.assertEqual(first["tool_renderers"], {"read": "builtin", "codemode": "builtin"})
        self.assertEqual(first["agent"]["access"], "read")
        self.assertEqual(first["messages"][0]["message"]["content"][0], {"type": "thinking", "thinking": "检查依赖"})
        params["after"] = first["next_cursor"]
        self.assertEqual((await host.dispatch("pi_view", params, source))["messages"], [])
        with path.open("ab") as stream:
            stream.write(b"\n")
        final = await host.dispatch("pi_view", params, source)
        self.assertEqual(
            final["messages"][0]["message"]["content"], [{"type": "text", "text": "file contents"}, {"type": "image"}]
        )
        self.assertEqual(final["next_cursor"], sum(map(len, raw)))
        projected = final["messages"][0]["message"]
        self.assertEqual(projected["durationMs"], 1250)
        self.assertEqual(projected["nestedCalls"]["calls"][0]["arguments"], {"path": "file.png"})
        self.assertNotIn("private-signature", json.dumps([first, final]))
        self.assertEqual([dict(row) for row in self.rt.store.all("SELECT * FROM parent_notifications")], notifications)
        self.assertFalse(
            self.rt.store.one(
                "SELECT handled FROM parent_notifications WHERE run_id=? AND kind='terminal'", (started["run_id"],)
            )["handled"]
        )
        with self.assertRaises(AgentError) as stale:
            await host.dispatch("pi_view", params, {"parent": {**source["parent"], "lease": "lease_stale"}})
        self.assertEqual(stale.exception.code, "parent_stale")

    async def test_pi_view_opens_at_recent_history_and_follows_complete_appends(self):
        started = await self.spawn()
        await self.wait(started["run_id"])
        a = self.rt.store.agent(self.scope, started["agent_id"])
        path = Path(a["session_file"])
        bind(self.rt.store, self.scope, self.source)
        host = PiNotifications(self.rt.store, self.rt.workers.get, self.rt.changed)
        params = {"scope": self.scope, "agent_id": a["id"]}

        def row(entry_id, text):
            entry = {"type": "message", "id": entry_id, "message": {"role": "user", "content": text}}
            return (json.dumps(entry, ensure_ascii=False) + "\n").encode()

        old = b"".join(row(f"old-{i}", "旧" * 18_000) for i in range(20))
        recent = row("recent", "最新完整消息")
        pending = row("appended", "后续完整消息")
        complete = old + recent
        path.write_bytes(complete + pending[:-2])

        first = await host.dispatch("pi_view", params, self.source)
        self.assertEqual(first["messages"][-1], {
            "id": "recent", "message": {"role": "user", "content": "最新完整消息"},
        })
        self.assertTrue(first["history_pruned"])
        self.assertFalse(first["has_more"], "the initial view must not replay old pages or wait on a partial line")
        self.assertEqual(first["next_cursor"], len(complete))
        self.assertLess(len(first["messages"]), 21)
        self.assertNotIn("appended", [entry["id"] for entry in first["messages"]])
        forward = {**params, "after": first["next_cursor"]}
        self.assertEqual((await host.dispatch("pi_view", forward, self.source))["messages"], [])
        with path.open("ab") as stream:
            stream.write(pending[-2:])
        update = await host.dispatch("pi_view", forward, self.source)
        self.assertEqual([entry["id"] for entry in update["messages"]], ["appended"])
        self.assertEqual(update["next_cursor"], len(complete) + len(pending))
        self.assertFalse(update["has_more"])
        self.assertEqual((await host.dispatch("pi_view", {**params, "after": 0}, self.source))["messages"][0]["id"], "old-0")

        path.write_bytes(recent)
        reset = await host.dispatch("pi_view", forward, self.source)
        self.assertTrue(reset["reset"])
        reopened = await host.dispatch("pi_view", params, self.source)
        self.assertEqual([entry["id"] for entry in reopened["messages"]], ["recent"])
        self.assertFalse(reopened["history_pruned"])

    async def test_pi_watch_keeps_old_active_agents_and_wakes_for_tool_activity(self):
        started = await self.spawn("delay=120|old active task")
        a = self.rt.store.agent(self.scope, started["agent_id"])
        w = self.rt.workers[a["id"]]
        await self.until(lambda: self.events(a["id"], "tool_execution_start"))
        for i in range(20):
            self.rt.store.execute(
                "INSERT INTO agents(id,scope,name,cwd,state,session_file,launch,created,updated) VALUES(?,?,?,?,?,?,?,?,?)",
                (
                    f"pi_history_{i}",
                    self.scope,
                    f"history-{i}",
                    a["cwd"],
                    "dormant",
                    a["session_file"],
                    a["launch"],
                    a["created"] + i + 1,
                    a["updated"],
                ),
            )
        source = self.source
        bind(self.rt.store, self.scope, source)
        host = PiNotifications(self.rt.store, self.rt.workers.get, self.rt.changed)
        snapshot = await host.dispatch("pi_watch", {"scope": self.scope}, source)
        self.assertEqual([a["id"] for a in snapshot["agents"]], [started["agent_id"]])
        self.assertGreater(snapshot["agents"][0]["started"], 0)
        tool_uses = snapshot["agents"][0]["tool_uses"]
        active_tools = snapshot["agents"][0]["active_tools"]
        waiting = asyncio.create_task(
            host.dispatch("pi_watch", {"scope": self.scope, "after": snapshot["cursor"]}, source)
        )
        await asyncio.sleep(0)
        self.rt.on_event(w, {"type": "tool_execution_start", "toolCallId": "watch-probe", "toolName": "grep"})
        snapshot = await asyncio.wait_for(waiting, 1)
        self.assertEqual(snapshot["agents"][0]["active_tools"], active_tools + ["grep"])
        self.assertEqual(snapshot["agents"][0]["tool_uses"], tool_uses + 1)
        waiting = asyncio.create_task(
            host.dispatch("pi_watch", {"scope": self.scope, "after": snapshot["cursor"]}, source)
        )
        await asyncio.sleep(0)
        self.rt.on_event(w, {"type": "tool_execution_end", "toolCallId": "watch-probe", "toolName": "grep"})
        self.assertEqual((await asyncio.wait_for(waiting, 1))["agents"][0]["active_tools"], active_tools)

    async def test_capacity_evicts_the_least_recently_active_idle_agent(self):
        self.rt.config["max_resident_agents"] = 2
        first = await self.spawn("simple")
        await self.wait(first["run_id"])
        second = await self.spawn("simple")
        await self.wait(second["run_id"])
        self.rt.workers[first["agent_id"]].last_activity -= 10
        third = await self.spawn("simple")
        self.assertFalse((await self.wait(third["run_id"]))["timed_out"])
        parked = self.rt.store.agent(self.scope, first["agent_id"])
        self.assertEqual((parked["state"], parked["cleanup"]), ("dormant", "verified"))
        self.assertEqual(self.rt.store.agent(self.scope, second["agent_id"])["state"], "idle")
        event = json.loads(self.events(first["agent_id"], "evicted")[0]["payload"])
        self.assertEqual((event["reason"], event["cleanup"]), ("capacity", "verified"))
        self.assertEqual(len([w for w in self.rt.workers.values() if not w.closed]), 2)

    async def test_capacity_never_evicts_a_pending_question(self):
        self.rt.config["max_resident_agents"] = 2
        asking = await self.spawn("UI_CONFIRM")
        self.assertEqual((await self.wait(asking["run_id"]))["runs"][0]["state"], "needs_input")
        idle = await self.spawn("simple")
        await self.wait(idle["run_id"])
        self.rt.workers[asking["agent_id"]].last_activity -= 10
        third = await self.spawn("simple")
        await self.wait(third["run_id"])
        self.assertEqual(self.rt.store.agent(self.scope, asking["agent_id"])["state"], "needs_input")
        self.assertEqual(self.rt.store.agent(self.scope, idle["agent_id"])["state"], "dormant")
        self.assertEqual(len(self.events(asking["agent_id"], "evicted")), 0)

    async def test_capacity_without_a_parkable_candidate_still_refuses(self):
        self.rt.config["max_resident_agents"] = 1
        asking = await self.spawn("UI_CONFIRM")
        self.assertEqual((await self.wait(asking["run_id"]))["runs"][0]["state"], "needs_input")
        with self.assertRaises(AgentError) as cm:
            await self.spawn("simple")
        self.assertEqual(cm.exception.code, "capacity_exceeded")
        await self.mutation("answer", asking["agent_id"], ui_request_id="ui-1", answer=False)
        self.assertFalse((await self.wait(asking["run_id"]))["timed_out"])

    async def test_eviction_with_unverified_cleanup_orphans_and_tries_the_next(self):
        self.rt.config["max_resident_agents"] = 2
        first = await self.spawn("simple")
        await self.wait(first["run_id"])
        second = await self.spawn("simple")
        await self.wait(second["run_id"])
        self.rt.workers[first["agent_id"]].last_activity -= 10
        original = worker.terminate

        async def unknown(directory, current):
            if current.agent["id"] == first["agent_id"]:
                return "unknown"  # No signal was authorized; the old worker is still resident.
            return await original(directory, current)

        with m.patch("metis_subagent.runtime.terminate", unknown):
            third = await self.spawn("simple")
        self.assertEqual((await self.wait(third["run_id"]))["runs"][0]["state"], "completed")
        event = json.loads(self.events(first["agent_id"], "evicted")[0]["payload"])
        self.assertEqual((event["reason"], event["cleanup"]), ("capacity", "unknown"))
        quarantined = self.rt.store.agent(self.scope, first["agent_id"])
        self.assertEqual((quarantined["state"], quarantined["cleanup"]), ("orphaned", "unknown"))
        parked = self.rt.store.agent(self.scope, second["agent_id"])
        self.assertEqual((parked["state"], parked["cleanup"]), ("dormant", "verified"))
        self.assertEqual(len([w for w in self.rt.workers.values() if not w.closed]), 2)

    async def test_reader_failure_after_interrupt_keeps_the_terminal_state(self):
        spawned = await self.spawn("delay=120|running")
        w = self.rt.workers[spawned["agent_id"]]
        await self.mutation("interrupt", spawned["agent_id"])
        before = self.rt.store.agent(self.scope, spawned["agent_id"])
        await self.rt.fail_worker(w, "late reader failure")
        self.assertEqual(self.rt.store.agent(self.scope, spawned["agent_id"]), before)
        self.assertEqual(self.rt.store.run(self.scope, spawned["run_id"])["state"], "interrupted")

    async def test_current_reader_failure_still_stops_its_worker(self):
        spawned = await self.spawn("delay=120|running")
        w = self.rt.workers[spawned["agent_id"]]
        await self.rt.fail_worker(w, "reader failed")
        self.assertEqual(self.rt.store.run(self.scope, spawned["run_id"])["state"], "failed")
        self.assertEqual(self.rt.store.agent(self.scope, spawned["agent_id"])["state"], "crashed")
        self.assertFalse(group_members(w.proc.pid))

    async def test_duplicate_settled_does_not_start_the_follow_up_twice(self):
        s = await self.spawn("dupsettled=1|work")
        q = await self.mutation("send", s["agent_id"], mode="follow_up", message="next")
        self.assertFalse((await self.wait(s["run_id"]))["timed_out"])
        self.assertFalse((await self.wait(q["run_id"]))["timed_out"])
        runs = self.rt.store.all("SELECT id FROM runs WHERE agent_id=?", (s["agent_id"],))
        self.assertEqual(len(runs), 2)
        terminal = [json.loads(e["payload"]) for e in self.events(s["agent_id"], "run_terminal")]
        self.assertEqual([e["state"] for e in terminal], ["completed", "completed"])

    async def test_spawn_wait_result_is_repeatable(self):
        s = await self.spawn()
        terminal = await self.wait(s["run_id"])
        self.assertFalse(terminal["timed_out"])
        self.assertEqual(terminal["runs"][0]["state"], "completed")
        r = await self.result(s["run_id"])
        self.assertEqual(r["text"], "Completed: simple")
        self.assertEqual((await self.result(s["run_id"]))["result_sha256"], r["result_sha256"])

    async def test_spawn_idempotency(self):
        p = {"scope": self.scope, "request_id": "same", "cwd": str(self.workspace), "task": "simple", "access": "read"}
        a = await self.rt.dispatch("spawn", p)
        b = await self.rt.dispatch("spawn", p)
        self.assertEqual(a["agent_id"], b["agent_id"])
        self.assertTrue(b["replayed"])
        self.assertEqual(len(self.rt.workers), 1)
        with self.assertRaises(AgentError) as cm:
            await self.rt.dispatch("spawn", {**p, "task": "different"})
        self.assertEqual(cm.exception.code, "idempotency_conflict")

    async def test_concurrent_duplicate_spawns(self):
        p = {
            "scope": self.scope,
            "request_id": "concurrent",
            "cwd": str(self.workspace),
            "task": "simple",
            "access": "read",
        }
        a, b = await asyncio.gather(self.rt.dispatch("spawn", p), self.rt.dispatch("spawn", p))
        self.assertEqual(a["agent_id"], b["agent_id"])

    async def steer_during_turn(self, task):
        gate = self.root / "release-steered-turn"
        s = await self.spawn(f"gate={gate}|{task}")
        try:
            r = await self.mutation("send", s["agent_id"], mode="steer", message="Only inspect")
        finally:
            gate.touch()
        terminal = await self.wait(s["run_id"])
        self.assertFalse(terminal["timed_out"])
        self.assertEqual(terminal["runs"][0]["state"], "completed")
        return self.rt.store.one("SELECT state FROM receipts WHERE id=?", (r["receipt_id"],))["state"]

    async def test_steering_consumed_receipt(self):
        self.assertEqual(await self.steer_during_turn("work"), "consumed")

    async def test_unconsumed_steering_is_not_success(self):
        self.assertEqual(await self.steer_during_turn("NO_CONSUME"), "not_consumed")

    async def test_followup_is_separate_durable_run(self):
        s = await self.spawn("delay=0.2|first")
        f = await self.mutation("send", s["agent_id"], mode="follow_up", message="second")
        self.assertEqual(f["state"], "queued")
        self.assertNotEqual(f["run_id"], s["run_id"])
        await self.wait(f["run_id"])
        self.assertEqual((await self.result(s["run_id"]))["text"], "Completed: first")
        self.assertEqual((await self.result(f["run_id"]))["text"], "Completed: second")

    async def test_send_busy_rejected(self):
        s = await self.spawn("delay=0.5|work")
        with self.assertRaises(AgentError) as cm:
            await self.mutation("send", s["agent_id"], mode="send", message="bad")
        self.assertEqual(cm.exception.code, "agent_busy")

    async def test_idle_steer_does_not_spawn(self):
        s = await self.spawn()
        await self.wait(s["run_id"])
        with self.assertRaises(AgentError) as cm:
            await self.mutation("send", s["agent_id"], mode="steer", message="bad")
        self.assertEqual(cm.exception.code, "agent_idle")
        self.assertEqual(len(self.rt.workers), 1)

    async def test_interrupt_cancels_followups_and_verifies_process_exit(self):
        s = await self.spawn("delay=2|work")
        f = await self.mutation("send", s["agent_id"], mode="follow_up", message="queued")
        done = await self.mutation("interrupt", s["agent_id"])
        self.assertFalse(done["process_retained"])
        self.assertEqual(done["cleanup"], "verified")
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "interrupted")
        self.assertEqual(self.rt.store.run(self.scope, f["run_id"])["state"], "cancelled")
        row = self.rt.store.agent(self.scope, s["agent_id"])
        self.assertEqual((row["state"], row["cleanup"]), ("dormant", "verified"))
        g = await self.mutation("respawn", s["agent_id"], message="new approach")
        await self.wait(g["run_id"])
        self.assertIn("new approach", (await self.result(g["run_id"]))["text"])

    async def test_interrupt_then_send(self):
        s = await self.spawn("delay=2|old")
        f = await self.mutation("send", s["agent_id"], message="replacement", interrupt=True)
        await self.wait(f["run_id"])
        self.assertEqual((await self.result(s["run_id"]))["run"]["state"], "interrupted")
        self.assertEqual((await self.result(f["run_id"]))["text"], "Completed: replacement")

    async def test_wait_timeout_never_cancels(self):
        s = await self.spawn("delay=2|work")
        start = asyncio.get_running_loop().time()
        result = await self.rt.dispatch("wait", {"scope": self.scope, "run_ids": [s["run_id"]], "timeout_seconds": 1})
        self.assertGreaterEqual(asyncio.get_running_loop().time() - start, 0.9)
        self.assertTrue(result["timed_out"])
        self.assertEqual(result["runs"][0]["state"], "running")
        await self.wait(s["run_id"])

    async def test_cancel_wait_never_cancels(self):
        release = self.root / "finish-after-wait-cancel"
        run_id = (await self.spawn(f"gate={release}|work"))["run_id"]
        with m.patch.object(self.rt.changed, "wait", wraps=self.rt.changed.wait) as waiting:
            task = asyncio.create_task(self.wait(run_id))
            try:
                await self.until(lambda: waiting.await_count or task.done())
                self.assertFalse(task.done(), "wait returned before cancellation")
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
        self.assertTrue(task.cancelled())
        self.assertEqual(self.rt.store.run(self.scope, run_id)["state"], "running")

        release.touch()
        self.assertEqual((await self.wait(run_id))["reason"], "completed")

    async def test_wait_any_all(self):
        a = await self.spawn("delay=0.05|A")
        b = await self.spawn("delay=0.4|B")
        ids = [a["run_id"], b["run_id"]]
        first = await self.rt.dispatch(
            "wait", {"scope": self.scope, "run_ids": ids, "mode": "any", "timeout_seconds": 3}
        )
        self.assertTrue(any(r["state"] == "completed" for r in first["runs"]))
        last = await self.rt.dispatch(
            "wait", {"scope": self.scope, "run_ids": ids, "mode": "all", "timeout_seconds": 3}
        )
        self.assertTrue(all(r["state"] == "completed" for r in last["runs"]))

    async def test_foreign_scope_is_rejected(self):
        s = await self.spawn()
        other = (await self.rt.dispatch("scope_open", {"cwd": str(self.workspace)}))["scope"]
        with self.assertRaises(AgentError):
            await self.rt.dispatch("inspect", {"scope": other, "agent_id": s["agent_id"]})

    async def test_scope_cwd_validation(self):
        with self.assertRaises(AgentError):
            await self.rt.dispatch("scope_open", {"scope": self.scope, "cwd": str(self.root)})
        with self.assertRaises(AgentError) as cm:
            self.rt.store.scope("scope_missing")
        self.assertEqual(cm.exception.code, "scope_not_found")
        self.assertIn(str(self.home), cm.exception.message)
        self.assertIn("reload", cm.exception.message)

    async def test_spawn_outside_scope_uses_explicit_cwd(self):
        other = self.root / "other-workspace"
        other.mkdir()
        spawned = await self.spawn(cwd=str(other))
        self.assertEqual(spawned["cwd"], str(other))

    async def test_writer_conflict(self):
        await self.spawn("delay=2|writer", access="write")
        with self.assertRaises(AgentError) as cm:
            await self.spawn("writer2", access="write")
        self.assertEqual(cm.exception.code, "writer_conflict")

    async def test_internal_projection_does_not_consume_delivery(self):
        s = await self.spawn()
        await self.wait(s["run_id"])
        await self.result(s["run_id"])
        listing = await self.rt.dispatch("list", {"scope": self.scope})
        self.assertEqual(listing["outstanding"]["total"], 1)

    async def test_result_utf8_pagination_and_hash(self):
        s = await self.spawn("BIG")
        await self.wait(s["run_id"])
        cursor = 0
        chunks = []
        while True:
            r = await self.result(s["run_id"], offset=cursor, max_bytes=4096)
            chunks.append(r["text"])
            self.assertGreater(r["next_offset"], cursor)
            cursor = r["next_offset"]
            if not r["has_more"]:
                break
        body = "".join(chunks)
        self.assertEqual(hashlib.sha256(body.encode()).hexdigest(), r["result_sha256"])
        self.assertIn("\u2028", body)

    async def test_wait_result_budget_and_pagination_preserve_exact_hash(self):
        agents = []
        for _ in range(6):
            agent = await self.spawn("BIG")
            agents.append(agent)
            await self.wait(agent["run_id"])
            await self.mutation("close", agent["agent_id"])
        page = await self.rt.dispatch(
            "wait", {"scope": self.scope, "run_ids": [a["run_id"] for a in agents], "mode": "all", "timeout_seconds": 0}
        )
        self.assertLessEqual(sum(len(r["result"].get("text", "").encode()) for r in page["runs"]), 8192)
        for run in page["runs"]:
            preview = run["result"]
            text = preview.get("text", "")
            more = preview["has_more"]
            offset = preview["next_offset"]
            while more:
                continuation = await self.result(run["id"], offset=offset)
                text += continuation["text"]
                more = continuation["has_more"]
                offset = continuation["next_offset"]
            self.assertEqual(hashlib.sha256(text.encode()).hexdigest(), preview["result_sha256"])

    async def test_wait_and_outstanding_use_bounded_scoped_reads(self):
        store = self.rt.store
        reader = views.ReadViews(
            store, lambda aid: None, asyncio.Condition(), 60,
            lambda sid, compact=False: {"enabled": False},
        )
        store.execute(
            """INSERT INTO agents(id,scope,name,cwd,state,session_file,launch,created,updated)
                         VALUES(?,?,?,?,?,?,?,?,?)""",
            ("read-agent", self.scope, "query-agent", str(self.workspace), "idle", "session", "{}", 0, 0),
        )
        ids = [f"read-run-{i}" for i in range(20)]
        for i, rid in enumerate(ids):
            store.execute(
                "INSERT INTO runs(id,agent_id,scope,state,task,created) VALUES(?,?,?,?,?,?)",
                (rid, "read-agent", self.scope, "running", "query", i),
            )
            store.finish(rid, "completed", f"answer {i}")
        selects = []
        store.db.set_trace_callback(
            lambda sql: selects.append(sql) if sql.lstrip().upper().startswith("SELECT") else None
        )
        try:
            listing = reader.outstanding(self.scope)
            list_reads = len(selects)
            selects.clear()
            waited = await reader.wait(
                {"scope": self.scope, "run_ids": list(reversed(ids)), "mode": "all", "timeout_seconds": 0}
            )
            wait_reads = len(selects)
        finally:
            store.db.set_trace_callback(None)
        self.assertLessEqual(list_reads, 5)
        self.assertLessEqual(wait_reads, 6)
        self.assertEqual([r["id"] for r in waited["runs"]], list(reversed(ids)))
        self.assertEqual({r["name"] for r in listing["runs"]}, {"query-agent"})
        self.assertFalse(waited["timed_out"])


    async def test_bounded_inspection_and_stable_cursor(self):
        s = await self.spawn("BIG")
        await self.wait(s["run_id"])
        seen = []
        cursor = 0
        for _ in range(50):
            r = await self.rt.dispatch(
                "inspect",
                {
                    "scope": self.scope,
                    "agent_id": s["agent_id"],
                    "after": cursor,
                    "limit": 2,
                    "max_bytes": 4096,
                    "detail": "full",
                },
            )
            self.assertLessEqual(len(dumps(r).encode()), 4096)
            seen += [e["seq"] for e in r["events"]]
            cursor = r["next_cursor"]
            if not r["has_more"]:
                break
        self.assertEqual(len(seen), len(set(seen)))
        self.assertGreater(len(seen), 2)

    async def test_close_respawn_keeps_identity_and_session(self):
        s = await self.spawn()
        await self.wait(s["run_id"])
        a = self.rt.store.agent(self.scope, s["agent_id"])
        session = a["session_file"]
        await self.mutation("close", s["agent_id"])
        revived = await self.mutation("respawn", s["agent_id"], message="continued")
        self.assertEqual(revived["generation"], 2)
        self.assertEqual(self.rt.store.agent(self.scope, s["agent_id"])["session_file"], session)
        await self.wait(revived["run_id"])
        self.assertIn("continued", (await self.result(revived["run_id"]))["text"])

    async def test_closed_workers_are_collected_without_losing_results_or_replay(self):
        refs = []
        completed = []
        for i in range(8):
            params = {
                "scope": self.scope,
                "request_id": self.key(),
                "cwd": str(self.workspace),
                "task": "BIG",
                "access": "read",
            }
            run = await self.rt.dispatch("spawn", params)
            refs.append(weakref.ref(self.rt.workers[run["agent_id"]]))
            await self.wait(run["run_id"])
            result = await self.result(run["run_id"])
            self.assertEqual((await self.mutation("close", run["agent_id"]))["cleanup"], "verified")
            completed.append((params, run, result["result_sha256"]))
        await self.until(lambda: not self.rt.workers, timeout=2)
        gc.collect()
        self.assertTrue(all(ref() is None for ref in refs))
        self.assertEqual(len(self.rt.agent_locks), 0)
        self.assertEqual(len(self.rt.request_locks), 0)
        for params, run, sha in completed:
            self.assertEqual((await self.result(run["run_id"]))["result_sha256"], sha)
            replay = await self.rt.dispatch("spawn", params)
            self.assertTrue(replay["replayed"])
            self.assertEqual(replay["agent_id"], run["agent_id"])
        revived = await self.mutation("respawn", completed[0][1]["agent_id"], message="after retirement")
        await self.wait(revived["run_id"])
        self.assertEqual((await self.result(revived["run_id"]))["text"], "Completed: after retirement")

    async def test_old_exit_cleanup_cannot_retire_a_replacement_worker(self):
        run = await self.spawn()
        await self.wait(run["run_id"])
        old = self.rt.workers[run["agent_id"]]
        reached = asyncio.Event()
        release = asyncio.Event()
        original = self.rt.worker_exited

        async def delayed(w, code):
            if w is old:
                reached.set()
                await release.wait()
            await original(w, code)

        old.on_exit = delayed
        try:
            await self.mutation("close", run["agent_id"])
            await asyncio.wait_for(reached.wait(), 3)
            revived = await self.mutation("respawn", run["agent_id"], message="delay=0.3|replacement")
            new = self.rt.workers[run["agent_id"]]
            exit_task = old.tasks[2]
            release.set()
            await asyncio.wait_for(exit_task, 3)
            await self.wait(revived["run_id"])
            self.assertIs(self.rt.workers[run["agent_id"]], new)
            self.assertEqual((await self.result(revived["run_id"]))["text"], "Completed: replacement")
        finally:
            release.set()

    async def test_lock_waiters_keep_one_identity_and_idle_locks_are_reclaimed(self):
        for locks in (self.rt.agent_locks, self.rt.request_locks):
            entered = asyncio.Event()
            release = asyncio.Event()
            waiting = asyncio.Event()
            second = asyncio.Event()
            release_second = asyncio.Event()
            order = []

            async def first():
                async with locks["shared"]:
                    entered.set()
                    await release.wait()

            async def cancelled():
                waiting.set()
                async with locks["shared"]:
                    self.fail("Cancelled waiter entered")

            async def next_owner():
                async with locks["shared"]:
                    order.append("second")
                    second.set()
                    await release_second.wait()

            async def last():
                async with locks["shared"]:
                    order.append("last")

            a = asyncio.create_task(first())
            await entered.wait()
            b = asyncio.create_task(cancelled())
            await waiting.wait()
            c = asyncio.create_task(next_owner())
            await asyncio.sleep(0)
            b.cancel()
            await asyncio.gather(b, return_exceptions=True)
            gc.collect()
            release.set()
            await second.wait()
            d = asyncio.create_task(last())
            await asyncio.sleep(0)
            self.assertEqual(order, ["second"])
            release_second.set()
            await asyncio.gather(a, c, d)
            # A retained cancelled Task owns its exception traceback (and lock).
            # The daemon releases finished tasks; mirror that ownership here.
            del a, b, c, d
            gc.collect()
            self.assertEqual(order, ["second", "last"])
            self.assertEqual(len(locks), 0)

    async def test_rpc_timeout_includes_waiting_for_the_write_lock(self):
        run = await self.spawn()
        await self.wait(run["run_id"])
        w = self.rt.workers[run["agent_id"]]
        async with w.write_lock:
            with self.assertRaises(AgentError) as caught:
                await asyncio.wait_for(w.rpc("get_state", timeout=0.1), 1)
            self.assertEqual(caught.exception.code, "rpc_timeout")
            self.assertEqual(w.pending, {})
        self.assertFalse((await w.rpc("get_state"))["isStreaming"])

    @unittest.skipIf(sys.platform == 'win32', 'needs SIGSTOP/SIGCONT on a process group')
    async def test_repeated_write_timeouts_do_not_accumulate_buffered_commands(self):
        run = await self.spawn("delay=30|blocked")
        w = self.rt.workers[run["agent_id"]]
        transport = w.proc.stdin.transport
        high = transport.get_write_buffer_limits()[1]
        os.killpg(w.proc.pid, signal.SIGSTOP)

        async def timed_out_write():
            with self.assertRaises(AgentError) as caught:
                await w.rpc("steer", timeout=0.1, message="x" * 60000)
            self.assertEqual(caught.exception.code, "rpc_timeout")
            self.assertEqual(w.pending, {})

        try:
            for _ in range(6):
                await timed_out_write()
                if transport.get_write_buffer_size() > high:
                    break
            size = transport.get_write_buffer_size()
            self.assertGreater(size, high)
            for _ in range(4):
                await timed_out_write()
                self.assertEqual(transport.get_write_buffer_size(), size)
        finally:
            try:
                await self.mutation("close", run["agent_id"])
            finally:
                try:
                    os.killpg(w.proc.pid, signal.SIGCONT)
                except ProcessLookupError:
                    pass


    async def test_send_auto_wakes_a_dormant_agent(self):
        s = await self.spawn("simple")
        await self.wait(s["run_id"])
        stopped = await self.mutation("interrupt", s["agent_id"])
        self.assertEqual(stopped["cleanup"], "verified")
        sent = await self.mutation("send", s["agent_id"], mode="send", message="after park")
        await self.wait(sent["run_id"])
        self.assertEqual((await self.result(sent["run_id"]))["text"], "Completed: after park")
        self.assertEqual(self.rt.store.agent(self.scope, s["agent_id"])["generation"], 2)
        self.assertEqual(len(self.events(s["agent_id"], "auto_wake")), 1)

    async def test_send_auto_wakes_a_closed_agent(self):
        s = await self.spawn("simple")
        await self.wait(s["run_id"])
        await self.mutation("close", s["agent_id"])
        sent = await self.mutation("send", s["agent_id"], mode="send", message="after close")
        await self.wait(sent["run_id"])
        self.assertIn("after close", (await self.result(sent["run_id"]))["text"])

    async def test_send_waits_for_verified_cleanup_before_waking_the_session(self):
        s = await self.spawn("simple")
        await self.wait(s["run_id"])
        aid = s["agent_id"]
        owner_path = self.home / "agents" / aid / "owner.json"
        original = worker.terminate
        proof = None

        async def missing_receipt(directory, current):
            nonlocal proof
            self.assertEqual(await original(directory, current), "verified")
            proof = json.loads(owner_path.read_text())
            owner_path.write_text("{unreadable receipt")
            return "unknown"

        with m.patch("metis_subagent.runtime.terminate", missing_receipt):
            stopped = await self.mutation("interrupt", aid)
        self.assertEqual(stopped["cleanup"], "unknown")
        await self.until(lambda: aid not in self.rt.workers)
        with self.assertRaises(AgentError) as cm:
            await self.mutation("send", aid, mode="send", message="must not boot")
        self.assertEqual(cm.exception.code, "worker_unavailable")
        self.assertEqual(self.rt.store.agent(self.scope, aid)["generation"], 1)
        owner_path.write_text(json.dumps(proof))
        resumed = await self.mutation("send", aid, mode="send", message="after cleanup")
        await self.wait(resumed["run_id"])
        self.assertEqual((await self.result(resumed["run_id"]))["text"], "Completed: after cleanup")

    async def test_steer_still_requires_a_live_worker_and_never_wakes(self):
        s = await self.spawn("simple")
        await self.wait(s["run_id"])
        await self.mutation("interrupt", s["agent_id"])
        with self.assertRaises(AgentError) as cm:
            await self.mutation("send", s["agent_id"], mode="steer", message="too late")
        self.assertEqual(cm.exception.code, "worker_unavailable")
        self.assertIn("subagents_followup_task", cm.exception.message)

    async def test_prompt_handled_without_a_run_is_reported_as_a_failed_run(self):
        # A handled input still gets a failed managed completion; the next task
        # can run without an empty success or a missing completion boundary.
        self.command.append("--handle-prompt")
        s = await self.spawn("PI_MOCK_OUTCOME first")
        await self.wait(s["run_id"])
        q = await self.mutation("send", s["agent_id"], mode="follow_up", message="second")
        await self.wait(q["run_id"])
        first = self.rt.store.run(self.scope, s["run_id"])
        second = self.rt.store.run(self.scope, q["run_id"])
        self.assertEqual(
            first["state"],
            "failed",
            "a handled prompt was recorded as a completed task: "
            + json.dumps({k: first[k] for k in ("state", "error")}),
        )
        self.assertIn("handled", first["error"] or "")
        self.assertEqual(second["state"], "completed")
        self.assertIn("second", (await self.result(q["run_id"]))["text"])
        # Only the handled run is a failure: the run queued behind it still runs.
        self.assertEqual(
            len(
                [
                    e
                    for e in self.rt.store.all("SELECT type FROM events WHERE agent_id=?", (s["agent_id"],))
                    if e["type"] == "run_terminal"
                ]
            ),
            2,
        )

    async def test_unacknowledged_prompt_is_stopped_without_replay(self):
        # A lost/delayed acceptance reply leaves execution uncertain. Stop the
        # owned process; neither resend the mutation nor trust a reported idle.
        self.command.append("--hold-prompt-ms=60000")
        self.rt.config["rpc_timeout_seconds"] = 1
        with self.assertRaises(AgentError) as caught:
            await self.rt.dispatch(
                "spawn",
                {
                    "scope": self.scope,
                    "request_id": self.key(),
                    "cwd": str(self.workspace),
                    "task": "work",
                    "access": "read",
                },
            )
        self.assertEqual(caught.exception.code, "rpc_timeout")
        aid = caught.exception.details["agent_id"]
        rid = caught.exception.details["run_id"]
        r = await self.mutation("interrupt", aid)
        self.assertFalse(
            r["process_retained"], "the daemon treated an idle reading as proof that the accepted prompt had stopped"
        )
        self.assertEqual(r["cleanup"], "verified")
        row = self.rt.store.agent(self.scope, aid)
        self.assertEqual((row["state"], row["cleanup"]), ("dormant", "verified"))
        self.assertEqual(self.rt.store.run(self.scope, rid)["state"], "interrupted")
        self.assertEqual(
            [e["type"] for e in self.rt.store.all("SELECT type FROM events WHERE agent_id=?", (aid,))].count(
                "run_terminal"
            ),
            1,
        )

    async def test_respawn_live_noop_returns_current_state(self):
        # Codex-style resume: an alive worker is left alone and its effective
        # state is returned; only a new message (which would replace a live
        # writer) is still refused.
        s = await self.spawn()
        await self.wait(s["run_id"])
        before = self.rt.store.agent(self.scope, s["agent_id"])
        noop = await self.mutation("respawn", s["agent_id"])
        self.assertTrue(noop["already_running"])
        self.assertEqual(noop["generation"], before["generation"])
        self.assertEqual(noop["state"], "idle")
        self.assertIsNone(noop["run_id"])
        self.assertEqual(len(self.rt.store.all("SELECT id FROM runs WHERE agent_id=?", (s["agent_id"],))), 1)
        with self.assertRaises(AgentError) as cm:
            await self.mutation("respawn", s["agent_id"], message="replace")
        self.assertEqual(cm.exception.code, "worker_alive")

    async def test_crashed_writer_releases_directory_after_guard_cleanup(self):
        crashed = await self.spawn("CRASH", access="write")
        result = await self.wait(crashed["run_id"])
        self.assertEqual(result["runs"][0]["state"], "crashed")
        replacement = await self.spawn(access="write")
        self.assertEqual((await self.wait(replacement["run_id"]))["runs"][0]["state"], "completed")

    async def test_event_retention_survives_short_worker_generations(self):
        s = await self.spawn()
        self.assertFalse((await self.wait(s["run_id"]))["timed_out"])
        self.rt.config["event_max_count_per_agent"] = 100
        agent = self.rt.store.agent(self.scope, s["agent_id"])
        for generation in range(30):
            current = self.rt.make_worker({**agent, "generation": agent["generation"] + generation + 1}, None)
            for event in range(10):
                self.rt.event(current, "synthetic", {"event": event})
        count = self.rt.store.one("SELECT count(*) AS n FROM events WHERE agent_id=?", (s["agent_id"],))["n"]
        self.assertLessEqual(count, 109)

    async def test_close_kills_owned_descendants(self):
        s = await self.spawn("SPAWN_CHILD")
        await asyncio.sleep(0.15)
        pid = self.rt.workers[s["agent_id"]].proc.pid
        self.assertGreaterEqual(len(group_members(pid)), 2)
        r = await self.mutation("close", s["agent_id"])
        self.assertEqual(r["cleanup"], "verified")
        self.assertEqual(group_members(pid), [])

    async def test_exited_guard_reconciles_even_if_descendant_keeps_pipes_open(self):
        for task in ("SPAWN_CHILD", "SPAWN_DETACHED_CHILD"):
            with self.subTest(task=task):
                s = await self.spawn(task)
                aid = s["agent_id"]
                w = self.rt.workers[aid]
                pgid = w.proc.pid
                queued = await self.mutation("send", aid, mode="follow_up", message="MUST_NOT_RUN")
                events = await self.until(lambda: self.events(aid, "tool_execution_start"))
                child = json.loads(events[0]["payload"])["args"]["pid"]
                owner = json.loads((self.home / "agents" / aid / "owner.json").read_text())
                # On Windows os.kill with SIGTERM uses TerminateProcess, which reports errors directly.
                os.kill(owner["pi_pid"], signal.SIGTERM if sys.platform == "win32" else signal.SIGKILL)
                # Guard exit and the daemon's final pipe drain are separate phases.
                await self.until(lambda: w.proc.returncode is not None)
                await self.until(lambda: aid not in self.rt.workers)
                self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "crashed")
                self.assertEqual(self.rt.store.run(self.scope, queued["run_id"])["state"], "cancelled")
                self.assertEqual(self.rt.store.agent(self.scope, aid)["cleanup"], "verified")
                self.assertIsNone(process_identity(child))
                self.assertEqual(group_members(pgid), [])
                self.assertTrue(w.closed)
                self.assertTrue(all(t.done() for t in w.tasks))

    @unittest.skipIf(sys.platform == 'win32', 'needs SIGKILL and /proc identity checks')
    async def test_killed_guard_cannot_claim_verified_cleanup(self):
        s = await self.spawn("SPAWN_DETACHED_CHILD", access="write")
        aid = s["agent_id"]
        w = self.rt.workers[aid]
        events = await self.until(lambda: self.events(aid, "tool_execution_start"))
        child = json.loads(events[0]["payload"])["args"]["pid"]
        owner_path = self.home / "agents" / aid / "owner.json"
        owner = json.loads(owner_path.read_text())
        identities = {pid: process_identity(pid) for pid in (owner["pi_pid"], child)}
        try:
            with self.assertRaises(AgentError) as alive:
                await self.mutation("close", aid, confirm_cleanup=owner["generation"])
            self.assertEqual(alive.exception.code, "ownership_unknown")
            os.kill(w.proc.pid, signal.SIGKILL)
            await self.until(lambda: self.rt.store.run(self.scope, s["run_id"])["state"] == "crashed", timeout=4)
            self.assertEqual(self.rt.store.agent(self.scope, aid)["cleanup"], "unknown")
            self.assertIsNotNone(process_identity(child))
            with self.assertRaises(AgentError) as competing:
                await self.spawn(access="write")
            self.assertEqual(competing.exception.code, "writer_conflict")
            with self.assertRaises(AgentError) as blocked:
                await self.mutation("respawn", aid)
            self.assertEqual(blocked.exception.code, "orphaned_worker")

            # Losing the receipt is not cleanup evidence, even after the old
            # process group is empty: the detached child is still alive.
            guard = owner["guard_pid"]
            if identities[owner["pi_pid"]] and process_identity(owner["pi_pid"]) == identities[owner["pi_pid"]]:
                os.kill(owner["pi_pid"], signal.SIGKILL)
            await self.until(lambda: group_members(guard) == [] and aid not in self.rt.workers)
            self.assertIsNotNone(process_identity(child))
            owner_path.unlink()
            try:
                with self.assertRaises(AgentError) as missing:
                    await self.spawn(access="write")
                self.assertEqual(missing.exception.code, "writer_conflict")
            finally:
                owner_path.write_text(json.dumps(owner))
        finally:
            for pid, identity in identities.items():
                if identity and process_identity(pid) == identity:
                    os.kill(pid, signal.SIGKILL)
            await self.until(lambda: all(process_identity(pid) is None for pid in identities))
        with self.assertRaises(AgentError) as stale:
            await self.mutation("close", aid, confirm_cleanup=owner["generation"] + 1)
        self.assertEqual(stale.exception.code, "ownership_unknown")
        closed = await self.mutation("close", aid, confirm_cleanup=owner["generation"])
        self.assertEqual((closed["state"], closed["cleanup"]), ("closed", "verified"))
        confirmed = json.loads((self.home / "agents" / aid / "owner.json").read_text())
        self.assertEqual(confirmed["cleanup_confirmation"]["by"], "operator")
        revived = await self.mutation("respawn", aid)
        self.assertEqual(revived["generation"], owner["generation"] + 1)

    @unittest.skipIf(sys.platform == "win32", "Linux boot identity")
    async def test_previous_boot_writer_can_be_replaced_and_resumed(self):
        first = await self.spawn(access="write")
        aid = first["agent_id"]
        await self.wait(first["run_id"])
        await self.mutation("close", aid)
        directory = self.home / "agents" / aid
        owner_path = directory / "owner.json"
        owner = json.loads(owner_path.read_text())
        previous_boot = "a5dcbea1-a225-4f2d-b3cf-a6a086a2e177"
        for name in ("guard_identity", "pi_identity"):
            owner[name] = previous_boot + ":" + owner[name].split(":")[1]
        owner["descendants_cleanup"] = "pending"
        owner_path.write_text(json.dumps(owner))
        self.rt.store.agent_update(aid, state="orphaned", cleanup="unknown")

        replacement = await self.spawn(access="write")
        self.assertEqual((await self.wait(replacement["run_id"]))["runs"][0]["state"], "completed")
        await self.mutation("close", replacement["agent_id"])
        resumed = await self.mutation("followup", aid, message="after reboot")
        self.assertEqual((await self.wait(resumed["run_id"]))["runs"][0]["state"], "completed")
        self.assertEqual((await self.result(resumed["run_id"]))["text"], "Completed: after reboot")
        self.assertEqual(self.rt.store.agent(self.scope, aid)["generation"], 2)

    async def test_needs_input_and_explicit_answer(self):
        s = await self.spawn("UI_CONFIRM")
        r = await self.wait(s["run_id"])
        self.assertEqual(r["runs"][0]["state"], "needs_input")
        with self.assertRaises(AgentError) as missing:
            await self.mutation("answer", s["agent_id"], ui_request_id="expired", answer=False)
        self.assertEqual(missing.exception.code, "input_not_found")
        await self.mutation("answer", s["agent_id"], ui_request_id="ui-1", answer=False)
        await self.wait(s["run_id"])
        self.assertIn("False", (await self.result(s["run_id"]))["text"])
        generation = self.rt.store.agent(self.scope, s["agent_id"])["generation"]
        for parked in (False, True):
            if parked:
                await self.mutation("interrupt", s["agent_id"])
            with self.assertRaises(AgentError) as expired:
                await self.mutation("answer", s["agent_id"], ui_request_id="ui-1", answer=False)
            self.assertEqual(expired.exception.code, "input_not_found")
            self.assertEqual(self.rt.store.agent(self.scope, s["agent_id"])["generation"], generation)

    async def test_select_answers_keep_original_option_identity(self):
        s = await self.spawn("UI_CONFIRM")
        await self.wait(s["run_id"])
        w = self.rt.workers[s["agent_id"]]
        long_option = "a" * 245
        options = [long_option, *[f"option-{i}" for i in range(1, 13)]]
        self.rt.on_event(
            w,
            {
                "type": "extension_ui_request",
                "id": "select-1",
                "method": "select",
                "options": options,
                "title": "Choose",
            },
        )
        self.assertEqual(w.run.ui["select-1"]["options"], options)
        with self.assertRaises(AgentError):
            await self.mutation("answer", s["agent_id"], ui_request_id="select-1", answer=long_option[:170])
        with m.patch.object(w, "raw", new_callable=m.AsyncMock) as send:
            await self.mutation("answer", s["agent_id"], ui_request_id="select-1", answer=options[-1])
            self.assertEqual(send.await_args.args[0]["value"], options[-1])
        self.rt.on_event(
            w,
            {
                "type": "extension_ui_request",
                "id": "select-2",
                "method": "select",
                "options": options,
                "title": "Choose",
            },
        )
        with m.patch.object(w, "raw", new_callable=m.AsyncMock) as send:
            await self.mutation("answer", s["agent_id"], ui_request_id="select-2", answer=long_option)
            self.assertEqual(send.await_args.args[0]["value"], long_option)

    async def test_model_silence_times_out_and_cancels_queued_work(self):
        loop = asyncio.create_task(self.idle_loop())
        try:
            s = await self.spawn("model=silent|delay=5|work", idle_timeout_seconds=1)
            queued = await self.mutation("send", s["agent_id"], mode="follow_up", message="must not execute")
            pid = self.rt.workers[s["agent_id"]].proc.pid
            r = await self.wait(s["run_id"])
            self.assertEqual(r["runs"][0]["state"], "timed_out")
            self.assertIn("No model output or thinking progress", (await self.result(s["run_id"]))["run"]["error"])
            self.assertEqual(self.rt.store.run(self.scope, queued["run_id"])["state"], "cancelled")
            self.assertEqual(group_members(pid), [])
        finally:
            loop.cancel()
            await asyncio.gather(loop, return_exceptions=True)

    async def test_streaming_progress_has_no_total_deadline(self):
        loop = asyncio.create_task(self.idle_loop())
        try:
            for kind in ("text", "thinking", "toolcall"):
                with self.subTest(kind=kind):
                    s = await self.spawn(f"model={kind}|delay=2.2|work", idle_timeout_seconds=1)
                    done = await self.wait(s["run_id"])
                    self.assertEqual(done["runs"][0]["state"], "completed", done)
                    self.assertEqual(self.events(s["agent_id"], "message_update"), [])
                    await self.mutation("close", s["agent_id"])
        finally:
            loop.cancel()
            await asyncio.gather(loop, return_exceptions=True)

    async def test_notifications_do_not_hide_a_stalled_model(self):
        loop = asyncio.create_task(self.idle_loop())
        try:
            s = await self.spawn("model=noise|delay=5|work", idle_timeout_seconds=1)
            self.assertEqual((await self.wait(s["run_id"]))["runs"][0]["state"], "timed_out")
        finally:
            loop.cancel()
            await asyncio.gather(loop, return_exceptions=True)

    async def test_silent_parallel_tools_are_not_model_silence(self):
        loop = asyncio.create_task(self.idle_loop())
        try:
            s = await self.spawn("parallel=1|delay=3|work", idle_timeout_seconds=1)
            done = await self.wait(s["run_id"])
            self.assertEqual(done["runs"][0]["state"], "completed", done)
            self.assertEqual(self.rt.workers[s["agent_id"]].run.active_tools, {})
        finally:
            loop.cancel()
            await asyncio.gather(loop, return_exceptions=True)

    async def test_tool_exit_restarts_silence_budget(self):
        s = await self.spawn("delay=1|after_tool=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        await self.until(lambda: w.run.active_tools)
        w.run.last_progress -= 3600
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        await self.until(lambda: not w.run.active_tools)
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        w.run.last_progress -= 2
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "timed_out")

    async def test_parent_wait_pauses_until_answer_or_ui_close(self):
        for answered in (True, False):
            with self.subTest(answered=answered):
                s = await self.spawn("UI_CONFIRM", idle_timeout_seconds=1)
                self.assertEqual((await self.wait(s["run_id"]))["runs"][0]["state"], "needs_input")
                w = self.rt.workers[s["agent_id"]]
                w.run.last_progress -= 3600
                await self.rt.check_idle()
                self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "needs_input")
                if answered:
                    await self.mutation("answer", s["agent_id"], ui_request_id="ui-1", answer=True)
                    self.assertEqual((await self.wait(s["run_id"]))["runs"][0]["state"], "completed")
                else:
                    self.rt.on_event(w, {"type": "extension_ui_closed", "id": "ui-1"})
                    await self.rt.check_idle()
                    self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
                    w.run.last_progress -= 2
                    await self.rt.check_idle()
                    self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "timed_out")
                await self.mutation("close", s["agent_id"])

    async def test_idle_observation_rechecked_after_control_lock(self):
        s = await self.spawn("model=silent|delay=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        lock = self.rt.agent_locks[s["agent_id"]]
        async with lock:
            w.run.last_progress -= 2
            checking = asyncio.create_task(self.rt.check_idle())
            await asyncio.sleep(0)
            self.rt.on_event(
                w, {"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": "new"}}
            )
        await checking
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")

    async def test_retry_backoff_is_not_silence_and_empty_delta_is_not_progress(self):
        s = await self.spawn("model=silent|delay=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        self.rt.on_event(w, {"type": "auto_retry_start", "delayMs": 5000})
        w.run.last_progress -= 2
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        self.rt.on_event(w, {"type": "auto_retry_end"})
        w.run.last_progress -= 2
        self.rt.on_event(
            w, {"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": ""}}
        )
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "timed_out")

    async def test_long_compaction_is_bounded_owned_work_not_model_silence(self):
        # A normal long summary call emits no ordinary text/thinking delta. It must
        # outlive the run's short silence budget without any fabricated progress,
        # and the ordinary budget must apply again from the boundary it ended at.
        s = await self.spawn("model=silent|delay=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        self.rt.on_event(w, {"type": "compaction_start", "reason": "threshold"})
        self.assertEqual(w.run.maintenance, "compaction")
        self.assertEqual(w.run.maintenance_window(), 1800, "the shipped default idle budget is the floor")
        self.assertIsNone(w.run.idle_seconds(), "owned maintenance work is not model silence")
        w.run.last_progress -= 120
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        # Ending the summary restarts the silence budget instead of inheriting the
        # 120 s that belonged to owned work.
        self.rt.on_event(
            w, {"type": "compaction_end", "reason": "threshold", "result": None, "aborted": False, "willRetry": False}
        )
        self.assertIsNone(w.run.maintenance)
        self.assertLess(w.run.idle_seconds(), 1)
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        # A duplicate terminal event with no open window must not refresh the
        # ordinary budget either: it belongs to work that already finished.
        marker = w.run.last_progress
        self.rt.on_event(
            w, {"type": "compaction_end", "reason": "threshold", "result": None, "aborted": False, "willRetry": False}
        )
        self.assertEqual(w.run.last_progress, marker)
        w.run.last_progress -= 2
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "timed_out")

    async def test_summarization_retry_backoff_never_extends_the_watchdog(self):
        # Pi's summarization retry runs inside the same phase: repeated
        # schedule/attempt events must not reset or grow the one window.
        s = await self.spawn("model=silent|delay=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        self.rt.on_event(w, {"type": "compaction_start", "reason": "threshold"})
        deadline = w.run.maintenance_deadline
        for attempt in range(1, 4):
            self.rt.on_event(
                w,
                {
                    "type": "summarization_retry_scheduled",
                    "attempt": attempt,
                    "maxAttempts": 5,
                    "delayMs": 60_000,
                    "errorMessage": "overloaded",
                },
            )
            self.rt.on_event(
                w, {"type": "summarization_retry_attempt_start", "source": "compaction", "reason": "threshold"}
            )
            self.assertEqual(w.run.maintenance_deadline, deadline, "a retry must not postpone the watchdog")
        w.run.last_progress -= 120
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running")
        # A nested retry ends its own phase; the enclosing compaction still owns the
        # run, so the window and the ordinary budget stay closed.
        self.rt.on_event(w, {"type": "summarization_retry_finished"})
        self.assertEqual(w.run.maintenance, "compaction")
        self.assertEqual(w.run.maintenance_deadline, deadline)
        self.assertIsNone(w.run.idle_seconds())
        self.rt.on_event(
            w, {"type": "compaction_end", "reason": "threshold", "result": None, "aborted": False, "willRetry": False}
        )
        self.assertIsNone(w.run.maintenance, "the last phase closes the window")
        self.assertLess(w.run.idle_seconds(), 1)

    async def test_hung_maintenance_is_stopped_by_its_own_watchdog(self):
        # The bounded window, not the run's short silence budget, is the only thing
        # that may stop a maintenance phase that never finishes.
        s = await self.spawn("model=silent|delay=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        pid = w.proc.pid
        self.rt.on_event(w, {"type": "compaction_start", "reason": "threshold"})
        self.assertEqual(w.run.maintenance, "compaction")
        w.run.last_progress -= 3600
        await self.rt.check_idle()
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "running",
                         "a long compaction is not model silence")
        w.run.maintenance_deadline -= 3600
        await self.rt.check_idle()
        run = self.rt.store.run(self.scope, s["run_id"])
        self.assertEqual(run["state"], "timed_out")
        self.assertIn("compaction", run["error"])
        self.assertIn("presumed hung", run["error"])
        self.assertEqual(group_members(pid), [], "the watchdog stops the real worker")
        self.assertIsNone(w.run.maintenance, "the stopped run keeps no maintenance window")

    async def test_cancelled_maintenance_is_not_retried_and_next_run_starts_clean(self):
        s = await self.spawn("model=silent|delay=120|work", idle_timeout_seconds=1)
        w = self.rt.workers[s["agent_id"]]
        pid = w.proc.pid
        self.rt.on_event(w, {"type": "compaction_start", "reason": "overflow"})
        await self.mutation("interrupt", s["agent_id"])
        self.assertEqual(self.rt.store.run(self.scope, s["run_id"])["state"], "interrupted")
        self.assertIsNone(w.run.maintenance, "interruption clears the bound run's window")
        self.assertEqual(group_members(pid), [])
        # The next run owns a fresh projection: no carried window, no carried phase.
        n = await self.mutation("respawn", s["agent_id"], message="next")
        fresh = self.rt.workers[s["agent_id"]]
        self.assertIsNone(fresh.run.maintenance)
        done = await self.wait(n["run_id"])
        self.assertEqual(done["runs"][0]["state"], "completed", done)
        await self.mutation("close", s["agent_id"])


    async def test_failed_worker_registration_only_stops_its_verified_guard(self):
        with m.patch.object(self.rt, "make_worker", side_effect=RuntimeError("registration refused")):
            with self.assertRaisesRegex(RuntimeError, "registration refused"):
                await self.spawn()
        agent = self.rt.store.one("SELECT * FROM agents WHERE scope=?", (self.scope,))
        self.assertEqual(agent["cleanup"], "verified")
        self.assertFalse(group_members(agent["pid"]))
        self.assertNotIn(agent["id"], self.rt.workers)

    async def test_unverified_boot_process_group_is_never_signalled(self):
        with m.patch("metis_subagent.worker.live_identity", return_value=None), m.patch(
            "metis_subagent.worker.ownership", return_value={"status": "unknown"}
        ), m.patch("metis_subagent.worker.group_members", return_value=[123]), m.patch(
            "metis_subagent.worker.stop_group"
        ) as stop:
            self.assertEqual(
                await worker.stop_owned_process(self.home, {"identity": "old"}, m.Mock(pid=123)), ("unknown", False)
            )
            stop.assert_not_called()

    async def test_schema_validation(self):
        with self.assertRaises(AgentError):
            validate_op("spawn", {"scope": self.scope, "task": "x"})
        with self.assertRaises(AgentError):
            validate_op("list", {"scope": self.scope, "limit": True})
        with self.assertRaises(AgentError):
            validate_op("list", {"scope": self.scope, "unexpected": 1})
        self.assertEqual(len({t["name"] for t in TOOLS}), len(TOOLS))

    async def test_respawn_cannot_bypass_new_writer(self):
        a = await self.spawn("first", access="write")
        await self.wait(a["run_id"])
        await self.mutation("close", a["agent_id"])
        b = await self.spawn("delay=1|second", access="write")
        with self.assertRaises(AgentError) as cm:
            await self.mutation("respawn", a["agent_id"])
        self.assertEqual(cm.exception.code, "writer_conflict")

    async def test_relative_scope_cwd_rejected(self):
        with self.assertRaises(AgentError):
            await self.rt.dispatch("scope_open", {"cwd": "."})

    async def test_mid_codepoint_result_offset_rejected(self):
        a = await self.spawn("BIG")
        await self.wait(a["run_id"])
        with self.assertRaises(AgentError) as cm:
            await self.result(a["run_id"], offset=1)
        self.assertEqual(cm.exception.code, "invalid_offset")

    async def test_inspection_strict_small_budget(self):
        a = await self.spawn("BIG")
        await self.wait(a["run_id"])
        r = await self.rt.dispatch(
            "inspect", {"scope": self.scope, "agent_id": a["agent_id"], "max_bytes": 1024, "detail": "full"}
        )
        self.assertLessEqual(len(dumps(r).encode()), 1024)
        # Stored diagnostics can be much larger than the requested event page.
        self.rt.store.execute("UPDATE runs SET usage=? WHERE id=?", (dumps({"large": "x" * 20000}), a["run_id"]))
        r = await self.rt.dispatch(
            "inspect", {"scope": self.scope, "agent_id": a["agent_id"], "max_bytes": 1024, "detail": "full"}
        )
        self.assertLessEqual(len(dumps(r).encode()), 1024)
        self.assertTrue(r["diagnostics_truncated"])
        self.assertEqual(r["run"]["id"], a["run_id"])

    async def test_pending_request_never_blindly_reexecutes(self):
        params = {
            "scope": self.scope,
            "request_id": "uncertain",
            "cwd": str(self.workspace),
            "task": "simple",
            "access": "read",
        }
        self.rt.store.request_begin(self.scope, "uncertain", "spawn", params)
        with self.assertRaises(AgentError) as cm:
            await self.rt.dispatch("spawn", params)
        self.assertEqual(cm.exception.code, "request_uncertain")



def seed_owner_row(owner=None, *, pid=None, identity=None, state="running", cleanup="pending", generation=0):
    """Seed one old worker ledger row and its optional guard owner record."""
    tmp = tempfile.TemporaryDirectory(prefix="restart-owner-")
    home = Path(tmp.name) / "state"
    home.mkdir()
    ws = Path(tmp.name) / "ws"
    ws.mkdir()
    (home / "config.toml").write_text("[inheritance]\nenabled = false\n")
    directory = home / "agents" / "pi_seed"
    (directory / "sessions").mkdir(parents=True)
    (directory / "session.jsonl").write_text("{}\n")
    if owner is not None:
        (directory / "owner.json").write_text(json.dumps(owner))
    store = Store(home)
    store.execute("INSERT INTO scopes(id,cwd,label,created) VALUES(?,?,?,?)", ("s1", str(ws), "t", 1.0))
    store.execute(
        "INSERT INTO agents(id,scope,name,cwd,state,session_file,launch,created,updated,pid,identity,cleanup,generation) "
        "VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (
            "pi_seed",
            "s1",
            "pi_seed",
            str(ws),
            state,
            str(directory / "session.jsonl"),
            json.dumps({"argv": ["x"], "cwd": str(ws), "access": "read"}),
            1.0,
            1.0,
            pid,
            identity,
            cleanup,
            generation,
        ),
    )
    store.close()
    return tmp, home


class RestartOwnershipVerdict(unittest.TestCase):
    """A ledger row whose owner record never landed must not be reported as a
    verified cleanup while a live process may still hold the session."""

    def test_live_pid_without_owner_record_is_orphaned_not_verified(self):
        # A real live child for the identity check; `sleep` does not exist here.
        alive = subprocess.Popen([python_executable(), "-c", "import time; time.sleep(60)"])
        try:
            tmp, home = seed_owner_row(pid=alive.pid, identity=process_identity(alive.pid))
            rt = Runtime(home)
            row = rt.store.one("SELECT * FROM agents WHERE id=?", ("pi_seed",))
            self.assertNotEqual(
                row["cleanup"], "verified", "a live, unverifiable process was reported as a verified cleanup"
            )
            self.assertEqual(row["state"], "orphaned")
            rt.store.close()
        finally:
            alive.kill()
            alive.wait()
            tmp.cleanup()

    def test_dead_pid_without_owner_record_may_be_verified(self):
        tmp, home = seed_owner_row(pid=999999, identity="boot:gone")
        rt = Runtime(home)
        row = rt.store.one("SELECT * FROM agents WHERE id=?", ("pi_seed",))
        self.assertEqual(row["cleanup"], "verified")
        rt.store.close()
        tmp.cleanup()

    def test_unreadable_owner_record_is_never_verified(self):
        tmp, home = seed_owner_row(pid=999999, identity="boot:gone")
        (home / "agents" / "pi_seed" / "owner.json").write_text("{not json")
        rt = Runtime(home)
        row = rt.store.one("SELECT * FROM agents WHERE id=?", ("pi_seed",))
        self.assertEqual(row["cleanup"], "unknown")
        rt.store.close()
        tmp.cleanup()

    def test_never_launched_row_is_verified_not_a_phantom_orphan(self):
        # cleanup='verified' means no child was ever marked pending: there is no
        # owner record to expect, so the row must not stay unresolvable forever.
        tmp,home=seed_owner_row(pid=None,identity=None)
        store=Store(home); store.agent_update('pi_seed',cleanup='verified'); store.close()
        rt=Runtime(home)
        row=rt.store.one('SELECT * FROM agents WHERE id=?',('pi_seed',))
        self.assertEqual((row['state'],row['cleanup']),('dormant','verified'))
        rt.store.close()
        tmp.cleanup()

    def test_pending_launch_without_owner_record_stays_unknown(self):
        # cleanup='pending' is set before the fork, so a missing record cannot
        # prove the child never started.
        tmp,home=seed_owner_row(pid=None,identity=None)
        with tmp:
            # Losing the daemon a second time is not new evidence of cleanup.
            for _ in range(2):
                rt = Runtime(home)
                try:
                    row = rt.store.agent("s1", "pi_seed")
                    self.assertEqual((row["state"], row["cleanup"]), ("orphaned", "unknown"))
                finally:
                    rt.store.close()

class ReconcileAndReapAgree(unittest.TestCase):
    """Crash reconciliation and orphan reaping must reach the same verdict on the
    same owner record: a divergence would let `close` reap a session the restart
    path called unknown, or leave a row unresolvable after a clean shutdown."""
    def test_both_paths_refuse_an_unverifiable_owner(self):
        tmp,home=seed_owner_row({'guard_pid':4081,'guard_identity':'boot:stale','spawning':True})
        rt=Runtime(home)
        row=rt.store.one('SELECT * FROM agents WHERE id=?',('pi_seed',))
        self.assertEqual(row['cleanup'],'unknown')
        with self.assertRaises(AgentError) as cm:
            asyncio.run(worker.reap_orphan(home/'agents'/'pi_seed',rt.store.one('SELECT * FROM agents WHERE id=?',('pi_seed',))))
        self.assertEqual(cm.exception.code,'ownership_unknown')
        rt.store.close()
        tmp.cleanup()

    @unittest.skipIf(sys.platform == "win32", "Linux boot identity")
    def test_reconcile_releases_only_the_matching_previous_boot_generation(self):
        old = {
            "guard_pid": 999999,
            "guard_identity": "a5dcbea1-a225-4f2d-b3cf-a6a086a2e177:123",
            "generation": 1,
            "spawning": True,
            "descendants_cleanup": "pending",
        }
        for generation, expected in ((1, ("dormant", "verified")), (2, ("crashed", "unknown"))):
            with self.subTest(generation=generation):
                tmp, home = seed_owner_row(old, state="crashed", cleanup="unknown", generation=generation)
                with tmp:
                    rt = Runtime(home)
                    try:
                        row = rt.store.agent("s1", "pi_seed")
                        self.assertEqual((row["state"], row["cleanup"]), expected)
                    finally:
                        rt.store.close()

    def test_both_paths_clear_a_verified_gone_owner(self):
        tmp,home=seed_owner_row({'guard_pid':999999,'guard_identity':'boot:gone',
                            'pi_pid':999998,'pi_identity':'boot:gone','spawning':False})
        rt=Runtime(home)
        row=rt.store.one('SELECT * FROM agents WHERE id=?',('pi_seed',))
        self.assertEqual((row['state'],row['cleanup']),('dormant','verified'))
        verdict=asyncio.run(worker.reap_orphan(home/'agents'/'pi_seed',rt.store.one('SELECT * FROM agents WHERE id=?',('pi_seed',))))
        self.assertEqual(verdict,'verified')
        rt.store.close()
        tmp.cleanup()

    def test_unconfirmed_delivery_reverts_and_stopping_worker_preserves_state_and_cleanup(self):
        from types import SimpleNamespace
        from metis_subagent.worker import RunProjection
        async def scenario():
            with tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp)
                rt = Runtime(home)
                try:
                    lease = "lease_reg"
                    source = {
                        "parent": {
                            "kind": "pi", "session_id": "s_reg", "agent_dir": str(home),
                            "session_file": "", "sdk_path": str(home), "node_path": str(home),
                            "lease": lease, "model": None,
                        }
                    }
                    sid = (await rt.dispatch("scope_open", {"cwd": str(home)}, source=source))["scope"]
                    rt.store.execute(
                        "INSERT INTO agents(id,scope,name,cwd,state,generation,session_file,launch,created,updated,cleanup) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                        ("ag_r1", sid, "w1", str(home), "dormant", 1, str(home / "s1.jsonl"), "{}", 1.0, 1.0, "verified"),
                    )
                    rt.store.execute(
                        "INSERT INTO runs(id,agent_id,scope,state,task,created) VALUES(?,?,?,?,?,?)",
                        ("run_r1", "ag_r1", sid, "completed", "task", 1.0),
                    )
                    rt.store.attention("run_r1", "terminal", None)
                    # 1. Failed delivery reverts pi_waiting -> pending
                    tok = rt.parent_notifications.reserve_delivery("wait", {"scope": sid, "run_ids": ["run_r1"]}, source)
                    rt.parent_notifications.prepare_delivery(tok, "wait", {"runs": [{"id": "run_r1", "state": "completed"}], "questions": []})
                    rt.parent_notifications.release_delivery(tok, delivered=False)
                    self.assertEqual(rt.store.one("SELECT state FROM parent_notifications WHERE run_id=?", ("run_r1",))["state"], "pending")
                    self.assertEqual(len(rt.parent_notifications.pending(sid)), 1)
                    # 2. Stopping/closed worker ignores draining extension_ui_request
                    w = SimpleNamespace(
                        agent={"id": "ag_r1", "scope": sid, "name": "w1"}, generation=1,
                        proc=SimpleNamespace(pid=999997), run=RunProjection(),
                        stopping=True, closed=True, exit_done=False, cleanup_verified=True,
                        tainted=None, transport_error=None, last_activity=1.0, events_written=0,
                    )
                    rt.on_event(w, {"type": "extension_ui_request", "id": "ui-1", "method": "confirm", "title": "Proceed?"})
                    await rt.worker_exited(w, 0)
                    row = rt.store.one("SELECT state, cleanup FROM agents WHERE id=?", ("ag_r1",))
                    self.assertEqual((row["state"], row["cleanup"]), ("dormant", "verified"))
                    # 3. worker_exited preserves verified cleanup after fail_worker
                    rt.store.agent_update("ag_r1", state="crashed", cleanup="verified")
                    await rt.worker_exited(w, 1)
                    row2 = rt.store.one("SELECT state, cleanup FROM agents WHERE id=?", ("ag_r1",))
                    self.assertEqual((row2["state"], row2["cleanup"]), ("crashed", "verified"))
                finally:
                    rt.store.close()
        asyncio.run(scenario())

if __name__=='__main__': unittest.main()
