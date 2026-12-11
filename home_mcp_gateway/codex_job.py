"""Standalone Codex command, transport validation and JSONL evidence helpers."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
from typing import Any
import uuid

MAX_JSONL_BYTES = 64 << 20
WINDOWS_COMMAND_LIMIT = 32767
OFFICIAL_ENTRYPOINT_SUFFIX = ("node_modules", "@openai", "codex", "bin", "codex.js")
APP_SERVER_TRANSPORT = "codex_app_server"
APP_SERVER_SPEC_KEYS = {"model", "model_provider", "effort", "input_text", "cwd", "sandbox", "approval_policy", "approvals_reviewer"}


def app_server_enabled() -> bool:
    """The separate transport is opt-in; ambient Codex config cannot enable it."""
    return os.environ.get("HOME_MCP_CODEX_APP_SERVER_ENABLED") == "1"


def validate_app_server_spec(spec: Any, *, model: str | None = None, effort: str | None = None,
                             input_text: str | None = None, cwd: str | None = None) -> dict[str, Any]:
    """Validate the complete immutable spec, including all restrictive policy values."""
    if (not isinstance(spec, dict) or set(spec) != APP_SERVER_SPEC_KEYS
            or not all(isinstance(value, str) for value in spec.values())):
        raise ValueError("invalid_app_server_spec")
    try:
        for value, limit, newlines in ((spec["model"], 160, False), (spec["input_text"], 100_000, True)):
            if (not value.strip() or len(value) > limit or "\x00" in value
                    or any(ord(c) < 32 and (not newlines or c not in "\r\n\t") for c in value)):
                raise ValueError("invalid_app_server_spec")
        spec["model"].encode("utf-8")
        spec["input_text"].encode("utf-8")
    except (ValueError, UnicodeEncodeError):
        raise ValueError("invalid_app_server_spec") from None
    if (spec["model_provider"] != "openai" or spec["effort"] not in {"low", "medium", "high", "xhigh", "max"}
            or spec["sandbox"] != "read-only" or spec["approval_policy"] != "never" or spec["approvals_reviewer"] != "user"
            or not isinstance(spec["cwd"], str) or not spec["cwd"] or "\x00" in spec["cwd"]
            or not Path(spec["cwd"]).is_absolute()):
        raise ValueError("invalid_app_server_spec")
    expected = {"model": model, "effort": effort, "input_text": input_text, "cwd": cwd}
    if any(value is not None and spec[key] != value for key, value in expected.items()):
        raise ValueError("invalid_app_server_spec")
    return dict(spec)


def _is_sha(value: Any) -> bool:
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def canonical_file(value: Any, *, official_entrypoint: bool = False) -> str:
    if not isinstance(value, str) or not value or "\x00" in value:
        raise ValueError("invalid_path")
    candidate = Path(value)
    if not candidate.is_absolute():
        raise ValueError("invalid_path")
    resolved = candidate.resolve(strict=True)
    if not resolved.is_file():
        raise ValueError("invalid_path")
    if os.path.normcase(os.path.normpath(str(resolved))) != os.path.normcase(os.path.normpath(value)):
        raise ValueError("invalid_path")
    if official_entrypoint:
        parts = tuple(part.casefold() for part in resolved.parts[-len(OFFICIAL_ENTRYPOINT_SUFFIX):])
        if parts != tuple(part.casefold() for part in OFFICIAL_ENTRYPOINT_SUFFIX):
            raise ValueError("invalid_path")
    return str(resolved)


def make_argv(node_executable: str, entrypoint: str, model: str, effort: str, message: str) -> list[str]:
    return [node_executable, entrypoint, "exec", "-m", model, "-c", f'model_reasoning_effort="{effort}"', "--json", message]


def validate_app_server_command(command: Any) -> list[str]:
    """Only the existing official Node entrypoint, in its default stdio mode."""
    if (not isinstance(command, list) or len(command) != 3
            or not all(isinstance(arg, str) for arg in command) or command[2] != "app-server"):
        raise ValueError("invalid_app_server_command")
    node = canonical_file(command[0])
    if Path(node).name.casefold() not in {"node", "node.exe"}:
        raise ValueError("invalid_app_server_command")
    entrypoint = canonical_file(command[1], official_entrypoint=True)
    normalized = [node, entrypoint, "app-server"]
    if command != normalized:
        raise ValueError("invalid_app_server_command")
    validate_command_line(normalized)
    return normalized


def make_app_server_argv(node_executable: str, entrypoint: str) -> list[str]:
    return validate_app_server_command([node_executable, entrypoint, "app-server"])


def command_line_chars(argv: list[str]) -> int:
    """Windows CreateProcess command line size, including its terminating NUL."""
    import subprocess
    return len(subprocess.list2cmdline(argv).encode("utf-16-le")) // 2 + 1


def validate_command_line(argv: list[str]) -> None:
    if command_line_chars(argv) > WINDOWS_COMMAND_LIMIT:
        raise ValueError("command_line_too_long")


def parse_codex_jsonl(data: bytes, expected_thread_id: str | None = None, max_bytes: int = MAX_JSONL_BYTES) -> dict[str, Any]:
    """Verify a complete own --json stream and select its final agent_message."""
    if not isinstance(data, bytes) or len(data) > max_bytes:
        return {"state": "result_pending", "code": "result_too_large"}
    log_digest = hashlib.sha256(data).hexdigest()
    try:
        text = data.decode("utf-8", errors="strict")
        events = [json.loads(line) for line in text.splitlines() if line.strip()]
    except (UnicodeDecodeError, ValueError, RecursionError):
        return {"state": "result_pending", "code": "invalid_jsonl"}
    if not events or any(not isinstance(event, dict) for event in events):
        return {"state": "result_pending", "code": "empty_or_invalid_jsonl"}
    starts = [event for event in events if event.get("type") == "thread.started"]
    if len(starts) != 1 or not isinstance(starts[0].get("thread_id"), str):
        return {"state": "result_pending", "code": "thread_identity_invalid"}
    thread_id = starts[0]["thread_id"]
    try:
        thread_id = str(uuid.UUID(thread_id)).lower()
    except (ValueError, AttributeError):
        return {"state": "result_pending", "code": "thread_identity_invalid"}
    if expected_thread_id is not None and thread_id != expected_thread_id.lower():
        return {"state": "result_pending", "code": "thread_identity_mismatch"}
    for event in events:
        event_thread = event.get("thread_id")
        if event_thread is not None and event_thread != thread_id:
            return {"state": "result_pending", "code": "thread_identity_conflict"}
    terminals = [(index, event) for index, event in enumerate(events)
                 if event.get("type") in ("turn.completed", "turn.failed", "error")]
    if len(terminals) != 1:
        return {"state": "result_pending", "code": "terminal_record_invalid"}
    terminal_index, terminal = terminals[0]
    if terminal_index != len(events) - 1:
        return {"state": "result_pending", "code": "events_after_terminal"}
    if terminal.get("type") != "turn.completed":
        return {"state": "failed", "code": "turn_failed", "thread_id": thread_id,
                "log_digest": log_digest, "log_bytes": len(data)}
    thread_start_index = next(index for index, event in enumerate(events) if event.get("type") == "thread.started")
    messages: list[tuple[str, Any]] = []
    for index, event in enumerate(events):
        if event.get("type") == "item.completed":
            item = event.get("item")
            if isinstance(item, dict) and item.get("type") == "agent_message":
                if index <= thread_start_index or index >= terminal_index or not isinstance(item.get("text"), str):
                    if index <= thread_start_index:
                        continue
                    return {"state": "result_pending", "code": "agent_message_invalid"}
                messages.append((item["text"], item.get("id")))
    if not messages:
        return {"state": "result_pending", "code": "final_message_missing"}
    result_text, final_item_id = messages[-1]
    result_digest = hashlib.sha256(result_text.encode("utf-8")).hexdigest()
    evidence = {"thread_id": thread_id, "result_digest": result_digest, "log_digest": log_digest, "log_bytes": len(data)}
    evidence_digest = hashlib.sha256(json.dumps(evidence, sort_keys=True, separators=(",", ":")).encode("utf-8")).hexdigest()
    result = {"state": "succeeded", "thread_id": thread_id, "result_text": result_text,
              "result_digest": result_digest, "result_chars": len(result_text), "log_digest": log_digest,
              "log_bytes": len(data), "evidence_digest": evidence_digest}
    if isinstance(final_item_id, str):
        result["final_item_id"] = final_item_id
    return result
