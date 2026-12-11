"""Gemini-only OAuth 2.1 adapter for the existing unrestricted Gateway.

The SDK validates OAuth requests, client authentication, redirects and PKCE.
The local provider persists grants in an owner-only SQLite directory.
No OAuth credential is accepted at the legacy Muse/Claude endpoints.
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import hashlib
import hmac
import html
import json
import logging
from pathlib import Path
import re
import secrets
import sqlite3
import time
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit

from .http_common import (
    AUDIT_PATH_CONTEXT, AUDIT_KNOWN_TOOLS_CONTEXT, install_audit_middleware,
    _audit_sink_writable, _prevent_http_transforms, _read_secret_file, gateway_mcp,
)
from mcp.server.auth.provider import (
    AccessToken, AuthorizationCode, AuthorizationParams, AuthorizeError,
    RefreshToken, RegistrationError, TokenError,
)
from mcp.server.auth.routes import create_auth_routes
from mcp.server.auth.settings import ClientRegistrationOptions, RevocationOptions
from mcp.server.transport_security import TransportSecuritySettings
from mcp.shared.auth import OAuthClientInformationFull, OAuthToken
from pydantic import AnyHttpUrl
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import HTMLResponse, JSONResponse, Response
from starlette.routing import Route

from .remote_http_config import require_origin, normalize_origin

PREFIX = "/gemini-mcp"
MCP_PATH = PREFIX + "/mcp"
OAUTH_PATH = PREFIX + "/oauth"
PRM_PATH = "/.well-known/oauth-protected-resource" + MCP_PATH
AS_METADATA = "/.well-known/oauth-authorization-server"
# Google Account Linking can request its built-in MCP permission name.
# It is an exact alias for the existing mcp permission, never a wildcard.
GOOGLE_MCP_SCOPE = "ACCESS_VIEW_MANAGE_MCP_CONTENT"
MCP_SCOPES = frozenset({"mcp", GOOGLE_MCP_SCOPE})
SCOPES = ["mcp", GOOGLE_MCP_SCOPE, "offline_access"]


def valid_mcp_scopes(scopes):
    requested = set(scopes)
    return bool(requested & MCP_SCOPES) and requested.issubset(SCOPES)


def compatible_client(client):
    # Both names authorize the same Gateway capability, subject to consent.
    # Restrict the compatibility expansion to Google redirect clients.
    scopes = set((client.scope or "").split())
    if scopes & MCP_SCOPES and scopes.issubset(SCOPES) and client.redirect_uris and all(
            valid_redirect(str(uri)) for uri in client.redirect_uris):
        allowed = scopes | MCP_SCOPES
        # This provider has always issued refresh tokens with this grant.
        # Google now requests offline_access explicitly along with both MCP aliases.
        if "refresh_token" in client.grant_types:
            allowed.add("offline_access")
        client.scope = " ".join(scope for scope in SCOPES if scope in allowed)
    return client

ACCESS_TTL = 3600
REFRESH_TTL = 30 * 86400
PENDING_TTL = 600
CODE_TTL = 120
LOGGER = logging.getLogger("uvicorn.error")
GOOGLE_CALLBACKS = {
    "oauth-redirect.googleusercontent.com",
    "oauth-redirect-sandbox.googleusercontent.com",
    "oauth-redirect-test.googleusercontent.com",
}
NO_STORE = {"Cache-Control": "no-store", "Referrer-Policy": "no-referrer",
            "X-Content-Type-Options": "nosniff"}
# A no-referrer document makes Chromium send Origin: null for a form POST.
# Keep the same-origin Origin check intact, while suppressing cross-origin referrers.
FORM_HEADERS = {**NO_STORE, "Referrer-Policy": "same-origin", "Content-Security-Policy":
    "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"}


def now() -> int:
    return int(time.time())


def digest(value: str) -> str:
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def valid_redirect(uri: str) -> bool:
    p = urlsplit(uri)
    return (
        p.scheme == "https" and p.netloc in GOOGLE_CALLBACKS
        and re.fullmatch(r"/(?:r|a)/[A-Za-z0-9._~%/+-]+", p.path) is not None
        and not p.fragment and not {"code", "state", "error"}.intersection(
            k for k, _ in parse_qsl(p.query, keep_blank_values=True))
    )


def redirect_result(uri: str, **values: str | None) -> str:
    p = urlsplit(uri)
    q = parse_qsl(p.query, keep_blank_values=True)
    q.extend((k, v) for k, v in values.items() if v is not None)
    return urlunsplit((p.scheme, p.netloc, p.path, urlencode(q), ""))


class Store:
    def __init__(self, path: Path):
        self.path = path
        with self.transaction() as c:
            c.execute("""CREATE TABLE IF NOT EXISTS oauth (
                kind TEXT NOT NULL, key TEXT NOT NULL, payload TEXT NOT NULL,
                expires INTEGER NOT NULL, family TEXT NOT NULL,
                PRIMARY KEY (kind, key))""")
            c.execute("CREATE INDEX IF NOT EXISTS oauth_family ON oauth(family)")

    @contextmanager
    def transaction(self):
        c = sqlite3.connect(self.path, timeout=10)
        try:
            c.execute("BEGIN IMMEDIATE")
            yield c
            c.commit()
        except BaseException:
            c.rollback()
            raise
        finally:
            c.close()

    @staticmethod
    def get(c, kind, key):
        row = c.execute("SELECT payload, expires, family FROM oauth WHERE kind=? AND key=?",
                        (kind, key)).fetchone()
        if row is None or (row[1] and row[1] <= now()):
            return None
        return json.loads(row[0]), row[2]

    @staticmethod
    def put(c, kind, key, payload, expires=0, family=""):
        c.execute("INSERT INTO oauth VALUES (?, ?, ?, ?, ?) "
                  "ON CONFLICT(kind,key) DO UPDATE SET payload=excluded.payload, "
                  "expires=excluded.expires,family=excluded.family",
                  (kind, key, json.dumps(payload), expires, family))

    @staticmethod
    def prune(c):
        c.execute("DELETE FROM oauth WHERE expires>0 AND expires<=?", (now(),))


class Provider:
    def __init__(self, store: Store, owner_secret: str, public_origin: str):
        self.store = store
        self.owner_secret = owner_secret
        self.origin = normalize_origin(public_origin)
        self.resource = self.origin + MCP_PATH
        self.issuer = self.origin + OAUTH_PATH

    async def get_client(self, client_id):
        with self.store.transaction() as c:
            row = self.store.get(c, "client", client_id)
        return compatible_client(OAuthClientInformationFull.model_validate(row[0])) if row else None

    async def register_client(self, client_info):
        if not client_info.redirect_uris or not all(valid_redirect(str(u)) for u in client_info.redirect_uris):
            raise RegistrationError("invalid_redirect_uri", "Only official Google OAuth callbacks are allowed")
        if (not set(client_info.grant_types).issubset({"authorization_code", "refresh_token"})
                or set(client_info.response_types) != {"code"}
                or client_info.token_endpoint_auth_method not in {"client_secret_basic", "client_secret_post", "none"}):
            raise RegistrationError("invalid_client_metadata", "Unsupported OAuth client configuration")
        compatible_client(client_info)
        with self.store.transaction() as c:
            self.store.prune(c)
            # Never expire a linked client merely because the process restarts.
            # Bound unused public registrations; only successful consent makes them permanent.
            if c.execute("SELECT COUNT(*) FROM oauth WHERE kind='client' AND expires>0").fetchone()[0] >= 256:
                raise RegistrationError("invalid_client_metadata", "Too many pending registrations")
            self.store.put(c, "client", client_info.client_id,
                           client_info.model_dump(mode="json"), now()+86400)

    async def authorize(self, client, params: AuthorizationParams):
        if not valid_redirect(str(params.redirect_uri)):
            raise AuthorizeError("invalid_request", "Invalid Google redirect")
        if params.resource not in (None, self.resource):
            raise AuthorizeError("invalid_target", "Unknown resource")
        scopes = params.scopes or ["mcp"]
        if not valid_mcp_scopes(scopes):
            raise AuthorizeError("invalid_scope", "The mcp scope is required")
        if not re.fullmatch(r"[A-Za-z0-9_-]{43}", params.code_challenge):
            raise AuthorizeError("invalid_request", "S256 PKCE challenge required")
        pending = secrets.token_urlsafe(32)
        with self.store.transaction() as c:
            self.store.prune(c)
            if c.execute("SELECT COUNT(*) FROM oauth WHERE kind='pending'").fetchone()[0] >= 256:
                raise AuthorizeError("temporarily_unavailable", "Too many pending authorizations")
            self.store.put(c, "pending", digest(pending),
                           {"client_id": client.client_id, "params": params.model_dump(mode="json"),
                            "scopes": scopes, "resource": self.resource}, now()+PENDING_TTL)
        return self.issuer + "/consent?" + urlencode({"request": pending})

    def approve(self, pending, owner_secret):
        if not hmac.compare_digest(digest(owner_secret), digest(self.owner_secret)):
            return None
        with self.store.transaction() as c:
            row = self.store.get(c, "pending", digest(pending))
            if not row:
                return None
            data = row[0]
            if data.get("resource") not in (None, self.resource):
                return None
            client = self.store.get(c, "client", data["client_id"])
            if not client:
                return None
            p = AuthorizationParams.model_validate(data["params"])
            if not valid_redirect(str(p.redirect_uri)):
                return None
            code = secrets.token_urlsafe(32)
            family = secrets.token_hex(24)
            record = AuthorizationCode(
                code="", scopes=data["scopes"], expires_at=now()+CODE_TTL,
                client_id=data["client_id"], code_challenge=p.code_challenge,
                redirect_uri=p.redirect_uri, redirect_uri_provided_explicitly=p.redirect_uri_provided_explicitly,
                resource=self.resource, subject=family)
            c.execute("DELETE FROM oauth WHERE kind='pending' AND key=?", (digest(pending),))
            self.store.put(c, "client", data["client_id"], client[0])
            self.store.put(c, "code", digest(code), record.model_dump(mode="json"), int(record.expires_at), family)
        return redirect_result(str(p.redirect_uri), code=code, state=p.state)

    async def load_authorization_code(self, client, authorization_code):
        with self.store.transaction() as c:
            row = self.store.get(c, "code", digest(authorization_code))
        if not row or row[0]["client_id"] != client.client_id or row[0].get("resource") != self.resource:
            return None
        return AuthorizationCode.model_validate({**row[0], "code": authorization_code})

    def issue(self, c, client_id, family, scopes, refresh=None):
        access = secrets.token_urlsafe(48)
        refresh = refresh or secrets.token_urlsafe(48)
        a = AccessToken(token="", client_id=client_id, scopes=scopes, expires_at=now()+ACCESS_TTL,
                        resource=self.resource, subject=family)
        r = RefreshToken(token="", client_id=client_id, scopes=scopes, expires_at=now()+REFRESH_TTL,
                         resource=self.resource, subject=family)
        self.store.prune(c)
        self.store.put(c, "access", digest(access), a.model_dump(mode="json"), a.expires_at, family)
        self.store.put(c, "refresh", digest(refresh), r.model_dump(mode="json"), r.expires_at, family)
        return OAuthToken(access_token=access, token_type="Bearer", expires_in=ACCESS_TTL,
                          refresh_token=refresh, scope=" ".join(scopes))

    async def exchange_authorization_code(self, client, authorization_code):
        with self.store.transaction() as c:
            key = digest(authorization_code.code)
            row = self.store.get(c, "code", key)
            if not row or row[0]["client_id"] != client.client_id or row[0].get("resource") != self.resource:
                raise TokenError("invalid_grant", "Authorization code already used or expired")
            c.execute("DELETE FROM oauth WHERE kind='code' AND key=?", (key,))
            return self.issue(c, client.client_id, row[1], authorization_code.scopes)

    async def load_refresh_token(self, client, refresh_token):
        with self.store.transaction() as c:
            row = self.store.get(c, "refresh", digest(refresh_token))
        if not row or row[0]["client_id"] != client.client_id or row[0].get("resource") != self.resource:
            return None
        return RefreshToken.model_validate({**row[0], "token": refresh_token})

    async def exchange_refresh_token(self, client, refresh_token, scopes):
        with self.store.transaction() as c:
            row = self.store.get(c, "refresh", digest(refresh_token.token))
            if (not row or row[0]["client_id"] != client.client_id
                    or row[0].get("resource") != self.resource
                    or not valid_mcp_scopes(scopes) or not set(scopes).issubset(row[0]["scopes"])):
                raise TokenError("invalid_grant", "Refresh grant invalid")
            # Google Persistent Linking explicitly requests the same refresh token
            # across refreshes. Keep the original scope and extend its lifetime.
            result = self.issue(c, client.client_id, row[1], scopes, refresh_token.token)
            original = row[0]
            original["expires_at"] = now()+REFRESH_TTL
            self.store.put(c, "refresh", digest(refresh_token.token), original, original["expires_at"], row[1])
            return result

    async def load_access_token(self, token):
        with self.store.transaction() as c:
            row = self.store.get(c, "access", digest(token))
        if not row:
            return None
        result = AccessToken.model_validate({**row[0], "token": token})
        return result if result.resource == self.resource and valid_mcp_scopes(result.scopes) else None

    async def revoke_token(self, token):
        with self.store.transaction() as c:
            kind = "access" if isinstance(token, AccessToken) else "refresh"
            row = self.store.get(c, kind, digest(token.token))
            if row and row[0]["client_id"] == token.client_id:
                c.execute("DELETE FROM oauth WHERE family=?", (row[1],))

    def revoke_all(self):
        with self.store.transaction() as c:
            c.execute("DELETE FROM oauth")


def build_app(db: Path, owner_secret: str, audit_path: Path, public_origin: str, *, mcp=None):
    mcp = gateway_mcp if mcp is None else mcp
    install_audit_middleware(mcp)
    known_tools = frozenset(tool.name for tool in mcp._tool_manager.list_tools())
    if not _audit_sink_writable(audit_path):
        raise ValueError("audit sink unavailable")
    provider = Provider(Store(db), owner_secret, public_origin)
    routes = create_auth_routes(
        provider, AnyHttpUrl(provider.issuer),
        client_registration_options=ClientRegistrationOptions(
            enabled=True, valid_scopes=SCOPES, default_scopes=list(SCOPES)),
        revocation_options=RevocationOptions(enabled=True),
    )

    async def consent(request: Request):
        if request.method == "GET":
            pending = request.query_params.get("request", "")
            if not re.fullmatch(r"[A-Za-z0-9_-]{43}", pending):
                return Response("Invalid request", status_code=400, headers=NO_STORE)
            with provider.store.transaction() as c:
                row = provider.store.get(c, "pending", digest(pending))
            if not row:
                return Response("Authorization expired", status_code=400, headers=NO_STORE)
            client_id = html.escape(row[0]["client_id"])
            return HTMLResponse(f"""<!doctype html><html lang="ja"><meta charset="utf-8">
<title>Home MCP Gateway - Gemini</title>
<h1>Gemini と自宅PCを接続</h1>
<p>この接続は Windows ユーザーのファイル・コマンド・デスクトップを操作できます。</p>
<p>Google OAuth クライアント: {client_id}</p>
<p>自宅PCで生成された接続承認キーを入力してください。チャットには入力しないでください。</p>
<form method="post" action="{OAUTH_PATH}/consent">
<input type="hidden" name="request" value="{html.escape(pending)}">
<label>接続承認キー <input type="password" name="owner_secret" autocomplete="off" required></label>
<button type="submit">接続を承認する</button></form></html>""", headers=FORM_HEADERS)
        if request.headers.get("origin") not in (None, provider.origin):
            return Response("Invalid origin", status_code=403, headers=NO_STORE)
        body = bytearray()
        async for chunk in request.stream():
            body.extend(chunk)
            if len(body) > 4096:
                return Response(status_code=413, headers=NO_STORE)
        try:
            values = dict(parse_qsl(body.decode("utf-8"), max_num_fields=4))
        except (ValueError, UnicodeError):
            return Response("Invalid request", status_code=400, headers=NO_STORE)
        target = provider.approve(values.get("request", ""), values.get("owner_secret", ""))
        if not target:
            return Response("Invalid approval or expired request", status_code=403, headers=NO_STORE)
        # Chrome/Edge apply form-action to the entire redirect chain. Google's
        # relay can redirect again to another origin. Complete the authenticated
        # form POST with a no-store document, then start a normal GET navigation.
        # approve() already validates the exact registered Google redirect URI.
        # Keep form-action restricted; no secret or form body is sent to Google.
        escaped = html.escape(target, quote=True)
        return HTMLResponse(
            '<!doctype html><html lang="ja"><meta charset="utf-8">'
            '<title>Gemini - 接続承認完了</title>'
            f'<meta http-equiv="refresh" content="0;url={escaped}">'
            '<h1>接続承認完了</h1><p>Geminiに戻ります。</p>'
            f'<p><a href="{escaped}" rel="noreferrer">Geminiに戻る</a></p></html>',
            headers={**NO_STORE, "Content-Security-Policy":
                     "default-src 'none'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'"})

    oauth = Starlette(routes=[*routes, Route("/consent", consent, methods=["GET", "POST"])])
    inner = _prevent_http_transforms(mcp.streamable_http_app(
        streamable_http_path=MCP_PATH, json_response=True, stateless_http=True,
        host="127.0.0.1",
        transport_security=TransportSecuritySettings(enable_dns_rebinding_protection=False)))
    metadata = {
        "resource": provider.resource, "authorization_servers": [provider.issuer],
        "bearer_methods_supported": ["header"], "scopes_supported": SCOPES,
    }

    async def app(scope, receive, send):
        if scope["type"] == "lifespan":
            return await inner(scope, receive, send)
        if scope["type"] != "http":
            return
        path = scope.get("path", "")
        if path == MCP_PATH:
            headers = [v for k, v in scope.get("headers", []) if k.lower() == b"authorization"]
            token = None
            if len(headers) == 1 and headers[0].startswith(b"Bearer "):
                try:
                    token = headers[0][7:].decode("ascii")
                except UnicodeDecodeError:
                    pass
            if not token or not await provider.load_access_token(token):
                LOGGER.info("Gemini MCP authentication required")
                return await Response("Unauthorized", status_code=401, headers={
                    **NO_STORE, "WWW-Authenticate":
                    f'Bearer resource_metadata="{provider.origin}{PRM_PATH}", scope="mcp"'
                })(scope, receive, send)
            ctx = AUDIT_PATH_CONTEXT.set(audit_path)
            tools_ctx = AUDIT_KNOWN_TOOLS_CONTEXT.set(known_tools)
            try:
                return await inner(scope, receive, send)
            finally:
                AUDIT_KNOWN_TOOLS_CONTEXT.reset(tools_ctx)
                AUDIT_PATH_CONTEXT.reset(ctx)
        if path in (PRM_PATH, MCP_PATH+"/.well-known/oauth-protected-resource",
                    PREFIX+"/.well-known/oauth-protected-resource") and scope["method"] == "GET":
            return await JSONResponse(metadata, headers=NO_STORE)(scope, receive, send)
        if path == AS_METADATA + OAUTH_PATH:
            mapped = AS_METADATA
        elif path.startswith(OAUTH_PATH + "/"):
            mapped = path[len(OAUTH_PATH):]
        else:
            return await Response("Not found", status_code=404, headers=NO_STORE)(scope, receive, send)
        if mapped not in {AS_METADATA, "/authorize", "/token", "/register", "/revoke", "/consent"}:
            return await Response("Not found", status_code=404, headers=NO_STORE)(scope, receive, send)
        # Diagnostic status only: never log query strings, bodies, client IDs,
        # redirect URLs, authorization codes, or credentials.
        async def observe_oauth(message):
            if message.get("type") == "http.response.start":
                category = "none"
                for name, value in message.get("headers", []):
                    if name.lower() == b"location":
                        try:
                            loc = urlsplit(value.decode("latin1"))
                            fields = dict(parse_qsl(loc.query, max_num_fields=64))
                        except ValueError:
                            category = "other_redirect"
                            continue
                        error = fields.get("error")
                        if error in {"invalid_request", "invalid_scope", "invalid_target", "access_denied",
                                     "unauthorized_client", "unsupported_response_type", "server_error",
                                     "temporarily_unavailable"}:
                            category = error
                        elif loc.path == OAUTH_PATH + "/consent":
                            category = "consent"
                        elif "code" in fields:
                            category = "code_grant"
                        else:
                            category = "other_redirect"
                LOGGER.warning("Gemini OAuth endpoint=%s method=%s status=%d result=%s",
                               mapped, scope["method"], message["status"], category)
            await send(message)
        if mapped == "/authorize" and scope["method"] == "GET":
            # Log only known permission names, not arbitrary query values.
            try:
                query = dict(parse_qsl(scope.get("query_string", b"").decode("latin1"), max_num_fields=64))
                requested = set(query.get("scope", "").split())
                LOGGER.warning("Gemini authorization scopes: known=%s unknown_count=%d",
                               sorted(requested.intersection(SCOPES)), len(requested.difference(SCOPES)))
            except ValueError:
                pass
        return await oauth({**scope, "path": mapped, "raw_path": mapped.encode("ascii")}, receive, observe_oauth)

    return app


def main(*, mcp=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--state-root", type=Path, required=True)
    parser.add_argument("--port", type=int, default=8767)
    parser.add_argument("--revoke-all", action="store_true")
    parser.add_argument("--public-origin", help="Public HTTPS origin; otherwise read .env")
    args = parser.parse_args()
    if not 1 <= args.port <= 65535:
        parser.error("invalid port")
    if not args.state_root.is_absolute():
        raise SystemExit("Absolute state directory required")
    directory = args.state_root / "secrets"
    owner = _read_secret_file(directory / "approval.secret", token=True)
    db = directory / "oauth.sqlite3"
    if db.is_symlink() or getattr(db, "is_junction", lambda: False)():
        raise SystemExit("Invalid OAuth database path")
    if args.revoke_all:
        with Store(db).transaction() as conn:
            conn.execute("DELETE FROM oauth")
        print("Gemini OAuth grants revoked")
        return
    import uvicorn
    uvicorn.run(build_app(db, owner, args.state_root / "gemini-audit.jsonl", require_origin(args.public_origin), mcp=mcp),
                host="127.0.0.1", port=args.port, access_log=False, log_level="warning")


if __name__ == "__main__":
    main()
