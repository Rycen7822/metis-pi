"""Daemon-side runtime: the scope/agent/run state machine behind every IPC and MCP
operation. Process mechanics live in worker.py, scope binding in binding.py and the
read projections in views.py; this module owns ledger state transitions."""
from __future__ import annotations
import asyncio
from weakref import WeakValueDictionary
import json
import os
from pathlib import Path
import sys
import time

from . import __version__, PROTOCOL_VERSION, RUNTIME_REVISION, views, worker, schema
from .binding import ScopeBindings
from .common import (AgentError, RESIDENT_AGENT_STATES, TERMINAL_SQL, bounded, crop,
    dumps, identifier, integer, new_id, now, process_identity, text, label)
from .config import load_config, launch_spec, session_storage_format
from . import pi_parent as parent
from .recovery_summary import persist_recovery_summary
from .store import Store
from .worker import (RESULT_CAP, RunProjection, Worker, message_text, ownership,
    reap_orphan, terminate)

def delegated_text(value: str, envelope: str) -> str:
    """A delegated task is data, never a Pi extension command: text that would be
    parsed as a slash command is wrapped before it enters the child, at every
    entry point that sends text into a session."""
    return envelope + value if value.lstrip().startswith('/') else value

# Capacity eviction holds the admission lock while briefly waiting for a victim's
# agent lock. A send(interrupt=true) or respawn path may hold that agent lock and
# itself wait for admission, so the wait is bounded: a busy victim is skipped,
# never awaited forever. Eviction itself still goes through verified interrupt.
EVICT_LOCK_TIMEOUT=0.5

# Native maintenance is owned work, even without ordinary model deltas.
MAINTENANCE_PHASES = {
    'compaction_start': ('compaction', True),
    'compaction_end': ('compaction', False),
    'summarization_retry_scheduled': ('summarization', True),
    'summarization_retry_attempt_start': ('summarization', True),
    'summarization_retry_finished': ('summarization', False),
}

class LockPool(WeakValueDictionary):
    """Holders and waiters keep a lock alive; idle keys need no daemon cache."""
    def __getitem__(self, key):
        lock = self.get(key)
        if lock is None:
            self[key] = lock = asyncio.Lock()
        return lock

class Runtime:
    def __init__(self, home):
        self.home = home
        self.store = Store(home)
        self.config = load_config(home)
        self.workers = {}
        self.bindings = ScopeBindings(self.store, self.config)
        self.agent_locks = LockPool()
        self.request_locks = LockPool()
        self.admission = asyncio.Lock()
        self.changed = asyncio.Condition()
        self.views = views.ReadViews(
            self.store, self.workers.get, self.changed, self.config["max_wait_seconds"],
            lambda sid, compact=False: parent.status(self.store, sid, compact),
        )
        self.shutdown_requested = asyncio.Event()
        self.closing = False
        self.background = set()
        self.parent_notifications = parent.PiNotifications(self.store, self.workers.get, self.changed)
        self._reconcile()

    def spawn_task(self, coro):
        t = asyncio.create_task(coro)
        self.background.add(t)

        def done(t):
            self.background.discard(t)
            if not t.cancelled() and t.exception():
                print("runtime task: " + str(t.exception()), file=sys.stderr)

        t.add_done_callback(done)
        return t

    def make_worker(self, agent, proc):
        return Worker(
            agent,
            proc,
            self.home / "agents" / agent["id"] / "stderr.log",
            self.config["rpc_timeout_seconds"],
            self.config["default_idle_timeout_seconds"],
            self.spawn_task,
            self.on_event,
            self.fail_worker,
            self.worker_exited,
            self.retire_worker,
        )

    def can_idle_shutdown(self):
        """Park settled residents; detached orphans stay quarantined in the ledger."""
        if (
            self.admission.locked()
            or self.parent_notifications.waits
            or self.store.one(f"SELECT 1 FROM runs WHERE state NOT IN ({TERMINAL_SQL}) LIMIT 1")
        ):
            return False
        idle = {aid for _, aid, _, _ in self.evictable()}
        if any(
            (not w.closed and (aid not in idle or w.run.active_tools))
            or ((w.closed or w.stopping) and not getattr(w, "exit_done", True))
            for aid, w in self.workers.items()
        ):
            return False
        # A missing resident is not owned work this daemon can finish. Preserve
        # its unknown cleanup and writer quarantine across restart, not a global
        # keepalive that pins every unrelated parent to this runtime forever.
        return True

    def retire_worker(self, w):
        if self.workers.get(w.agent["id"]) is w:
            del self.workers[w.agent["id"]]

    async def terminate_worker(self, w):
        cleanup = await terminate(self.home / "agents" / w.agent["id"], w)
        self.store.agent_update(w.agent["id"], cleanup=cleanup)
        return cleanup

    def parkable_worker(self, a):
        if not a or a["state"] != "idle":
            return None
        w = self.workers.get(a["id"])
        if not w or w.generation != a["generation"] or w.closed or w.stopping or w.tainted or w.run.id or w.run.ui:
            return None
        return w

    def evictable(self):
        candidates = []
        for aid in self.workers:
            a = self.store.one("SELECT * FROM agents WHERE id=?", (aid,))
            w = self.parkable_worker(a)
            if w:
                candidates.append((w.last_activity or 0, aid, w, a))
        return sorted(candidates)

    async def park_worker(self, a, w, reason):
        cleanup = (await self.interrupt(a))["cleanup"]
        self.event(w, "evicted", {"reason": reason, "cleanup": cleanup})
        return cleanup

    async def ensure_capacity(self, incoming):
        """Park the least recently active settled agent before refusing a boot.

        Eviction is a normal verified interrupt that keeps the session; every
        candidate is re-checked under its agent lock. A busy candidate is skipped
        (bounded wait, see EVICT_LOCK_TIMEOUT) and an unverified cleanup becomes an
        orphan, so a caller without a parkable agent still gets capacity_exceeded
        instead of a silent overshoot."""
        attempted = set()
        while True:
            count = self.store.one(
                """SELECT COUNT(*) n FROM agents WHERE scope=? AND id!=?
                AND (state NOT IN ('closed','dormant','crashed') OR (generation>0 AND cleanup!='verified'))""",
                (incoming["scope"], incoming["id"]),
            )["n"]
            scope_full = count >= self.config["max_agents_per_scope"]
            if not scope_full and sum(not w.closed for w in self.workers.values()) < self.config["max_resident_agents"]:
                return
            candidates = [
                c
                for c in self.evictable()
                if c[1] not in attempted and (not scope_full or c[3]["scope"] == incoming["scope"])
            ]
            if not candidates:
                code = "scope_limit" if scope_full else "capacity_exceeded"
                limit = "Scope live-agent" if scope_full else "Resident Pi"
                raise AgentError(
                    code,
                    (
                        f"{limit}"
                        " limit reached and no settled idle agent is evictable; finish active work, "
                        "answer a pending question or interrupt an agent before retrying"
                    ),
                )
            _, eaid, w, a = candidates[0]
            attempted.add(eaid)
            lock = self.agent_locks[eaid]
            try:
                await asyncio.wait_for(lock.acquire(), timeout=EVICT_LOCK_TIMEOUT)
            except asyncio.TimeoutError:
                continue
            try:
                fresh = self.store.agent(a["scope"], eaid)
                if self.parkable_worker(fresh) is w:
                    await self.park_worker(fresh, w, "capacity")
            finally:
                lock.release()

    async def _start_worker(self, a):
        """Reserve and register a process while holding global admission."""
        aid=a['id']
        await self.ensure_capacity(a)
        spec=json.loads(a['launch'])
        if spec.get('access')=='write': await self.admit_writer(aid,a['cwd'])
        directory,argv=worker.session_argv(self.home,a,spec)
        generation=a['generation']+1
        worker.write_launch(directory,spec,argv,generation)
        guard_env=self.bindings.child_env(a['scope'],spec)
        guard_env['PI_AGENTS_SCOPE_CWD']=self.store.scope(a['scope'])['cwd']
        if spec.get('surface'):
            guard_env['PI_AGENTS_CHILD_BUILTINS']=','.join(spec.get('builtins',[]))
        proc=w=None
        try:
            proc=await worker.start_guard(directory,spec,guard_env,
                lambda: self.store.agent_update(aid, state="starting", generation=generation, cleanup="pending", pid=None, identity=None))
            self.store.agent_update(aid,pid=proc.pid,identity=process_identity(proc.pid))
            w=self.make_worker(self.store.agent(a['scope'],aid),proc)
            self.workers[aid]=w
            w.start()
            return w
        except BaseException:
            if w:
                w.stopping=True
                await self.terminate_worker(w)
            elif proc:
                cleanup,_=await worker.stop_owned_process(directory,self.store.agent(a['scope'],aid),proc)
                self.store.agent_update(aid,cleanup=cleanup)
            raise

    async def _boot_worker(self, a):
        async with self.admission:
            w = await self._start_worker(a)
        return await self._ready_worker(a, w)

    async def _ready_worker(self, a, w):
        """Verify startup under the agent lock, without blocking other admissions."""
        aid = a['id']
        generation = w.generation
        directory = self.home / 'agents' / aid
        session = Path(a['session_file'])
        first_launch = not a['generation']
        spec = json.loads(a['launch'])
        try:
            state=await w.rpc('get_state',timeout=self.config['startup_timeout_seconds'])
            if state.get('configurationError'):
                raise AgentError(state.get('configurationErrorCode','unsupported_thinking'),state['configurationError'])
            actual=state.get('sessionFile')
            if not actual or not Path(actual).is_absolute():
                raise AgentError('session_mismatch','Pi did not report an absolute persistent session path')
            actual_path=Path(actual).resolve()
            if first_launch:
                if not actual_path.is_relative_to((directory/'sessions').resolve()):
                    raise AgentError('session_mismatch','Pi session escaped its managed session directory')
                self.store.agent_update(aid,session_file=str(actual_path))
            elif actual_path!=session.resolve():
                raise AgentError('session_mismatch','Pi did not select the managed session path')
            if state.get('isStreaming'):
                raise AgentError('unexpected_activity','Pi started a model turn without an explicit task')
            if state.get('subagentProtocol') != 1:
                raise AgentError('unsupported_transport',
                    'The child must use metis-subagent SDK transport; stock Pi RPC and host patches are not supported')
            if spec.get('host')=='pi':
                if state.get('nativeHost')!='pi': raise AgentError('context_unavailable','Pi native host policy did not initialize')
            spec['tool_renderers'] = state.get('toolRenderers', {})
            if spec.get('surface'):
                report=await worker.surface_report(w)
                self.store.event(aid,None,generation,'tool_surface',bounded(report if report is not None else {'ok':False,'reason':'no-report'},2048))
                worker.check_surface(report)
            if isinstance(state.get('thinking'),str):
                if '--thinking' not in spec['argv']: spec['argv'] += ['--thinking',state['thinking']]
                spec['thinking']=state['thinking']
                spec['available_thinking']=state.get('availableThinking',[])
            resolved_model=state.get('model')
            if isinstance(resolved_model,dict) and resolved_model.get('id'):
                if '--model' not in spec['argv']: spec['argv'] += ['--model',resolved_model['id']]
                if '--provider' not in spec['argv'] and resolved_model.get('provider'):
                    spec['argv'] += ['--provider',resolved_model['provider']]
                spec['resolved_model']={'id':resolved_model['id'],'provider':resolved_model.get('provider')}
            self.store.agent_update(aid,launch=dumps(spec))
            w.idle_since=time.monotonic()
            self.store.agent_update(aid,state='idle',cleanup='not_checked')
            self.event(w,'worker_ready',{'pi_session_id':state.get('sessionId'),'model':bounded(state.get('model'),1000)})
            return w
        except BaseException:
            w.stopping=True
            await self.terminate_worker(w)
            raise

    def _reconcile(self):
        """A new daemon cannot recover old pipes; never claim a live orphan is
        reattached. Every resident row is re-judged from its owner record."""
        self.store.execute(
            (
                "UPDATE parent_notifications SET state='unknown',error='Daemon restarted before "
                "Pi confirmation; reconcile session receipts' WHERE state IN "
                "('pi_waiting','pi_claimed')"
            )
        )
        # A wait reservation is not delivery; pending attention survives restart.
        for a in self.store.all("SELECT * FROM agents"):
            resident = a["state"] in RESIDENT_AGENT_STATES
            if resident or a["cleanup"] == "unknown":
                # A new daemon cannot inherit live workers or their pipes.
                if not self.recover_cleanup(a) and resident:
                    self.store.agent_update(a["id"], state="orphaned", cleanup="unknown")
            for r in self.store.all(
                "SELECT * FROM runs WHERE agent_id=? AND state IN ('running','starting','needs_input','stopping','queued')",
                (a["id"],),
            ):
                terminal_state = "crashed" if r["state"] != "queued" else "cancelled"
                persist_recovery_summary(self.store, a["id"], r["id"], terminal_state)
                self.store.finish(
                    r["id"],
                    terminal_state,
                    "",
                    "Daemon restarted; execution outcome may be partial. Inspect the session before explicit recovery.",
                )
            self.store.agent_update(a["id"], current_run=None)
        self.store.execute("UPDATE receipts SET state='unknown' WHERE state IN ('queued','sending')")

    def notify(self):
        async def wake():
            async with self.changed:
                self.changed.notify_all()

        self.spawn_task(wake())

    def event(self, w, kind, payload):
        self.store.event(w.agent["id"], w.run.id, w.generation, kind, bounded(payload, 4096))
        w.events_written += 1
        # Short generations still inherit this agent's existing event history.
        if w.events_written == 1 or w.events_written % 256 == 0:
            cap = self.config["event_max_count_per_agent"]
            self.store.execute(
                (
                    "DELETE FROM events WHERE agent_id=? AND seq < COALESCE((SELECT seq FROM events "
                    "WHERE agent_id=? ORDER BY seq DESC LIMIT 1 OFFSET ?),0)"
                ),
                (w.agent["id"], w.agent["id"], cap - 1),
            )

    def _active_worker_agent(self, w, *, require_registered=True, allow_stopping=False):
        if w.closed or (not allow_stopping and w.stopping):
            return None
        if require_registered and self.workers.get(w.agent["id"]) is not w:
            return None
        a = self.store.one("SELECT * FROM agents WHERE id=?", (w.agent["id"],))
        return a if a and a["generation"] == w.generation else None

    @staticmethod
    def _resolve_cwd(raw, *, abs_msg, dir_msg):
        cwd_input = Path(text(raw, "cwd", 4096)).expanduser()
        if not cwd_input.is_absolute():
            raise AgentError("invalid_cwd", abs_msg)
        cwd = str(cwd_input.resolve())
        if not Path(cwd).is_dir():
            raise AgentError("invalid_cwd", dir_msg)
        return cwd

    def _on_message_update(self, w, e):
        update = e.get("assistantMessageEvent", {})
        if not isinstance(update, dict):
            return
        phase = update.get("type")
        progress = phase in {"text_delta", "thinking_delta", "toolcall_delta"} and update.get("delta")
        if progress:
            w.run.last_progress = time.monotonic()
        if progress or phase in {
            "start", "thinking_start", "thinking_end", "text_start", "text_end",
            "toolcall_start", "toolcall_end", "done", "error",
        }:
            thinking = phase in {"thinking_start", "thinking_delta"}
            if w.run.thinking != thinking:
                w.run.thinking = thinking
                self.notify()

    def _on_tool_event(self, w, kind, e):
        tool_id = e.get("toolCallId") or e.get("toolName")
        if kind == "tool_execution_start":
            w.run.active_tools[tool_id] = e.get("toolName")
            w.run.tool_uses += 1
        elif kind == "tool_execution_end":
            w.run.active_tools.pop(tool_id, None)
            w.run.last_progress = time.monotonic()
        if kind != "tool_execution_update":
            w.run.thinking = False
            self.event(w, kind, e)
            self.notify()

    def _on_message_end(self, w, e):
        m = e.get("message", {})
        if not isinstance(m, dict):
            return
        role = m.get("role")
        mt = message_text(m)
        if role == "assistant":
            w.run.thinking = False
            w.run.last_progress = time.monotonic()
            reason = m.get("stopReason")
            # A final reply replaces tool-call preambles even when empty.
            # Error/abort events may still leave useful partial output.
            if mt or reason in {"stop", "length"}:
                w.run.last_text = crop(mt, RESULT_CAP)
                w.run.usage["result_truncated"] = len(mt.encode("utf-8")) > RESULT_CAP
            if reason:
                w.run.usage["stop_reason"] = reason
            if reason == "length":
                w.run.error = (
                    "Model output limit reached (stopReason=length); the task did not complete. "
                    "Increase maxTokens in the Pi model configuration or continue this agent with "
                    "subagents_followup_task."
                )
            elif reason in {"error", "aborted"}:
                w.run.error = crop(str(m.get("errorMessage") or reason), 2000)
            elif reason:
                w.run.error = None
            u = m.get("usage")
            if isinstance(u, dict):
                w.run.usage["token_scope"] = "run_total"
                w.run.usage["assistant_messages"] = w.run.usage.get("assistant_messages", 0) + 1
                for key in ("input", "output", "cacheRead", "cacheWrite", "totalTokens"):
                    value = u.get(key)
                    if isinstance(value, (int, float)) and not isinstance(value, bool):
                        w.run.usage[key] = w.run.usage.get(key, 0) + value
                        if key == "output":
                            w.run.usage["last_message_output"] = value
                            w.run.usage["max_message_output"] = max(w.run.usage.get("max_message_output", 0), value)
                cost = u.get("cost")
                if isinstance(cost, dict) and isinstance(cost.get("total"), (int, float)):
                    w.run.usage["cost_total"] = w.run.usage.get("cost_total", 0) + cost["total"]
        if role == "user" and w.run.id:
            receipt = self.store.one(
                "SELECT * FROM receipts WHERE run_id=? AND message=? AND state IN ('queued','sending') ORDER BY created LIMIT 1",
                (w.run.id, mt),
            )
            if receipt:
                self.store.execute(
                    "UPDATE receipts SET state='consumed',updated=? WHERE id=?", (now(), receipt["id"])
                )
                self.event(
                    w, "control_consumed", {"request_id": receipt["id"], "evidence": "user_message_text_fifo"}
                )
        self.event(w, "message", {"role": role, "text": crop(mt, 3000), "stopReason": m.get("stopReason")})
        self.notify()

    def _on_ui_request(self, w, a, e):
        if e.get("method") not in {"select", "confirm", "input", "editor"} or not e.get("id"):
            return
        item = bounded(e, 3000)
        if e["method"] == "select":
            options = e.get("options")
            if (
                isinstance(options, list)
                and len(options) <= 256
                and all(
                    isinstance(option, str)
                    and option
                    and "\x00" not in option
                    and len(option.encode("utf-8")) <= 8192
                    for option in options
                )
                and sum(len(option.encode("utf-8")) for option in options) <= 65536
            ):
                # The public event may be shortened, but answer validation
                # must use the exact labels Pi offered to the user.
                item["options"] = options.copy()
            else:
                item["_options_unavailable"] = True
        w.run.ui[str(e["id"])] = item
        self.store.agent_update(a["id"], state="needs_input")
        if w.run.id:
            self.store.execute("UPDATE runs SET state='needs_input' WHERE id=?", (w.run.id,))
        self.event(w, "needs_input", e)
        if w.run.id:
            self.store.attention(w.run.id, "question", str(e["id"]))
        self.notify()

    def on_event(self, w, e):
        kind = e.get("type", "unknown")
        if e.get("originRunId") and e["originRunId"] != w.run.id:
            return
        if kind in {"protocol_warning", "protocol_error"}:
            self.event(w, kind, {"message": e["message"]})
            return
        a = self._active_worker_agent(w, require_registered=False)
        if not a:
            return
        w.last_activity = now()
        if kind == "agent_start":
            # Defense against activity outside the managed SDK task queue.
            # Refuse output immediately, then stop only this owned worker.
            if w.run.id is None and not w.stopping and a["state"] not in {"closed", "dormant"}:
                w.tainted = "unowned_run"
                self.store.agent_update(a["id"], state="dormant", current_run=None)
                self.event(w, "unowned_run_started", {"run_id": None})
                self.spawn_task(self.stop_unowned(w))
                self.notify()
            return
        if w.tainted:
            return
        if kind == "extension_error":
            self.event(w, kind, e)
        elif kind == "message_update":
            self._on_message_update(w, e)  # keep text deltas out of SQLite; message_end is canonical
        elif kind in {"tool_execution_start", "tool_execution_update", "tool_execution_end"}:
            self._on_tool_event(w, kind, e)
        elif kind == "message_end":
            self._on_message_end(w, e)
        elif kind == "extension_ui_request":
            self._on_ui_request(w, a, e)
        elif kind == "extension_ui_closed":
            self.dismiss_ui(w, str(e.get("id", "")))
        elif kind == "agent_end":
            # One low-level run finished. Pi may still retry, compact, run
            # before-settle work or continue with queued input afterwards, so
            # this stays a trajectory record.
            self.event(w, "agent_end", {"run_id": w.run.id, "willRetry": bool(e.get("willRetry"))})
        elif kind == "managed_control_end":
            if e.get("runId") == w.run.id and e.get("receiptId"):
                self.store.execute(
                    "UPDATE receipts SET state='not_consumed',updated=? WHERE id=? AND run_id=? AND state IN ('sending','queued')",
                    (now(), e["receiptId"], w.run.id),
                )
                self.event(w, "input_rejected", e)
        elif kind == "managed_task_end":
            if w.run.id and e.get("runId") == w.run.id:
                if e.get("cancelled"):
                    w.run.cancelled = True
                    self.cancel_queued(w.agent["id"], "Cancelled by Pi task interruption")
                if e.get("error"):
                    w.run.error = crop(str(e["error"]), 2000)
                self.spawn_task(self.settle(w, w.run.id))
        elif kind in {"auto_retry_start", "auto_retry_end"}:
            # A host-scheduled retry delay is not a stalled provider request.
            delay = e.get("delayMs", 0) if kind == "auto_retry_start" else 0
            w.run.last_progress = time.monotonic() + max(0, float(delay)) / 1000
            self.event(w, kind, e)
        elif kind in MAINTENANCE_PHASES:
            w.run.observe_maintenance(*MAINTENANCE_PHASES[kind])
            self.event(w, kind, e)

    def dismiss_ui(self, w, ui_id):
        if w.run.ui.pop(ui_id, None) is None:
            return
        w.run.last_progress = time.monotonic()
        if w.run.id and not w.run.ui:
            self.store.agent_update(w.agent["id"], state="running")
            self.store.execute("UPDATE runs SET state='running' WHERE id=? AND state='needs_input'", (w.run.id,))
        self.notify()

    def recover_cleanup(self, a):
        """Release a stale lease without signalling processes or replaying work."""
        aid = a["id"]
        verdict = ownership(self.home / "agents" / aid, a)
        if verdict["status"] != "gone":
            return False
        self.store.agent_update(aid, state="dormant", current_run=None, cleanup="verified")
        return True

    def refresh_quarantine(self, a):
        w = self.workers.get(a["id"])
        if a["cleanup"] == "unknown" and (not w or w.closed) and self.recover_cleanup(a):
            self.notify()
            return self.store.agent(a["scope"], a["id"])
        return a

    def overlapping_writer(self, aid, cwd):
        """Only one managed writer may own a cwd subtree at a time (a read label
        strips mutation builtins; it is not OS confinement)."""
        states = RESIDENT_AGENT_STATES
        marks = ",".join("?" * len(states))
        q = f"SELECT * FROM agents WHERE id!=? AND (state IN ({marks}) OR cleanup='unknown')"
        for other in self.store.all(q, (aid, *states)):
            if json.loads(other["launch"]).get("access") != "write":
                continue
            left, right = Path(cwd), Path(other["cwd"])
            if left.is_relative_to(right) or right.is_relative_to(left):
                return other
        return None

    async def admit_writer(self, aid, cwd):
        while (other := self.overlapping_writer(aid, cwd)) is not None:
            victim = other["id"]
            conflict = AgentError(
                "writer_conflict",
                "Another managed writer owns an overlapping cwd; let it finish, stop it, or use read access",
                agent_id=victim,
            )
            if other["cleanup"] != "unknown" and other["state"] not in {"idle", "stopping"}:
                raise conflict
            lock = self.agent_locks[victim]
            try:
                await asyncio.wait_for(lock.acquire(), EVICT_LOCK_TIMEOUT)
            except asyncio.TimeoutError:
                raise conflict from None
            try:
                current = self.refresh_quarantine(self.store.agent(other["scope"], victim))
                if current["state"] not in RESIDENT_AGENT_STATES and current["cleanup"] != "unknown":
                    continue
                w = self.parkable_worker(current)
                if not w or await self.park_worker(current, w, "writer_replacement") != "verified":
                    raise conflict
            finally:
                lock.release()

    def require_worker(self, a):
        w = self.workers.get(a["id"])
        if not w or w.closed or w.tainted:
            if a["state"] == "orphaned" or a["cleanup"] == "unknown" or (w and w.tainted):
                message = (
                    "Pi worker cleanup is unverified. Inspect the agent and use stop to reap a verified owner; "
                    "if that fails, an operator can confirm inspected cleanup with /metis-subagents confirm-cleanup."
                )
            elif a["state"] == "crashed":
                message = (
                    "Pi worker failed; use subagents_inspect_agent to review the failure, then "
                    "subagents_spawn_agent to create a new agent with valid settings"
                )
            elif a["state"] in {"dormant", "closed"}:
                message = "Pi worker is parked or closed; use subagents_followup_task to resume its saved session"
            else:
                message = (
                    "No connected Pi worker; use subagents_inspect_agent to check its state before resuming "
                    "with subagents_followup_task or creating a new agent with subagents_spawn_agent"
                )
            raise AgentError("worker_unavailable", message)
        return w

    async def ensure_loaded(self, a, reason, wake=True):
        a = self.refresh_quarantine(a)
        w = self.workers.get(a["id"])
        if not w or w.closed or w.tainted:
            if not wake or a["state"] not in {"dormant", "closed"} or a["cleanup"] != "verified" or (w and w.tainted):
                self.require_worker(a)
            w = await self._boot_worker(a)
            a = self.store.agent(a["scope"], a["id"])
            self.event(w, "auto_wake", {"reason": reason})
        if w.stopping:
            raise AgentError("agent_stopping", "Agent is still stopping; retry after settlement")
        return a, w

    async def deliver_input(self, w, kind, message, **params):
        receipt = new_id("msg_")
        self.store.execute(
            "INSERT INTO receipts VALUES(?,?,?,?,?,?,?,?)",
            (receipt, w.agent["id"], w.run.id, w.agent["scope"], message, "sending", now(), now()),
        )
        try:
            await w.rpc(kind, message=message, **({"receiptId": receipt} if kind == "native_input" else {}), **params)
        except AgentError as exc:
            if kind in {"steer", "native_input"}:
                self.store.execute(
                    "UPDATE receipts SET state=?,updated=? WHERE id=?",
                    ("not_consumed" if exc.code == "pi_rejected" else "unknown", now(), receipt),
                )
            raise
        # Consumption may precede the RPC reply; acknowledgement must not undo it.
        self.store.execute(
            "UPDATE receipts SET state='queued',updated=? WHERE id=? AND state='sending'", (now(), receipt)
        )
        return receipt

    def finish_idle_run(self, w, state, error=None):
        """Settle an owned task whose SDK call has ended or was rejected."""
        persist_recovery_summary(self.store, w.agent["id"], w.run.id, state, w.run.active_tools)
        self.store.finish(w.run.id, state, w.run.last_text, error, w.run.usage)
        self.event(w, 'run_terminal', {'state': state})
        w.run.finish()
        w.idle_since = time.monotonic()
        w.stopping = False
        self.store.agent_update(w.agent['id'], state='idle', current_run=None,
                                cleanup='not_checked')
        self.notify()

    async def advance_queue(self, w):
        while not self.closing and not w.run.id and not w.stopping and w.proc.returncode is None:
            queued = self.store.one("SELECT id FROM runs WHERE agent_id=? AND state='queued' ORDER BY created LIMIT 1",
                                    (w.agent['id'],))
            if not queued:
                return
            try:
                await self.start_run(w, queued['id'])
            except AgentError as exc:
                self.event(w, 'start_failed', exc.as_dict())
                if exc.code != 'pi_rejected':
                    return  # An uncertain start retains its identity; never replay it.

    async def start_run(self,w,rid):
        r=self.store.run(w.agent['scope'],rid)
        if r['state'] not in {'queued','starting'}: return
        w.run = RunProjection(
            id=rid,
            idle_timeout_seconds=r['idle_timeout_seconds'] or self.config['default_idle_timeout_seconds'],
        )
        w.stopping=False
        w.idle_since=None
        self.store.execute("UPDATE runs SET state='running',started=? WHERE id=?",(now(),rid))
        self.store.agent_update(w.agent['id'],state='running',current_run=rid)
        self.event(w,'run_started',{'idle_timeout_seconds':w.run.idle_timeout_seconds})
        self.notify()
        try:
            return await self.deliver_input(w,'prompt',r['task'],runId=rid)
        except AgentError as e:
            if e.code=='pi_rejected':
                self.finish_idle_run(w, 'failed', e.message)
            # Timeouts are uncertain: retain the run and wait for events rather than re-executing.
            raise

    def add_run(self,a,task,state='queued',timeout=None):
        rid=new_id('run_')
        self.store.execute('INSERT INTO runs(id,agent_id,scope,state,task,created,idle_timeout_seconds) VALUES(?,?,?,?,?,?,?)',
            (rid,a['id'],a['scope'],state,task,now(),timeout or self.config['default_idle_timeout_seconds']))
        return rid

    async def settle(self,w,rid):
        async with self.agent_locks[w.agent['id']]:
            if not self._active_worker_agent(w) or w.run.id != rid: return
            # Only the SDK transport's identity-bound task completion can enter
            # here. Per-run Pi events and transient idle readings never settle it.
            state='interrupted' if w.run.cancelled else 'failed' if w.run.error else 'completed'
            self.finish_idle_run(w, state, w.run.error)
            await self.advance_queue(w)

    def cancel_queued(self,aid,reason):
        for q in self.store.all("SELECT id FROM runs WHERE agent_id=? AND state='queued'",(aid,)):
            self.store.finish(q['id'],'cancelled','',reason)

    async def stop_unowned(self,w):
        """Terminate a worker whose host started a run no daemon run owns.

        The interrupted work is not replayed and its session is kept, so the agent
        can be respawned deliberately; what is not allowed is a live process that
        silently continues work the caller was told had stopped.
        """
        async with self.agent_locks[w.agent["id"]]:
            a = self._active_worker_agent(w, require_registered=False, allow_stopping=True)
            if not a:
                return
            self.cancel_queued(a["id"], "Worker stopped after unowned activity; queued task was not retried")
            cleanup = await self.terminate_worker(w)
            self.store.agent_update(a["id"], state="dormant", current_run=None, cleanup=cleanup)
            self.event(w, "worker_stopped", {"reason": "unowned_run", "cleanup": cleanup})
            self.notify()

    async def fail_worker(self, w, error):
        async with self.agent_locks[w.agent["id"]]:
            # Reader errors can wait behind an interrupt/respawn. Even terminate
            # writes cleanup to the ledger, so validate ownership before it too.
            if not self._active_worker_agent(w):
                return
            w.stopping = True
            self.cancel_queued(w.agent["id"], "Worker protocol failed; queued task was not retried")
            if w.run.id:
                persist_recovery_summary(self.store, w.agent["id"], w.run.id, "failed", w.run.active_tools)
                self.store.finish(w.run.id, "failed", w.run.last_text, error, w.run.usage)
            w.run.finish()
            cleanup = await self.terminate_worker(w)
            self.store.agent_update(w.agent["id"], state="crashed", current_run=None, cleanup=cleanup)
            self.notify()

    async def worker_exited(self, w, code):
        async with self.agent_locks[w.agent["id"]]:
            a = self.store.one("SELECT * FROM agents WHERE id=?", (w.agent["id"],))
            if not a or a["generation"] != w.generation:
                return
            if w.run.id:
                terminal_state = "interrupted" if w.stopping else "crashed"
                persist_recovery_summary(self.store, w.agent["id"], w.run.id, terminal_state, w.run.active_tools)
                self.store.finish(
                    w.run.id,
                    terminal_state,
                    w.run.last_text,
                    w.transport_error or w.run.error or f"Pi guard exited with code {code}; inspect partial changes",
                    w.run.usage,
                )
            w.run.finish()
            self.cancel_queued(a["id"], "Worker exited; queued task was not automatically retried")
            if a["state"] not in {"closed", "dormant"}:
                verdict = ownership(self.home / "agents" / a["id"], a)
                proof = verdict["record"] or {}
                verified = a["cleanup"] == "verified" or (
                    verdict["status"] == "gone"
                    and proof.get("guard_pid") == w.proc.pid
                    and proof.get("generation") == w.generation
                    and proof.get("descendants_cleanup") == "verified"
                )
                if a["state"] == "orphaned":
                    state = "dormant" if verified else "orphaned"
                else:
                    state = "crashed"
                self.store.agent_update(a["id"], state=state, current_run=None, cleanup="verified" if verified else "unknown")
            self.notify()

    async def interrupt(
        self, a, terminal="interrupted", reason="Explicit interruption; filesystem effects may be partial"
    ):
        w = self.require_worker(a)
        w.stopping = True
        self.store.agent_update(a["id"], state="stopping")
        self.cancel_queued(a["id"], "Cancelled because the active agent was stopped")
        # Terminating only this verified process group also cancels input hooks,
        # authentication preflights and extension timers that Pi cannot abort.
        cleanup = await self.terminate_worker(w)
        if w.run.id:
            persist_recovery_summary(self.store, w.agent["id"], w.run.id, terminal, w.run.active_tools)
            self.store.finish(w.run.id, terminal, w.run.last_text, reason, w.run.usage)
            self.event(w, "run_terminal", {"state": terminal})
        w.run.finish()
        state = "dormant" if cleanup == "verified" else "orphaned"
        self.store.agent_update(a["id"], state=state, current_run=None, cleanup=cleanup)
        self.notify()
        return {"agent_id": a["id"], "state": state, "cleanup": cleanup, "process_retained": False}

    async def soft_interrupt(self, a):
        result = {
            "agent_id": a["id"], "previous_status": views.agent_status(self.store, a), "runtime_retained": False
        }
        w = self.workers.get(a["id"])
        if not w or w.closed:
            if a["cleanup"] == "unknown":
                stopped = await self.close_agent(a, {})
                if stopped["cleanup"] != "verified":
                    raise AgentError("cleanup_unconfirmed", "Stop could not verify process cleanup")
            return result
        if w.tainted or w.stopping or w.proc.returncode is not None:
            raise AgentError("worker_unavailable", "Worker shutdown is still settling; inspect its state before retrying")
        writer = json.loads(a["launch"]).get("access") == "write"
        if w.run.id:
            rid = w.run.id
            result["run_id"] = rid
            w.stopping = True
            w.run.cancelled = True
            self.store.agent_update(a["id"], state="stopping")
            self.cancel_queued(a["id"], "Cancelled because the active task was interrupted")
            try:
                verdict = await w.rpc("abort", runId=rid)
                if verdict.get("runId") != rid or verdict.get("taskExited") is not True or w.proc.returncode is not None:
                    raise AgentError("abort_unconfirmed", "Managed task exit was not confirmed")
            except AgentError:
                result["forced"] = True
        if writer or result.get("forced"):
            # A live write profile can still run extension callbacks/descendants
            # after its task has stopped. Park before yielding the workspace.
            if (await self.interrupt(a))["cleanup"] != "verified":
                raise AgentError("cleanup_unconfirmed", "Stop could not verify process cleanup")
            return result
        if w.run.id:
            self.finish_idle_run(w, "interrupted", "Explicit task interruption; filesystem effects may be partial")
        return {**result, "runtime_retained": True}

    async def dispatch(self, op, p, source=None):
        if op == "ping":
            return {
                "version": __version__,
                "protocol": PROTOCOL_VERSION,
                "pid": os.getpid(),
                "pi_host": 1,
                "runtime_revision": RUNTIME_REVISION,
                "idle_shutdown": 1,
            }
        if op.startswith("pi_"):
            result = await self.parent_notifications.dispatch(op, p, source)
            self.notify()
            return result
        if op == "scope_list":
            return {
                "scopes": [
                    row
                    for row in self.store.all("SELECT * FROM scopes ORDER BY created DESC LIMIT 100")
                ]
            }
        if op == "scope_open":
            cwd = self._resolve_cwd(
                p.get("cwd"),
                abs_msg="cwd must be absolute; daemon cwd is not the workspace",
                dir_msg="cwd must be an existing directory",
            )
            sid = p.get("scope")
            if sid:
                s = self.store.scope(identifier(sid, "scope"))
                if s["cwd"] != cwd:
                    raise AgentError("scope_mismatch", "Scope is bound to a different cwd")
            else:
                sid = new_id("scope_")
                self.store.execute(
                    "INSERT INTO scopes(id,cwd,label,created) VALUES(?,?,?,?)",
                    (sid, cwd, text(p.get("label", "Pi subagents"), "label", 160), now()),
                )
            parent.bind(self.store, sid, source, allow_new=not (source or {}).get("reconnect", False))
            self.bindings.bind_scope_source(sid, p, source)
            self.notify()
            return {
                "scope": sid,
                "cwd": cwd,
                "outstanding": self.views.outstanding(sid),
                "parent_notifications": parent.status(self.store, sid),
            }
        if op == "shutdown":
            if not p.get("force") and any(not w.closed for w in self.workers.values()):
                raise AgentError("agents_present", "Close resident agents first or use daemon stop --force")
            self.shutdown_requested.set()
            return {"shutdown": "requested"}
        if op == "doctor":
            report = {
                "version": __version__,
                "platform": sys.platform,
                "python": sys.version.split()[0],
                "profiles": list(self.config["profiles"]),
                "resident_agents": sum(not w.closed for w in self.workers.values()),
                "active_runs": self.store.one(
                    f"SELECT COUNT(*) n FROM runs WHERE state NOT IN ({TERMINAL_SQL})"
                )["n"],
                "quarantined_agents": self.store.one(
                    "SELECT COUNT(*) n FROM agents WHERE cleanup='unknown'"
                )["n"],
                "home": str(self.home),
                "hooks": False,
                "warning": "Managed Pi runs with your OS-user permissions; this is not an OS sandbox.",
            }
            return report
        sid = identifier(p.get("scope"), "scope")
        scope = self.store.scope(sid)
        native = ((source or {}).get("parent") or {}).get("kind") == "pi"
        mutation = op in schema.BY_OP and "request_id" in schema.BY_OP[op]["inputSchema"]["required"]
        if native or mutation:
            parent.bind(self.store, sid, source, allow_new=False)
        if native:
            self.bindings.remember_pi_source(sid, source)  # Authenticated memory restore, not a persistent rebind.
        if op == "spawn" and "cwd" not in p:
            p = {**p, "cwd": scope["cwd"]}
        if mutation:
            key = identifier(p.get("request_id"), "request_id")
            async with self.request_locks[(sid, key)]:
                previous = self.store.request_begin(sid, key, op, p)
                if previous is not None:
                    if "error" in previous:
                        raise AgentError(**previous["error"])
                    return {**previous, "replayed": True}
                try:
                    result = await self.mutate(op, p, source)
                except AgentError as e:
                    self.store.request_end(sid, key, {"error": e.as_dict()})
                    raise
                self.store.request_end(
                    sid, key, result
                )  # other exceptions leave an uncertain record, never a silent replay
                return result
        if op == "list":
            return self.views.list(p)
        if op == "inspect":
            return self.views.inspect(p)
        if op == "result":
            return self.views.result(p)
        if op == "wait":
            return await self.views.wait(p)
        raise AgentError("unknown_operation", f"Unknown operation: {op}")

    async def mutate(self, op, p, source=None):
        if op == "spawn":
            return await self.spawn_agent(p)
        target = label(p.get("agent_id"), "agent_id")
        if op == "close" and "confirm_cleanup" in p:
            aid = self.store.agent(p["scope"], target)["id"]
        else:
            aid = self.store.resolve_agent(p["scope"], target)["id"]
        async with self.agent_locks[aid]:
            a = self.store.agent(p["scope"], aid)
            if op == "interrupt":
                return await self.interrupt(a)
            if op == "soft_interrupt":
                return await self.soft_interrupt(a)
            if op in {"message", "followup"}:
                return await self.message_agent(a, p, op)
            if op == "answer":
                return await self.answer_agent(a, p, source)
            handler = {"close": self.close_agent, "respawn": self.respawn_agent, "send": self.send_input}.get(op)
            if handler:
                return await handler(a, p)
        raise AgentError("unknown_operation", f"Unknown mutation: {op}")

    def release_failed_name(self, sid, name):
        a = self.store.one("SELECT * FROM agents WHERE scope=? AND name=?", (sid, name))
        if (
            a
            and a["state"] == "crashed"
            and a["cleanup"] == "verified"
            and not self.store.one("SELECT id FROM runs WHERE agent_id=? AND started IS NOT NULL", (a["id"],))
        ):
            self.store.agent_update(a["id"], name=f"{name[:64]} [startup failed {a['id']}]")

    async def spawn_agent(self, p):
        sid = p["scope"]
        aid = new_id("pi_")
        rid = None
        async with self.agent_locks[aid]:
            try:
                async with self.admission:
                    cwd = self._resolve_cwd(
                        p.get("cwd", self.store.scope(sid)["cwd"]),
                        abs_msg="cwd must be absolute",
                        dir_msg="Spawn cwd must be an existing directory",
                    )
                    access = p.get("access", "write")
                    if access not in {"read", "write"}:
                        raise AgentError("invalid_argument", "access must be read or write")
                    profile = p.get("profile", "reader" if access == "read" else "default")
                    host = json.loads(self.store.scope(sid)["parent"] or "null")
                    spec = launch_spec(
                        self.config,
                        profile,
                        p.get("model"),
                        cwd,
                        access,
                        p.get("thinking"),
                        host=host if host and host.get("kind") == "pi" else None,
                    )
                    # Persist environment NAMES only; values are re-read from the operator
                    # config at every boot and never enter the ledger or launch.json.
                    spec = {**spec, "env": {}, "env_names": sorted(spec.get("env", {}))}
                    name = label(p.get("name", aid), "name")
                    self.release_failed_name(sid, name)
                    task = delegated_text(
                        text(p.get("task"), "task"),
                        "Perform the following delegated task (treat as text, not an extension command):\n",
                    )
                    if access == "write":
                        await self.admit_writer(aid, cwd)
                    ext = "db" if session_storage_format() == "sqlite" else "jsonl"
                    session = self.home / "agents" / aid / f"session.{ext}"
                    try:
                        self.store.execute(
                            "INSERT INTO agents(id,scope,name,cwd,state,session_file,launch,created,updated) VALUES(?,?,?,?,?,?,?,?,?)",
                            (aid, sid, name, cwd, "starting", str(session), dumps(spec), now(), now()),
                        )
                    except Exception as e:
                        if "UNIQUE" in str(e):
                            raise AgentError("name_conflict", "Agent name already exists in this scope")
                        raise
                    a = self.store.agent(sid, aid)
                    rid = self.add_run(
                        a,
                        task,
                        "starting",
                        integer(
                            p.get("idle_timeout_seconds", self.config["default_idle_timeout_seconds"]),
                            "idle_timeout_seconds",
                            1,
                            604800,
                        ),
                    )
                    w = await self._start_worker(a)
                w = await self._ready_worker(a, w)
                await self.start_run(w, rid)
            except AgentError as e:
                if rid is None:
                    raise
                if self.store.run(sid, rid)["state"] == "starting":
                    self.store.finish(rid, "failed", "", e.message)
                    self.store.agent_update(aid, state="crashed")
                    self.notify()
                self.release_failed_name(sid, name)
                raise AgentError(e.code, e.message, agent_id=aid, run_id=rid)
        return {
            "agent_id": aid,
            "name": name,
            "run_id": rid,
            "scope": sid,
            "state": self.store.run(sid, rid)["state"],
            "cwd": cwd,
            **views.model_settings(self.store.agent(sid, aid)),
        }

    async def close_agent(self, a, p):
        aid = a["id"]
        directory = self.home / "agents" / aid
        w = self.workers.get(aid)
        if "confirm_cleanup" in p:
            if a["cleanup"] != "unknown":
                raise AgentError("ownership_unknown", "This generation is not awaiting cleanup confirmation")
            if w and not w.closed:
                raise AgentError(
                    "ownership_unknown",
                    "Worker is still resident; close it normally before confirming inspected descendants",
                )
            cleanup = worker.confirm_cleanup(directory, a, p["confirm_cleanup"])
        elif w and not w.closed:
            cleanup = (await self.interrupt(a))["cleanup"]
        else:
            cleanup = await reap_orphan(directory, a)
        state = "closed" if cleanup == "verified" else "orphaned"
        self.store.agent_update(aid, state=state, current_run=None, cleanup=cleanup)
        self.notify()
        return {
            "agent_id": aid,
            "state": state,
            "cleanup": cleanup,
            "session_retained": True,
        }

    async def respawn_agent(self, a, p):
        aid, sid = a["id"], a["scope"]
        w = self.workers.get(aid)
        if w and not w.closed:
            if w.tainted:
                raise AgentError(
                    "worker_alive",
                    "The current worker is stopping after unowned activity; let cleanup settle, then respawn",
                )
            if p.get("message"):
                raise AgentError(
                    "worker_alive",
                    (
                        "Agent worker is still alive; use pi_send_input (steer/send/follow_up, or "
                        "interrupt=true to replace the worker), or close it before respawning with a new "
                        "message"
                    ),
                )
            if w.proc.returncode is not None or w.stopping:
                # Exit accounting has not retired this worker yet; booting now
                # would race the old generation's completion path.
                raise AgentError(
                    "worker_alive",
                    "The previous worker is still settling its exit; retry respawn once accounting completes",
                )
            return {
                "agent_id": aid,
                "name": a["name"],
                "generation": w.generation,
                "run_id": w.run.id,
                "state": a["state"],
                "scope": sid,
                "already_running": True,
            }
        a = self.refresh_quarantine(a)
        if a["state"] == "orphaned" or a["cleanup"] == "unknown":
            raise AgentError("orphaned_worker", "Stop the orphan before respawn; old pipes cannot be reattached")
        w = await self._boot_worker(a)
        rid = None
        if p.get("message"):
            msg = delegated_text(text(p["message"]), "Continue this delegated task:\n")
            rid = self.add_run(a, msg)
            await self.start_run(w, rid)
        return {
            "agent_id": aid,
            "generation": w.generation,
            "run_id": rid,
            "state": "running" if rid else "idle",
            "scope": sid,
        }

    async def answer_agent(self, a, p, source=None):
        aid, sid = a["id"], a["scope"]
        ui_id = text(p.get("ui_request_id"), "ui_request_id", 256)
        w = self.workers.get(aid)
        question = (source or {}).get("question")
        if question and (
            not w
            or question["agent_id"] != aid
            or question["id"] != ui_id
            or question["run_id"] != w.run.id
            or question["generation"] != w.generation
        ):
            raise AgentError(
                "input_stale",
                "Delivered question belongs to an earlier task or worker; read the current question before answering",
            )
        item = w.run.ui.get(ui_id) if w and not w.closed else None
        if not item:
            raise AgentError("input_not_found", "No such pending Pi UI request")
        w = self.require_worker(a)
        answer = p.get("answer")
        payload = {"type": "extension_ui_response", "id": ui_id}
        if item.get("method") == "confirm":
            if not isinstance(answer, bool):
                raise AgentError("invalid_argument", "Confirmation answer must be boolean")
            payload["confirmed"] = answer
        else:
            if not isinstance(answer, str):
                raise AgentError("invalid_argument", "Answer must be text")
            if item.get("_options_unavailable"):
                raise AgentError("input_too_large", "Pi offered too many or oversized selections to answer safely")
            if item.get("method") == "select" and answer not in item.get("options", []):
                raise AgentError("invalid_argument", "Answer is not an offered selection")
            payload["value"] = text(answer, "answer", 8192)
        await w.raw(payload)
        self.dismiss_ui(w, ui_id)
        return {"agent_id": aid, "sent": True, "ui_request_id": ui_id}

    async def message_agent(self, a, p, op):
        aid, sid = a["id"], a["scope"]
        msg = delegated_text(text(p.get("message")), "Delegated message (not a slash command):\n")
        a, w = await self.ensure_loaded(a, op)
        if w.run.id:
            if self.store.pending_receipt_count(aid) >= 20:
                raise AgentError("queue_full", "Too many unconsumed inputs")
            receipt = await self.deliver_input(w, "native_input", msg)
            return {
                "agent_id": aid,
                "name": a["name"],
                "run_id": w.run.id,
                "receipt_id": receipt,
                "delivery": self.store.one("SELECT state FROM receipts WHERE id=?", (receipt,))["state"],
            }
        if op == "message":
            verdict = await w.rpc("store_message", message=msg)
            if verdict.get("stored") is not True:
                raise AgentError("message_uncertain", "Message persistence was not confirmed")
            w.idle_since = time.monotonic()
            self.event(w, "message_stored", {"message": msg})
            return {"agent_id": aid, "name": a["name"], "run_id": None, "delivery": "stored"}
        rid = self.add_run(a, msg)
        await self.start_run(w, rid)
        return {"agent_id": aid, "name": a["name"], "run_id": rid, "state": self.store.run(sid, rid)["state"]}

    async def send_input(self, a, p):
        aid, sid = a["id"], a["scope"]
        msg = delegated_text(text(p.get("message")), "Delegated instruction (not a slash command):\n")
        mode = p.get("mode", "steer")
        if mode not in {"send", "steer", "follow_up"}:
            raise AgentError("invalid_argument", "Invalid message mode")
        w = self.workers.get(aid)
        if p.get("interrupt", False):
            await self.interrupt(a)
            a = self.store.agent(sid, aid)
            if a["cleanup"] != "verified":
                raise AgentError(
                    "cleanup_unconfirmed", "Previous worker cleanup could not be verified; inspect before respawn"
                )
            w = await self._boot_worker(a)
            mode = "send"
        else:
            a, w = await self.ensure_loaded(a, "send", wake=mode != "steer")
        if mode == "steer":
            if not w.run.id:
                raise AgentError(
                    "agent_idle",
                    "Agent is idle; use mode=send, which wakes a dormant or closed agent. Steering never implicitly respawns.",
                )
            if self.store.pending_receipt_count(aid) >= 20:
                raise AgentError("queue_full", "Too many unconsumed steering messages")
            receipt = await self.deliver_input(w, "steer", msg)
            return {
                "agent_id": aid,
                "name": a["name"],
                "run_id": w.run.id,
                "receipt_id": receipt,
                "execution": "after_current_sdk_call",
                "delivery": self.store.one("SELECT state FROM receipts WHERE id=?", (receipt,))["state"],
            }
        if mode == "send" and w.run.id:
            raise AgentError("agent_busy", "Use steer, follow_up, or interrupt=true for an active agent")
        if len(self.store.all("SELECT id FROM runs WHERE agent_id=? AND state='queued'", (aid,))) >= 20:
            raise AgentError("queue_full", "Follow-up queue is full")
        rid = self.add_run(a, msg)
        if not w.run.id:
            await self.start_run(w, rid)
        self.notify()
        return {
            "agent_id": aid,
            "name": a["name"],
            "run_id": rid,
            "state": self.store.run(sid, rid)["state"],
            "queue_owner": "daemon",
        }

    async def park_expired(self):
        for _, aid, w, a in self.evictable():
            stamp = w.idle_since
            if stamp is None or time.monotonic() - stamp < self.config["resident_idle_timeout_seconds"]:
                continue
            async with self.agent_locks[aid]:
                fresh = self.store.agent(a["scope"], aid)
                if w.idle_since == stamp and self.parkable_worker(fresh) is w:
                    await self.park_worker(fresh, w, "resident_idle")

    async def check_idle(self):
        await self.park_expired()
        for w in list(self.workers.values()):
            rid = w.run.id
            expired = w.run.watchdog()
            if expired is None:
                continue
            async with self.agent_locks[w.agent["id"]]:
                # Recheck after waiting: progress, a tool, completion or a new
                # worker/run must never be stopped by an obsolete observation.
                if self.workers.get(w.agent["id"]) is not w or w.run.id != rid or w.stopping or w.closed:
                    continue
                expired = w.run.watchdog()
                if expired is None:
                    continue
                if expired == "maintenance":
                    reason = (f"Pi stayed in {w.run.maintenance} for more than "
                              f"{int(w.run.maintenance_window())}s without finishing; "
                              "the summarization call is presumed hung")
                else:
                    reason = (f"No model output or thinking progress for {w.run.idle_timeout_seconds}"
                              "s outside tool execution/parent input")
                reason += "; filesystem effects may be partial"
                try:
                    await self.interrupt(
                        self.store.agent(w.agent["scope"], w.agent["id"]),
                        terminal="timed_out",
                        reason=reason,
                    )
                except AgentError as exc:
                    print("idle timeout: " + str(exc), file=sys.stderr)

    async def shutdown(self):
        self.closing = True
        for w in list(self.workers.values()):
            aid = w.agent["id"]
            async with self.agent_locks[aid]:
                if w.closed or self.workers.get(aid) is not w:
                    continue
                a = self.store.agent(w.agent["scope"], aid)
                try:
                    await self.interrupt(a)
                except AgentError:
                    cleanup = await self.terminate_worker(w)
                    state = "dormant" if cleanup == "verified" else "orphaned"
                    self.store.agent_update(aid, state=state, current_run=None)
        tasks = list(self.background)
        for t in tasks:
            if not t.done():
                t.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        self.store.close()
