from concurrent.futures import ThreadPoolExecutor
import io
import os
from pathlib import Path
import subprocess
import sys
from threading import Barrier
import time
from unittest.mock import Mock

import psutil
import pytest

from home_mcp_gateway import job_worker, jobs, windows_job_launch


def make_job(runtime, **overrides):
    job_id = jobs.stable_job_id("synthetic-lifecycle")
    directory = jobs._directory(job_id, str(runtime))
    directory.mkdir(parents=True)
    metadata = {
        "job_id": job_id, "status": "starting", "started_at": 0, "exit_code": None,
        "cwd": str(runtime), "command": ["synthetic-command"],
        "stdout_path": str(directory / "stdout.log"), "stderr_path": str(directory / "stderr.log"),
        **overrides,
    }
    jobs._save(directory / "metadata.json", metadata)
    return job_id, directory, metadata


def test_status_refreshes_starting_snapshot_if_worker_has_published(tmp_path, monkeypatch):
    job_id, _, metadata = make_job(tmp_path)
    running = {**metadata, "status": "running", "pid": 101, "process_create_time": 1,
               "worker_pid": 102, "worker_create_time": 2}
    read = Mock(side_effect=[metadata, running])
    monkeypatch.setattr(jobs, "_read", read)
    monkeypatch.setattr(jobs, "identity", lambda pid, _: "alive" if pid in {101, 102} else "missing")

    result = jobs.job_status(job_id, str(tmp_path))

    assert read.call_count == 2
    assert result["status"] == "running"
    assert result["process_identity"] == result["worker_identity"] == "alive"


def test_status_recovers_exit_published_while_checking_new_worker(tmp_path, monkeypatch):
    job_id, _, metadata = make_job(tmp_path)
    running = {**metadata, "status": "running", "pid": 101, "process_create_time": 1,
               "worker_pid": 102, "worker_create_time": 2}
    final = {**running, "status": "exited", "exit_code": 7}
    monkeypatch.setattr(jobs, "_read", Mock(side_effect=[metadata, running, final]))
    monkeypatch.setattr(jobs, "identity", lambda *_: "missing")

    result = jobs.job_status(job_id, str(tmp_path))

    assert (result["status"], result["exit_code"]) == ("exited", 7)


def test_pid_reuse_leaves_time_for_live_worker_to_publish_exit(tmp_path, monkeypatch):
    job_id, directory, metadata = make_job(tmp_path, status="running", pid=101, process_create_time=1,
                                           worker_pid=102, worker_create_time=2)
    monkeypatch.setattr(jobs, "identity", lambda pid, _: "alive" if pid == 102 else "pid_reused")
    terminate = Mock()
    monkeypatch.setattr(jobs, "_terminate_tree", terminate)

    pending = jobs.job_wait(job_id, 0, str(tmp_path))
    assert pending["status"] == "running"
    assert pending["timed_out"]
    assert pending["process_identity"] == "pid_reused"
    jobs._save(directory / "metadata.json", {**metadata, "status": "exited", "exit_code": 7})
    assert jobs.job_wait(job_id, 0, str(tmp_path))["exit_code"] == 7
    terminate.assert_not_called()


@pytest.mark.parametrize("error, expected", [(psutil.NoSuchProcess(101), "missing"),
                                               (psutil.AccessDenied(101), "access_denied")])
def test_terminate_tree_handles_process_disappearing_between_lookups(monkeypatch, error, expected):
    monkeypatch.setattr(jobs, "identity", lambda *_: "alive")
    parent = Mock()
    parent.create_time.return_value = 1
    parent.children.side_effect = error
    monkeypatch.setattr(psutil, "Process", Mock(return_value=parent))

    assert jobs._terminate_tree(101, 1) == {"identity": expected, "affected_pids": []}
    parent.kill.assert_not_called()


def test_orphan_stop_does_not_overwrite_concurrent_terminal_metadata(tmp_path, monkeypatch):
    job_id, directory, metadata = make_job(tmp_path, status="running", pid=101, process_create_time=1)
    monkeypatch.setattr(jobs, "identity", lambda pid, _: "alive" if pid == 101 else "missing")

    def exits_during_stop(*_args, **_kwargs):
        jobs._save(directory / "metadata.json", {**metadata, "status": "exited", "exit_code": 7, "finished_at": 10})
        monkeypatch.setattr(jobs, "identity", lambda *_: "missing")
        return {"identity": "alive", "affected_pids": [101]}

    monkeypatch.setattr(jobs, "_terminate_tree", exits_during_stop)
    result = jobs.job_stop(job_id, runtime_dir=str(tmp_path))

    assert (result["status"], result["exit_code"], result["finished_at"]) == ("exited", 7, 10)
    assert jobs._read(directory / "metadata.json")["status"] == "exited"


@pytest.mark.parametrize("retry", ["signal", "pid_reused"])
def test_orphan_stop_retries_surviving_descendant_after_parent_exit(tmp_path, monkeypatch, retry):
    job_id, _, _ = make_job(tmp_path, status="running", pid=101, process_create_time=1)
    states = {101: "alive", 102: "alive"}
    parent, child = Mock(pid=101), Mock(pid=102)
    parent.create_time.return_value = 1
    child.create_time.return_value = 2
    parent.children.return_value = [child]
    child.children.return_value = []
    parent.kill.side_effect = lambda: states.update({101: "missing"})
    child.kill.side_effect = psutil.AccessDenied(102)
    monkeypatch.setattr(jobs, "identity", lambda pid, _: states.get(pid, "missing"))
    monkeypatch.setattr(psutil, "Process", {101: parent, 102: child}.__getitem__)
    monkeypatch.setattr(psutil, "wait_procs", lambda procs, **_: ([], [
        proc for proc in procs if states[proc.pid] == "alive"]))

    pending = jobs.job_stop(job_id, runtime_dir=str(tmp_path))

    assert pending["status"] == "stopping"
    assert pending["stop_result"]["remaining_pids"] == [102]
    assert jobs.job_wait(job_id, 0, str(tmp_path))["timed_out"]
    child.kill.assert_called_once()
    if retry == "signal":
        child.kill.side_effect = lambda: states.update({102: "missing"})
    else:
        states[102] = "pid_reused"

    final = jobs.job_stop(job_id, runtime_dir=str(tmp_path))

    assert final["status"] == "stopped"
    assert final["exit_code"] is None
    assert final["stop_result"]["remaining_pids"] == []
    assert final["stop_result"]["affected_pids"] == ([101, 102] if retry == "signal" else [101])
    assert child.kill.call_count == (2 if retry == "signal" else 1)


@pytest.mark.parametrize("wait", [False, True])
def test_tail_and_wait_bound_output_appended_after_seek(tmp_path, monkeypatch, wait):
    job_id, directory, _ = make_job(tmp_path, status="running", pid=101, process_create_time=1)
    monkeypatch.setattr(jobs, "identity", lambda pid, _: "alive" if pid == 101 else "missing")
    path = directory / "stdout.log"
    path.write_bytes(b"log")

    class GrowingLog(io.BytesIO):
        def seek(self, offset, whence=0):
            position = super().seek(offset, whence)
            if whence == 2:
                self.write(b"x" * 8000)
            return position

    open_file = Path.open
    monkeypatch.setattr(Path, "open", lambda self, *args, **kwargs:
                        GrowingLog(b"log") if self == path else open_file(self, *args, **kwargs))

    result = jobs.job_wait(job_id, 0, str(tmp_path)) if wait else jobs.job_tail(job_id, 3, str(tmp_path))

    assert result["last_output" if wait else "stdout"] == "log"


def test_incomplete_reservation_has_empty_tails(tmp_path):
    job_id = jobs.stable_job_id("partial")
    jobs._directory(job_id, str(tmp_path)).mkdir(parents=True)

    result = jobs.job_tail(job_id, runtime_dir=str(tmp_path))

    assert result["error_code"] == "reservation_incomplete"
    assert result["stdout"] == result["stderr"] == ""


@pytest.mark.skipif(os.name != "nt", reason="Windows launch adapter fixture")
def test_cancel_requested_during_keyed_start_prevents_launch_and_replay(tmp_path, monkeypatch):
    runtime = str(tmp_path)
    monkeypatch.setattr("home_mcp_gateway.git_qa.git_status", lambda _: {})
    launch = Mock()
    popen = Mock(side_effect=OSError("fixture must be cancelled before spawning"))
    monkeypatch.setattr(job_worker.subprocess, "Popen", popen)

    def delayed_worker(directory, _env, metadata):
        launch()
        pending = jobs.job_stop(metadata["job_id"], timeout_sec=0, runtime_dir=runtime)
        assert pending["timed_out"]
        job_worker.main(directory)

    monkeypatch.setattr(windows_job_launch, "launch", delayed_worker)
    command = ["synthetic-command"]
    options = dict(cwd=runtime, runtime_dir=runtime, idempotency_key="synthetic-cancel")
    result = jobs.job_start(command, **options)
    replay = jobs.job_start(command, **options)

    assert result["status"] == replay["status"] == "stopped"
    assert result["pid"] is result["exit_code"] is None
    assert replay["job_id"] == result["job_id"]
    assert jobs.job_start(["other-command"], **options)["error"] == "idempotency_conflict"
    launch.assert_called_once()
    popen.assert_not_called()


@pytest.mark.parametrize("upgrade", [False, True])
def test_running_stop_keeps_concurrent_request_and_requires_a_signal(tmp_path, monkeypatch, upgrade):
    _, directory, _ = make_job(tmp_path)
    request = directory / "stop.json"
    exit_code = -15 if upgrade else 7
    proc = Mock(pid=101)

    def request_stop():
        jobs._save(request, {"force": False})
        return None

    polls = iter([request_stop, lambda: None if request.exists() else exit_code, lambda: exit_code])
    proc.poll.side_effect = lambda: next(polls)()
    proc.wait.return_value = exit_code
    monkeypatch.setattr(job_worker.subprocess, "Popen", Mock(return_value=proc))
    monkeypatch.setattr(job_worker, "process_create_time", lambda _: 1)
    terminate = Mock(side_effect=lambda _pid, _created, force, **_:
                     {"identity": "alive" if force else "missing", "affected_pids": [101] if force else []})
    monkeypatch.setattr(jobs, "_terminate_tree", terminate)

    def read_with_concurrent_stop(path):
        data = jobs._read(path)
        if upgrade and path.name.startswith("stop.") and not data["force"]:
            jobs._save(request, {"force": True})
        return data

    monkeypatch.setattr(job_worker, "_read", read_with_concurrent_stop)
    job_worker.main(directory)

    final = jobs._read(directory / "metadata.json")
    assert [call.args[-1] for call in terminate.call_args_list] == ([False, True] if upgrade else [False])
    assert final["status"] == ("stopped" if upgrade else "exited")
    assert final["exit_code"] == exit_code
    assert not list(directory.glob("stop.*"))


def test_worker_keeps_stop_pending_and_exit_code_until_descendant_is_gone(tmp_path, monkeypatch):
    job_id, directory, _ = make_job(tmp_path)
    request = directory / "stop.json"
    proc = Mock(pid=101)
    proc.poll.side_effect = [None, 7, 7]
    monkeypatch.setattr(job_worker.subprocess, "Popen", Mock(return_value=proc))
    monkeypatch.setattr(job_worker, "process_create_time", lambda _: 1)
    monkeypatch.setattr(jobs, "identity", lambda pid, _: "alive" if pid == 102 else "missing")
    jobs._save(request, {"force": False})

    def terminate(_pid, _created, force, *, pending, **_):
        if not force:
            pending["102"] = 2
            return {"identity": "alive", "affected_pids": [101], "errors": ["access denied"]}
        pending.clear()
        return {"identity": "missing", "affected_pids": [102]}

    take_stop = job_worker._take_stop_request

    def request_stop_again(path):
        state = jobs._read(directory / "metadata.json")
        if state["status"] == "starting":
            return None  # The first stop request arrives once the command has launched.
        if state["exit_code"] is not None:
            progress = jobs.job_wait(job_id, 0, str(tmp_path))
            assert (progress["status"], progress["exit_code"], progress["timed_out"]) == ("stopping", 7, True)
            assert progress["stop_result"]["remaining_pids"] == [102]
            assert "_stop_targets" not in progress
            jobs._save(request, {"force": True})
        return take_stop(path)

    monkeypatch.setattr(jobs, "_terminate_tree", terminate)
    monkeypatch.setattr(job_worker, "_take_stop_request", request_stop_again)

    job_worker.main(directory)

    final = jobs.job_status(job_id, str(tmp_path))
    assert (final["status"], final["exit_code"]) == ("stopped", 7)
    assert final["stop_result"]["affected_pids"] == [101, 102]
    assert final["stop_result"]["remaining_pids"] == []


@pytest.mark.skipif(os.name != "nt", reason="Windows launch adapter fixture")
def test_existing_key_replays_even_when_launch_environment_becomes_unavailable(tmp_path, monkeypatch):
    runtime = str(tmp_path)
    monkeypatch.setattr("home_mcp_gateway.git_qa.git_status", lambda _: {})
    policy = Mock(return_value={})
    monkeypatch.setattr(jobs, "apply_codex_windowsapps_policy", policy)
    launch = Mock(side_effect=lambda directory, _env, metadata: jobs._save(
        directory / "metadata.json", {**metadata, "status": "exited", "exit_code": 7}))
    monkeypatch.setattr(windows_job_launch, "launch", launch)
    command = ["synthetic-command"]
    first = jobs.job_start(command, cwd=runtime, runtime_dir=runtime, idempotency_key="same")
    policy.side_effect = jobs.CodexWindowsAppsPolicyError("fixture shell unavailable")

    replay = jobs.job_start(command, cwd=runtime, runtime_dir=runtime, idempotency_key="same")
    rejected = jobs.job_start(command, cwd=runtime, runtime_dir=runtime, idempotency_key="new")

    assert replay["job_id"] == first["job_id"]
    assert replay["status"] == "exited"
    assert replay["exit_code"] == 7
    assert rejected["status"] == "failed"
    assert not jobs._directory(rejected["job_id"], runtime).exists()
    launch.assert_called_once()


@pytest.mark.skipif(os.name != "nt", reason="Windows launch adapter fixture")
def test_concurrent_start_reserves_only_one_job(tmp_path, monkeypatch):
    runtime = str(tmp_path)
    monkeypatch.setattr("home_mcp_gateway.git_qa.git_status", lambda _: {})
    both_checked = Barrier(2)

    def check_environment(*_args):
        both_checked.wait(timeout=5)
        return {}

    monkeypatch.setattr(jobs, "apply_codex_windowsapps_policy", check_environment)
    launch = Mock(side_effect=lambda directory, _env, metadata: jobs._save(
        directory / "metadata.json", {**metadata, "status": "exited", "exit_code": 0}))
    monkeypatch.setattr(windows_job_launch, "launch", launch)

    def start():
        return jobs.job_start(["synthetic-command"], cwd=runtime, runtime_dir=runtime, idempotency_key="concurrent")

    with ThreadPoolExecutor(max_workers=2) as executor:
        requests = [executor.submit(start) for _ in range(2)]
        first, second = (request.result(timeout=10) for request in requests)

    assert first["job_id"] == second["job_id"]
    assert start()["exit_code"] == 0
    launch.assert_called_once()


@pytest.mark.skipif(os.name != "nt", reason="Windows launch adapter fixture")
@pytest.mark.parametrize("cancel", [False, True])
def test_worker_process_persists_logs_and_terminal_state_for_reconnect(tmp_path, monkeypatch, cancel):
    runtime = str(tmp_path)
    monkeypatch.setattr("home_mcp_gateway.git_qa.git_status", lambda _: {})
    workers = []

    def launch_worker(directory, environment, _metadata):
        script = Path(job_worker.__file__).resolve()
        workers.append(subprocess.Popen(
            [sys.executable, "-B", str(script), str(directory)], cwd=runtime, env=environment,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            creationflags=subprocess.CREATE_NO_WINDOW,
        ))

    monkeypatch.setattr(windows_job_launch, "launch", launch_worker)
    code = "import sys,time; print('fixture output'); print('fixture error', file=sys.stderr); "
    code += "time.sleep(60)" if cancel else "sys.exit(7)"
    command = [sys.executable, "-u", "-c", code]
    options = dict(cwd=runtime, runtime_dir=runtime, idempotency_key="synthetic-reconnect")

    job_id = None
    try:
        job_id = jobs.job_start(command, **options)["job_id"]
        if cancel:
            deadline = time.monotonic() + 15
            while not jobs.job_tail(job_id, runtime_dir=runtime)["stderr"]:
                assert time.monotonic() < deadline
                time.sleep(0.02)
            final = jobs.job_stop(job_id, runtime_dir=runtime)
            assert final["status"] == "stopped"
            assert final["pid"] in final["stop_result"]["affected_pids"]
            assert final["process_identity"] == "missing"
        else:
            final = jobs.job_wait(job_id, 5, runtime)
            assert final["status"] == "exited"
            assert final["exit_code"] == 7

        assert workers[0].wait(timeout=5) == 0
        replay = jobs.job_start(command, **options)
        assert len(workers) == 1
        assert (replay["job_id"], replay["status"], replay["exit_code"]) == (job_id, final["status"], final["exit_code"])
        tails = jobs.job_tail(job_id, 0, runtime)
        assert tails["stdout"].strip() == "fixture output"
        assert tails["stderr"].strip() == "fixture error"
        assert jobs.job_tail(job_id, 6, runtime)["stdout_truncated"]
        assert not jobs.job_list(runtime, active_only=True)["jobs"]
    finally:
        if cancel and job_id is not None:
            state = jobs.job_status(job_id, runtime)
            if state["process_identity"] == "alive":
                jobs._terminate_tree(state["pid"], state["process_create_time"])
        for worker in workers:
            try:
                worker.wait(timeout=10)
            except subprocess.TimeoutExpired:
                worker.kill()
                worker.wait(timeout=5)
