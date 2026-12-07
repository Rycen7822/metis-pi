"""Contract parity tests for the Rust metis_subagent_bridge (pi-host + worker-guard)."""
from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

from paths import ROOT
from metis_subagent import RUNTIME_REVISION, ipc, worker
from metis_subagent.common import dumps, python_executable, read_frame
import test_pi_host
import test_transport


def bridge_bin() -> Path | None:
    return worker.resolve_subagent_bridge_bin()


def rust_pi_host_argv(home: Path) -> list[str]:
    binary = bridge_bin()
    assert binary is not None
    return [
        str(binary),
        "--home",
        str(home),
        "--python",
        python_executable(),
        "--backend-main",
        str(ROOT / "main.py"),
        "pi-host",
    ]


@unittest.skipUnless(bridge_bin() is not None, "metis_subagent_bridge binary not configured")
class RustPiHostContracts(test_pi_host.PiHostContracts):
    async def asyncSetUp(self):
        original_exec = asyncio.create_subprocess_exec

        async def spawn_rust(program, *args, **kwargs):
            if "pi-host" in args:
                return await original_exec(*rust_pi_host_argv(self.home), **kwargs)
            return await original_exec(program, *args, **kwargs)

        with mock.patch("asyncio.create_subprocess_exec", side_effect=spawn_rust):
            await super().asyncSetUp()


@unittest.skipUnless(bridge_bin() is not None, "metis_subagent_bridge binary not configured")
class RustNativeHostOutputTests(test_transport.NativeHostOutputTests):
    async def asyncSetUp(self):
        original_exec = asyncio.create_subprocess_exec

        async def spawn_rust(program, *args, **kwargs):
            if "pi-host" in args:
                return await original_exec(*rust_pi_host_argv(self.home), **kwargs)
            return await original_exec(program, *args, **kwargs)

        with mock.patch("asyncio.create_subprocess_exec", side_effect=spawn_rust):
            await super().asyncSetUp()


@unittest.skipUnless(bridge_bin() is not None, "metis_subagent_bridge binary not configured")
class RustDeliveryAndParkTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="metis-rust-bridge-")
        self.home = Path(self.tmp.name)
        self.calls: list[tuple[str, dict]] = []
        self.receipts_acked: list[dict] = []
        self.peers: list = []
        self.jobs: list = []

        async def handle(reader, writer):
            self.peers.append(writer)
            try:
                frame = await read_frame(reader)
                op = frame["op"]
                self.calls.append((op, frame["params"]))
                if op == "ping":
                    result = {"pi_host": 1, "pid": 9999, "runtime_revision": RUNTIME_REVISION, "idle_shutdown": 1}
                elif op == "scope_open":
                    result = {"scope": "scope_rust_delivery"}
                elif op == "wait":
                    blob = "x" * 30000 if frame["params"].get("timeout_seconds") == 7 else ""
                    result = {
                        "scope": "scope_rust_delivery",
                        "timed_out": False,
                        "reason": "completed",
                        "runs": [{"blob": blob}] if blob else [],
                        "questions": [],
                        "_pi_delivery": {"receipts": ["rcpt_1"]},
                    }
                else:
                    result = {}
                writer.write((dumps({"ok": True, "result": result}) + "\n").encode())
                await writer.drain()
                if frame.get("delivery_receipt"):
                    ack = await read_frame(reader)
                    if ack is not None:
                        self.receipts_acked.append(ack)
            finally:
                writer.close()
                await writer.wait_closed()

        self.server = await ipc.serve(lambda r, w: self.jobs.append(asyncio.create_task(handle(r, w))), self.home)
        self.addAsyncCleanup(self.cleanup)

    async def cleanup(self):
        self.server.close()
        await self.server.wait_closed()
        for peer in self.peers:
            peer.close()
        await asyncio.gather(*self.jobs, return_exceptions=True)
        self.tmp.cleanup()

    async def _start_host(self):
        proc = await asyncio.create_subprocess_exec(
            *rust_pi_host_argv(self.home),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        source = {
            "env": {},
            "parent": {
                "kind": "pi",
                "session_id": "rust-delivery",
                "agent_dir": str(self.home),
                "session_file": "",
                "sdk_path": str(self.home / "index.js"),
                "node_path": sys.executable,
                "lease": "lease_rust_delivery",
                "model": None,
            },
        }
        proc.stdin.write((dumps({"id": "init", "operation": "initialize", "params": {"cwd": str(self.home)}, "source": source}) + "\n").encode())
        await proc.stdin.drain()
        reply = json.loads(await asyncio.wait_for(proc.stdout.readline(), 5))
        self.assertTrue(reply["ok"], reply)
        return proc

    async def test_delivery_receipt_ack_and_park_skips_detach(self):
        proc = await self._start_host()
        try:
            proc.stdin.write((dumps({"id": "w1", "operation": "subagents_wait_agent", "params": {"timeout_seconds": 0}}) + "\n").encode())
            await proc.stdin.drain()
            reply = json.loads(await asyncio.wait_for(proc.stdout.readline(), 5))
            self.assertTrue(reply["ok"], reply)
            self.assertEqual(reply["result"]["_pi_delivery"]["receipts"], ["rcpt_1"])
            # Wait briefly for delivery ack frame to land on the mock server.
            for _ in range(50):
                if self.receipts_acked:
                    break
                await asyncio.sleep(0.01)
            self.assertEqual(self.receipts_acked, [{"received": True}])

            proc.stdin.write((dumps({"park": True}) + "\n").encode())
            await proc.stdin.drain()
            proc.stdin.close()
            await asyncio.wait_for(proc.wait(), 5)
            self.assertEqual(proc.returncode, 0, (await proc.stderr.read()).decode())
            self.assertNotIn("pi_detach", [op for op, _ in self.calls])
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()

    @unittest.skipIf(sys.platform == "win32", "pipe capacity/occupancy probes need fcntl/termios")
    async def test_cancelled_delivery_releases_receipt_and_broken_stdout_marks_uncertain(self):
        import array
        import fcntl
        import termios

        # 1. Cancelled while blocked writing delivery frame -> sends pi_release.
        proc = await self._start_host()
        try:
            output = proc.stdout._transport
            fd = output.get_extra_info("pipe").fileno()
            capacity = fcntl.fcntl(fd, fcntl.F_SETPIPE_SZ, 4096)
            output.pause_reading()
            proc.stdin.write(
                (dumps({"id": "w_cancel", "operation": "subagents_wait_agent", "params": {"timeout_seconds": 7}}) + "\n").encode()
            )
            await proc.stdin.drain()
            size = array.array("i", [0])
            for _ in range(200):
                fcntl.ioctl(fd, termios.FIONREAD, size, True)
                if size[0] == capacity:
                    break
                await asyncio.sleep(0.01)
            self.assertEqual(size[0], capacity)
            proc.stdin.write((dumps({"cancel": "w_cancel"}) + "\n").encode())
            await proc.stdin.drain()
            end = asyncio.get_running_loop().time() + 5
            while proc.returncode is None and asyncio.get_running_loop().time() < end:
                await asyncio.sleep(0.01)
            self.assertEqual(proc.returncode, 0, "rust bridge did not exit after cancelled partial delivery")
            output.resume_reading()
            await proc.stdout.read()
            await asyncio.wait_for(proc.wait(), 2)
            self.assertIn(("pi_release", {"scope": "scope_rust_delivery", "receipt": "rcpt_1"}), self.calls)
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()

        # 2. Broken stdout pipe during delivery write -> sends pi_uncertain.
        self.calls.clear()
        proc2 = await self._start_host()
        try:
            proc2.stdout._transport.close()
            proc2.stdin.write(
                (dumps({"id": "w_broken", "operation": "subagents_wait_agent", "params": {"timeout_seconds": 7}}) + "\n").encode()
            )
            await proc2.stdin.drain()
            await asyncio.wait_for(proc2.wait(), 5)
            self.assertEqual(proc2.returncode, 0)
            self.assertIn(("pi_uncertain", {"scope": "scope_rust_delivery", "receipt": "rcpt_1"}), self.calls)
        finally:
            if proc2.returncode is None:
                proc2.kill()
                await proc2.wait()

    async def test_unparked_eof_sends_pi_detach(self):
        proc = await self._start_host()
        try:
            proc.stdin.close()
            await asyncio.wait_for(proc.wait(), 5)
            self.assertEqual(proc.returncode, 0, (await proc.stderr.read()).decode())
            self.assertIn("pi_detach", [op for op, _ in self.calls])
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()

    async def test_worker_guard_owner_record_passes_python_ownership(self):
        spec = {
            "argv": [python_executable(), "-c", "import os; assert os.environ['PI_AGENTS_MANAGED_CHILD'] == '1'"],
            "cwd": str(self.home),
            "env": {},
            "generation": 1,
        }
        spec_path = self.home / "launch.json"
        spec_path.write_text(dumps(spec), encoding="utf-8")
        proc = await worker.start_guard(self.home, spec, dict(os.environ), lambda: None)
        stdout, stderr = await asyncio.wait_for(proc.communicate(), 10)
        self.assertEqual(proc.returncode, 0, stderr.decode())
        self.assertEqual(stdout, b"")
        verdict = worker.ownership(self.home, {"generation": 1})
        self.assertEqual(verdict["status"], "gone", verdict)
        self.assertEqual(verdict["record"]["descendants_cleanup"], "verified")

    async def test_autostart_spawns_real_daemon_and_serves_initialize(self):
        with tempfile.TemporaryDirectory(prefix="metis-rust-autostart-") as td:
            home = Path(td)
            proc = await asyncio.create_subprocess_exec(
                *rust_pi_host_argv(home),
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            try:
                source = {
                    "env": {"PATH": os.environ.get("PATH", "/usr/bin:/bin")},
                    "parent": {
                        "kind": "pi",
                        "session_id": "rust-autostart",
                        "agent_dir": str(home),
                        "session_file": "",
                        "sdk_path": str(home / "index.js"),
                        "node_path": sys.executable,
                        "lease": "lease_rust_autostart",
                        "model": None,
                    },
                }
                proc.stdin.write(
                    (
                        dumps(
                            {
                                "id": "init",
                                "operation": "initialize",
                                "params": {"cwd": str(home)},
                                "source": source,
                            }
                        )
                        + "\n"
                    ).encode()
                )
                await proc.stdin.drain()
                reply = json.loads(await asyncio.wait_for(proc.stdout.readline(), 20))
                self.assertTrue(reply["ok"], reply)
                self.assertIn("scope", reply["result"])
                self.assertGreaterEqual(reply["result"]["boot_timeout"], 45)
                proc.stdin.close()
                await asyncio.wait_for(proc.wait(), 5)
                self.assertEqual(proc.returncode, 0, (await proc.stderr.read()).decode())
            finally:
                if proc.returncode is None:
                    proc.kill()
                    await proc.wait()
                from metis_subagent.client import request as py_request
                from metis_subagent.common import process_identity
                daemon_pid = None
                try:
                    info = await py_request(home, "ping", {}, timeout=5, autostart=False)
                    daemon_pid = info.get("pid")
                except Exception:
                    pass
                try:
                    await py_request(home, "shutdown", {"force": True}, timeout=5, autostart=False)
                except Exception:
                    pass
                # Wait briefly for daemon socket and process exit before tempdir deletion.
                for _ in range(100):
                    if not ipc.exists(home) and (not daemon_pid or process_identity(daemon_pid) is None):
                        break
                    await asyncio.sleep(0.05)
