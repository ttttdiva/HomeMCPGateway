"""隔離した SQLite で旧版と Rust 版を往復し、Gemini の認可と MCP 接続を検証する。"""
from __future__ import annotations

import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import logging
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
from time import monotonic, sleep
from urllib.parse import parse_qs, urlsplit

import httpx
from starlette.testclient import TestClient

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "scripts"))
import test_gemini_http as legacy
from init_gemini_mcp_secrets import initialize


def child_environment(work: Path):
    env = dict(
        os.environ, TEMP=str(work), TMP=str(work), TMPDIR=str(work),
        HOME_MCP_TOOL_LOG="0", HOME_MCP_RUNTIME_DIR=str(work / "runtime"),
        PYTHONDONTWRITEBYTECODE="1",
    )
    env.pop("HOME_MCP_PROFILE", None)
    return env


@contextmanager
def serving(exe: Path, work: Path):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    assert port not in (8765, 8766, 8767)
    cmd = [
        exe, "gemini", "--state-root", work, "--port", str(port),
        "--public-origin", legacy.ORIGIN,
    ]
    with (work / "process.log").open("ab") as log, subprocess.Popen(
        cmd, cwd=ROOT, env=child_environment(work), stdin=subprocess.DEVNULL, stdout=log,
        stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
    ) as process:
        try:
            with httpx.Client(base_url=f"http://127.0.0.1:{port}", timeout=12, trust_env=False) as http:
                deadline = monotonic() + 20
                while True:
                    assert process.poll() is None, "Gemini の起動に失敗"
                    try:
                        metadata = http.get(legacy.g.PRM_PATH)
                    except httpx.TransportError:
                        assert monotonic() < deadline, "Gemini の起動待ち時間を超過"
                        sleep(0.05)
                        continue
                    assert metadata.status_code == 200 and metadata.json()["resource"] == legacy.RESOURCE
                    break
                yield http
        finally:
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
                raise


def authorize(http, client):
    response = legacy.auth(http, client)
    assert response.status_code == 302
    location = response.headers["location"]
    assert location.startswith(legacy.ISSUER + "/consent?")
    return location


def approve(http, location, owner):
    page = legacy.consent(http, location, owner)
    assert owner not in page.text
    callback = legacy.consent_callback(page)
    fields = parse_qs(urlsplit(callback).query)
    assert fields["state"] == ["test-state"]
    return fields["code"][0]


def exchange(http, client, code):
    params = dict(grant_type="authorization_code", code=code, redirect_uri=legacy.CALLBACK)
    assert legacy.token(http, client, **params, code_verifier="z" * 64).status_code == 400
    issued = legacy.token(http, client, **params, code_verifier=legacy.VERIFIER)
    assert issued.status_code == 200
    assert legacy.token(http, client, **params, code_verifier=legacy.VERIFIER).status_code == 400
    return issued.json()


def check_mcp(http, access, audit):
    assert legacy.rpc(http).status_code == 401
    assert legacy.rpc(http, access).status_code == 200
    listed = legacy.rpc(http, access, "tools/list", {"cursor": None})
    assert listed.status_code == 200
    assert "no-transform" in listed.headers["cache-control"]
    names = [t["name"] for t in listed.json()["result"]["tools"]]
    assert names == [tool.name for tool in legacy.g.gateway_mcp._tool_manager.list_tools()]

    def check(i):
        resp = legacy.rpc(http, access, "tools/call", {
            "name": "path_info", "arguments": {"path": str(audit.parent)},
        }, i)
        assert resp.status_code == 200
        result = resp.json()["result"]
        assert not result.get("isError") and result["structuredContent"]["is_dir"]

    with ThreadPoolExecutor(max_workers=15) as pool:
        list(pool.map(check, range(1, 16)))
    records = [json.loads(line) for line in audit.read_text(encoding="utf-8").splitlines()]
    assert [(r["tool"], r["result"]) for r in records] == [("path_info", "ok")] * 15
    print(f"Gemini のツール {len(names)} 件、15 並列実行と監査を確認")


def verify(exe: Path, work: Path):
    initialize(work)
    db = work / "secrets/oauth.sqlite3"
    owner = (work / "secrets/approval.secret").read_text(encoding="ascii")
    audit = work / "gemini-audit.jsonl"
    provider = legacy.g.Provider(legacy.g.Store(db), owner, legacy.ORIGIN)

    # 同意待ち、コード発行済み、トークン発行済みの三つの時点で切り替える。
    with TestClient(legacy.g.build_app(db, owner, audit, legacy.ORIGIN)) as old:
        client = legacy.register(old).json()
        grant = exchange(old, client, approve(old, authorize(old, client), owner))
        old_pending = authorize(old, client)
        old_code = approve(old, authorize(old, client), owner)
    with serving(exe, work) as new:
        exchange(new, client, old_code)
        exchange(new, client, approve(new, old_pending, owner))
        check_mcp(new, grant["access_token"], audit)
        refreshed = legacy.token(new, client, grant_type="refresh_token", refresh_token=grant["refresh_token"])
        assert refreshed.status_code == 200
        assert refreshed.json()["refresh_token"] == grant["refresh_token"]
        access = refreshed.json()["access_token"]
        new_client = legacy.register(new).json()
        issued = exchange(new, new_client, approve(new, authorize(new, new_client), owner))
        new_pending = authorize(new, new_client)
        new_code = approve(new, authorize(new, new_client), owner)

    with TestClient(legacy.g.build_app(db, owner, audit, legacy.ORIGIN)) as old:
        exchange(old, new_client, new_code)
        exchange(old, new_client, approve(old, new_pending, owner))
        assert legacy.rpc(old, access).status_code == 200
        assert legacy.rpc(old, issued["access_token"]).status_code == 200
        record = asyncio.run(provider.get_client(new_client["client_id"]))
        assert record and asyncio.run(provider.load_refresh_token(record, issued["refresh_token"]))
    print("旧版と Rust 版の双方向で同意待ち、認可コード、トークンを継承")

    with serving(exe, work) as new:
        assert legacy.rpc(new, access).status_code == 200
        result = new.post(legacy.g.OAUTH_PATH + "/revoke", data={
            "client_id": client["client_id"], "client_secret": client["client_secret"],
            "token": grant["refresh_token"], "token_type_hint": "refresh_token",
        })
        assert result.status_code == 200
        assert legacy.rpc(new, grant["access_token"]).status_code == 401
        assert legacy.rpc(new, access).status_code == 401
        assert legacy.rpc(new, issued["access_token"]).status_code == 200
    assert not asyncio.run(provider.load_access_token(access))
    assert not asyncio.run(provider.load_access_token(grant["access_token"]))
    logs = (work / "process.log").read_bytes() + audit.read_bytes()
    for secret in (owner, client["client_secret"], new_client["client_secret"], access,
                   grant["access_token"], grant["refresh_token"], issued["access_token"],
                   issued["refresh_token"], old_code, new_code):
        assert secret.encode() not in logs, "資格情報のログ出力"
    print("Rust 再起動、同じ系列のみの失効、旧版への反映とログを確認")
    # 一時 DB に残した別系列も、既存の CLI による全失効で消えること。
    subprocess.run(
        [exe, "gemini", "--state-root", work, "--revoke-all"], cwd=ROOT,
        env=child_environment(work), stdin=subprocess.DEVNULL,
        check=True, timeout=15, capture_output=True, creationflags=subprocess.CREATE_NO_WINDOW,
    )
    assert not asyncio.run(provider.load_access_token(issued["access_token"]))
    assert not asyncio.run(provider.get_client(new_client["client_id"]))


def main():
    if not __debug__:
        raise RuntimeError("検証には Python の assert が必要です")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    exe = parser.parse_args().exe.resolve(strict=True)
    base = ROOT / ".local/tmp"
    configured = Path(os.environ.get("TEMP", ""))
    parent = configured if configured.is_relative_to(base) and ".." not in configured.parts else base
    assert parent.resolve() == parent and parent.is_relative_to(base), "一時ディレクトリのリンクを拒否"
    parent.mkdir(parents=True, exist_ok=True)
    # httpx 既定のリクエストログには一時の同意 ID も入る。
    logging.disable(logging.CRITICAL)
    with tempfile.TemporaryDirectory(prefix="gemini-migration-", dir=parent) as directory:
        verify(exe, Path(directory))


if __name__ == "__main__":
    main()
