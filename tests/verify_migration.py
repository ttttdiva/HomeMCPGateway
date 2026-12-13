"""旧版と移行版を別プロセスで実行し、stdio 上の契約、動作、実測値を比較する。"""
from __future__ import annotations

import argparse
import base64
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
from queue import Empty, Queue
from statistics import median
import subprocess
import sys
import tempfile
import threading
from time import monotonic, perf_counter, sleep

import psutil
from PIL import Image

from qa_test_support import HTML

ROOT = Path(__file__).resolve().parents[1]
PYTHON = [sys.executable, str(ROOT / "scripts/gateway_stdio.py"), "--reference"]
PROTOCOL = "2025-03-26"


def require(condition, label):
    if not condition:
        raise AssertionError(label)


def contract_diff(current, expected):
    # Python の比較では false と 0 が一致するため、型も比較する。
    def encode(value):
        return json.dumps(value, sort_keys=True)

    return sorted(k for k in current.keys() | expected.keys()
                  if k not in current or k not in expected or encode(current[k]) != encode(expected[k]))


@contextmanager
def fixture():
    # キャンセル時のRPC応答の有無に依存せず、実際に再試行が止まるかを観測する。
    polls = []
    first = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path == "/poll":
                polls.append(monotonic())
                first.set()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.end_headers()
            self.wfile.write(HTML)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/", polls, first
        finally:
            server.shutdown()
            thread.join(timeout=5)


class Client:
    """行区切りの実メッセージを検査する。SDKの既定値による差分の消失を避ける。"""

    def __init__(self, command, work):
        self.messages = Queue()
        self.counter = 0
        self.cancelled = set()
        self.called = set()
        environment = dict(os.environ)
        environment.pop("HOME_MCP_PROFILE", None)
        environment.update(
            TEMP=str(work), TMP=str(work), TMPDIR=str(work), PYTHONDONTWRITEBYTECODE="1",
            HOME_MCP_TOOL_LOG_DIR=str(work / "logs"), HOME_MCP_TOOL_LOG="1",
            HOME_MCP_RUNTIME_DIR=str(work / "runtime"), CONTROL_PLANE_API_KEY="QA-canary",
            GIT_OPTIONAL_LOCKS="0",
        )
        self.start = perf_counter()
        with (work / "stderr.log").open("ab") as errors:
            self.proc = subprocess.Popen(
                command, cwd=ROOT, env=environment, stderr=errors,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        try:
            for line in self.proc.stdout:
                self.messages.put(json.loads(line))
        finally:
            self.messages.put(None)

    def send(self, method, params, *, notify=False):
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.counter += 1
            msg["id"] = self.counter
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()
        return msg.get("id")

    def result(self, request, timeout=40):
        deadline = monotonic() + timeout
        while True:
            try:
                response = self.messages.get(timeout=max(0, deadline - monotonic()))
            except Empty:
                raise TimeoutError(f"応答待ち時間超過 id={request}") from None
            require(response and response["jsonrpc"] == "2.0", f"予期しない切断 id={request}")
            if "id" not in response:
                continue
            if response["id"] in self.cancelled and "error" in response:
                continue
            require(response["id"] == request, f"並行リクエスト応答順序の異常 id={request}")
            require("result" in response, f"予期しないRPCエラー id={request}")
            return response["result"]

    def initialize(self):
        info = self.result(self.send("initialize", {
            "protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "migration-qa", "version": "1"},
        }))
        self.init_ms = round((perf_counter() - self.start) * 1000, 2)
        require(info["protocolVersion"] == PROTOCOL, "プロトコル交渉")
        require(info["serverInfo"]["name"] == "Home MCP Gateway", "サーバー名")
        self.send("notifications/initialized", {}, notify=True)
        return info

    def call(self, name, /, *, error=False, **arguments):
        result = self.result(self.send("tools/call", {"name": name, "arguments": arguments}))
        require(result.get("isError", False) is error, f"{name} の isError が想定外")
        blocks = result["content"]
        require(blocks and blocks[0]["type"] == "text", f"{name} のテキストがない")
        if error:
            require(blocks[0]["text"] and "structuredContent" not in result, f"{name} のエラー形式")
            return
        self.called.add(name)
        payload = result["structuredContent"]
        require(json.loads(blocks[0]["text"]) == payload, f"{name} の構造化応答との不一致")
        if name == "browser_screenshot":
            require(len(blocks) == 2 and blocks[1]["type"] == "image", "MCP画像ブロック")
            require(blocks[1]["mimeType"] == "image/png", "MCP画像形式")
            with Image.open(io.BytesIO(base64.b64decode(blocks[1]["data"], validate=True))) as png:
                png.load()
                require(png.format == "PNG" and png.size == (payload["width"], payload["height"]), "PNG寸法")
        return payload

    def rss(self):
        # Windowsのvenvランチャー、常駐ワーカーも含む。プロセス間の共有ページは重複計上。
        root = psutil.Process(self.proc.pid)
        total = 0
        for process in [root, *root.children(recursive=True)]:
            try:
                total += process.memory_info().rss
            except psutil.NoSuchProcess:
                pass
        return round(total / (1024 ** 2), 2)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.proc.stdin.close()
        try:
            require(self.proc.wait(timeout=12) == 0, "stdio の EOF で異常終了")
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)
            raise
        finally:
            self.reader.join(timeout=3)
            self.proc.stdout.close()


def verify_operations(client, work):
    call = client.call
    folder = work / "files"
    path = str(folder / "検証.txt")
    call("make_directory", path=str(folder))
    call("write_text", path=path, text="あいう")
    call("append_text", path=path, text="えお")
    require(call("read_text", path=path, max_chars=2) == {
        "text": "あい", "truncated": True, "path": path,
    }, "文字数の切り詰め")
    data = "あいうえお".encode()
    binary = str(folder / "copy.bin")
    encoded = call("read_file_base64", path=path)["base64"]
    require(base64.b64decode(encoded) == data, "バイナリ読取")
    call("write_file_base64", path=binary, base64_data=encoded)
    require(call("hash_file", path=binary)["digest"] == hashlib.sha256(data).hexdigest(), "SHA256")
    copy = str(folder / "copy.txt")
    moved = str(folder / "moved.txt")
    call("copy_path", source=path, destination=copy)
    call("move_path", source=copy, destination=moved)
    call("delete_path", path=moved)
    require(not call("path_info", path=moved)["exists"], "削除確認")
    require(len(call("list_directory", path=str(folder))["items"]) == 2, "一覧")
    require(call("glob_paths", pattern=str(folder / "*.txt"))["matches"] == [path], "glob")
    search = call("search_text", root=str(folder), file_glob="*.txt", query="いう")
    require(not search["timed_out"] and len(search["results"]) == 1, "検索")
    call("read_text", error=True)
    call("read_text", path=moved, error=True)
    call("unknown_migration_tool", error=True)
    call("job_steer", runtime_dir=str(work), job_id="00000000-0000-0000-0000-000000000000",
         expected_turn_id="absent", idempotency_key="negative", text="test", error=True)
    require(call("get_environment", name="CONTROL_PLANE_API_KEY")["value"] is None, "秘密変数の継承")
    call("set_environment", name="GATEWAY_QA", value="ok")
    result = call("run_python", code="import os; print(os.getenv('GATEWAY_QA'), 'CONTROL_PLANE_API_KEY' in os.environ)")
    require(result["returncode"] == 0 and result["stdout"].strip() == "ok False", "子の環境")
    require(call("set_environment", name="GATEWAY_QA")["removed"], "環境の削除")
    require(call("run_command", command="echo test")["stdout"].strip() == "test", "シェル")
    require(call("run_powershell", script="6 * 7")["stdout"].strip() == "42", "PowerShell")
    require(call("run_python", code="import time; time.sleep(4)", timeout_sec=0.3)["timed_out"], "コマンド期限")
    require(call("process_status", pid=os.getpid())["running"], "クライアントのプロセス状態")
    require(call("list_processes", name_contains="__absent_mcp_qa__")["processes"] == [], "プロセス絞り込み")
    require(Path(call("git_resolve", repository_path=str(ROOT))["repository_root"]) == ROOT, "Gitルート")
    require(call("git_status", repository_path=str(ROOT))["head"], "Git状態")
    trees = call("git_worktree_list", repository_path=str(ROOT))["worktrees"]
    require(any(Path(tree["worktree"]) == ROOT for tree in trees), "worktree一覧")
    require(call("adb_devices", adb_path=str(work / "missing.exe"))["error"] == "adb_not_found", "ADB未導入時")
    require(call("x_fetch_post", url="https://example.org/status/123")["status"] == "invalid_input", "X入力")
    plan = call("local_read_plan", steps=[{"operation": "read_text", "args": {"path": path, "max_chars": 80}}])
    require(plan["steps"][0]["result"]["text"] == "あいうえお", "ローカル一括読取")
    if os.name == "nt":
        observation = call("desktop_observe", mode="windows", title_contains="__absent_mcp_qa__")
        require(observation["observation_id"] and observation["windows"] == [], "デスクトップ観測")
    info = call("system_info")["gateway"]
    if info["fastsh"]["available"]:
        first = call("fastsh_run", cmd="cat VERSION", cwd=str(ROOT))
        second = call("fastsh_run_batch", cmds=["cat VERSION", "cat VERSION"], cwd=str(ROOT))
        require(first["ok"] and second["ok"] and first["pid"] == second["pid"], "fastsh常駐")
    else:
        print("fastsh が未導入または無効のため常駐確認を省略", flush=True)
    require(Path(call("tool_log_info")["log_root"]) == work / "logs", "テレメトリ出力先")
    summary = call("tool_log_summary", top_n=100)
    # 予熱1回 + 計測25回 + バイナリ照合1回。ワーカーとの二重計上も検出する。
    require(any(row["tool"] == "hash_file" and row["calls"] == 27 for row in summary["tools"]), "ログ集計")


def verify_network(client, work, channel):
    call = client.call
    with fixture() as (url, polls, first):
        require(call("wait_tcp", port=int(url.rstrip("/").split(":")[-1]))["ready"], "TCP待機")
        require(call("wait_http", url=url, body_contains="Local QA")["ready"], "HTTP待機")
        require(call("http_request", method="GET", url=url, max_response_bytes=4)["text"] == "<!do", "HTTP上限")
        dst = work / "download.html"
        call("download_url", url=url, destination=str(dst))
        require(dst.read_bytes() == HTML, "ダウンロード")
        req = client.send("tools/call", {"name": "wait_http", "arguments": {
            "url": url + "poll", "expected_status": 503, "timeout_sec": 12, "interval_sec": 0.1,
        }})
        require(first.wait(4), "キャンセル対象が開始しない")
        require(call("read_text", path="VERSION")["text"], "並行実行")
        client.send("notifications/cancelled", {"requestId": req, "reason": "QA"}, notify=True)
        client.cancelled.add(req)
        sleep(0.3)
        count = len(polls)
        sleep(0.65)
        require(count == len(polls), "キャンセル後もHTTP再試行が継続")
        require(client.result(client.send("ping", {})) == {}, "キャンセル後の応答")
        started = call("browser_start", headless=True, channel=channel, width=640, height=480)
        sid = started["session_id"]
        try:
            call("browser_navigate", session_id=sid, url=url)
            call("browser_fill", session_id=sid, selector="#name", value="検証")
            call("browser_click", session_id=sid, selector="#go")
            text = call("browser_page_text", session_id=sid, selector="#result")
            require(text["text"] == "検証", "ブラウザ入力")
            require(call("browser_screenshot", session_id=sid)["width"] == 640, "画像サイズ")
        finally:
            require(call("browser_close", session_id=sid)["closed"], "ブラウザ終了")


@contextmanager
def job_scope(work):
    """比較中にどちらかの版が停止しても、検証ジョブに終了を通知して回収を待つ。"""
    marker = work / "resume"
    try:
        yield marker
    finally:
        marker.touch(exist_ok=True)
        for path in (work / "runtime" / "jobs").glob("*/metadata.json"):
            metadata = json.loads(path.read_text(encoding="utf-8"))
            deadline = monotonic() + 45
            while not metadata.get("worker_pid") and metadata.get("status") == "starting" and monotonic() < deadline:
                sleep(.25)
                metadata = json.loads(path.read_text(encoding="utf-8"))
            pid = metadata.get("worker_pid")
            if pid:
                try:
                    worker = psutil.Process(pid)
                    if abs(worker.create_time() - metadata["worker_create_time"]) < 0.01:
                        worker.wait(timeout=30)
                except psutil.NoSuchProcess:
                    pass


def verify(label, command, reconnect, work, channel, previous=None):
    work.mkdir()
    with job_scope(work) as marker:
        return run(label, command, reconnect, work, channel, previous, marker)


def run(label, command, reconnect, work, channel, previous, marker):
    with Client(command, work) as client:
        info = client.initialize()
        listing = client.result(client.send("tools/list", {}))
        tools = listing["tools"]
        names = [tool["name"] for tool in tools]
        require(not listing.get("nextCursor") and len(set(names)) == len(names), "一覧の欠落・重複")
        require(names[:2] == ["desktop_observe", "desktop_act"], "デスクトップツール順")
        if previous:
            old_info, old_tools = previous
            fields = contract_diff(info, old_info)
            require(not fields, f"initialize差分 {fields}")
            by_name = {tool["name"]: tool for tool in old_tools}
            require(names == list(by_name), "ツール名または順序変更")
            for tool in tools:
                old = by_name[tool["name"]]
                diff = contract_diff(tool, old)
                require(not diff, f"{tool['name']} の契約差分 {diff}")
        metrics = {"一覧件数": len(names), "initialize_ms": client.init_ms, "一覧後RSS_MiB": client.rss()}
        for name in ("read_text", "hash_file"):
            samples = []
            client.call(name, path="VERSION")
            for _ in range(25):
                t0 = perf_counter()
                client.call(name, path="VERSION")
                samples.append((perf_counter() - t0) * 1000)
            metrics[f"{name}_中央値ms"] = round(median(samples), 3)
            metrics[f"{name}_p95ms"] = round(sorted(samples)[23], 3)
        print(label, metrics, flush=True)
        verify_operations(client, work)
        verify_network(client, work, channel)
        print(label, "操作後RSS_MiB", client.rss(), flush=True)
        args = dict(runtime_dir=str(work / "runtime"))
        program = (
            "import pathlib,sys,time\nprint('before')\ndeadline=time.monotonic()+60\n"
            "while not pathlib.Path(sys.argv[1]).exists():\n"
            " if time.monotonic() > deadline: sys.exit(1)\n time.sleep(.05)\nprint('after')"
        )
        start = dict(**args, cwd=str(ROOT), idempotency_key=work.name + "-" + work.parent.name,
                     command=[sys.executable, "-u", "-c", program, str(marker)])
        job = client.call("job_start", **start)
        key = dict(job_id=job["job_id"], **args)
        deadline = monotonic() + 40
        while job["status"] == "starting" and monotonic() < deadline:
            sleep(.2)
            job = client.call("job_status", **key)
        require(job["status"] == "running", f"長時間ジョブ起動 {job['status']}")
        require(client.call("job_wait", **key, timeout_sec=0.05)["timed_out"], "ジョブ待機期限")
        called = client.called
    with Client(reconnect, work) as client:
        client.initialize()
        try:
            require(client.call("job_status", **key)["status"] == "running", "実行中のジョブへ再接続")
            jobs = client.call("job_list", active_only=True, **args)["jobs"]
            require([entry["job_id"] for entry in jobs] == [key["job_id"]], "実行中ジョブ一覧")
            replay = client.call("job_start", **start)
            require(replay["job_id"] == key["job_id"] and replay["pid"] == job["pid"], "再接続後の冪等性")
        finally:
            marker.touch()
        done = client.call("job_wait", **key, timeout_sec=10)
        require(done["status"] == "exited" and done["exit_code"] == 0, "再接続後のジョブ終了")
        require(client.call("job_tail", **key)["stdout"].splitlines() == ["before", "after"], "ジョブ出力")
        peer = "旧版" if reconnect == PYTHON else "新版"
        print(f"{label}→{peer} 成功ツール合計 {len(called | client.called)} 種、"
              "並行・キャンセル・ジョブ再接続を確認", flush=True)
    return info, tools


def verify_worker_recovery(command, work):
    work.mkdir()
    with Client(command, work) as client:
        client.initialize()
        # rmcp の既定 16 MiB を越える単一要求でも完全なバイナリが届く。
        path = work / "large.bin"
        body = bytes(12 * 1024 * 1024 + 3)
        client.call("write_file_base64", path=str(path), base64_data=base64.b64encode(body).decode())
        require(path.read_bytes() == body, "大容量の stdio 入力")
        marker = "qa-worker-literal-0d791"
        client.call("write_text", path=str(path), text=marker)
        require(client.call("read_text", path=str(path), encoding="ascii")["text"] == marker, "特殊 codec")
        # 起動した専用ワーカーだけを対象に切断し、次の新規要求で復帰できることを確認する。
        root = psutil.Process(client.proc.pid)
        group = [p for p in root.children(recursive=True) if "home_mcp_gateway.native_worker" in p.cmdline()]
        require(group, "ワーカーを識別できない")
        leaf = next(p for p in group if not p.children())
        leaf.terminate()
        leaf.wait(timeout=10)
        deadline = monotonic() + 10
        while root.children() and monotonic() < deadline:
            sleep(.05)
        require(client.call("read_text", path=str(path))["text"] == marker, "Rustの継続")
        require(client.call("read_text", path=str(path), encoding="ascii")["text"] == marker, "ワーカー再起動")
        logs = list((work / "logs").rglob("*.jsonl"))
        require(len(logs) == 1, "計時ログ出力")
        data = logs[0].read_text(encoding="utf-8")
        require(marker not in data, "計時ログからの本文漏洩")
        event = next(json.loads(line) for line in data.splitlines() if json.loads(line)["tool"] == "write_text")
        require(event["args"]["text"] == {"type": "str", "chars": len(marker)}, "本文の長さだけを記録")
        print("大容量入力、ログの秘匿、ワーカー切断後の復帰を確認", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--exe", type=Path)
    mode.add_argument("--baseline-only", action="store_true")
    parser.add_argument("--channel", default="msedge" if os.name == "nt" else None)
    args = parser.parse_args()
    base = ROOT / ".local" / "tmp"
    configured = Path(os.environ.get("TEMP", ""))
    parent = configured if configured.is_relative_to(base) and ".." not in configured.parts else base
    require(parent.resolve() == parent and parent.is_relative_to(base), "作業先のリンクを拒否")
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=parent, prefix="stdio-migration-") as tmp:
        binary = [str(args.exe.resolve(strict=True)), "stdio"] if args.exe else PYTHON
        old = verify("旧版", PYTHON, binary, Path(tmp) / "old", args.channel)
        if args.exe:
            verify("新版", binary, PYTHON, Path(tmp) / "new", args.channel, old)
            verify_worker_recovery(binary, Path(tmp) / "recovery")


if __name__ == "__main__":
    main()
