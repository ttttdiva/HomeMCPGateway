"""Shared configuration for remote HTTP MCP endpoints (not the OpenAI tunnel)."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
from urllib.parse import urlsplit

from dotenv import dotenv_values

ROOT = Path(__file__).resolve().parents[1]
PORTS = {"muse": 8765, "claude": 8766, "gemini": 8767}
STATES = {
    "muse": ".local/muse-grok-native/mcp",
    "claude": ".local/claude-code-mcp",
    "gemini": ".local/gemini-mcp",
}
GEMINI_PREFIX = "/gemini-mcp"
GEMINI_MCP_PATH = GEMINI_PREFIX + "/mcp"
GEMINI_OAUTH_PATH = GEMINI_PREFIX + "/oauth"
GEMINI_PRM_PATH = "/.well-known/oauth-protected-resource" + GEMINI_MCP_PATH
GEMINI_AS_METADATA = "/.well-known/oauth-authorization-server"
# Cloudflared matches Go regex syntax and forwards the complete path.
ROUTES = {
    "muse": r"^(/muse-mcp/[0-9A-Fa-f]{32,}/mcp|/muse-bearer/mcp)$",
    "claude": r"^/claude-mcp/[0-9A-Fa-f]{32,}/mcp$",
    "gemini": r"^(/gemini-mcp/(mcp|oauth/(authorize|token|register|revoke|consent|\.well-known/oauth-authorization-server)|(mcp/)?\.well-known/oauth-protected-resource)|/\.well-known/(oauth-protected-resource/gemini-mcp/mcp|oauth-authorization-server/gemini-mcp/oauth))$",
}
QUICK_URL = re.compile(r"https://[a-z0-9-]+\.trycloudflare\.com\b", re.I)


def setting(name: str, *, root: Path = ROOT) -> str:
    """Read only requested configuration; do not export unrelated .env secrets."""
    value = os.environ.get(name)
    if value is None:
        value = dotenv_values(root / ".env", interpolate=False).get(name)
    return (value or "").strip()


def normalize_origin(value: str) -> str:
    p = urlsplit(value.strip())
    try:
        port = p.port
    except ValueError:
        raise ValueError("Public HTTPS origin has an invalid port") from None
    if (p.scheme != "https" or not p.hostname or p.username or p.password
            or p.path not in ("", "/") or p.query or p.fragment
            or not re.fullmatch(r"[A-Za-z0-9.-]+", p.hostname)
            or port == 0):
        raise ValueError("Use an HTTPS origin, for example https://mcp.example.com")
    return f"https://{p.hostname.lower()}" + (f":{port}" if port and port != 443 else "")


def resolve_origin(explicit: str | None = None, *, root: Path = ROOT) -> str | None:
    value = explicit or setting("HOME_MCP_PUBLIC_ORIGIN", root=root)
    if not value:
        host = setting("HOME_MCP_DDNS_HOST", root=root)
        value = ("https://" + host) if host and "://" not in host else host
    return normalize_origin(value) if value else None


def require_origin(explicit: str | None = None, *, root: Path = ROOT) -> str:
    origin = resolve_origin(explicit, root=root)
    if not origin:
        raise ValueError("No public origin configured. Use setup_remote_http.ps1 for Quick Tunnel setup.")
    return origin


def cloudflared_executable(*, root: Path = ROOT) -> str:
    configured = setting("HOME_MCP_CLOUDFLARED_PATH", root=root)
    if configured:
        path = Path(configured).expanduser()
        if not path.is_absolute():
            path = root / path
        if path.is_file():
            return str(path.resolve())
        raise ValueError("HOME_MCP_CLOUDFLARED_PATH does not exist")
    bundled = root / "cloudflared.exe"
    if bundled.is_file():
        return str(bundled)
    found = shutil.which("cloudflared")
    if not found:
        raise ValueError("Install cloudflared or set HOME_MCP_CLOUDFLARED_PATH")
    return found


def connector_url(service: str, origin: str, path_secret: str | None = None) -> str:
    origin = normalize_origin(origin)
    if service == "gemini":
        return origin + GEMINI_MCP_PATH
    if service == "muse":
        return origin + "/muse-bearer/mcp"
    if service == "claude" and path_secret:
        return origin + "/claude-mcp/" + path_secret + "/mcp"
    raise ValueError("Claude connector requires its generated private path")


def named_tunnel_config(origin: str, tunnel_id: str, credentials_file: Path,
                        services: list[str]) -> dict:
    p = urlsplit(normalize_origin(origin))
    if p.port:
        raise ValueError("A Cloudflare named tunnel requires a standard HTTPS hostname")
    if not re.fullmatch(r"[A-Fa-f0-9-]{36}", tunnel_id):
        raise ValueError("Provide the existing Cloudflare Tunnel UUID")
    if not credentials_file.is_absolute() or not credentials_file.is_file():
        raise ValueError("Provide an existing absolute Tunnel credentials JSON path")
    services = list(dict.fromkeys(services))
    if not services or any(s not in PORTS for s in services):
        raise ValueError("Select at least one remote HTTP service")
    return {
        "tunnel": tunnel_id,
        "credentials-file": str(credentials_file),
        "ingress": [
            {"hostname": p.hostname, "path": ROUTES[s], "service": f"http://127.0.0.1:{PORTS[s]}",
             "originRequest": {"httpHostHeader": "127.0.0.1"}}
            for s in services
        ] + [{"service": "http_status:404"}],
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--public-origin")
    p.add_argument("--services", nargs="+", choices=PORTS, default=list(PORTS))
    p.add_argument("--tunnel-id")
    p.add_argument("--credentials-file", type=Path)
    p.add_argument("--output", type=Path)
    args = p.parse_args()
    origin = resolve_origin(args.public_origin)
    if args.tunnel_id or args.credentials_file:
        if not (origin and args.tunnel_id and args.credentials_file and args.output):
            p.error("Named tunnel requires origin, tunnel ID, credentials file and output")
        config = named_tunnel_config(origin, args.tunnel_id, args.credentials_file, args.services)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        # JSON is valid YAML; no external YAML package required.
        args.output.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
        print(f"Named tunnel config: {args.output}")
        return
    print(json.dumps({"mode": "existing" if origin else "quick", "public_origin": origin,
                      "routes": [{"service": s, "path_regex": ROUTES[s],
                                  "target": f"http://127.0.0.1:{PORTS[s]}"} for s in args.services],
                      "cloudflared": cloudflared_executable() if not origin else None},
                     ensure_ascii=False))


if __name__ == "__main__":
    main()
