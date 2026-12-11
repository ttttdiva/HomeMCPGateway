# Offline verification scope

The app-server tests use a Python fake stdio server and do not establish live
Codex or provider behavior. `test_codex_app_server_runtime.py` exercises the
handshake, policy, stop and steer paths; `test_codex_app_server_integration.py`
passes the resulting journal to the real verifier. `test_job_guard_boundary.py`
checks injection, fail-closed behavior and standalone worker execution.

The earlier combined acceptance record covered the then-current dispatcher and
observer fixtures as well as Gateway runtime tests. Those integration tests
belong to the owning application after the separation and their historical
results do not certify the present source tree.

Live behavior, including provider policy resolution, native client IDs, steer
acceptance and Windows pipe behavior, requires separate live verification. See
[the transport contract](codex-app-server.md) for the standalone API.
