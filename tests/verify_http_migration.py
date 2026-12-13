"""Muse / Claude 用の実行ファイルを一時資格情報、実 ACL、動的ポートで検証する。"""
from __future__ import annotations

import argparse
import asyncio
from contextlib import contextmanager
from datetime import datetime, timedelta
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
from time import monotonic, sleep

import httpx
import httpx2
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client
import ntsecuritycon
import win32api
import win32con
import win32file
import win32security as security


ROOT = Path(__file__).resolve().parents[1]
CATALOG = json.loads((ROOT / "crates/core/src/catalog.json").read_text(encoding="utf-8"))
PROTOCOLS = ("2025-03-26", "2025-06-18", "2025-11-25")
ALIAS = "/muse-bearer/mcp"


def require(condition, label):
    if not condition:
        raise AssertionError(label)


def attributes(owner_only):
    # 所有者と ACL は生成時に指定し、既存のファイルや親の ACL は変更しない。
    process = security.OpenProcessToken(win32api.GetCurrentProcess(), security.TOKEN_QUERY)
    try:
        owner = security.GetTokenInformation(process, security.TokenUser)[0]
    finally:
        process.Close()
    acl = security.ACL()
    acl.AddAccessAllowedAceEx(security.ACL_REVISION, 0, ntsecuritycon.FILE_ALL_ACCESS, owner)
    if not owner_only:
        other = security.CreateWellKnownSid(security.WinWorldSid, None)
        acl.AddAccessAllowedAceEx(security.ACL_REVISION, 0, ntsecuritycon.FILE_GENERIC_READ, other)
    descriptor = security.SECURITY_DESCRIPTOR()
    descriptor.SetSecurityDescriptorOwner(owner, False)
    descriptor.SetSecurityDescriptorDacl(True, acl, False)
    protected = security.SE_DACL_PROTECTED
    descriptor.SetSecurityDescriptorControl(protected, protected)
    result = security.SECURITY_ATTRIBUTES()
    result.SECURITY_DESCRIPTOR = descriptor
    return result


def credentials(folder, invalid=None):
    win32file.CreateDirectory(str(folder), attributes(invalid != "directory"))
    key, token = secrets.token_hex(32), secrets.token_urlsafe(48)
    for name, value in (("path.secret", key), ("token.secret", token)):
        handle = win32file.CreateFile(
            str(folder / name), win32con.GENERIC_WRITE, 0, attributes(invalid != name),
            win32con.CREATE_NEW, 0, None,
        )
        try:
            win32file.WriteFile(handle, value.encode("ascii"))
        finally:
            handle.Close()
    return key, token


@contextmanager
def server(exe, work, service, invalid=None):
    work.mkdir()
    folder = work / "secrets"
    key, token = credentials(folder, invalid)
    audit = work / "audit.jsonl"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    require(port not in (8765, 8766, 8767), "常駐ポートは使えません")
    cmd = [
        exe, "http", "--secret-dir", folder, "--audit", audit, "--port", str(port),
        "--host", "127.0.0.1", "--prefix", f"/{service}-mcp",
    ]
    if service == "muse":
        cmd.append("--enable-muse-bearer-only")
    environment = dict(
        os.environ, TEMP=str(work), TMP=str(work), TMPDIR=str(work),
        HOME_MCP_TOOL_LOG="0", HOME_MCP_RUNTIME_DIR=str(work / "runtime"),
        PYTHONDONTWRITEBYTECODE="1", CONTROL_PLANE_API_KEY="QA-canary", OPENAI_ADMIN_KEY="QA-canary",
    )
    environment.pop("HOME_MCP_PROFILE", None)
    log = work / "process.log"
    with log.open("wb") as output, subprocess.Popen(
        cmd, env=environment, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=output,
        stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
    ) as proc:
        try:
            if invalid:
                require(proc.wait(timeout=15) != 0, "不正な ACL で起動")
                require(b"invalid_secret_acl" in log.read_bytes(), "ACL による起動拒否が未確認")
                yield None
            else:
                deadline = monotonic() + 20
                while True:
                    require(proc.poll() is None, f"{service} 起動失敗")
                    try:
                        with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                            break
                    except OSError:
                        require(monotonic() < deadline, f"{service} 起動待ち時間超過")
                        sleep(0.05)
                yield f"http://127.0.0.1:{port}", key, token, audit
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=10)
    for file in (log, audit):
        if file.exists():
            data = file.read_bytes()
            require(key.encode() not in data and token.encode() not in data, "秘密情報のログ出力")


async def sdk_call(url, auth, work):
    async with httpx2.AsyncClient(headers=auth, trust_env=False, timeout=10) as http:
        async with streamable_http_client(url, http_client=http) as streams:
            async with ClientSession(*streams[:2]) as session:
                await session.initialize()
                tools = (await session.list_tools()).tools
                require([t.name for t in tools] == [t["name"] for t in CATALOG["tools"]], "SDK のツール一覧")
                value = await session.call_tool("path_info", {"path": str(work)})
                require(not value.is_error and value.structured_content["is_dir"], "SDK でのツール実行")


def verify_split_body(base, path):
    # 認証拒否の直後に同じ接続を使うクライアント。ヘッダーと本文の到着を分ける。
    from http.client import HTTPConnection
    port = int(base.rsplit(":", 1)[1])
    c = HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        for route, code in [("/unknown", 404), (path, 401)] * 6:
            c.putrequest("POST", route)
            c.putheader("Content-Type", "application/json")
            c.putheader("Content-Length", "2")
            c.endheaders()
            sleep(.02)
            c.send(b"{}")
            response = c.getresponse()
            require(response.status == code and response.read(), "分割受信時の拒否応答")
    finally:
        c.close()


def verify_route(client, url, auth, work, expected):
    for headers in [[], [("Authorization", "Bearer invalid")], list(auth.items()) * 2]:
        response = client.post(url, headers=headers, json={})
        require(response.status_code == 401 and response.text == "unauthorized", "認証失敗の処理")

    def rpc(method, params, seq=None):
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if seq is not None:
            msg["id"] = seq
        response = client.post(url, headers=headers, json=msg)
        require(response.headers.get("cache-control") == "no-store, no-transform", "変換防止ヘッダー")
        require("content-encoding" not in response.headers, "圧縮されている応答")
        require("mcp-session-id" not in response.headers, "不要なセッション割当")
        if seq is None:
            require(response.status_code == 202 and not response.content, "初期化通知の受理")
            return
        require(response.status_code == 200, f"{method} HTTP {response.status_code}")
        require(response.headers.get("content-length") == str(len(response.content)), "応答長")
        data = response.json()
        require(data["id"] == seq and data["jsonrpc"] == "2.0", "RPC 形式")
        return data

    for protocol in PROTOCOLS:
        headers = dict(auth)
        if protocol == PROTOCOLS[0]:
            headers["Mcp-Session-Id"] = "diagnostic-session"
        info = rpc("initialize", {
            "protocolVersion": protocol, "capabilities": {},
            "clientInfo": {"name": "gateway-http-qa", "version": "1"},
        }, 1)["result"]
        require(info["serverInfo"]["name"] == "Home MCP Gateway", "サーバー名")
        require(info["protocolVersion"] == protocol, f"プロトコル交渉 {protocol}")
        headers["MCP-Protocol-Version"] = protocol
        rpc("notifications/initialized", {})
        listing = rpc("tools/list", {}, 2)["result"]["tools"]
        require(listing == CATALOG["tools"], "カタログの公開契約")
        result = rpc("tools/call", {"name": "path_info", "arguments": {"path": str(work)}}, 3)["result"]
        require(result["isError"] is False and result["structuredContent"]["is_dir"], "実ディレクトリの確認")
        require(json.loads(result["content"][0]["text"]) == result["structuredContent"], "テキスト内容の一致")
        result = rpc("tools/call", {"name": "read_text", "arguments": {"path": str(work / "absent")}}, 4)["result"]
        require(result["isError"] is True and result["content"], "存在しないファイルのエラー")
        expected.extend([("path_info", "ok"), ("read_text", "error")])

    for name in ("CONTROL_PLANE_API_KEY", "OPENAI_ADMIN_KEY"):
        result = rpc("tools/call", {"name": "get_environment", "arguments": {"name": name}}, 5)["result"]
        require(result["structuredContent"]["value"] is None, "管理用の環境変数が露出")
        expected.append(("get_environment", "ok"))
    asyncio.run(asyncio.wait_for(sdk_call(url, auth, work), timeout=30))
    expected.append(("path_info", "ok"))


def verify_service(exe, work, service):
    with server(exe, work, service) as (base, key, token, audit), httpx.Client(
        trust_env=False, timeout=15,
        headers={"Accept": "application/json, text/event-stream", "Accept-Encoding": "gzip"},
    ) as client:
        auth = {"Authorization": f"Bearer {token}"}
        routes = [f"/{service}-mcp/{key}/mcp"]
        rejected = ["/", f"/{service}-mcp/wrong/mcp"]
        if service == "muse":
            routes.append(ALIAS)
            rejected.append(f"/claude-mcp/{key}/mcp")
        else:
            rejected.extend([ALIAS, f"/muse-mcp/{key}/mcp"])
        for path in rejected:
            response = client.post(base + path, headers=auth, json={})
            require(response.status_code == 404 and response.text == "not found", "未登録の経路")
        verify_split_body(base, routes[0])
        expected = []
        for path in routes:
            verify_route(client, base + path, auth, work, expected)
        records = [json.loads(line) for line in audit.read_text(encoding="utf-8").splitlines()]
        require([(r["tool"], r["result"]) for r in records] == expected, "監査件数または結果の不一致")
        for record in records:
            require(set(record) == {"tool", "timestamp", "result"}, "監査に余分な情報")
            date = datetime.fromisoformat(record["timestamp"].replace("Z", "+00:00"))
            require(date.utcoffset() == timedelta(), "監査時刻が UTC 以外")
        # 起動後に監査先が使えなくなったら、副作用を起こす前に拒否する。
        audit.rename(work / "saved.jsonl")
        audit.mkdir()
        marker = work / "forbidden"
        try:
            failure = client.post(base + routes[0], headers=auth, json={
                "jsonrpc": "2.0", "method": "tools/call", "id": 7,
                "params": {"name": "write_text", "arguments": {"path": str(marker), "text": "x"}},
            }).json()
            require(not marker.exists(), "監査不能時に書き込みが発生")
            require(failure["error"]["code"] == -32603, "監査不能時の RPC エラー")
            require(failure["error"]["message"] == "audit_sink_unavailable", "監査不能時の理由")
        finally:
            audit.rmdir()
            (work / "saved.jsonl").rename(audit)
    print(f"{service} の {len(routes)} 経路で {len(PROTOCOLS)} 版、SDK と監査 {len(expected)} 件を確認")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    exe = parser.parse_args().exe.resolve(strict=True)
    base = ROOT / ".local/tmp"
    configured = Path(os.environ.get("TEMP", ""))
    parent = configured if configured.is_relative_to(base) and ".." not in configured.parts else base
    require(parent.resolve() == parent and parent.is_relative_to(base), "一時ディレクトリのリンクを拒否")
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="http-migration-", dir=parent) as directory:
        work = Path(directory)
        for invalid in ("directory", "path.secret", "token.secret"):
            with server(exe, work / invalid, "muse", invalid):
                pass
        print("所有者以外に許可されたディレクトリ、パス、トークンを拒否")
        for service in ("muse", "claude"):
            verify_service(exe, work / service, service)


if __name__ == "__main__":
    main()
