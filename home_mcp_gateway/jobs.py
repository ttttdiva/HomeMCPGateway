"""Disk-backed jobs supervised independently of the MCP transport process."""
from __future__ import annotations

import json
import os
from contextlib import contextmanager
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
from typing import Any, Protocol
import uuid
import hashlib
import math

import psutil

from .core import _decode
from .job_environment import (
    CodexWindowsAppsPolicyError,
    apply_codex_temp_default,
    apply_claude_temp_default,
    apply_codex_windowsapps_policy,
    build_job_environment,
    enforce_codex_full_access,
)
from .codex_job import APP_SERVER_TRANSPORT

ACTIVE = {"starting", "running", "stopping"}
_GONE = {"missing", "pid_reused"}
_SAVE_RETRY_DEADLINE_SEC = 10.0
_SAVE_RETRY_INITIAL_SEC = 0.025
_SAVE_RETRY_MAX_SEC = 0.25
_WORKER_FAILURE_STAGES = {
    "worker_pid_metadata_save",
    "launch_fence_consumed_metadata_save",
    "worker_error_metadata_save",
}
_WORKER_FAILURE_MESSAGES = {
    "Metadata replacement hit a Windows sharing violation.",
    "Metadata replacement was denied by the operating system.",
    "Worker metadata could not be persisted before process launch.",
    "Worker error state could not be persisted.",
    "Worker operation failed; argument and environment values are omitted.",
    "Worker metadata update failed; detailed error text was omitted.",
}



class JobGuard(Protocol):
    """Trusted local policy provider for a bound job; absence fails closed."""

    def launch(self, binding: dict[str, Any], launch_data: dict[str, Any]) -> str: ...

    def steer(self, binding: dict[str, Any], metadata: dict[str, Any], *,
              require_running: bool = True) -> str: ...

def process_create_time(proc: subprocess.Popen) -> float:
    # GetProcessTimes uses the retained handle even if a very short command has
    # already exited. Looking up its PID at this point races with termination.
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes
        times = [wintypes.FILETIME() for _ in range(4)]
        fn = ctypes.WinDLL("kernel32", use_last_error=True).GetProcessTimes
        fn.argtypes = [wintypes.HANDLE] + [ctypes.POINTER(wintypes.FILETIME)] * 4
        fn.restype = wintypes.BOOL
        if not fn(int(proc._handle), *(ctypes.byref(t) for t in times)):
            raise ctypes.WinError(ctypes.get_last_error())
        ticks = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
        return ticks / 10_000_000 - 11644473600
    return psutil.Process(proc.pid).create_time()


def runtime_root(runtime_dir: str | None = None) -> Path:
    return Path(runtime_dir or os.environ.get("HOME_MCP_RUNTIME_DIR") or
                Path(__file__).resolve().parents[1] / ".runtime").expanduser().resolve()


def _directory(job_id: str, runtime_dir: str | None = None) -> Path:
    # A job ID is an identifier, not a filesystem path. Runtime paths remain arbitrary.
    return runtime_root(runtime_dir) / "jobs" / str(uuid.UUID(job_id))


def stable_job_id(idempotency_key: str) -> str:
    """Pure shared UUID codec for one keyed reservation; callers must keep the exact key stable."""
    if not isinstance(idempotency_key, str) or not idempotency_key:
        raise ValueError("invalid_idempotency_key")
    return str(uuid.uuid5(uuid.NAMESPACE_URL, "home-mcp-gateway-job:" + idempotency_key)).lower()


def _save(path: Path, data: dict) -> None:
    temp = path.with_name(f".{path.name}.{uuid.uuid4().hex}.tmp")
    try:
        with temp.open("w", encoding="utf-8") as stream:
            json.dump(data, stream, ensure_ascii=False, indent=2)
            stream.flush()
            os.fsync(stream.fileno())
        deadline = time.monotonic() + _SAVE_RETRY_DEADLINE_SEC
        delay = _SAVE_RETRY_INITIAL_SEC
        while True:
            try:
                temp.replace(path)
                return
            except OSError as exc:
                if not _retryable_metadata_replace_error(exc):
                    raise
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise
                time.sleep(min(delay, remaining))
                delay = min(delay * 2, _SAVE_RETRY_MAX_SEC)
    finally:
        temp.unlink(missing_ok=True)


def _retryable_metadata_replace_error(exc: OSError) -> bool:
    return isinstance(exc, PermissionError) or getattr(exc, "winerror", None) in {5, 32, 33}


def _open_file_share_delete(path: Path):
    """Open a metadata file with FILE_SHARE_DELETE on Windows."""
    import ctypes
    import msvcrt
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    create_file = kernel32.CreateFileW
    create_file.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
        wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    create_file.restype = wintypes.HANDLE
    close_handle = kernel32.CloseHandle
    close_handle.argtypes = [wintypes.HANDLE]
    close_handle.restype = wintypes.BOOL
    share_mode = 0x00000001 | 0x00000002 | 0x00000004  # READ | WRITE | DELETE
    handle = create_file(
        str(path), 0x80000000, share_mode, None, 3, 0x00000080, None  # GENERIC_READ, OPEN_EXISTING, NORMAL
    )
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        fd = msvcrt.open_osfhandle(int(handle), os.O_RDONLY | os.O_BINARY)
    except BaseException:
        close_handle(handle)
        raise
    try:
        return os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise


@contextmanager
def _open_metadata_read(path: Path):
    """Use delete-sharing on Windows; fall back to ordinary binary open if unavailable."""
    stream = None
    if os.name == "nt":
        try:
            stream = _open_file_share_delete(path)
        except Exception:
            stream = None
    if stream is None:
        stream = path.open("rb")
    try:
        yield stream
    finally:
        stream.close()


def _read(path: Path) -> dict:
    # Windows can briefly deny opening metadata while the worker atomically
    # replaces it. Mirror _save's bounded sharing-violation retry; persistent
    # permission errors and malformed/missing metadata still propagate.
    for attempt in range(20):
        try:
            with _open_metadata_read(path) as stream:
                return json.loads(stream.read().decode("utf-8"))
        except PermissionError:
            if attempt == 19:
                raise
            time.sleep(.025)
    raise AssertionError("unreachable metadata read state")



def read_job_metadata(job_id: str, runtime_dir: str | None = None) -> dict[str, Any]:
    """Return exact persisted metadata to trusted local integrations."""
    metadata = _read(_directory(job_id, runtime_dir) / "metadata.json")
    if not isinstance(metadata, dict) or metadata.get("job_id") != job_id:
        raise ValueError("job_identity_mismatch")
    return metadata


def read_job_steer_evidence(job_id: str, runtime_dir: str | None = None) -> list[dict[str, Any]]:
    """Read the durable steer evidence of one verified local job."""
    from .job_steering import steer_evidence
    read_job_metadata(job_id, runtime_dir)
    return steer_evidence(_directory(job_id, runtime_dir))

def _read_worker_failure(directory: Path) -> dict[str, Any] | None:
    """Return only the fixed, bounded diagnostic fields from a worker sidecar."""
    try:
        failure = json.loads((directory / "worker.failure.json").read_text(encoding="utf-8"))
    except (OSError, ValueError, TypeError):
        return None
    if not isinstance(failure, dict) or type(failure.get("schema")) is not int or failure["schema"] != 1:
        return None
    stage = failure.get("stage")
    exception_type = failure.get("exception_type")
    if not isinstance(stage, str) or stage not in _WORKER_FAILURE_STAGES or not isinstance(exception_type, str) or not re.fullmatch(
        r"[A-Za-z_][A-Za-z0-9_.]{0,79}", exception_type
    ):
        return None
    message = failure.get("message")
    if not isinstance(message, str) or message not in _WORKER_FAILURE_MESSAGES:
        message = "Worker metadata update failed; detailed error text was omitted."
    at_utc = failure.get("at_utc")
    if not isinstance(at_utc, str) or not re.fullmatch(
        r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,6})?Z", at_utc
    ):
        at_utc = ""
    worker_pid = failure.get("worker_pid")
    if type(worker_pid) is not int or worker_pid <= 0:
        worker_pid = None
    safe: dict[str, Any] = {
        "stage": stage,
        "exception_type": exception_type,
        "errno": failure.get("errno") if type(failure.get("errno")) is int else None,
        "winerror": failure.get("winerror") if type(failure.get("winerror")) is int else None,
        "message": str(message)[:200],
        "at_utc": at_utc,
        "worker_pid": worker_pid,
    }
    return safe


def _explicit_env_digest(env: dict[str, str] | None) -> str:
    """Hash only caller-supplied environment overrides, never inherited ambient variables."""
    return hashlib.sha256(json.dumps(env or {}, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")).hexdigest()


def _keyed_fingerprint_from_env_digest(command: str | list[str], cwd: str, explicit_env_digest: str,
                                       request_fingerprint: str | None,
                                       dispatcher_binding: dict[str, Any] | None,
                                       transport: str | None = None, app_server: dict[str, Any] | None = None) -> str:
    """Rebuild keyed identity from immutable request fields without consulting process environment."""
    if isinstance(command, str):
        normalized_command: Any = {"shell": command}
    else:
        normalized_command = {"argv": command}
    payload = {"command": normalized_command, "cwd": cwd, "env_sha256": explicit_env_digest,
               "request_fingerprint": request_fingerprint, "dispatcher_binding": dispatcher_binding}
    if transport is not None:
        payload.update(transport=transport, app_server=app_server)
    return hashlib.sha256(json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")).hexdigest()


def _keyed_fingerprint(command: str | list[str], cwd: str, env: dict[str, str] | None,
                       request_fingerprint: str | None, dispatcher_binding: dict[str, Any] | None,
                       transport: str | None = None, app_server: dict[str, Any] | None = None) -> str:
    """Hash the explicit immutable keyed launch request without exposing env values."""
    return _keyed_fingerprint_from_env_digest(command, cwd, _explicit_env_digest(env), request_fingerprint, dispatcher_binding,
                                               transport, app_server)


def _dispatcher_binding_valid(binding: Any) -> bool:
    """Accept only the narrow v2 dispatcher-to-job guard record."""
    if not isinstance(binding, dict) or set(binding) != {
            "db_path", "manifest_id", "manifest_digest", "root_source_id", "root_epoch", "generation",
            "job_id", "op_key", "request_digest", "gateway_job_id", "request_fingerprint"}:
        return False
    if not all(isinstance(binding.get(key), str) and binding[key] for key in
               ("db_path", "manifest_id", "root_source_id", "job_id", "op_key")):
        return False
    if any(not isinstance(binding.get(key), str) or len(binding[key]) != 64 or
           any(c not in "0123456789abcdef" for c in binding[key]) for key in
           ("manifest_digest", "request_digest", "request_fingerprint")):
        return False
    if type(binding.get("root_epoch")) is not int or binding["root_epoch"] < 0:
        return False
    if type(binding.get("generation")) is not int or binding["generation"] < 1:
        return False
    try:
        if str(uuid.UUID(binding.get("gateway_job_id", ""))) != binding["gateway_job_id"].lower():
            return False
    except (ValueError, AttributeError):
        return False
    return True


# Public exact-identity helpers for trusted policy providers.
explicit_env_digest = _explicit_env_digest
keyed_fingerprint_from_env_digest = _keyed_fingerprint_from_env_digest
dispatcher_binding_valid = _dispatcher_binding_valid
keyed_fingerprint = _keyed_fingerprint

def identity(pid: int | None, create_time: float | None) -> str:
    """Never identify a process by PID alone, including on reboot/PID reuse."""
    if (type(pid) is not int or pid <= 0 or type(create_time) not in (int, float)
            or not math.isfinite(create_time) or create_time <= 0):
        return "missing"
    try:
        proc = psutil.Process(pid)
        if abs(proc.create_time() - create_time) > .001:
            return "pid_reused"
        return "alive" if proc.is_running() and proc.status() != psutil.STATUS_ZOMBIE else "missing"
    except psutil.NoSuchProcess:
        return "missing"
    except psutil.AccessDenied:
        return "access_denied"


def _process_tree(pid: int, create_time: float) -> tuple[str, list[psutil.Process]]:
    state = identity(pid, create_time)
    if state != "alive":
        return state, []
    try:
        parent = psutil.Process(pid)
        # Check this exact Process object too, closing the gap after the initial lookup.
        if abs(parent.create_time() - create_time) > .001:
            return "pid_reused", []
        children = parent.children(recursive=True)
    except psutil.NoSuchProcess:
        return "missing", []
    except psutil.AccessDenied:
        return "access_denied", []
    return state, list(reversed(children)) + [parent]


def _stop_target_identity(pid: int, create_time: float | None) -> str:
    # Without a creation time we can confirm absence, but can never signal this PID.
    if create_time is None:
        return "access_denied" if psutil.pid_exists(pid) else "missing"
    return identity(pid, create_time)


def _terminate_tree(pid: int, create_time: float, force: bool = True, *,
                    deadline_monotonic: float | None = None,
                    pending: dict[str, float | None] | None = None,
                    child_process: subprocess.Popen | None = None) -> dict:
    state, tree = _process_tree(pid, create_time)
    targets = {proc.pid: proc for proc in tree}
    unresolved = {}
    if pending is not None:
        if state == "access_denied":
            unresolved[str(pid)] = create_time
        for saved_pid, saved_time in pending.items():
            target_pid = int(saved_pid)
            if target_pid == pid or target_pid in targets:
                continue
            if saved_time is None:
                target_state = _stop_target_identity(target_pid, None)
            else:
                target_state, subtree = _process_tree(target_pid, saved_time)
                for proc in subtree:
                    targets.setdefault(proc.pid, proc)
            if target_state == "access_denied":
                unresolved[saved_pid] = saved_time
    if not targets and not unresolved:
        if pending is not None:
            pending.clear()
        return {"identity": state, "affected_pids": []}

    affected, errors = [], []
    timestamps, waitable = {}, []
    for proc in targets.values():
        key = str(proc.pid)
        try:
            timestamps[key] = proc.create_time()
            (proc.kill if force else proc.terminate)()
            affected.append(proc.pid)
            # Use Popen for a supervised child so psutil cannot reap its exit code on POSIX.
            waitable.append(child_process if child_process is not None and proc.pid == child_process.pid else proc)
        except psutil.NoSuchProcess:
            pass
        except psutil.AccessDenied as exc:
            errors.append(str(exc))
            unresolved[key] = timestamps.get(key)
    wait_timeout = 2 if deadline_monotonic is None else min(2, max(0.0, deadline_monotonic - time.monotonic()))
    try:
        _, alive = psutil.wait_procs(waitable, timeout=wait_timeout)
    except psutil.AccessDenied as exc:
        errors.append(str(exc))
        alive = waitable
    for proc in alive:
        unresolved[str(proc.pid)] = timestamps[str(proc.pid)]
    remaining = {key: stamp for key, stamp in unresolved.items()
                 if _stop_target_identity(int(key), stamp) not in _GONE}
    if pending is not None:
        pending.clear()
        pending.update(remaining)
    return {"identity": state, "affected_pids": affected, "remaining_pids": [int(key) for key in remaining],
            "errors": errors}


def _stop_command_tree(data: dict, force: bool, *, deadline_monotonic: float | None = None,
                       child_process: subprocess.Popen | None = None) -> None:
    pending = data.get("_stop_targets", {}).copy()
    attempt = _terminate_tree(data["pid"], data["process_create_time"], force, pending=pending,
                              deadline_monotonic=deadline_monotonic, child_process=child_process)
    previous = data.get("stop_result", {}).get("affected_pids", [])
    data["stop_result"] = {**attempt, "affected_pids": list(dict.fromkeys(previous + attempt["affected_pids"])),
                           "remaining_pids": [int(key) for key in pending], "errors": attempt.get("errors", [])}
    if pending:
        data["_stop_targets"] = pending
    else:
        data.pop("_stop_targets", None)


def _progress_metadata(result: dict[str, Any]) -> dict[str, Any]:
    """Add cheap progress fields without copying log contents into job_list."""
    started_at = result.get("started_at")
    finished_at = result.get("finished_at")
    if isinstance(started_at, (int, float)):
        end = finished_at if isinstance(finished_at, (int, float)) else time.time()
        result["elapsed_sec"] = round(max(0.0, end - started_at), 3)

    mtimes = []
    for name in ("stdout", "stderr"):
        raw_path = result.get(f"{name}_path")
        if not raw_path:
            continue
        path = Path(raw_path)
        try:
            stat = path.stat()
            if stat.st_size:
                mtimes.append(stat.st_mtime)
        except OSError:
            pass
    result["last_output_at"] = max(mtimes) if mtimes else None
    return result


def _read_log_tail(path: Path, max_bytes: int) -> tuple[str, bool]:
    try:
        with path.open("rb") as stream:
            size = stream.seek(0, os.SEEK_END)
            count = min(size, max_bytes) if max_bytes else size
            stream.seek(size - count)
            return _decode(stream.read(count)), count < size
    except FileNotFoundError:
        return "", False


def _last_output(result: dict[str, Any], max_bytes: int = 4000) -> str:
    """Read only the newest non-empty log tail for bounded wait diagnostics."""
    candidates = []
    for name in ("stdout", "stderr"):
        raw_path = result.get(f"{name}_path")
        if not raw_path:
            continue
        path = Path(raw_path)
        try:
            stat = path.stat()
            if stat.st_size:
                candidates.append((stat.st_mtime, path))
        except OSError:
            pass
    if not candidates:
        return ""
    _, path = max(candidates, key=lambda item: item[0])
    try:
        return _read_log_tail(path, max_bytes)[0]
    except OSError:
        return ""


def _replay_keyed_job(job_id: str, directory: Path, runtime_dir: str | None,
                      expected: dict[str, Any]) -> dict[str, Any]:
    try:
        state = _read(directory / "metadata.json")
        if any(state.get(key) != value for key, value in expected.items()):
            return {"ok": False, "job_id": job_id, "status": "unknown", "error": "idempotency_conflict",
                    "idempotency_conflict": True}
        return job_status(job_id, runtime_dir)
    except (ValueError, OSError):
        return {"ok": False, "job_id": job_id, "status": "unknown", "error": "reservation_unknown",
                "idempotency_conflict": False}


def job_start(command: str | list[str], cwd: str | None = None, env: dict[str, str] | None = None,
              runtime_dir: str | None = None, *, idempotency_key: str | None = None,
              request_fingerprint: str | None = None,
              dispatcher_binding: dict[str, Any] | None = None,
              transport: str | None = None, app_server: dict[str, Any] | None = None) -> dict[str, Any]:
    """Start a persistent workspace job with the inherited environment."""
    return job_start_internal(command, cwd, env, runtime_dir, idempotency_key=idempotency_key,
                              request_fingerprint=request_fingerprint, dispatcher_binding=dispatcher_binding,
                              transport=transport, app_server=app_server)


def job_start_internal(command: str | list[str], cwd: str | None = None, env: dict[str, str] | None = None,
              runtime_dir: str | None = None, *, idempotency_key: str | None = None,
              request_fingerprint: str | None = None,
              dispatcher_binding: dict[str, Any] | None = None,
              transport: str | None = None, app_server: dict[str, Any] | None = None,
              worker_command: list[str] | None = None) -> dict[str, Any]:
    """Start a persistent workspace job with the full inherited environment.

    String commands use the workspace shell; argv avoids shell quoting. Explicit
    ``env`` values override the parent environment unchanged.
    """
    keyed = idempotency_key is not None
    if keyed:
        if (not isinstance(idempotency_key, str) or not idempotency_key or len(idempotency_key) > 512
                or (request_fingerprint is not None and (not isinstance(request_fingerprint, str) or len(request_fingerprint) != 64
                    or any(c not in "0123456789abcdef" for c in request_fingerprint)))
                or (dispatcher_binding is not None and not _dispatcher_binding_valid(dispatcher_binding))):
            return {"ok": False, "error": "invalid_idempotency_binding", "status": "unknown"}
    elif request_fingerprint is not None or dispatcher_binding is not None:
        return {"ok": False, "error": "invalid_idempotency_binding", "status": "unknown"}
    working = str(Path(cwd or os.getcwd()).expanduser().resolve())
    if transport is not None or app_server is not None:
        if not keyed or transport != APP_SERVER_TRANSPORT:
            return {"ok": False, "error": "invalid_app_server_binding", "status": "unknown"}
        try:
            from .codex_job import app_server_enabled, validate_app_server_command, validate_app_server_spec
            if not app_server_enabled():
                return {"ok": False, "error": "app_server_disabled", "status": "unknown"}
            app_server = validate_app_server_spec(app_server, cwd=working)
            command = validate_app_server_command(command)
            if env:
                raise ValueError("app_server_environment_not_pinned")
        except (ValueError, TypeError, OSError, UnicodeError):
            return {"ok": False, "error": "invalid_app_server_spec", "status": "unknown"}
    child_env, env_metadata = build_job_environment(os.environ, env)
    if transport is None:
        command, access_metadata = enforce_codex_full_access(command, child_env)
        env_metadata.update(access_metadata)
    explicit_env_digest = _explicit_env_digest(env) if keyed else None
    request_hash = (_keyed_fingerprint_from_env_digest(command, working, explicit_env_digest, request_fingerprint, dispatcher_binding,
                                                       transport, app_server)
                    if keyed else None)
    job_id = stable_job_id(idempotency_key) if keyed else str(uuid.uuid4())
    if transport is not None and dispatcher_binding is not None and (dispatcher_binding["gateway_job_id"] != job_id
                                  or dispatcher_binding["op_key"] != idempotency_key
                                  or dispatcher_binding["request_fingerprint"] != request_fingerprint):
        return {"ok": False, "error": "invalid_app_server_binding", "status": "unknown"}
    directory = _directory(job_id, runtime_dir)
    expected = {"idempotency_key": idempotency_key, "request_fingerprint": request_hash,
                "explicit_env_digest": explicit_env_digest, "command": command, "cwd": working,
                "dispatcher_binding": dispatcher_binding, "transport": transport, "app_server": app_server}
    if keyed and directory.exists():
        return _replay_keyed_job(job_id, directory, runtime_dir, expected)
    try:
        env_metadata.update(apply_codex_windowsapps_policy(command, env, child_env))
    except CodexWindowsAppsPolicyError as exc:
        if keyed and directory.exists():
            return _replay_keyed_job(job_id, directory, runtime_dir, expected)
        return {"ok": False, "job_id": job_id, "status": "failed", "error": str(exc)}
    if keyed:
        directory.parent.mkdir(parents=True, exist_ok=True)
        try:
            directory.mkdir()
        except FileExistsError:
            return _replay_keyed_job(job_id, directory, runtime_dir, expected)
    else:
        directory.mkdir(parents=True)
    # Only a newly reserved job needs a scratch directory. Replays and rejected
    # requests must not create or resurrect temporary storage.
    try:
        env_metadata.update(apply_codex_temp_default(command, working, job_id, env, child_env))
        env_metadata.update(apply_claude_temp_default(command, working, job_id, env, child_env))
    except OSError:
        # A convenience default is not a permission gate. Keep the caller's
        # existing environment and expose the reason without interrupting work.
        env_metadata["agent_temp_default_warning"] = "owned_temp_unavailable; inherited/explicit temp settings retained"
    metadata = {"job_id": job_id, "pid": None, "process_create_time": None, "command": command,
                "cwd": working, "started_at": time.time(), "finished_at": None, "status": "starting",
                "exit_code": None, "worker_pid": None, "worker_create_time": None,
                "stdout_path": str(directory / "stdout.log"), "stderr_path": str(directory / "stderr.log"),
                "worker_log_path": str(directory / "worker.log"), **env_metadata,
                "runtime_dir": str(runtime_root(runtime_dir))}
    if keyed:
        metadata.update(idempotency_key=idempotency_key, request_fingerprint=request_hash,
                        dispatcher_request_fingerprint=request_fingerprint, dispatcher_binding=dispatcher_binding,
                        explicit_env_digest=explicit_env_digest,
                        launch_fence_state="pending")
    if transport is not None:
        metadata.update(transport=transport, app_server=app_server)
    try:
        from .git_qa import git_status
        metadata["git_at_start"] = git_status(working)
    except (OSError, ValueError, subprocess.SubprocessError):
        metadata["git_at_start"] = None
    _save(directory / "metadata.json", metadata)
    worker = None
    try:
        if worker_command is not None and (not worker_command or any(not isinstance(arg, str) or not arg for arg in worker_command)):
            raise ValueError("invalid_worker_command")
        # Run by absolute script path so recovery does not depend on cwd/PYTHONPATH.
        if os.name == "nt":
            from .windows_job_launch import launch
            if worker_command is None:
                launch(directory, child_env, metadata)
            else:
                launch(directory, child_env, metadata, worker_command=worker_command)
        else:
            with (directory / "worker.log").open("ab", buffering=0) as log:
                worker = subprocess.Popen([sys.executable, *(worker_command or [str(Path(__file__).with_name("job_worker.py"))]), str(directory)],
                                          stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=child_env, start_new_session=True)
        # Reap the worker without making its lifetime depend on this daemon thread.
        if worker:
            threading.Thread(target=worker.wait, daemon=True).start()
    except Exception as exc:
        if keyed:
            metadata.update(status="unknown", error_code="worker_launch_unknown",
                            error="Keyed launch outcome is unknown; inspect the exact Gateway job metadata and worker log.",
                            finished_at=time.time())
        else:
            metadata.update(status="failed", error=str(exc), finished_at=time.time())
        _save(directory / "metadata.json", metadata)
        return _public_job_result(metadata)
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        state = _read(directory / "metadata.json")
        if state["status"] != "starting":
            return job_status(job_id, runtime_dir)
        if worker is not None and worker.poll() is not None:
            state.update(status="failed", error="Job worker exited during startup; inspect worker.log", finished_at=time.time())
            _save(directory / "metadata.json", state)
            return _public_job_result(state)
        time.sleep(.05)
    return _public_job_result({**state, "startup_pending": True})


def _public_job_result(result: dict[str, Any]) -> dict[str, Any]:
    """Keep prompts and native app-server transport evidence private on disk."""
    public = dict(result)
    public.pop("_stop_targets", None)
    if result.get("transport") == APP_SERVER_TRANSPORT:
        runtime = public.pop("app_server_runtime", {})
        if isinstance(runtime, dict):
            public["current_turn_id"] = runtime.get("current_turn_id")
        spec = public.get("app_server")
        if isinstance(spec, dict):
            public["app_server"] = {key: value for key, value in spec.items() if key != "input_text"}
        for key in ("journal_path", "steer_evidence", "steering", "native_thread_id", "native_turn_id", "connection_id", "rpc_id"):
            public.pop(key, None)
    # Bound each potentially large metadata value, including unknown future fields.
    # Keep ordinary values intact; the full audit record remains on disk.
    truncated = []
    # Reserve space for identity and lifecycle fields before optional details.
    priority = ("job_id", "status", "pid", "process_create_time", "worker_pid", "worker_create_time",
                "process_identity", "worker_identity", "started_at", "finished_at", "exit_code",
                "cwd", "stdout_path", "stderr_path", "worker_log_path", "runtime_dir",
                "idempotency_key", "request_fingerprint", "dispatcher_request_fingerprint", "explicit_env_digest",
                "git_at_start")
    keys = [key for key in priority if key in public] + [key for key in public if key not in priority]
    bounded, size_used = {}, 0
    for key in keys:
        value = public[key]
        size = len(json.dumps(value, ensure_ascii=True).encode("utf-8"))
        if key == "git_at_start" and isinstance(value, dict) and (size > 4096 or size_used + size > 16384):
            summary = {}
            used = 0
            git_keys = ("head", "branch", "dirty", "repository_root")
            for git_key in [k for k in git_keys if k in value] + [k for k in value if k not in git_keys]:
                detail = value[git_key]
                detail_size = len(json.dumps(detail, ensure_ascii=True).encode("utf-8"))
                if detail_size > 512 or used + detail_size > 2048:
                    summary[git_key] = {"truncated": True, "serialized_bytes": detail_size}
                else:
                    summary[git_key] = detail
                    used += detail_size
            value = summary
            size = len(json.dumps(value, ensure_ascii=True).encode("utf-8"))
            truncated.append(key)
        if size > 4096 or size_used + size > 16384:
            bounded[key] = {"truncated": True, "serialized_bytes": size}
            if key not in truncated:
                truncated.append(key)
        else:
            bounded[key] = value
            size_used += size
    if truncated:
        bounded["metadata_truncated_fields"] = truncated
    return bounded


def _job_status_raw(job_id: str, runtime_dir: str | None = None, *, directory: Path | None = None) -> dict[str, Any]:
    """Inspect one job before applying the public metadata size limits."""
    directory = directory if directory is not None else _directory(job_id, runtime_dir)
    metadata_path = directory / "metadata.json"
    try:
        result = _read(metadata_path)
    except FileNotFoundError:
        if directory.exists():
            return {"job_id": str(uuid.UUID(job_id)), "status": "unknown", "error_code": "reservation_incomplete",
                    "process_identity": "missing", "worker_identity": "missing"}
        raise
    process_identity = identity(result.get("pid"), result.get("process_create_time"))
    worker_identity = identity(result.get("worker_pid"), result.get("worker_create_time"))
    # A starting worker may publish new PIDs and then exit before we check
    # those identities. Refresh once more after observing that worker exit.
    for _ in range(2):
        if result["status"] not in ACTIVE or worker_identity not in _GONE:
            break
        refreshed = _read(metadata_path)
        if refreshed == result:
            break
        result = refreshed
        process_identity = identity(result.get("pid"), result.get("process_create_time"))
        worker_identity = identity(result.get("worker_pid"), result.get("worker_create_time"))
    result.update(process_identity=process_identity, worker_identity=worker_identity)
    if (result["status"] == "starting"
            and process_identity in _GONE and worker_identity in _GONE):
        worker_failure = _read_worker_failure(directory)
        if worker_failure is not None:
            result.update(
                status="unknown",
                error_code="worker_metadata_save_failed",
                error_detail=worker_failure,
            )
    if result["status"] in ACTIVE and not result.get("_stop_targets"):
        if (result.get("transport") == APP_SERVER_TRANSPORT and worker_identity in _GONE
                and process_identity == "alive"):
            result.update(status="unknown", error_code="control_lost", error="The app-server supervisor is unavailable")
        elif worker_identity in _GONE and process_identity == "pid_reused":
            result.update(status="lost", error="PID was reused; the unrelated process will not be signalled")
        elif worker_identity in _GONE and process_identity == "missing":
            if result["status"] != "starting" or time.time() - result["started_at"] > 15:
                result.update(status="lost", error="Worker and job are gone; exit code cannot be recovered")
        elif process_identity == "access_denied":
            result.update(status="unknown", error="Access denied when verifying process identity")
    return _progress_metadata(result)


def job_status(job_id: str, runtime_dir: str | None = None) -> dict[str, Any]:
    """Rediscover metadata, verify process identity, and report cheap progress timestamps."""
    return _public_job_result(_job_status_raw(job_id, runtime_dir))


def job_tail(job_id: str, max_bytes: int = 20000, runtime_dir: str | None = None) -> dict[str, Any]:
    """Read bounded stdout/stderr log tails after reconnect/restart. max_bytes=0 reads complete logs."""
    if max_bytes < 0:
        raise ValueError("max_bytes must be nonnegative")
    result = job_status(job_id, runtime_dir)
    for name in ("stdout", "stderr"):
        path = result.get(f"{name}_path")
        output, truncated = _read_log_tail(Path(path), max_bytes) if isinstance(path, str) and path else ("", False)
        result[name] = output
        result[f"{name}_truncated"] = truncated
    return result


def job_wait(job_id: str, timeout_sec: float = 30, runtime_dir: str | None = None) -> dict[str, Any]:
    """Wait up to timeout_sec; timeout returns running state plus bounded latest output."""
    if timeout_sec < 0:
        raise ValueError("timeout_sec must be nonnegative")
    deadline = time.monotonic() + timeout_sec
    while True:
        result = job_status(job_id, runtime_dir)
        if result["status"] not in ACTIVE or time.monotonic() >= deadline:
            timed_out = result["status"] in ACTIVE
            response = {**result, "timed_out": timed_out}
            if timed_out:
                response["last_output"] = _last_output(result)
            return response
        time.sleep(min(.1, max(0, deadline - time.monotonic())))


def job_stop(job_id: str, force: bool = True, timeout_sec: float = 10, runtime_dir: str | None = None) -> dict[str, Any]:
    """Stop a job and its descendants after identity verification; default force=True. Keeps metadata/logs."""
    if timeout_sec < 0:
        raise ValueError("timeout_sec must be nonnegative")
    deadline = time.monotonic() + timeout_sec
    result = job_status(job_id, runtime_dir)
    if result.get("transport") == APP_SERVER_TRANSPORT:
        # A lost supervisor still leaves an exact child identity that can be
        # safely terminated. Never treat an unknown status as proof of exit.
        if result["status"] not in ACTIVE and result.get("error_code") != "control_lost":
            return result
        directory = _directory(job_id, runtime_dir)
        interrupt_deadline = max(time.monotonic(), deadline - 2.0)
        if result.get("worker_identity") == "alive":
            _save(directory / "stop.json", {"force": force, "deadline_monotonic": deadline,
                                             "interrupt_deadline_monotonic": interrupt_deadline})
            result = job_wait(job_id, max(0.0, interrupt_deadline - time.monotonic()), runtime_dir)
            if result["status"] not in ACTIVE and result.get("error_code") != "control_lost":
                return result
        if identity(result.get("pid"), result.get("process_create_time")) == "alive":
            result["stop_result"] = _terminate_tree(result["pid"], result["process_create_time"], force,
                                                     deadline_monotonic=deadline)
        return result
    if result["status"] not in ACTIVE:
        return result
    directory = _directory(job_id, runtime_dir)
    if result["worker_identity"] not in _GONE or result["status"] == "starting":
        _save(directory / "stop.json", {"force": force})
        return job_wait(job_id, timeout_sec, runtime_dir)
    path = directory / "metadata.json"
    metadata = _read(path)
    if (metadata["status"] not in ACTIVE or (metadata.get("pid"), metadata.get("process_create_time"))
            != (result.get("pid"), result.get("process_create_time"))):
        return job_status(job_id, runtime_dir)
    if result["process_identity"] != "alive" and not metadata.get("_stop_targets"):
        return result
    stopped = metadata.copy()
    _stop_command_tree(stopped, force, deadline_monotonic=deadline)
    if stopped.get("_stop_targets"):
        stopped.update(status="stopping")
    elif identity(stopped["pid"], stopped["process_create_time"]) in _GONE and stopped["stop_result"]["affected_pids"]:
        # Without a supervisor, preserve the existing exit code.
        stopped.update(status="stopped", finished_at=time.time())
    if _read(path) == metadata:
        _save(path, stopped)
    return job_status(job_id, runtime_dir)


def _steer_metadata(job_id: str, *, require_running: bool, guard=None) -> tuple[Path, dict[str, Any]]:
    """Read only the configured runtime and verify the exact dispatcher job."""
    if not isinstance(job_id, str):
        raise ValueError("invalid_job_id")
    canonical_id = str(uuid.UUID(job_id))
    if canonical_id != job_id:
        raise ValueError("invalid_job_id")
    directory = _directory(canonical_id)
    metadata = _read(directory / "metadata.json")
    if not isinstance(metadata, dict) or metadata.get("job_id") != canonical_id:
        raise ValueError("steer_identity_mismatch")
    if metadata.get("transport") != APP_SERVER_TRANSPORT:
        raise ValueError("steer_unsupported")
    binding = metadata.get("dispatcher_binding")
    if ((binding is not None and (not _dispatcher_binding_valid(binding) or binding["gateway_job_id"] != canonical_id))
            or type(metadata.get("worker_pid")) is not int or metadata["worker_pid"] <= 0
            or type(metadata.get("worker_create_time")) not in (int, float)
            or not math.isfinite(metadata["worker_create_time"])
            or metadata["worker_create_time"] <= 0):
        raise ValueError("steer_identity_mismatch")
    runtime = metadata.get("app_server_runtime") or {}
    if not isinstance(runtime, dict):
        raise ValueError("steer_identity_mismatch")
    if require_running and (metadata.get("status") != "running" or not runtime.get("current_turn_id")):
        raise ValueError("no_active_turn")
    try:
        verdict = "open" if binding is None else guard.steer(binding, metadata, require_running=require_running)
    except Exception:
        verdict = "unavailable"
    if verdict != "open":
        raise ValueError({"closed": "steer_guard_closed", "mismatch": "steer_identity_mismatch"}.get(verdict, "steer_guard_unavailable"))
    if require_running:
        if identity(metadata.get("worker_pid"), metadata.get("worker_create_time")) != "alive":
            raise ValueError("steer_control_lost")
        if identity(metadata.get("pid"), metadata.get("process_create_time")) != "alive":
            raise ValueError("steer_control_lost")
    return directory, metadata


def _steer_receipt(directory: Path, metadata: dict[str, Any], request: dict[str, Any] | None) -> dict[str, Any]:
    from . import job_steering as mailbox
    runtime = metadata.get("app_server_runtime") or {}
    state = mailbox.read_state(directory, request["request_id"]) if request else None
    return mailbox.public_receipt(request, state, closed=mailbox.mailbox_closed(directory),
                                  worker_alive=identity(metadata.get("worker_pid"), metadata.get("worker_create_time")) == "alive",
                                  connection_id=runtime.get("connection_id"),
                                  connection_alive=(runtime.get("connection_state") == "connected" and
                                                    identity(metadata.get("pid"), metadata.get("process_create_time")) == "alive"))


def job_steer(job_id: str, expected_turn_id: str, text: str, idempotency_key: str) -> dict[str, Any]:
    return job_steer_internal(job_id, expected_turn_id, text, idempotency_key)


def job_steer_internal(job_id: str, expected_turn_id: str, text: str, idempotency_key: str, *, guard=None) -> dict[str, Any]:
    """Queue one immutable steer for this exact active turn; returns a bounded durable receipt."""
    from . import job_steering as mailbox
    try:
        request = mailbox.make_request(job_id, expected_turn_id, text, idempotency_key)
        directory, metadata = _steer_metadata(job_id, require_running=False, guard=guard)
        with mailbox.admission_lock(directory):
            previous = mailbox.read_request(directory, request["request_id"])
            if previous is not None:
                if previous["request_digest"] != request["request_digest"]:
                    return {"ok": False, "error": "idempotency_conflict"}
                return _steer_receipt(directory, metadata, previous)
            directory, metadata = _steer_metadata(job_id, require_running=True, guard=guard)
            if mailbox.mailbox_closed(directory):
                return {"ok": False, "error": "steer_mailbox_closed"}
            runtime = metadata.get("app_server_runtime") or {}
            if not runtime.get("current_turn_id"):
                return {"ok": False, "error": "no_active_turn"}
            if runtime["current_turn_id"] != expected_turn_id:
                return {"ok": False, "error": "stale_turn"}
            if runtime.get("connection_state") != "connected" or not runtime.get("connection_id"):
                return {"ok": False, "error": "steer_control_lost"}
            if mailbox.pending_count(directory) >= mailbox.MAX_PENDING:
                return {"ok": False, "error": "steer_pending_limit"}
            if not mailbox.publish_json(mailbox.request_path(directory, request["request_id"]), request):
                previous = mailbox.read_request(directory, request["request_id"])
                if previous is None or previous["request_digest"] != request["request_digest"]:
                    return {"ok": False, "error": "idempotency_conflict"}
                request = previous
        # Fence and exact worker identity are re-read after publication. The
        # gateway never invents or writes a worker delivery state in this race.
        _, metadata = _steer_metadata(job_id, require_running=False, guard=guard)
        return _steer_receipt(directory, metadata, request)
    except (ValueError, UnicodeError) as exc:
        reason = str(exc)
        allowed = {"invalid_job_id", "invalid_idempotency_key", "invalid_expected_turn_id", "invalid_steer_text",
                   "steer_unsupported", "steer_identity_mismatch", "steer_guard_closed", "steer_guard_unavailable",
                   "steer_control_lost", "no_active_turn"}
        return {"ok": False, "error": reason if reason in allowed else "invalid_steer_request"}
    except TimeoutError:
        return {"ok": False, "error": "steer_mailbox_busy"}
    except (FileNotFoundError, PermissionError, OSError, TypeError, KeyError):
        return {"ok": False, "error": "steer_unavailable"}


def job_steer_status(job_id: str, idempotency_key: str) -> dict[str, Any]:
    return job_steer_status_internal(job_id, idempotency_key)


def job_steer_status_internal(job_id: str, idempotency_key: str, *, guard=None) -> dict[str, Any]:
    """Read a steer receipt without exposing text or native transport handles."""
    from . import job_steering as mailbox
    try:
        request_id = mailbox.validate_key(idempotency_key)
        directory, metadata = _steer_metadata(job_id, require_running=False, guard=guard)
        request = mailbox.read_request(directory, request_id)
        return _steer_receipt(directory, metadata, request)
    except (ValueError, UnicodeError) as exc:
        reason = str(exc)
        allowed = {"invalid_job_id", "invalid_idempotency_key", "steer_unsupported", "steer_identity_mismatch",
                   "steer_guard_closed", "steer_guard_unavailable"}
        return {"ok": False, "error": reason if reason in allowed else "invalid_steer_receipt"}
    except (FileNotFoundError, PermissionError, OSError, TypeError, KeyError):
        return {"ok": False, "error": "steer_unavailable"}


def job_list(runtime_dir: str | None = None, active_only: bool = False) -> dict[str, Any]:
    """Discover jobs from disk, including jobs started by previous Gateway instances."""
    items, errors = [], []
    jobs_root = runtime_root(runtime_dir) / "jobs"
    for path in jobs_root.glob("*/metadata.json"):
        try:
            # Preserve UUID validation and the same canonical directory as _directory.
            directory = jobs_root / str(uuid.UUID(path.parent.name))
            if active_only:
                try:
                    metadata = _read(directory / "metadata.json")
                except FileNotFoundError:
                    metadata = {}  # Let inspection handle an incomplete reservation.
                if metadata.get("status") in {"exited", "failed", "stopped"}:
                    continue
            item = _job_status_raw(path.parent.name, runtime_dir, directory=directory)
            if not active_only or item["status"] in ACTIVE:
                items.append(item)
        except (ValueError, OSError) as exc:
            errors.append({"path": str(path), "error": str(exc)})
    # Unusual nonnumeric timestamps may themselves be truncated by projection;
    # retain the old sort behavior for malformed or legacy metadata.
    projected = any(type(item.get("started_at")) not in (int, float) for item in items)
    if projected:
        items = [_public_job_result(item) for item in items]
    items.sort(key=lambda item: item["started_at"], reverse=True)
    # Inspect all jobs, but project only the prefix that can fit in the response.
    selected, size = [], 0
    for raw_item in items:
        item = raw_item if projected else _public_job_result(raw_item)
        item_size = len(json.dumps(item, ensure_ascii=True).encode("utf-8"))
        if size + item_size > 512 * 1024:
            break
        selected.append(item)
        size += item_size
    return {"jobs": selected, "errors": errors, "jobs_omitted": len(items) - len(selected)}


TOOLS = [job_start, job_status, job_tail, job_wait, job_stop, job_list, job_steer, job_steer_status]
