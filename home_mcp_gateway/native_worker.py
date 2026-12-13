"""Rust から専用パイプで呼ぶ Windows / Playwright / ジョブのアダプター。

MCP サーバーや外部リスナーは起動しない。ブラウザー・観測 ID は同じイベント
ループで維持し、同期処理は並行実行する。標準出力は内部応答だけに使う。
"""
from __future__ import annotations

import asyncio
import inspect
import json
import os
import sys

from . import core, telemetry

_CORE = frozenset({
    "system_info", "screenshot", "run_command", "start_process", "process_status",
    "list_processes", "kill_process", "hash_file", "read_text", "write_text",
    "append_text", "move_path", "glob_paths", "path_info", "list_directory",
    "read_file_base64", "write_file_base64", "make_directory", "copy_path", "delete_path",
})


def resolve(name):
    if name in _CORE:
        return getattr(core, name)
    if name == "tool_log_summary":
        return telemetry.summarize_logs
    if name == "local_read_plan":
        from .local_plan import local_read_plan
        return local_read_plan
    if name == "image_library_register_context":
        from .image_library import image_library_register_context
        return image_library_register_context
    if name in {"wait_tcp", "wait_http"}:
        from .readiness import TOOLS
    elif name.startswith("browser_"):
        from .browser_qa import TOOLS
    elif name.startswith("desktop_"):
        from .desktop import TOOLS
    elif name.startswith("job_"):
        from .jobs import TOOLS
    else:
        raise ValueError("unknown_adapter")
    return next(fn for fn in TOOLS if fn.__name__ == name)


async def execute(request):
    name = request["name"]
    args = request["args"]
    try:
        fn = resolve(name)
        if inspect.iscoroutinefunction(fn):
            value = await fn(**args)
        elif name == "desktop_act":
            from .desktop_input import run_cancellable
            value = await run_cancellable(fn, **args)
        else:
            value = await asyncio.to_thread(fn, **args)
        if isinstance(value, dict):
            return {"value": value}
        return {"wire": value.model_dump(mode="json", by_alias=True, exclude_none=True)}
    except Exception as error:
        message = f"Error executing tool {name}"
        if name.startswith(("browser_", "desktop_", "job_")):
            message += f": {type(error).__name__}: {error}"
        return {"error": message}


async def serve():
    # 標準ハンドルを子へ渡すと、Git がパイプを読み取ろうとして競合する。
    # IPC は専用の非継承 FD へ退避し、標準入出力は無効化する。
    source = os.fdopen(os.dup(0), "rb")
    output = os.fdopen(os.dup(1), "wb")
    with open(os.devnull, "r+b") as sink:
        os.dup2(sink.fileno(), 0)
        os.dup2(sink.fileno(), 1)
    if os.name == "nt":
        import msvcrt
        import win32api
        win32api.SetStdHandle(-10, msvcrt.get_osfhandle(0))
        win32api.SetStdHandle(-11, msvcrt.get_osfhandle(1))
    pending = {}
    lock = asyncio.Lock()

    async def respond(request):
        seq = request["id"]
        try:
            result = await execute(request)
            try:
                data = json.dumps(dict(id=seq, **result), ensure_ascii=True, allow_nan=False)
            except (TypeError, ValueError):
                data = json.dumps({"id": seq, "error": "invalid_adapter_output"})
            async with lock:
                # 途中でキャンセルされてもフレームの境界を守る。
                output.write(data.encode("ascii") + b"\n")
                output.flush()
        finally:
            pending.pop(seq, None)

    try:
        while line := await asyncio.to_thread(source.readline):
            request = json.loads(line)
            seq = request["id"]
            if "cancel" in request:
                if task := pending.get(seq):
                    task.cancel()
                continue
            for key, value in request.get("changes", {}).items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
            pending[seq] = asyncio.create_task(respond(request))
    finally:
        source.close()
        output.close()
        tasks = list(pending.values())
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if "home_mcp_gateway.fastsh_runtime" in sys.modules:
            from .fastsh_runtime import close_all as close_fastsh
            close_fastsh()
        if "home_mcp_gateway.browser_qa" in sys.modules:
            from .browser_qa import close_all
            await close_all()


if __name__ == "__main__":
    if os.environ.get("HOME_MCP_PROFILE"):
        raise SystemExit("invalid profile")
    asyncio.run(serve())
