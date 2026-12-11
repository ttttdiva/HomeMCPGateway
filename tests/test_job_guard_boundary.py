"""Trusted job guard injection and fail-closed boundary."""
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

from home_mcp_gateway import job_worker, jobs


class GuardBoundaryTests(unittest.TestCase):
    def make_job(self, root, binding):
        directory = Path(root) / "job"
        directory.mkdir()
        data = {"job_id": "job", "idempotency_key": "key", "dispatcher_binding": binding,
                "command": [sys.executable, "-c", "print(42)"], "cwd": root,
                "request_fingerprint": "f", "dispatcher_request_fingerprint": "d",
                "explicit_env_digest": "e", "status": "starting", "exit_code": None,
                "stdout_path": str(directory / "stdout"), "stderr_path": str(directory / "stderr")}
        jobs._save(directory / "metadata.json", data)
        return directory

    def test_bound_job_fails_closed_without_provider(self):
        with tempfile.TemporaryDirectory() as root:
            directory = self.make_job(root, {"owner": "fixture"})
            with patch("subprocess.Popen") as launch:
                job_worker.main(directory)
            launch.assert_not_called()
            self.assertEqual(jobs._read(directory / "metadata.json")["launch_result"], "guard_unavailable")

    def test_injected_guard_can_admit_or_refuse(self):
        for verdict in ("open", "closed", "mismatch"):
            with self.subTest(verdict=verdict), tempfile.TemporaryDirectory() as root:
                binding = {"owner": "fixture"}
                directory = self.make_job(root, binding)
                guard = Mock()
                guard.launch.return_value = verdict
                job_worker.main(directory, guard=guard)
                data = jobs._read(directory / "metadata.json")
                self.assertEqual(data["status"], {"open": "exited", "closed": "not_launched", "mismatch": "unknown"}[verdict])
                self.assertEqual(guard.launch.call_args.args[0], binding)
                if verdict == "open":
                    self.assertIn("42", (directory / "stdout").read_text())

    def test_unbound_job_does_not_require_aoi(self):
        with tempfile.TemporaryDirectory() as root:
            directory = self.make_job(root, None)
            job_worker.main(directory)
            self.assertEqual(jobs._read(directory / "metadata.json")["status"], "exited")

    def test_codex_validation_does_not_import_application_modules(self):
        import builtins
        from home_mcp_gateway import codex_job
        original = builtins.__import__
        def guarded(name, *args, **kwargs):
            if "aoitalk" in name or "work_dispatcher" in name:
                raise AssertionError("application-specific import")
            return original(name, *args, **kwargs)
        spec = {"model": "model", "model_provider": "openai", "effort": "high",
                "input_text": "hello", "cwd": str(Path.cwd()), "sandbox": "read-only",
                "approval_policy": "never", "approvals_reviewer": "user"}
        with patch("builtins.__import__", side_effect=guarded):
            self.assertEqual(codex_job.validate_app_server_spec(spec), spec)
            with self.assertRaises(ValueError):
                codex_job.validate_app_server_spec({**spec, "input_text": "bad\x00input"})

    def test_bound_steer_without_provider_is_closed(self):
        from home_mcp_gateway.codex_app_server_runtime import _Runtime
        runtime = _Runtime(Path("."), {"app_server": {}, "dispatcher_binding": {"id": "x"}}, lambda _: None)
        self.assertEqual(runtime._guard_steer(), "unavailable")
        runtime.guard = Mock()
        runtime.guard.steer.return_value = "closed"
        self.assertEqual(runtime._guard_steer(), "closed")


if __name__ == "__main__":
    unittest.main()
