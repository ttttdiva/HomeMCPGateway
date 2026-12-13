"""稼働中の固定 HTTP コネクターを読み取り操作で確認する。経路も資格情報も出力しない。"""
from __future__ import annotations

import argparse
import json
import logging

import httpx

from remote_http_config import PORTS, ROOT, STATES, require_origin
from gateway_muse_http import _read_secret_file


def verify(service: str, public: bool) -> int:
    state = ROOT / STATES[service]
    base = f"http://127.0.0.1:{PORTS[service]}"
    if public:
        base = require_origin()
        connection = json.loads((state / "connection.json").read_text("utf-8"))
        if (connection.get("service"), connection.get("public_origin"), connection.get("mode")) != (
            service, base, "existing"
        ):
            raise RuntimeError("origin_mismatch")
    path = "/muse-bearer/mcp"
    if service == "claude":
        path = "/claude-mcp/" + _read_secret_file(state / "secrets/path.secret") + "/mcp"
    token = _read_secret_file(state / "secrets/token.secret", token=True)
    expected = json.loads((ROOT / "crates/core/src/catalog.json").read_text("utf-8"))["tools"]
    url = base + path
    headers = {"Accept": "application/json, text/event-stream", "User-Agent": "HomeMCPGateway/1.0"}
    with httpx.Client(timeout=15, follow_redirects=False, trust_env=False, headers=headers) as client:
        if client.post(url, json={}).status_code != 401:
            raise RuntimeError("challenge_failed")
        client.headers["Authorization"] = f"Bearer {token}"

        def request(seq, method, params):
            response = client.post(url, json={"jsonrpc": "2.0", "id": seq, "method": method, "params": params})
            response.raise_for_status()
            data = response.json()
            if data.get("id") != seq or "result" not in data or data["result"].get("isError"):
                raise RuntimeError("invalid_result")
            return data["result"]

        info = request(1, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                       "clientInfo": {"name": "migration-check", "version": "1"}})
        if info["serverInfo"]["name"] != "Home MCP Gateway" or request(2, "tools/list", {})["tools"] != expected:
            raise RuntimeError("catalog_mismatch")
        pid = request(3, "tools/call", {"name": "tool_log_info", "arguments": {}})["structuredContent"]["gateway_pid"]
        result = request(4, "tools/call", {"name": "read_text", "arguments": {"path": "VERSION"}})
        if result["structuredContent"]["text"].strip() != (ROOT / "VERSION").read_text().strip():
            raise RuntimeError("version_mismatch")
        return pid


if __name__ == "__main__":
    logging.disable(logging.CRITICAL)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("service", choices=["muse", "claude"])
    parser.add_argument("--https", action="store_true", help="設定済みの固定 HTTPS 経路も照合")
    options = parser.parse_args()
    try:
        pid = verify(options.service, False)
        print(f"{options.service} local OK pid={pid}")
        if options.https:
            if verify(options.service, True) != pid:
                raise RuntimeError("different_backend")
            print(f"{options.service} HTTPS OK pid={pid}")
    except Exception as exc:
        code = exc.response.status_code if isinstance(exc, httpx.HTTPStatusError) else type(exc).__name__
        raise SystemExit(f"{options.service} failed ({code})") from None
