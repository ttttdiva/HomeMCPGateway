"""Supervise a local authenticated MCP HTTP server with safe console status output.

The backend writes stdout/stderr only to files. Do not echo secret-bearing
request paths, headers, or exception text into the visible terminal.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack
import json
import os
import socket
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

from remote_http_config import PORTS, connector_url, resolve_origin
from remote_quick_tunnel import quick_tunnel


def _stamp() -> str:
    return datetime.now().strftime("%Y-%m-%d %H:%M:%S")


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.5):
            return True
    except OSError:
        return False


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Visible, safe-status MCP HTTP supervisor")
    parser.add_argument("--label", required=True)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--python", required=True)
    parser.add_argument("--entry", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--stderr-log", required=True)
    parser.add_argument("--heartbeat-seconds", type=int, default=60)
    parser.add_argument("--public-service", choices=PORTS)
    parser.add_argument("backend_args", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    if not 1 <= args.port <= 65535 or args.heartbeat_seconds < 5:
        parser.error("Invalid port or heartbeat interval.")
    backend_args = args.backend_args[1:] if args.backend_args[:1] == ["--"] else args.backend_args
    command = [args.python, args.entry]
    # 任意指定された別サーバーや限定プロファイルには適用しない。
    for script, mode in (("gateway_muse_http.py", "http"), ("gateway_gemini_http.py", "gemini")):
        if Path(args.entry).resolve() == Path(__file__).resolve().with_name(script):
            from native_runtime import selected
            native = selected()
            if native:
                command = [str(native), mode]
            break
    stdout_log = Path(args.log)
    stderr_log = Path(args.stderr_log)
    if not stdout_log.parent.is_dir() or not stderr_log.parent.is_dir():
        raise SystemExit("Server log directory is missing.")

    print(f"[{_stamp()}] [{args.label}] Starting MCP HTTP server on 127.0.0.1:{args.port}", flush=True)
    print(f"[{_stamp()}] [{args.label}] Logs: {stdout_log} | errors: {stderr_log}", flush=True)
    if _port_open(args.port):
        print(f"[{_stamp()}] [{args.label}] ERROR | Port {args.port} is already in use; refusing duplicate start.", flush=True)
        return 1

    child: subprocess.Popen[bytes] | None = None
    connection = stdout_log.parent / "connection.json" if args.public_service else None
    resources = ExitStack()
    tunnel = None
    info = None
    try:
        if args.public_service:
            connection.unlink(missing_ok=True)
            origin = resolve_origin()
            mode = "existing"
            if origin is None:
                print(f"[{_stamp()}] [{args.label}] Allocating Cloudflare Quick Tunnel...", flush=True)
                origin, tunnel = resources.enter_context(quick_tunnel(args.port, stdout_log.parent))
                mode = "quick"
            info = {"service": args.public_service, "mode": mode, "public_origin": origin,
                    "local_port": args.port}
            if args.public_service == "gemini":
                backend_args += ["--public-origin", origin]
                info["url"] = connector_url("gemini", origin)
            else:
                # Reuse the existing local credential initializer. It preserves
                # credentials and writes the current URL to the private handoff.
                subprocess.run([args.python, str(Path(__file__).with_name("init_claude_mcp_secrets.py")),
                                "--state-root", str(stdout_log.parent.resolve()),
                                "--service", args.public_service, "--public-origin", origin], check=True)
                info["connector_file"] = str(stdout_log.parent / "secrets" / "connector.txt")
                if args.public_service == "muse":
                    info["url"] = connector_url("muse", origin)
            print(f"[{_stamp()}] [{args.label}] Public origin ({mode}): {origin}", flush=True)
            if mode == "quick":
                print("Quick Tunnel URL changes when the tunnel restarts; reconnect the AI app if needed.", flush=True)
        with stdout_log.open("wb") as out, stderr_log.open("wb") as err:
            creationflags = subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0
            child = subprocess.Popen(
                [*command, *backend_args],
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=err,
                creationflags=creationflags,
            )
            last_ready: bool | None = None
            last_report = 0.0
            while child.poll() is None:
                if tunnel is not None and tunnel.poll() is not None:
                    print(f"[{_stamp()}] [{args.label}] Quick Tunnel stopped; restarting service.", flush=True)
                    return 1
                ready = _port_open(args.port)
                now = time.monotonic()
                if last_ready is None or ready != last_ready:
                    state = "READY" if ready else "WAITING"
                    print(f"[{_stamp()}] [{args.label}] {state} | port={args.port}", flush=True)
                    if ready and connection is not None:
                        tmp = connection.with_suffix(".tmp")
                        tmp.write_text(json.dumps(info, indent=2, ensure_ascii=False)+"\n", encoding="utf-8")
                        tmp.replace(connection)
                    elif connection is not None:
                        connection.unlink(missing_ok=True)
                    last_ready = ready
                    last_report = now
                elif now - last_report >= args.heartbeat_seconds:
                    state = "READY" if ready else "WAITING"
                    print(f"[{_stamp()}] [{args.label}] heartbeat | state={state} | port={args.port}", flush=True)
                    last_report = now
                time.sleep(2)

            exit_code = child.wait()
            print(f"[{_stamp()}] [{args.label}] STOPPED | exit={exit_code} | error log: {stderr_log}", flush=True)
            return exit_code
    except KeyboardInterrupt:
        print(f"[{_stamp()}] [{args.label}] Interrupted; stopping server.", flush=True)
        return 130
    finally:
        try:
            if child is not None and child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)
        finally:
            if connection is not None:
                connection.unlink(missing_ok=True)
            resources.close()


if __name__ == "__main__":
    sys.exit(main())
