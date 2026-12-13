"""起動先の選択。検証中の target から直接起動せず、選択済みの版だけを使う。"""
from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BASE = ROOT / ".runtime" / "native"
SELECTOR = BASE / "active"
EXE = "home-mcp-gateway.exe"


def checked(path: Path) -> Path:
    if path.resolve() != path or not path.is_relative_to(BASE):
        raise RuntimeError("Gateway の起動先にリンクを使用できません")
    return path


def digest(path: Path) -> str:
    with path.open("rb") as stream:
        sha = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


def selected() -> Path | None:
    if not checked(SELECTOR).exists():
        return None  # 既存の未移行インストール
    version = SELECTOR.read_text("ascii").strip()
    if version == "python":
        return None
    if not re.fullmatch("[0-9a-f]{64}", version):
        raise RuntimeError("Gateway の版指定が不正です")
    binary = checked(BASE / version / EXE)
    if digest(binary) != version:
        raise RuntimeError("Gateway 実行ファイルのハッシュ不一致")
    return binary


def activate(engine: str) -> None:
    checked(BASE).mkdir(parents=True, exist_ok=True)
    version = "python"
    if engine == "rust":
        source = ROOT / "target/release" / EXE
        if source.resolve() != source:
            raise RuntimeError("ビルド出力のリンクを拒否しました")
        version = digest(source)
        target = checked(BASE / version / EXE)
        target.parent.mkdir(exist_ok=True)
        if not target.exists():
            with tempfile.TemporaryDirectory(dir=BASE) as tmp:
                staging = Path(tmp) / EXE
                shutil.copyfile(source, staging)
                if digest(staging) != version:
                    raise RuntimeError("配置中にビルドが変更されました")
                os.replace(staging, target)
        if digest(target) != version:
            raise RuntimeError("実行ファイルの検証に失敗しました")
    checked(SELECTOR)
    with tempfile.TemporaryDirectory(dir=BASE) as tmp:
        marker = Path(tmp) / "active"
        marker.write_text(version + "\n", "ascii")
        os.replace(marker, SELECTOR)


def cli():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("engine", choices=["rust", "python", "status"])
    mode = parser.parse_args().engine
    if mode != "status":
        activate(mode)
    print(selected() or "python")

def main() -> None:
    """既存の stdio ランチャーと pip エントリで同じ起動先を選ぶ。"""
    profile = os.environ.get("HOME_MCP_PROFILE")
    if profile:
        from .local_agent_profile import PROFILE, clean_environment, main as scoped
        if profile != PROFILE:
            raise SystemExit("invalid HOME_MCP_PROFILE")
        env = clean_environment(os.environ)
        os.environ.clear()
        os.environ.update(env)
        scoped()
        return
    for name in tuple(os.environ):
        if name in {"CONTROL_PLANE_API_KEY", "OPENAI_ADMIN_KEY"} or name.endswith("_RUNTIME_API_KEY"):
            os.environ.pop(name, None)
    native = None if sys.argv[1:] == ["--reference"] else selected()
    if native:
        raise SystemExit(subprocess.call(
            [str(native), "stdio"], cwd=ROOT, stdin=sys.stdin, stdout=sys.stdout, stderr=sys.stderr,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        ))
    from .server import mcp
    mcp.run()
