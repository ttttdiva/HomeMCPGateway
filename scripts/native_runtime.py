"""通常起動に使用する検証済みの版を選択する。"""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from home_mcp_gateway.launcher import cli, selected  # noqa: E402,F401

if __name__ == "__main__":
    cli()
