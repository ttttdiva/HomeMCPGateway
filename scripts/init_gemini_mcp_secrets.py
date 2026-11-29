"""Create the Gemini-only private state directory and consent key."""
from pathlib import Path
import argparse
import secrets
from gateway_muse_http import _read_secret_file
from init_claude_mcp_secrets import _owner_only_acl, _write_new_private_file


def initialize(state: Path):
    if not state.is_absolute():
        raise ValueError("Absolute state directory required")
    state.mkdir(parents=True, exist_ok=True)
    directory = state / "secrets"
    if directory.is_symlink() or getattr(directory, "is_junction", lambda: False)():
        raise ValueError("Invalid secret directory")
    directory.mkdir(exist_ok=True)
    _owner_only_acl(directory, directory=True)
    approval = directory / "approval.secret"
    if not approval.exists() and not approval.is_symlink():
        _write_new_private_file(approval, secrets.token_urlsafe(48))
    _read_secret_file(approval, token=True)
    print("Gemini private approval key initialized; not displayed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--state-root", type=Path, required=True)
    initialize(parser.parse_args().state_root)
