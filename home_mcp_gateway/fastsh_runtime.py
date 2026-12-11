"""Resident fastsh MCP client and tool bridge for Home MCP Gateway.

Maintains a persistent ``fastsh.exe mcp`` stdio subprocess so repeated commands,
built-ins (rg, fd, awk, jq, sed, diff, outline, slice, fetch, ...), parallel
batches, and background sessions reuse fastsh's 64 MB live-invalidated RAM
cache and 150 ms orphan-pipe close without spawning a shell per call.
"""
from __future__ import annotations

import atexit
from concurrent.futures import Future
import hashlib
import io
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import threading
import time
from typing import Any


_DISABLED_VALUES = {"0", "false", "no", "off"}
_PROTOCOL_VERSION = "2024-11-05"
_INIT_TIMEOUT_SEC = 10.0
_DEFAULT_CALL_TIMEOUT_SEC = 120.0
_RESTART_LOCK = threading.Lock()


def is_fastsh_enabled() -> bool:
    raw = os.environ.get("HOME_MCP_FASTSH_ENABLED", "1").strip().lower()
    return raw not in _DISABLED_VALUES


def find_fastsh_binary() -> str | None:
    if not is_fastsh_enabled():
        return None
    configured = os.environ.get("HOME_MCP_FASTSH_PATH", "").strip()
    if configured:
        p = Path(configured).expanduser()
        return str(p) if p.is_file() else None
    found = shutil.which("fastsh")
    if found:
        return found
    local_app_data = os.environ.get("LOCALAPPDATA", "").strip()
    if local_app_data:
        candidate = Path(local_app_data) / "fastsh" / "fastsh.exe"
        if candidate.is_file():
            return str(candidate)
    return None


def _environment_digest(env: dict[str, str]) -> bytes:
    encoded = json.dumps(env, sort_keys=True, separators=(",", ":")).encode("ascii")
    return hashlib.sha256(encoded).digest()


class FastshUnavailableError(RuntimeError):
    """Raised when fastsh is disabled or its executable cannot be located."""


class FastshRuntimeError(RuntimeError):
    """Raised when the resident fastsh MCP server fails or times out."""


class _FastshTimeoutError(FastshRuntimeError):
    pass


class _ResidentFastshClient:
    """Thread-safe JSON-RPC stdio client for a single resident ``fastsh mcp`` process."""

    def __init__(self, root: str | None = None) -> None:
        self._root = root
        self._lock = threading.Lock()
        self._proc: subprocess.Popen[bytes] | None = None
        self._writes: queue.SimpleQueue[tuple[bytes, Future[None]] | None] | None = None
        self._next_id = 1
        self._pending: dict[int, tuple[subprocess.Popen[bytes], queue.Queue[dict[str, Any]]]] = {}
        self._pending_lock = threading.Lock()
        self._reader_failed_proc: subprocess.Popen[bytes] | None = None
        self._stderr_tail: list[str] = []
        self._started_at: float | None = None
        self._version: str | None = None
        self._environment: bytes | None = None

    @property
    def pid(self) -> int | None:
        proc = self._proc
        if proc is not None and proc.poll() is None:
            return proc.pid
        return None

    def is_running(self) -> bool:
        with self._pending_lock:
            proc = self._proc
            return proc is not None and proc is not self._reader_failed_proc and proc.poll() is None

    def _start_locked(self) -> None:
        exe = find_fastsh_binary()
        if not exe:
            raise FastshUnavailableError(
                "fastsh executable not found (set HOME_MCP_FASTSH_PATH or install to %LOCALAPPDATA%\\fastsh\\fastsh.exe)"
            )
        args = [exe, "mcp"]
        if self._root:
            args.extend(["--root", self._root])

        kwargs: dict[str, Any] = {}
        if os.name == "nt":
            flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
            flags |= getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
            if flags:
                kwargs["creationflags"] = flags

        env = os.environ.copy()
        proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
            env=env,
            **kwargs,
        )
        writes: queue.SimpleQueue[tuple[bytes, Future[None]] | None] = queue.SimpleQueue()
        with self._pending_lock:
            self._proc = proc
            self._writes = writes
            self._reader_failed_proc = None
        self._started_at = time.time()
        self._version = None
        self._environment = _environment_digest(env)
        self._stderr_tail = []

        threading.Thread(
            target=self._read_stdout_loop,
            args=(proc,),
            name="fastsh-mcp-stdout",
            daemon=True,
        ).start()

        threading.Thread(
            target=self._read_stderr_loop,
            args=(proc,),
            name="fastsh-mcp-stderr",
            daemon=True,
        ).start()

        threading.Thread(
            target=self._write_loop,
            args=(proc.stdin, writes),
            name="fastsh-mcp-stdin",
            daemon=True,
        ).start()

        try:
            init_resp = self._send_rpc_locked(
                "initialize",
                {
                    "protocolVersion": _PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "home-mcp-gateway", "version": "1.0.0"},
                },
                timeout_sec=_INIT_TIMEOUT_SEC,
            )
            if "error" in init_resp:
                raise FastshRuntimeError(f"fastsh initialize failed: {init_resp['error']}")
            server_info = (init_resp.get("result") or {}).get("serverInfo") or {}
            if isinstance(server_info, dict) and isinstance(server_info.get("version"), str):
                self._version = server_info["version"]
            self._send_payload(proc, b'{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}\n',
                               _INIT_TIMEOUT_SEC)
        except Exception:
            self._close_locked()
            raise

    def _read_stdout_loop(self, proc: subprocess.Popen[bytes]) -> None:
        stdout = proc.stdout
        if stdout is None:
            return
        # Raw pipe readline reads byte by byte on Windows.
        reader = io.BufferedReader(stdout) if isinstance(stdout, io.RawIOBase) else stdout
        try:
            while True:
                line = reader.readline()
                if not line:
                    break
                text = line.decode("utf-8", errors="replace").strip()
                if not text:
                    continue
                try:
                    msg = json.loads(text)
                except json.JSONDecodeError:
                    continue
                if isinstance(msg, dict) and type(msg.get("id")) is int:
                    req_id = msg.get("id")
                    with self._pending_lock:
                        entry = self._pending.get(req_id)
                        if entry is not None and entry[0] is proc:
                            self._pending.pop(req_id, None)
                        else:
                            entry = None
                    if entry is not None:
                        entry[1].put(msg)
        except (OSError, ValueError):
            pass
        finally:
            # Wake any pending callers if the process exited unexpectedly.
            with self._pending_lock:
                if self._proc is proc:
                    self._reader_failed_proc = proc
                ids = [key for key, entry in self._pending.items() if entry[0] is proc]
                waiters = [self._pending.pop(key)[1] for key in ids]
            for waiter in waiters:
                waiter.put({"_eof": True})

    def _read_stderr_loop(self, proc: subprocess.Popen[bytes]) -> None:
        stderr = proc.stderr
        if stderr is None:
            return
        try:
            while True:
                line = stderr.readline()
                if not line:
                    break
                text = line.decode("utf-8", errors="replace").rstrip()
                if text:
                    self._stderr_tail.append(text)
                    if len(self._stderr_tail) > 20:
                        self._stderr_tail = self._stderr_tail[-20:]
        except (OSError, ValueError):
            pass

    def _write_loop(self, stream: Any, writes: queue.SimpleQueue[tuple[bytes, Future[None]] | None]) -> None:
        while (item := writes.get()) is not None:
            payload, written = item
            if written.set_running_or_notify_cancel():
                try:
                    self._write_all(stream, payload)
                except (OSError, ValueError) as exc:
                    written.set_exception(exc)
                else:
                    written.set_result(None)

    def _send_payload(self, proc: subprocess.Popen[bytes], payload: bytes, timeout_sec: float) -> None:
        written: Future[None] = Future()
        with self._pending_lock:
            if self._writes is None or proc is not self._proc or self._reader_failed_proc is proc:
                raise FastshRuntimeError("fastsh process is not running")
            self._writes.put((payload, written))
        try:
            try:
                written.result(timeout=timeout_sec)
            except TimeoutError as exc:
                if written.cancel():
                    raise _FastshTimeoutError("fastsh request timed out before dispatch") from exc
                # A partial record makes this stream unusable. Terminating this
                # generation unblocks the writer without replaying the request.
                if not written.done():
                    raise FastshRuntimeError("fastsh stdin write timed out") from exc
                written.result()
        except (OSError, ValueError) as exc:
            raise FastshRuntimeError(f"failed writing to fastsh stdin: {exc}") from exc

    @staticmethod
    def _write_all(stream: Any, payload: bytes) -> None:
        remaining = memoryview(payload)
        while remaining:
            written = stream.write(remaining)
            if written is None or written <= 0:
                raise OSError("fastsh stdin write made no progress")
            remaining = remaining[written:]

    def _send_rpc_locked(self, method: str, params: dict[str, Any], timeout_sec: float,
                         proc: subprocess.Popen[bytes] | None = None) -> dict[str, Any]:
        proc = proc if proc is not None else self._proc
        if proc is None or proc.stdin is None or proc.poll() is not None:
            raise FastshRuntimeError("fastsh process is not running")
        deadline = time.monotonic() + timeout_sec
        waiter: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=1)
        with self._pending_lock:
            req_id = self._next_id
            self._next_id += 1
        payload = (json.dumps(
            {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params},
            ensure_ascii=False,
        ) + "\n").encode("utf-8")
        with self._pending_lock:
            if proc is not self._proc or self._reader_failed_proc is proc:
                raise FastshRuntimeError("fastsh process is not running")
            self._pending[req_id] = (proc, waiter)
        try:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise _FastshTimeoutError("fastsh request timed out before dispatch")
            self._send_payload(proc, payload, remaining)
            resp = waiter.get(timeout=max(0.0, deadline - time.monotonic()))
        except queue.Empty as exc:
            raise _FastshTimeoutError(f"fastsh RPC '{method}' timed out after {timeout_sec:.1f}s") from exc
        finally:
            with self._pending_lock:
                self._pending.pop(req_id, None)

        if resp.get("_eof"):
            tail = "; ".join(self._stderr_tail[-3:])
            raise FastshRuntimeError(f"fastsh process exited unexpectedly{(': ' + tail) if tail else ''}")
        return resp

    def call_tool(self, name: str, arguments: dict[str, Any], *, timeout_sec: float | None = None) -> dict[str, Any]:
        effective_timeout = timeout_sec if timeout_sec and timeout_sec > 0 else _DEFAULT_CALL_TIMEOUT_SEC
        with self._lock:
            if not self.is_running():
                self._close_locked()
                self._start_locked()
            proc = self._proc
        start = time.monotonic()
        try:
            resp = self._send_rpc_locked(
                "tools/call", {"name": name, "arguments": arguments},
                timeout_sec=effective_timeout, proc=proc,
            )
        except _FastshTimeoutError:
            # A timeout does not prove the worker died or that the operation stopped.
            raise
        except FastshRuntimeError:
            with self._lock:
                if self._proc is proc:
                    self._close_locked()
            # Dispatch may already have executed; never replay it automatically.
            raise
        duration = time.monotonic() - start
        if "error" in resp:
            raise FastshRuntimeError(f"fastsh tool '{name}' RPC error: {resp['error']}")
        result = resp.get("result") or {}
        content = result.get("content") or []
        text = "\n".join(item.get("text", "") for item in content
                         if isinstance(item, dict) and item.get("type") == "text")
        is_error = bool(result.get("isError", False))
        return {
            "ok": not is_error, "is_error": is_error, "text": text,
            "duration_sec": round(duration, 6), "backend": "fastsh",
            "pid": proc.pid if proc is not None else None,
        }

    def _close_locked(self) -> None:
        with self._pending_lock:
            proc = self._proc
            self._proc = None
            if self._writes is not None:
                self._writes.put(None)
                self._writes = None
        self._started_at = None
        self._version = None
        self._environment = None
        if proc is None:
            return
        if proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=2.0)
            except Exception:
                try:
                    proc.kill()
                    proc.wait(timeout=2.0)
                except Exception:
                    pass
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass

    def close(self) -> None:
        with self._lock:
            self._close_locked()

    def environment_matches(self, pid: int) -> bool:
        with self._lock:
            return self.pid == pid and self._environment == _environment_digest(os.environ.copy())


_DEFAULT_CLIENT = _ResidentFastshClient()


def close_all() -> None:
    """Terminate the resident fastsh MCP worker cleanly."""
    _DEFAULT_CLIENT.close()


def fastsh_environment_matches(pid: int) -> bool:
    """Check whether a result came from a worker with the Gateway's current environment."""
    return _DEFAULT_CLIENT.environment_matches(pid)


atexit.register(close_all)


def fastsh_status() -> dict[str, Any]:
    enabled = is_fastsh_enabled()
    exe = find_fastsh_binary()
    return {
        "enabled": enabled,
        "available": bool(exe),
        "path": exe,
        "running": _DEFAULT_CLIENT.is_running(),
        "pid": _DEFAULT_CLIENT.pid,
        "server_version": _DEFAULT_CLIENT._version,
        "started_at": _DEFAULT_CLIENT._started_at,
    }


def _strip_none(mapping: dict[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in mapping.items() if v is not None}


def fastsh_run(
    cmd: str,
    cwd: str | None = None,
    timeout_ms: int | None = None,
    compact: bool = False,
    max_output_bytes: int | None = None,
) -> dict[str, Any]:
    """Run a single POSIX/bash command via the resident fastsh MCP server.

    Supports 50+ zero-spawn Rust built-ins (rg, fd, awk, jq, sed, diff, outline,
    slice, fetch, stat, du, wc, sort, uniq, xargs, compact, ...) with a 64 MB
    live-invalidated RAM cache and 150 ms orphan-pipe hang protection.
    """
    args = _strip_none({
        "cmd": cmd,
        "cwd": cwd,
        "timeout_ms": timeout_ms,
        "compact": compact,
        "max_output_bytes": max_output_bytes,
    })
    rpc_timeout = (timeout_ms / 1000.0 + 15.0) if timeout_ms and timeout_ms > 0 else _DEFAULT_CALL_TIMEOUT_SEC
    return _DEFAULT_CLIENT.call_tool("run", args, timeout_sec=rpc_timeout)


def fastsh_run_batch(
    cmds: list[str] | None = None,
    jobs: list[dict[str, Any]] | None = None,
    cwd: str | None = None,
    timeout_ms: int | None = None,
    max_concurrency: int | None = None,
    max_output_bytes: int | None = None,
    compact: bool = False,
    fail_fast: bool = False,
) -> dict[str, Any]:
    """Run multiple independent or DAG-dependent commands in parallel via resident fastsh.

    Pass either ``cmds`` (list of command strings sharing ``cwd``) or ``jobs``
    (list of objects with ``cmd`` and optional ``id``, ``cwd``, ``timeout_ms``,
    ``after``, ``after_any`` using ``$OUT_<id>`` / ``$FILE_<id>``). Enforces a
    compact total response budget (default 8800 bytes with spill to %TEMP%).
    """
    args = _strip_none({
        "cmds": cmds,
        "jobs": jobs,
        "cwd": cwd,
        "timeout_ms": timeout_ms,
        "max_concurrency": max_concurrency,
        "max_output_bytes": max_output_bytes,
        "compact": compact,
        "fail_fast": fail_fast,
    })
    rpc_timeout = (timeout_ms / 1000.0 + 30.0) if timeout_ms and timeout_ms > 0 else max(_DEFAULT_CALL_TIMEOUT_SEC, 180.0)
    return _DEFAULT_CLIENT.call_tool("run_batch", args, timeout_sec=rpc_timeout)


def fastsh_session(
    action: str,
    id: str | None = None,
    cmd: str | None = None,
    cwd: str | None = None,
    input: str | None = None,
    wait_ms: int | None = None,
    wait_for: str | None = None,
    timeout_ms: int | None = None,
) -> dict[str, Any]:
    """Manage long-running background processes or REPL sessions via resident fastsh.

    Actions: ``start``, ``read``, ``write``, ``kill``. Supports ``wait_for``
    regex or ``port:<N>`` readiness checks.
    """
    args = _strip_none({
        "action": action,
        "id": id,
        "cmd": cmd,
        "cwd": cwd,
        "input": input,
        "wait_ms": wait_ms,
        "wait_for": wait_for,
        "timeout_ms": timeout_ms,
    })
    rpc_timeout = (timeout_ms / 1000.0 + 15.0) if timeout_ms and timeout_ms > 0 else 60.0
    return _DEFAULT_CLIENT.call_tool("session", args, timeout_sec=rpc_timeout)


TOOLS = [fastsh_run, fastsh_run_batch, fastsh_session]
