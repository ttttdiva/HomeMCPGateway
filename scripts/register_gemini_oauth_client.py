"""Provision the exact Gemini callback copied from its 'Other settings' dialog."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import uuid

from gateway_gemini_http import Store, SCOPES, now, valid_redirect
from init_gemini_mcp_secrets import initialize
from mcp.shared.auth import OAuthClientInformationFull
from remote_http_config import ROOT, STATES


def register_manual_client(db: Path, callback: str) -> str:
    callback = callback.strip()
    if not valid_redirect(callback):
        raise ValueError("Copy the exact Google OAuth redirect URI from Gemini")
    store = Store(db)
    with store.transaction() as conn:
        for client_id, raw, expires in conn.execute(
                "SELECT key,payload,expires FROM oauth WHERE kind='client'"):
            data = json.loads(raw)
            if (data.get("client_name") == "Gemini manual client"
                    and data.get("token_endpoint_auth_method") == "none"
                    and data.get("redirect_uris") == [callback]):
                if expires:
                    store.put(conn, "client", client_id, data, now() + 86400)
                return client_id
        client_id = "gemini-manual-" + uuid.uuid4().hex
        client = OAuthClientInformationFull(
            client_id=client_id, client_name="Gemini manual client",
            redirect_uris=[callback], token_endpoint_auth_method="none",
            grant_types=["authorization_code", "refresh_token"], response_types=["code"],
            scope=" ".join(SCOPES), client_id_issued_at=now(), application_type="native",
        )
        store.put(conn, "client", client_id, client.model_dump(mode="json"), now()+86400)
    return client_id


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state-root", type=Path, default=ROOT / STATES["gemini"])
    parser.add_argument("--callback", required=True)
    args = parser.parse_args()
    state = args.state_root.resolve()
    initialize(state)
    client_id = register_manual_client(state / "secrets" / "oauth.sqlite3", args.callback)
    print(f"Client ID: {client_id}")
    print("Client secret: leave blank (public client with PKCE)")
    print("No grant has been issued. Complete the normal Gemini approval flow.")


if __name__ == "__main__":
    main()
