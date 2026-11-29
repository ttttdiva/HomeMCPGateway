"""Launch a Cloudflare Quick Tunnel when no stable public origin is configured."""
from __future__ import annotations

from contextlib import contextmanager
import os
from pathlib import Path
import subprocess
import time

from remote_http_config import QUICK_URL, cloudflared_executable, normalize_origin


def stop_process(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def _windows_tunnel_job(process):
    # Tie only cloudflared to the launcher lifetime. Do not attach the Gateway
    # server or its independently managed CLI jobs to this Windows job object.
    if os.name != "nt":
        return None
    import win32api
    import win32con
    import win32job

    job = win32job.CreateJobObject(None, "")
    try:
        info = win32job.QueryInformationJobObject(job, win32job.JobObjectExtendedLimitInformation)
        info["BasicLimitInformation"]["LimitFlags"] |= win32job.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        win32job.SetInformationJobObject(job, win32job.JobObjectExtendedLimitInformation, info)
        handle = win32api.OpenProcess(win32con.PROCESS_SET_QUOTA | win32con.PROCESS_TERMINATE, False, process.pid)
        try:
            win32job.AssignProcessToJobObject(job, handle)
        finally:
            handle.Close()
        return job
    except BaseException:
        job.Close()
        raise


@contextmanager
def quick_tunnel(port: int, state: Path, timeout: float = 90, *, executable: str | None = None):
    state.mkdir(parents=True, exist_ok=True)
    logfile = state / "cloudflared-quick.log"
    config = state / "cloudflared-quick.yml"
    # An explicit empty config avoids accidentally using a user's named tunnel.
    config.write_text("{}\n", encoding="utf-8")
    process = None
    job = None
    try:
        with logfile.open("wb") as log:
            process = subprocess.Popen(
                [executable or cloudflared_executable(), "tunnel", "--config", str(config),
                 "--no-autoupdate", "--url", f"http://127.0.0.1:{port}"],
                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                env={k:v for k,v in os.environ.items() if not k.upper().startswith(("TUNNEL_", "CONTROL_PLANE_"))},
                creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
            )
            job = _windows_tunnel_job(process)
            deadline = time.monotonic() + timeout
            origin = None
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise RuntimeError(f"Cloudflared exited; inspect {logfile}")
                # Current cloudflared prints the allocated hostname in its startup log.
                match = QUICK_URL.search(logfile.read_text(encoding="utf-8", errors="replace"))
                if match:
                    origin = normalize_origin(match.group(0))
                    break
                time.sleep(0.25)
            if not origin:
                raise RuntimeError(f"Quick Tunnel URL allocation timed out; inspect {logfile}")
            yield origin, process
    finally:
        try:
            if process is not None:
                stop_process(process)
        finally:
            if job is not None:
                job.Close()
