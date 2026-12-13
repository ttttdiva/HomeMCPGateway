"""稼働中の選択ファイルには触れず、配置と切戻しの境界を検証する。"""
import hashlib
import pytest
from home_mcp_gateway import launcher


def test_switch_preserves_installed_image_and_fails_closed(tmp_path, monkeypatch):
    root = tmp_path.resolve()
    monkeypatch.setattr(launcher, "ROOT", root)
    monkeypatch.setattr(launcher, "BASE", root / ".runtime/native")
    monkeypatch.setattr(launcher, "SELECTOR", launcher.BASE / "active")
    assert launcher.selected() is None
    exe = root / "target/release" / launcher.EXE
    exe.parent.mkdir(parents=True)
    exe.write_bytes(b"first")
    launcher.activate("rust")
    first = launcher.selected()
    assert first.parent.name == hashlib.sha256(b"first").hexdigest()
    exe.write_bytes(b"second")
    assert first.read_bytes() == b"first"
    launcher.activate("rust")
    second = launcher.selected()
    assert second.read_bytes() == b"second"
    assert first.read_bytes() == b"first"
    launcher.activate("python")
    assert launcher.selected() is None
    launcher.activate("rust")
    assert launcher.selected() == second
    second.write_bytes(b"modified")
    with pytest.raises(RuntimeError):
        launcher.selected()
    launcher.SELECTOR.write_text("../other", encoding="ascii")
    with pytest.raises(RuntimeError):
        launcher.selected()
