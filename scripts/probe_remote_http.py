"""Check the local/public HTTP MCP endpoints without printing credentials."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import time

import httpx

from remote_http_config import (
    ROOT, STATES, PORTS, GEMINI_MCP_PATH, GEMINI_OAUTH_PATH, GEMINI_PRM_PATH,
    GEMINI_AS_METADATA, connector_url, normalize_origin, resolve_origin,
)


def connection_info(service: str, root: Path = ROOT) -> dict:
    state = root / STATES[service]
    file = state / "connection.json"
    origin = resolve_origin(root=root)
    if origin:
        return {"public_origin": origin, "mode": "existing"}
    if file.exists():
        info = json.loads(file.read_text(encoding="utf-8"))
        if info.get("service") != service or info.get("local_port") != PORTS[service]:
            raise ValueError("Invalid connection state; restart the service")
        return {"public_origin": normalize_origin(info["public_origin"]), "mode": info["mode"]}
    raise ValueError("Connection URL not ready; inspect the service startup log")


def probe(service: str, origin: str, state: Path, *, local: bool = False) -> None:
    base = f"http://127.0.0.1:{PORTS[service]}" if local else origin
    headers = {"User-Agent": "HomeMCPGateway-Setup/1.0", "Accept": "application/json, text/event-stream"}
    with httpx.Client(timeout=8, follow_redirects=False, headers=headers) as c:
        if service == "gemini":
            prm = c.get(base + GEMINI_PRM_PATH)
            if prm.status_code != 200:
                raise RuntimeError(f"Gemini discovery HTTP {prm.status_code}")
            prm_data = prm.json()
            resource = origin + GEMINI_MCP_PATH
            issuer = origin + GEMINI_OAUTH_PATH
            if prm_data.get("resource") != resource or issuer not in prm_data.get("authorization_servers", []):
                raise RuntimeError("Gemini resource/issuer mismatch; restart with configured public origin")
            meta = c.get(base + GEMINI_AS_METADATA + GEMINI_OAUTH_PATH)
            if meta.status_code != 200 or meta.json().get("issuer") != issuer:
                raise RuntimeError(f"Gemini authorization discovery mismatch (HTTP {meta.status_code})")
            path = GEMINI_MCP_PATH
        elif service == "muse":
            path = "/muse-bearer/mcp"
        else:
            from gateway_muse_http import _read_secret_file
            key = _read_secret_file((state / "secrets/path.secret").resolve())
            path = "/claude-mcp/" + key + "/mcp"
        response = c.post(base + path, json={
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                       "clientInfo": {"name": "setup", "version": "1"}},
        })
        if response.status_code != 401:
            raise RuntimeError(f"Expected authentication challenge (401), got HTTP {response.status_code}")
        if service == "gemini" and "resource_metadata=" not in response.headers.get("www-authenticate", ""):
            raise RuntimeError("Gemini authentication discovery challenge missing")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--services", nargs="+", choices=PORTS, default=list(PORTS))
    p.add_argument("--wait-seconds", type=int, default=60)
    p.add_argument("--local-only", action="store_true")
    args = p.parse_args()
    failed = False
    for service in dict.fromkeys(args.services):
        try:
            deadline = time.monotonic() + max(0, args.wait_seconds)
            state = ROOT / STATES[service]
            while True:
                try:
                    info = connection_info(service)
                    origin = info["public_origin"]
                    probe(service, origin, state, local=True)
                    if not args.local_only:
                        probe(service, origin, state)
                    break
                except (httpx.HTTPError, ValueError, RuntimeError, OSError) as exc:
                    if time.monotonic() >= deadline:
                        if isinstance(exc, httpx.HTTPError):
                            raise RuntimeError(type(exc).__name__) from None
                        raise
                    time.sleep(2)
            endpoint = connector_url(service, origin) if service != "claude" else "see private connector.txt"
            print(f"{service}: {'local' if args.local_only else 'local + public HTTPS'} OK; {endpoint}")
        except (httpx.HTTPError, ValueError, RuntimeError, OSError) as exc:
            # Never include an HTTP exception's URL (Claude uses a private path).
            message = type(exc).__name__ if isinstance(exc, httpx.HTTPError) else str(exc)
            print(f"{service}: NOT READY ({message})")
            failed = True
    if failed:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
