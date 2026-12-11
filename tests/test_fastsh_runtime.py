"""Tests for resident fastsh MCP integration in Home MCP Gateway."""
from __future__ import annotations

import concurrent.futures
import os
from pathlib import Path
import queue
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

from home_mcp_gateway import core, fastsh_runtime


@unittest.skipUnless(fastsh_runtime.find_fastsh_binary(), "fastsh binary not installed")
class FastshRuntimeLiveTests(unittest.TestCase):
    def tearDown(self) -> None:
        fastsh_runtime.close_all()

    def test_resident_process_reused_across_calls_and_closed_cleanly(self) -> None:
        r1 = fastsh_runtime.fastsh_run("echo hello_fastsh")
        self.assertTrue(r1["ok"], r1)
        self.assertIn("hello_fastsh", r1["text"])
        pid1 = r1["pid"]
        self.assertIsNotNone(pid1)

        r2 = fastsh_runtime.fastsh_run("echo second_call")
        self.assertTrue(r2["ok"], r2)
        self.assertIn("second_call", r2["text"])
        self.assertEqual(r2["pid"], pid1, "resident fastsh process should be reused")

        info = core.system_info()
        self.assertTrue(info["gateway"]["fastsh"]["available"])
        self.assertTrue(info["gateway"]["fastsh"]["running"])
        self.assertEqual(info["gateway"]["fastsh"]["pid"], pid1)

        fastsh_runtime.close_all()
        self.assertFalse(fastsh_runtime.fastsh_status()["running"])

    def test_exit_code_and_error_reporting(self) -> None:
        res = fastsh_runtime.fastsh_run("exit 7")
        self.assertFalse(res["ok"])
        self.assertTrue(res["is_error"])
        self.assertIn("exit 7", res["text"])

    def test_worker_environment_match_detects_changes_after_launch(self) -> None:
        pid = fastsh_runtime.fastsh_run("echo ready")["pid"]
        self.assertTrue(fastsh_runtime.fastsh_environment_matches(pid))
        with patch.dict(os.environ, {"GIT_OPTIONAL_LOCKS": "fastsh-environment-test"}):
            self.assertFalse(fastsh_runtime.fastsh_environment_matches(pid))
        self.assertTrue(fastsh_runtime.fastsh_environment_matches(pid))

    def test_batch_parallel_and_dag_dependencies(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            Path(td, "a.txt").write_text("alpha\nbeta\n", encoding="utf-8")
            Path(td, "b.txt").write_text("gamma\nbeta\n", encoding="utf-8")
            res = fastsh_runtime.fastsh_run_batch(
                cwd=td,
                jobs=[
                    {"id": "step1", "cmd": "rg -c beta ."},
                    {"id": "step2", "cmd": "echo done:$OUT_step1", "after": ["step1"]},
                ],
            )
            self.assertTrue(res["ok"], res)
            self.assertIn("done:", res["text"])

    def test_cache_invalidation_after_file_mutation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            f = Path(td, "sample.txt")
            f.write_text("TOKEN_BEFORE\n", encoding="utf-8")
            r1 = fastsh_runtime.fastsh_run("rg TOKEN_ sample.txt", cwd=td)
            self.assertTrue(r1["ok"], r1)
            self.assertIn("TOKEN_BEFORE", r1["text"])

            f.write_text("TOKEN_AFTER\n", encoding="utf-8")
            r2 = fastsh_runtime.fastsh_run("rg TOKEN_ sample.txt", cwd=td)
            self.assertTrue(r2["ok"], r2)
            self.assertIn("TOKEN_AFTER", r2["text"])
            self.assertNotIn("TOKEN_BEFORE", r2["text"])

    def test_compact_and_max_output_bytes_spill(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            big = Path(td, "big.log")
            big.write_text("".join(f"INFO line {i:05d} payload_value\n" for i in range(600)), encoding="utf-8")
            res = fastsh_runtime.fastsh_run("cat big.log", cwd=td, max_output_bytes=2048)
            self.assertTrue(res["ok"], res)
            self.assertLessEqual(len(res["text"].encode("utf-8")), 2048 + 64)
            self.assertIn("00000", res["text"])
            self.assertIn("00599", res["text"])

    def test_session_start_read_write_kill(self) -> None:
        started = fastsh_runtime.fastsh_session(
            action="start",
            cmd="python -u -c \"import sys; print('READY', flush=True); line=sys.stdin.readline().strip(); print('ECHO:' + line, flush=True)\"",
            wait_for="READY",
            timeout_ms=10000,
        )
        self.assertTrue(started["ok"], started)
        self.assertIn("READY", started["text"])
        # Extract session id from output (format: session <id> ...)
        sid = None
        for token in started["text"].split():
            if token.startswith("s") and token[1:].isdigit():
                sid = token
                break
        if sid is None:
            for line in started["text"].splitlines():
                if "id:" in line.lower() or "session" in line.lower():
                    parts = [p.strip(":,[]()") for p in line.split()]
                    for p in parts:
                        if p.startswith("s") and len(p) >= 2 and p[1:].isalnum():
                            sid = p
                            break
        self.assertIsNotNone(sid, f"Could not parse session id from: {started['text']}")
        try:
            wrote = fastsh_runtime.fastsh_session(
                action="write",
                id=sid,
                input="ping123\n",
                wait_for="ECHO:ping123",
                timeout_ms=5000,
            )
            self.assertTrue(wrote["ok"], wrote)
            self.assertIn("ECHO:ping123", wrote["text"])
        finally:
            fastsh_runtime.fastsh_session(action="kill", id=sid)

    def test_concurrent_multi_cwd_calls_are_isolated(self) -> None:
        with tempfile.TemporaryDirectory() as td1, tempfile.TemporaryDirectory() as td2:
            Path(td1, "marker.txt").write_text("DIR_ONE\n", encoding="utf-8")
            Path(td2, "marker.txt").write_text("DIR_TWO\n", encoding="utf-8")

            def worker(idx: int) -> tuple[int, str]:
                target = td1 if idx % 2 == 0 else td2
                res = fastsh_runtime.fastsh_run("cat marker.txt", cwd=target)
                self.assertTrue(res["ok"], res)
                return idx, res["text"]

            with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
                results = list(pool.map(worker, range(12)))
            for idx, text in results:
                expected = "DIR_ONE" if idx % 2 == 0 else "DIR_TWO"
                other = "DIR_TWO" if idx % 2 == 0 else "DIR_ONE"
                self.assertIn(expected, text)
                self.assertNotIn(other, text)

    def test_concurrent_calls_overlap_and_route_responses(self) -> None:
        fastsh_runtime.fastsh_run("echo warm")
        start = time.monotonic()
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            futures = [pool.submit(fastsh_runtime.fastsh_run, f"sleep 1; echo marker_{i}")
                       for i in range(2)]
            results = [future.result() for future in futures]
        self.assertLess(time.monotonic() - start, 1.8)
        self.assertEqual(results[0]["pid"], results[1]["pid"])
        for i, result in enumerate(results):
            self.assertTrue(result["ok"], result)
            self.assertIn(f"marker_{i}", result["text"])
            self.assertNotIn(f"marker_{1-i}", result["text"])

    def test_timeout_does_not_interrupt_healthy_worker(self) -> None:
        client = fastsh_runtime._ResidentFastshClient()
        try:
            first = client.call_tool("run", {"cmd": "echo warm"})
            with self.assertRaisesRegex(fastsh_runtime.FastshRuntimeError, "timed out"):
                client.call_tool("run", {"cmd": "sleep 2"}, timeout_sec=0.1)
            second = client.call_tool("run", {"cmd": "echo recovered"})
            self.assertTrue(second["ok"], second)
            self.assertIn("recovered", second["text"])
            self.assertEqual(first["pid"], second["pid"])
        finally:
            client.close()


class FastshRetryTests(unittest.TestCase):
    def test_stalled_writer_does_not_hold_the_rpc_caller_indefinitely(self) -> None:
        client = fastsh_runtime._ResidentFastshClient()
        entered = threading.Event()
        release = threading.Event()

        def block_write(payload: memoryview) -> int:
            entered.set()
            release.wait(timeout=5)
            return len(payload)

        proc = Mock()
        proc.poll.return_value = None
        proc.stdin.write.side_effect = block_write
        client._proc = proc
        writes = queue.SimpleQueue()
        client._writes = writes
        writer = threading.Thread(target=client._write_loop, args=(proc.stdin, writes), daemon=True)
        writer.start()
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                call = pool.submit(client.call_tool, "run", {"cmd": "side effect"}, timeout_sec=0.5)
                self.assertTrue(entered.wait(timeout=3))
                with self.assertRaisesRegex(fastsh_runtime.FastshRuntimeError, "stdin write timed out"):
                    call.result(timeout=3)
            proc.terminate.assert_called_once()
            proc.stdin.write.assert_called_once()
            self.assertFalse(client.is_running())
        finally:
            release.set()
            client.close()
            writer.join(timeout=3)

    def test_short_writes_are_completed(self) -> None:
        output = bytearray()
        def write(data: memoryview) -> int:
            chunk = bytes(data[:3])
            output.extend(chunk)
            return len(chunk)
        fastsh_runtime._ResidentFastshClient._write_all(Mock(write=write), b"abcdefgh")
        self.assertEqual(output, b"abcdefgh")

    def test_reader_eof_prevents_registration_even_if_process_is_alive(self) -> None:
        client = fastsh_runtime._ResidentFastshClient()
        proc = Mock()
        proc.poll.return_value = None
        proc.stdout.readline.side_effect = OSError("closed")
        client._proc = proc
        client._read_stdout_loop(proc)
        with self.assertRaises(fastsh_runtime.FastshRuntimeError):
            client._send_rpc_locked("tools/call", {}, 0.1, proc)
        self.assertFalse(client._pending)
        proc.stdin.write.assert_not_called()

    def test_invalid_payload_does_not_leave_pending_request(self) -> None:
        client = fastsh_runtime._ResidentFastshClient()
        proc = Mock()
        proc.poll.return_value = None
        client._proc = proc
        with self.assertRaises(TypeError):
            client._send_rpc_locked("tools/call", {"bad": object()}, 0.1, proc)
        self.assertFalse(client._pending)

    def test_ambiguous_failure_is_not_replayed(self) -> None:
        client = fastsh_runtime._ResidentFastshClient()
        with patch.object(client, "is_running", return_value=True), \
             patch.object(client, "_send_rpc_locked", side_effect=fastsh_runtime.FastshRuntimeError("EOF")) as send, \
             patch.object(client, "_close_locked"):
            with self.assertRaises(fastsh_runtime.FastshRuntimeError):
                client.call_tool("run", {"cmd": "side effect"})
            self.assertEqual(send.call_count, 1)


class FastshDisabledFallbackTests(unittest.TestCase):
    def test_disabled_env_reports_unavailable(self) -> None:
        with patch.dict(os.environ, {"HOME_MCP_FASTSH_ENABLED": "0"}):
            self.assertFalse(fastsh_runtime.is_fastsh_enabled())
            self.assertIsNone(fastsh_runtime.find_fastsh_binary())
            status = fastsh_runtime.fastsh_status()
            self.assertFalse(status["enabled"])
            self.assertFalse(status["available"])


if __name__ == "__main__":
    unittest.main()
