from __future__ import annotations

import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
from html.parser import HTMLParser
from pathlib import Path
import sys
from urllib.parse import parse_qs, urlsplit

from starlette.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import gateway_gemini_http as g

ORIGIN = "https://mcp.example.com"
RESOURCE = ORIGIN + g.MCP_PATH
ISSUER = ORIGIN + g.OAUTH_PATH

APPROVAL = "test-approval-" + "a"*48
CALLBACK = "https://oauth-redirect.googleusercontent.com/r/test-gateway"
VERIFIER = "v"*64
CHALLENGE = base64.urlsafe_b64encode(hashlib.sha256(VERIFIER.encode()).digest()).decode().rstrip("=")
HEADERS = {"Accept": "application/json, text/event-stream", "Content-Type": "application/json"}


def register(c, redirect=CALLBACK):
    return c.post(g.OAUTH_PATH+"/register", json={
        "redirect_uris": [redirect],
        "client_name": "Gemini test",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "client_secret_post",
        "scope": "mcp offline_access",
    })


def auth(c, client, resource=RESOURCE, scope="mcp offline_access"):
    return c.get(g.OAUTH_PATH+"/authorize", params={
        "client_id": client["client_id"], "redirect_uri": CALLBACK,
        "response_type": "code", "scope": scope, "state": "test-state",
        "resource": resource, "code_challenge": CHALLENGE, "code_challenge_method": "S256",
    }, follow_redirects=False)


def consent(c, location, approval=APPROVAL):
    url = urlsplit(location)
    pending = parse_qs(url.query)["request"][0]
    page = c.get(url.path+"?"+url.query)
    assert page.status_code == 200
    assert page.headers["referrer-policy"] == "same-origin"
    assert APPROVAL not in page.text
    for foreign in ("null", "https://other.example"):
        denied = c.post(g.OAUTH_PATH+"/consent", data={"request": pending, "owner_secret": approval},
                        headers={"Origin": foreign}, follow_redirects=False)
        assert denied.status_code == 403
    return c.post(g.OAUTH_PATH+"/consent", data={"request": pending, "owner_secret": approval},
                  headers={"Origin": ORIGIN}, follow_redirects=False)


class CallbackPage(HTMLParser):
    def __init__(self):
        super().__init__()
        self.target = None
        self.refresh = None

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if tag == "a":
            self.target = a.get("href")
        if tag == "meta" and a.get("http-equiv") == "refresh":
            self.refresh = a.get("content")


def consent_callback(response):
    assert response.status_code == 200
    assert response.headers["referrer-policy"] == "no-referrer"
    assert "no-store" in response.headers["cache-control"]
    assert "form-action 'none'" in response.headers["content-security-policy"]
    assert APPROVAL not in response.text
    page = CallbackPage()
    page.feed(response.text)
    assert page.target and page.refresh == "0;url=" + page.target
    assert g.valid_redirect(page.target.split("?", 1)[0])
    return page.target


def token(c, client, **params):
    return c.post(g.OAUTH_PATH+"/token", data={
        "client_id":client["client_id"],
        **({"client_secret":client["client_secret"]} if client.get("client_secret") else {}),
        **params,
    })


def rpc(c, bearer=None, method="initialize", params=None, i=1):
    headers = dict(HEADERS)
    if bearer:
        headers["Authorization"] = "Bearer "+bearer
    return c.post(g.MCP_PATH, headers=headers, json={
        "jsonrpc":"2.0", "id":i, "method":method, "params":params or {
            "protocolVersion":"2025-03-26", "capabilities":{}, "clientInfo":{"name":"test","version":"1"},
        },
    })


def login(c):
    reg = register(c)
    assert reg.status_code == 201, reg.text
    client = reg.json()
    a = auth(c, client)
    assert a.status_code == 302, a.text
    assert a.headers["location"].startswith(ISSUER+"/consent?")
    rejected = consent(c, a.headers["location"], "wrong")
    assert rejected.status_code == 403
    approved = consent(c, a.headers["location"])
    query = parse_qs(urlsplit(consent_callback(approved)).query)
    assert query["state"] == ["test-state"]
    code = query["code"][0]
    args = {"grant_type":"authorization_code","code":code,"redirect_uri":CALLBACK}
    assert token(c, client, **args, code_verifier="z"*64).status_code == 400
    t = token(c, client, **args, code_verifier=VERIFIER)
    assert t.status_code == 200, t.text
    assert token(c, client, **args, code_verifier=VERIFIER).status_code == 400
    return client, t.json()


def test_metadata_and_denied_unauthenticated(tmp_path):
    with TestClient(g.build_app(tmp_path/"state.db", APPROVAL, tmp_path/"audit.jsonl", ORIGIN)) as c:
        response = rpc(c)
        assert response.status_code == 401
        assert ORIGIN+g.PRM_PATH in response.headers["www-authenticate"]
        assert rpc(c, "invalid").status_code == 401
        assert c.get("/muse-bearer/mcp").status_code == 404
        resource = c.get(g.PRM_PATH).json()
        assert resource["resource"] == RESOURCE
        assert resource["authorization_servers"] == [ISSUER]
        for path in (g.AS_METADATA+g.OAUTH_PATH, g.OAUTH_PATH+g.AS_METADATA):
            meta = c.get(path).json()
            assert meta["issuer"] == ISSUER
            assert meta["registration_endpoint"] == ISSUER+"/register"
            assert "S256" in meta["code_challenge_methods_supported"]
        assert register(c, "https://evil.example/r/test").status_code == 400
        assert register(c, "https://oauth-redirect.googleusercontent.com.evil.example/r/test").status_code == 400
        client = register(c).json()
        bad = auth(c, client, "https://other.example/mcp")
        assert "invalid_target" in bad.headers["location"]


def test_oauth_full_catalog_persistence_parallel_refresh_revoke(tmp_path):
    db, audit = tmp_path/"state.db", tmp_path/"audit.jsonl"
    with TestClient(g.build_app(db, APPROVAL, audit, ORIGIN)) as c:
        client, tokens = login(c)
        access = tokens["access_token"]
        assert rpc(c, access).status_code == 200
        tools = rpc(c, access, "tools/list", {"cursor":None})
        assert tools.status_code == 200, tools.text
        names = {t["name"] for t in tools.json()["result"]["tools"]}
        assert names == {t.name for t in g.gateway_mcp._tool_manager.list_tools()}
        assert {"system_info", "run_powershell", "job_start"}.issubset(names)
        def call(i):
            result = rpc(c, access, "tools/call", {"name":"system_info","arguments":{}}, i)
            return result.status_code == 200 and not result.json()["result"].get("isError")
        with ThreadPoolExecutor(max_workers=15) as pool:
            assert all(pool.map(call, range(15)))
        assert sum('"tool":"system_info"' in line for line in audit.read_text().splitlines()) == 15
        assert access not in db.read_bytes().decode("latin1")
        assert tokens["refresh_token"] not in db.read_bytes().decode("latin1")
    # Process restart must not lose the OAuth grants.
    with TestClient(g.build_app(db, APPROVAL, audit, ORIGIN)) as c:
        assert rpc(c, access).status_code == 200
        new = token(c, client, grant_type="refresh_token", refresh_token=tokens["refresh_token"])
        assert new.status_code == 200, new.text
        assert new.json()["refresh_token"] == tokens["refresh_token"]
        access2 = new.json()["access_token"]
        assert rpc(c, access2).status_code == 200
        r = c.post(g.OAUTH_PATH+"/revoke", data={
            "client_id":client["client_id"], "client_secret":client["client_secret"],
            "token":tokens["refresh_token"], "token_type_hint":"refresh_token"})
        assert r.status_code == 200, r.text
        assert rpc(c, access).status_code == 401
        assert rpc(c, access2).status_code == 401
        assert token(c, client, grant_type="refresh_token", refresh_token=tokens["refresh_token"]).status_code == 400


def test_google_account_linking_scope_and_public_manual_client(tmp_path):
    db = tmp_path/"state.db"
    with TestClient(g.build_app(db, APPROVAL, tmp_path/"audit.jsonl", ORIGIN)) as c:
        # Existing clients registered with only mcp must accept the exact
        # Google Account Linking alias without enabling arbitrary scopes.
        client = c.post(g.OAUTH_PATH+"/register", json={
            "redirect_uris":[CALLBACK], "client_name":"Google manual QA",
            "grant_types":["authorization_code","refresh_token"],
            "response_types":["code"], "token_endpoint_auth_method":"none", "scope":"mcp",
        }).json()
        assert set(client["scope"].split()) == set(g.SCOPES)
        assert g.GOOGLE_MCP_SCOPE in c.get(g.PRM_PATH).json()["scopes_supported"]
        for invalid in ("offline_access", "mcp unknown", "ACCESS_VIEW_MANAGE_MCP_CONTENT_extra"):
            r = auth(c, client, scope=invalid)
            assert r.status_code == 302 and "invalid_scope" in r.headers["location"]
        a = auth(c, client, scope=" ".join(g.SCOPES))
        assert a.status_code == 302 and a.headers["location"].startswith(ISSUER+"/consent?")
        result = consent(c, a.headers["location"])
        code = parse_qs(urlsplit(consent_callback(result)).query)["code"][0]
        t = token(c, client, grant_type="authorization_code", code=code,
                  redirect_uri=CALLBACK, code_verifier=VERIFIER)
        assert t.status_code == 200, t.text
        assert set(t.json()["scope"].split()) == set(g.SCOPES)
        assert rpc(c,t.json()["access_token"]).status_code == 200
        r = token(c,client,grant_type="refresh_token",refresh_token=t.json()["refresh_token"])
        assert r.status_code == 200
        assert set(r.json()["scope"].split()) == set(g.SCOPES)


def test_injected_catalog_audit_is_scoped(tmp_path):
    from mcp.server import MCPServer
    import json

    mcp = MCPServer("Injected catalog")

    @mcp.tool()
    def injected_tool() -> str:
        return "ok"

    db = tmp_path / "injected.sqlite3"
    audit = tmp_path / "audit.jsonl"
    app = g.build_app(db, APPROVAL, audit, ORIGIN, mcp=mcp)
    provider = g.Provider(g.Store(db), APPROVAL, ORIGIN)
    with provider.store.transaction() as conn:
        token = provider.issue(conn, "test-client", "test-family", ["mcp"]).access_token
    with TestClient(app) as client:
        response = client.post(g.MCP_PATH, headers={**HEADERS, "Authorization": "Bearer " + token}, json={
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "injected_tool", "arguments": {}},
        })
        assert response.status_code == 200
        assert "result" in response.json()
    records = [json.loads(line) for line in audit.read_text(encoding="utf-8").splitlines()]
    assert records[-1]["tool"] == "injected_tool"
    assert "injected_tool" not in {tool.name for tool in g.gateway_mcp._tool_manager.list_tools()}
