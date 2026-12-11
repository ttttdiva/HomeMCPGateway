"""On-demand Rust Cua Driver MCP adapter (shared implementation in 41/80).
No permanent daemon, no global-input fallback after an uncertain dispatch.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
from pathlib import Path
import queue
import subprocess
import threading
import time


class CuaError(RuntimeError):
    def __init__(self, code, *, uncertain=False):
        self.code = code
        self.uncertain = uncertain
        super().__init__(code)


def legacy_enabled():
    return os.getenv("CUA_DRIVER_BACKEND", "").lower() == "legacy"


def executable():
    if os.name != "nt" or legacy_enabled():
        return None
    explicit = os.getenv("CUA_DRIVER_PATH")
    if explicit:
        path = Path(explicit)
        if not path.is_file():
            raise CuaError("cua_driver_configured_executable_missing")
        return str(path.resolve())
    root = vendored_root()
    path = root / "cua-driver.exe"
    if not path.is_file():
        raise CuaError("cua_driver_bundled_executable_missing")
    validate_vendored_bundle(root)
    return str(path.resolve())


VENDORED_MANIFEST_SHA256 = "40220d705c3a0ff42ef5bddc47e8486f59b4e0cc1b3ceecf574c3e730ecd9503"
VENDORED_FILES = frozenset({"cua-driver.exe", "cua-driver-uia.exe", "cua-cursor-theme.exe",
                            "LICENSE.md", "THIRD_PARTY_NOTICES.md", "manifest.json"})


def vendored_root():
    # PyInstaller sets __file__ relative to its private extraction root.
    # This path is also valid for editable installs and ordinary wheels.
    return Path(__file__).resolve().parent / "vendor" / "cua_driver"


def _sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def validate_vendored_bundle(root=None):
    root = Path(root) if root is not None else vendored_root()
    try:
        entries = {p.name: p for p in root.iterdir()}
        if set(entries) != VENDORED_FILES or any(not p.is_file() or p.is_symlink() for p in entries.values()):
            raise ValueError("bundle inventory mismatch")
        manifest = entries["manifest.json"]
        if _sha256(manifest) != VENDORED_MANIFEST_SHA256:
            raise ValueError("manifest mismatch")
        data = json.loads(manifest.read_bytes())
        if set(data["files"]) != VENDORED_FILES - {"manifest.json"}:
            raise ValueError("manifest inventory mismatch")
        for name, expected in data["files"].items():
            if _sha256(entries[name]) != expected:
                raise ValueError("file digest mismatch")
    except (OSError, ValueError, KeyError, TypeError) as exc:
        raise CuaError("cua_driver_bundled_integrity_error") from exc
    return root


class Driver:
    """Private stdio runtime. One transaction owns observations and action tokens."""
    def __init__(self, binary, cancelled=None, timeout=25):
        self.binary = binary
        self.cancelled = cancelled or (lambda: None)
        self.timeout = timeout
        self.proc = None
        self.messages = queue.Queue()
        self.seq = 0

    def __enter__(self):
        self.cancelled()
        self.proc = subprocess.Popen(
            [self.binary, "mcp"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, encoding="utf-8", errors="strict",
            text=True, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        def read():
            try:
                for line in self.proc.stdout:
                    self.messages.put(json.loads(line))
            except Exception:
                pass
            finally:
                self.messages.put(None)
        threading.Thread(target=read, daemon=True, name="cua-stdio-reader").start()
        try:
            self.request("initialize", {"protocolVersion": "2025-06-18",
                         "capabilities": {}, "clientInfo": {"name": "desktop-adapter", "version": "1"}})
            self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
            return self
        except BaseException:
            self.close()
            raise

    def send(self, message):
        self.proc.stdin.write(json.dumps(message, ensure_ascii=True) + "\n")
        self.proc.stdin.flush()

    def request(self, method, params, *, mutating=False):
        self.cancelled()
        self.seq += 1
        ident = self.seq
        try:
            self.send({"jsonrpc": "2.0", "id": ident, "method": method, "params": params})
            deadline = time.monotonic() + self.timeout
            while time.monotonic() < deadline:
                self.cancelled()
                try:
                    reply = self.messages.get(timeout=.1)
                except queue.Empty:
                    continue
                if reply is None:
                    raise CuaError("cua_driver_disconnected", uncertain=mutating)
                if reply.get("id") != ident:
                    continue
                if "error" in reply:
                    raise CuaError("cua_driver_protocol_error", uncertain=mutating)
                return reply["result"]
            raise CuaError("cua_driver_timeout", uncertain=mutating)
        except CuaError:
            raise
        except Exception as exc:
            raise CuaError("cua_driver_interrupted", uncertain=mutating) from exc

    def call(self, tool, args, *, mutating=False):
        result = self.request("tools/call", {"name": tool, "arguments": args}, mutating=mutating)
        data = result.get("structuredContent") or {}
        if result.get("isError"):
            code = data.get("code") or "cua_driver_refused"
            # Only report machine codes; never echo UI text or user input.
            if not isinstance(code, str) or not code.replace("_", "").isalnum() or len(code) > 80:
                code = "cua_driver_refused"
            raise CuaError(code, uncertain=mutating and code not in {
                "background_unavailable", "foreground_unavailable", "stale_observation",
                "stale_element", "stale_snapshot", "permission_denied"})
        if mutating:
            status = data.get("status")
            effect = data.get("effect")
            if data.get("ok") is False or status in ("failed", "error", "refused") or effect in ("unknown", "no_effect", "not_applied", "partial", "suspected_noop", "refused"):
                raise CuaError("cua_driver_effect_unverified", uncertain=True)
        return result

    def close(self):
        if self.proc is None:
            return
        p = self.proc
        try:
            if p.stdin:
                p.stdin.close()
            p.wait(timeout=2)
        except Exception:
            p.kill()
            p.wait(timeout=3)
        finally:
            if p.stdout:
                p.stdout.close()

    def __exit__(self, *_):
        self.close()

    def observe(self, pid, hwnd, *, screenshot=True, elements=True, max_elements=250, max_image_dimension=0):
        result = self.call("get_window_state", {
            "pid": int(pid), "window_id": int(hwnd), "tree_format": "elements",
            "include_screenshot": screenshot, "include_accessibility_tree": elements,
            "max_elements": max_elements, "max_image_dimension": max_image_dimension,
        })
        state = result.get("structuredContent") or {}
        if state.get("pid") != int(pid) or state.get("window_id") != int(hwnd):
            raise CuaError("cua_driver_target_mismatch")
        return state, next((b for b in result.get("content", []) if b.get("type") == "image"), None)


def frame_rect(frame):
    if not isinstance(frame, dict):
        return None
    try:
        x, y, w, h = (int(frame[k]) for k in ("x", "y", "w", "h"))
    except (KeyError, TypeError, ValueError):
        return None
    return [x, y, x+w, y+h]


def element_match(state, target):
    """Refuse ambiguity; match the exact observed screen rectangle, role and label."""
    rect = target.get("rect")
    label = target.get("label", "")
    role = str(target.get("type", "")).casefold()
    matches = [e for e in state.get("elements", [])
               if e.get("element_token") and e.get("enabled", True)
               and frame_rect(e.get("frame")) == rect
               and str(e.get("role", "")).casefold() == role
               and e.get("label", "") == label]
    if len(matches) != 1:
        raise CuaError("cua_driver_stale_or_ambiguous_element")
    return matches[0]


def pixel(state, x, y):
    if x is None or y is None or not all(math.isfinite(v) for v in (x, y)):
        raise CuaError("cua_driver_coordinates_required")
    b = state.get("window_bounds") or {}
    scale = state.get("frame_scale", 1)
    sx = round((x - b["x"]) * scale)
    sy = round((y - b["y"]) * scale)
    if not (0 <= sx < state["screenshot_width"] and 0 <= sy < state["screenshot_height"]):
        raise CuaError("cua_driver_point_outside_window")
    return sx, sy


def perform(driver, *, pid, hwnd, action, x=None, y=None, end_x=None, end_y=None,
            text="", keys=None, button="left", delta_x=0, delta_y=0, duration_ms=350,
            modifiers=None, delivery_mode="background", target=None, validate=None,
            state=None, token=None):
    """One exact-window operation. Never replay or switch foreground automatically."""
    if delivery_mode not in ("background", "foreground"):
        raise CuaError("cua_driver_invalid_delivery_mode")
    pointer = action in ("click", "double_click", "right_click", "middle_click", "drag", "move")
    # Pixel actions are grounded in the fresh captured frame; keep its token alive
    # in this same MCP transport until dispatch.
    if state is None:
        state, _ = driver.observe(pid, hwnd, screenshot=pointer or (action == "scroll" and x is not None),
                                  elements=bool(target) or not pointer)
    elif state.get("pid") != int(pid) or state.get("window_id") != int(hwnd):
        raise CuaError("cua_driver_target_mismatch")
    if validate:
        validate()
    args = {"pid": int(pid), "window_id": int(hwnd), "delivery_mode": delivery_mode}
    if target:
        e = element_match(state, target)
        if token is not None and e.get("element_token") != token:
            raise CuaError("cua_driver_stale_or_ambiguous_element")
        if pointer and x is not None and y is not None:
            rect = frame_rect(e.get("frame"))
            if not rect or not (rect[0] <= x < rect[2] and rect[1] <= y < rect[3]):
                raise CuaError("cua_driver_point_outside_element")
        if action in ("click", "type") and button == "left" and not modifiers and delivery_mode == "background":
            # type_text with element token replaces the entire value, unlike
            # the legacy insert-text contract. Do not use this path for insert.
            if action == "click" and "invoke" in e.get("actions", []):
                args["element_token"] = e["element_token"]
        if x is None or y is None:
            r = frame_rect(e.get("frame"))
            if r:
                x, y = (r[0]+r[2])//2, (r[1]+r[3])//2
    if action in ("click", "double_click", "right_click", "middle_click"):
        if action == "right_click":
            button = "right"
        if action == "middle_click":
            button = "middle"
        args["button"] = button
        args["count"] = 2 if action == "double_click" else 1
        if "element_token" not in args:
            args["x"], args["y"] = pixel(state, x, y)
            if state.get("capture_id"):
                args["capture_id"] = state["capture_id"]
        if modifiers:
            args["modifier"] = modifiers
        tool = "click"
    elif action == "drag":
        args["from_x"], args["from_y"] = pixel(state, x, y)
        args["to_x"], args["to_y"] = pixel(state, end_x, end_y)
        args.update(button=button, duration_ms=duration_ms)
        if modifiers:
            args["modifier"] = modifiers
        tool = "drag"
    elif action == "set_value":
        if not target:
            raise CuaError("cua_driver_set_value_requires_element")
        args.update(element_token=e["element_token"], value=text)
        tool = "set_value"
    elif action in ("text", "type"):
        args.update(text=text, literal=True)
        if target and not target.get("focused"):
            # The token writes a replacement, not an insertion. Selecting a
            # field by pixel click would also destroy an existing selection.
            raise CuaError("cua_driver_targeted_insert_requires_focus_or_set_value")
        tool = "type_text"
    elif action in ("key", "press"):
        if not keys:
            raise CuaError("cua_driver_keys_required")
        args["keys"] = list(keys)
        tool = "hotkey"
    elif action == "press_key":
        if not keys:
            raise CuaError("cua_driver_keys_required")
        sent = 0
        try:
            for key in keys:
                if validate:
                    validate()
                driver.call("press_key", {**args, "key": key}, mutating=True)
                sent += 1
        except Exception as exc:
            if sent:
                raise CuaError("cua_driver_partial_sequence", uncertain=True) from exc
            raise
        return {"backend": "CuaDriver", "delivery_mode": delivery_mode,
                "execution_status": "accepted", "verification": {"status": "unknown"}}
    elif action == "scroll":
        if (delta_x and delta_y) or modifiers:
            raise CuaError("cua_driver_combined_scroll_requires_legacy")
        delta = delta_x or delta_y
        if not delta or abs(delta) % 120 or abs(delta)//120 > 50:
            raise CuaError("cua_driver_scroll_units_unsupported")
        args.update(direction=("right" if delta_x > 0 else "left") if delta_x else ("up" if delta_y > 0 else "down"),
                    amount=abs(delta)//120, by="line")
        if x is not None or y is not None:
            args["x"], args["y"] = pixel(state, x, y)
        tool = "scroll"
    elif action == "move":
        # Cua's synthetic cursor is not equivalent to SetCursorPos / app hover.
        # Preserve the explicit legacy operation instead of claiming a no-op.
        raise CuaError("cua_driver_real_pointer_move_requires_legacy")
    else:
        raise CuaError("cua_driver_action_unsupported")
    if validate:
        validate()
    result = driver.call(tool, args, mutating=True)
    native = result.get("structuredContent") or {}
    # A successful dispatch and an application-level effect are different.
    # UIA Invoke frequently reports unverifiable even when its handler ran.
    # A value replacement can be independently checked on a fresh read.
    verification = {"status": "unknown"}
    if action == "set_value":
        try:
            current, _ = driver.observe(pid, hwnd, screenshot=False)
            live = element_match(current, target)
            if live.get("value") == text and not live.get("is_password", False):
                verification = {"status": "confirmed", "kind": "value_readback"}
        except Exception:
            pass  # Input may already have happened: never retry from this path.
    return {"backend": "CuaDriver", "delivery_mode": delivery_mode,
            "execution_status": "accepted", "driver_effect": native.get("effect", "unknown"),
            "verification": verification, "retry_policy": "observe_before_retry"}
