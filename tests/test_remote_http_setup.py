from __future__ import annotations

import asyncio
import json
from pathlib import Path
import re
import sys

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import remote_http_config as cfg
from register_gemini_oauth_client import register_manual_client
from gateway_gemini_http import Store, Provider, SCOPES

CALLBACK = "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-example"


@pytest.fixture(autouse=True)
def clear_env(monkeypatch):
    for key in ("HOME_MCP_PUBLIC_ORIGIN", "HOME_MCP_DDNS_HOST", "HOME_MCP_CLOUDFLARED_PATH"):
        monkeypatch.delenv(key, raising=False)


def test_origin_precedence_and_quick_fallback(tmp_path, monkeypatch):
    assert cfg.resolve_origin(root=tmp_path) is None
    (tmp_path/".env").write_text("HOME_MCP_DDNS_HOST=ddns.example.com\n", encoding="utf-8")
    assert cfg.resolve_origin(root=tmp_path) == "https://ddns.example.com"
    (tmp_path/".env").write_text("HOME_MCP_DDNS_HOST=ddns.example.com\nHOME_MCP_PUBLIC_ORIGIN=https://public.example.com/\n", encoding="utf-8")
    assert cfg.resolve_origin(root=tmp_path) == "https://public.example.com"
    monkeypatch.setenv("HOME_MCP_PUBLIC_ORIGIN", "https://env.example.com")
    assert cfg.resolve_origin(root=tmp_path) == "https://env.example.com"
    assert cfg.resolve_origin("https://explicit.example.com:8443/", root=tmp_path) == "https://explicit.example.com:8443"
    assert cfg.normalize_origin("https://EXAMPLE.COM:443") == "https://example.com"
    for invalid in ("http://example.com", "https://x:y@example.com", "https://example.com/mcp",
                    "https://example.com?foo=bar", "https://example.com:99999"):
        with pytest.raises(ValueError):
            cfg.normalize_origin(invalid)


def test_named_tunnel_routes_and_no_external_repo(tmp_path):
    cred = tmp_path/"tunnel.json"
    cred.write_text("{}", encoding="utf-8")
    tunnel = "01234567-89ab-cdef-0123-456789abcdef"
    data = cfg.named_tunnel_config("https://mcp.example.com", tunnel, cred, ["gemini","muse","claude","gemini"])
    assert data["tunnel"] == tunnel
    assert len(data["ingress"]) == 4
    assert data["ingress"][-1] == {"service":"http_status:404"}
    paths = {
        "gemini": [cfg.GEMINI_MCP_PATH, cfg.GEMINI_PRM_PATH,
                   cfg.GEMINI_AS_METADATA+cfg.GEMINI_OAUTH_PATH,
                   cfg.GEMINI_OAUTH_PATH+cfg.GEMINI_AS_METADATA,
                   *[cfg.GEMINI_OAUTH_PATH+"/"+s for s in ("authorize","token","consent","register","revoke")]],
        "muse": ["/muse-bearer/mcp","/muse-mcp/"+"a"*64+"/mcp"],
        "claude": ["/claude-mcp/"+"b"*64+"/mcp"],
    }
    for svc, expected in paths.items():
        for path in expected:
            matches = [rule["service"] for rule in data["ingress"][:-1] if re.fullmatch(rule["path"],path)]
            assert matches == [f"http://127.0.0.1:{cfg.PORTS[svc]}"]
    assert not any(re.fullmatch(rule["path"],"/admin") for rule in data["ingress"][:-1])
    assert cfg.connector_url("gemini","https://test.trycloudflare.com") == "https://test.trycloudflare.com/gemini-mcp/mcp"
    assert cfg.connector_url("muse","https://test.trycloudflare.com") == "https://test.trycloudflare.com/muse-bearer/mcp"


def test_manual_gemini_registration_idempotent(tmp_path):
    db = tmp_path/"oauth.sqlite3"
    cid = register_manual_client(db,CALLBACK)
    assert register_manual_client(db,CALLBACK) == cid
    provider = Provider(Store(db),"test-approval","https://mcp.example.com")
    client = asyncio.run(provider.get_client(cid))
    assert client.client_id == cid
    assert client.client_secret is None
    assert set(client.scope.split()) == set(SCOPES)
    assert [str(uri) for uri in client.redirect_uris] == [CALLBACK]
    assert client.token_endpoint_auth_method == "none"
    with pytest.raises(ValueError):
        register_manual_client(db,"https://evil.example.com/r/callback")
    with Store(db).transaction() as c:
        assert c.execute("SELECT COUNT(*) FROM oauth WHERE kind='client'").fetchone()[0] == 1
        assert c.execute("SELECT COUNT(*) FROM oauth WHERE kind IN ('access','refresh','code')").fetchone()[0] == 0


def test_origin_specific_resource_tokens(tmp_path):
    db = tmp_path/"oauth.sqlite3"
    old = Provider(Store(db),"test-approval","https://old.example.com")
    new = Provider(Store(db),"test-approval","https://new.example.com")
    cid = register_manual_client(db,CALLBACK)
    client = asyncio.run(old.get_client(cid))
    with old.store.transaction() as c:
        issued = old.issue(c,cid,"test-family",list(SCOPES))
    assert asyncio.run(old.load_access_token(issued.access_token))
    assert asyncio.run(new.load_access_token(issued.access_token)) is None
    assert asyncio.run(new.load_refresh_token(client,issued.refresh_token)) is None
    assert asyncio.run(old.load_refresh_token(client,issued.refresh_token))
