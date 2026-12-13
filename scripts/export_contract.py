"""比較用サーバーの実際の stdio 応答から、配布する公開契約だけを抽出する。"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
CATALOG = ROOT / "crates/core/src/catalog.json"


def snapshot():
    env = dict(os.environ, HOME_MCP_TOOL_LOG="0", HOME_MCP_PROFILE="")
    with subprocess.Popen(
        [sys.executable, "-B", str(ROOT / "scripts/gateway_stdio.py"), "--reference"],
        env=env, cwd=ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    ) as process:
        def send(method, params, seq=None):
            message = {"jsonrpc": "2.0", "method": method, "params": params}
            if seq is not None:
                message["id"] = seq
            process.stdin.write(json.dumps(message).encode()+b"\n")
            process.stdin.flush()
            if seq is not None:
                return json.loads(process.stdout.readline())["result"]

        try:
            info = send("initialize", {"protocolVersion":"2025-11-25", "capabilities":{},
                                      "clientInfo":{"name":"contract","version":"1"}}, 1)
            send("notifications/initialized", {})
            tools = send("tools/list", {}, 2)["tools"]
            return {"info": info, "tools": tools}
        finally:
            process.stdin.close()
            try:
                process.wait(10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args()
    data = snapshot()
    if args.write:
        CATALOG.write_text(json.dumps(data, ensure_ascii=False, indent=2)+"\n", encoding="utf-8", newline="\n")
    elif data != json.loads(CATALOG.read_text(encoding="utf-8")):
        raise SystemExit("公開ツール契約が旧版と一致しません")
    print(f"ツール契約 {len(data['tools'])} 件")
