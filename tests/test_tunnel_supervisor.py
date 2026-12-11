"""Windows PowerShell watchdog regression tests with an isolated fake tunnel client."""
import ctypes
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from contextlib import contextmanager
from ctypes import wintypes

ROOT = Path(__file__).resolve().parents[1]
LAUNCHER = ROOT / "scripts" / "connect_tunnel.ps1"
POWERSHELL = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32/WindowsPowerShell/v1.0/powershell.exe"

FAKE_CLIENT = r"""
$global:LASTEXITCODE = 0
Add-Content -LiteralPath $env:FAKE_CALLS -Value $args[1]
switch ($args[1]) {
    'connect' { }
    'stop' { }
    'status' {
        if (Test-Path -LiteralPath $env:FAKE_FAIL) {
            $global:LASTEXITCODE = 7
        } else {
            Write-Output '{"process_running":true,"healthy":true,"ready":true,"process":{"pid":12345},"ui_url":"http://127.0.0.1:1/ui"}'
        }
    }
    default { $global:LASTEXITCODE = 9 }
}
"""


@contextmanager
def exclusively_locked(path):
    """Deny all sharing, just like a conflicting Windows file handle."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    create_file = kernel.CreateFileW
    create_file.argtypes = (
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
        wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    )
    create_file.restype = wintypes.HANDLE
    close_handle = kernel.CloseHandle
    close_handle.argtypes = (wintypes.HANDLE,)
    close_handle.restype = wintypes.BOOL
    handle = create_file(str(path), 0xC0000000, 0, None, 3, 0x80, None)
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        yield
    finally:
        close_handle(handle)


@unittest.skipUnless(sys.platform == "win32" and POWERSHELL.is_file(), "Windows PowerShell required")
class TestTunnelSupervisor(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / ".local" / "tmp"
        scratch.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix="tunnel-watchdog-test-", dir=scratch)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.alias = "test-" + uuid.uuid4().hex
        self.client = self.root / "fake-client.ps1"
        self.client.write_text(FAKE_CLIENT, encoding="utf-8")
        self.envfile = self.root / "empty.env"
        self.envfile.touch()
        self.calls = self.root / "calls.txt"
        self.fail = self.root / "fail-status"
        self.env = dict(
            os.environ, TUNNEL_CLIENT_PATH=str(self.client),
            CONTROL_PLANE_API_KEY="fixture-only", FAKE_CALLS=str(self.calls),
            FAKE_FAIL=str(self.fail), TEMP=str(self.root), TMP=str(self.root),
            TMPDIR=str(self.root),
        )
        self.status = self.root / "supervisor-status.json"
        self.log = self.root / "supervisor.log"
        self.output = self.root / "console.txt"

    def command(self, *, alias=None, runtime=None, watch=True):
        return [
            str(POWERSHELL), "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
            "-File", str(LAUNCHER), "-TunnelId", "fixture-tunnel",
            "-Alias", alias or self.alias, "-PythonPath", sys.executable,
            "-RuntimeRoot", str(runtime or self.root), "-ProfileDir", str(self.root / "profiles"),
            "-EnvFile", str(self.envfile), *(["-Watch"] if watch else []),
        ]

    def launch(self):
        with self.output.open("wb") as output:
            process = subprocess.Popen(
                self.command(), cwd=ROOT, env=self.env, stdout=output,
                stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
            )
        def cleanup():
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)
        self.addCleanup(cleanup)
        return process

    def console(self):
        return self.output.read_text(encoding="utf-8", errors="replace")

    def wait_for(self, process, predicate, timeout=12):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if process.poll() is not None:
                self.fail_test_process(process)
            if predicate():
                return
            time.sleep(0.1)
        self.fail("Timed out; console:\n" + self.console())

    def fail_test_process(self, process):
        self.fail(f"Supervisor exited ({process.returncode}):\n{self.console()}")

    def read_calls(self):
        return self.calls.read_text(encoding="utf-8-sig").splitlines()

    def test_locked_status_and_log_do_not_restart_healthy_tunnel(self):
        self.status.write_text("{}", encoding="utf-8")
        self.log.touch()
        with exclusively_locked(self.status), exclusively_locked(self.log):
            monitor = self.launch()
            self.wait_for(monitor, lambda: "Could not write supervisor.log; monitoring continues." in self.console())
            self.assertIn("tunnel health is unaffected", self.console())
            self.assertNotIn("Tunnel status failed", self.console())
            self.assertEqual(self.read_calls(), ["connect", "status"])

            # Both the alias and the shared status/log directory must be exclusive,
            # even if a second manual or scheduled invocation uses other arguments.
            for options in ({}, {"runtime": self.root / "different-root"},
                            {"alias": self.alias + "-other"}):
                duplicate = subprocess.run(
                    self.command(**options), cwd=ROOT, env=self.env,
                    capture_output=True, timeout=12, creationflags=subprocess.CREATE_NO_WINDOW,
                )
                self.assertEqual(duplicate.returncode, 0, duplicate.stdout + duplicate.stderr)
                self.assertIn(b"duplicate launch skipped", duplicate.stdout)
            self.assertEqual(self.read_calls(), ["connect", "status"])

        def recovered():
            try:
                return json.loads(self.status.read_text(encoding="utf-8")).get("ready") is True
            except (OSError, ValueError):
                return False

        self.wait_for(monitor, recovered, timeout=40)
        self.assertEqual(self.read_calls(), ["connect", "status", "status"])
        self.assertFalse(list(self.root.glob(".supervisor-status.*.tmp")))

    def test_locked_log_does_not_terminate_monitor_on_tunnel_failure(self):
        self.fail.touch()
        self.log.touch()
        with exclusively_locked(self.log):
            monitor = self.launch()
            self.wait_for(monitor, lambda: "Tunnel status failed; retrying" in self.console())
            self.assertIn("Could not write supervisor.log; monitoring continues.", self.console())
            self.assertIsNone(monitor.poll())
            self.assertEqual(self.read_calls(), ["connect", "status"])

    def test_one_shot_writes_valid_snapshot_without_tunnel_restart(self):
        completed = subprocess.run(
            self.command(watch=False), cwd=ROOT, env=self.env, capture_output=True,
            timeout=15, creationflags=subprocess.CREATE_NO_WINDOW,
        )
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        self.assertTrue(json.loads(self.status.read_text(encoding="utf-8"))["ready"])
        self.assertEqual(self.read_calls(), ["connect", "status"])
        self.assertFalse(list(self.root.glob(".supervisor-status.*.tmp")))


if __name__ == "__main__":
    unittest.main()
