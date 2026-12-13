# Cua Driver (Windows Computer Use)

The native window input engine is Cua Driver's Rust runtime. The Python adapter
starts a private stdio MCP process on demand; no service, permanent daemon,
browser profile change or third-party model is required. Existing browser
automation, device selection, desktop captures and physical game input remain
separate.

## Installation and discovery

The pinned Windows x64 release **0.73.0** is committed in this project's own
home_mcp_gateway/vendor/cua_driver/ directory, with its manifest and upstream
notices. Each project has its own complete copy of the native executable
and Windows helpers. No PATH entry, shared tool directory, Git clone of Cua,
network download, or Rust installation is required at runtime. Ordinary
Python wheel installation retains the bundle.
The official source is https://github.com/trycua/cua/releases/tag/cua-driver-rs-v0.73.0 .
An explicit trusted-host CUA_DRIVER_PATH override remains available for
development only; the default never searches another application or PATH.

## Delivery semantics

- Default targeted window actions use background delivery (UIA / synthetic
  window input). A refused background operation never automatically raises
  a window or resends the operation.
- Explicit `delivery_mode=foreground` uses the driver's foreground path.
  Use only when visible control is authorized; re-observe before retry.
- Explicit `delivery_mode=legacy` or host `CUA_DRIVER_BACKEND=legacy`
  preserves existing input behavior. Desktop-wide physical input, explicit
  focus/restore and the held-key game API retain their original paths.
- Window-targeted actions must observe/validate the PID, HWND and geometry;
  stale observations and ambiguous control matches are rejected.
- API acceptance is not proof of the intended effect. Inspect the returned
  driver effect and obtain a new observation. Uncertain dispatches are never
  blindly replayed. `set_value` is a full replacement, unlike `type`.
- Cua Driver cannot deliver every Chromium/GTK/game/occluded surface action
  in the background. Keep the existing Playwright/browser broker for web
  content; explicit legacy physical input covers unsupported controls.

## Window capture

Gateway window observations prefer the separate Windows Graphics Capture worker
and fall back to PrintWindow in automatic mode. The native frame wait is 3
seconds; the default total worker budget also reserves 5 seconds for process
startup, imports, teardown, PNG encoding and IPC. Worker containment and explicit
shorter caller timeouts are unchanged. Inspect `capture_attempts` before acting:
PrintWindow can fail to represent GPU-rendered content. Windows integrity-level
and foreground restrictions still apply to input; do not silently replay an
uncertain action or elevate the Gateway to work around them.

## Smoke test

Run the deterministic adapter tests before deploying. The integration was
also exercised with a disposable non-activating WinForms window: the external
click counter and edit field were inspected independently, and the original
foreground HWND was checked after each action.
