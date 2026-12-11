# Codex app-server steering

This transport is disabled by default. Set `HOME_MCP_CODEX_APP_SERVER_ENABLED=1`
in the Gateway and worker environment to enable new app-server jobs. The
existing exec route remains available without this setting; an exec job cannot be
steered or converted to app-server after launch.

## Standalone launch

Use `job_start` with a unique `idempotency_key`, the transport and an immutable
spec. The command must be the canonical Node executable and official Codex
entrypoint, followed by `app-server`. For example, substitute installed absolute
paths, a model, and an absolute working directory:

```json
{
  "command": ["C:\\path\\node.exe", "C:\\path\\node_modules\\@openai\\codex\\bin\\codex.js", "app-server"],
  "cwd": "D:\\work\\project",
  "idempotency_key": "my-unique-operation",
  "transport": "codex_app_server",
  "app_server": {
    "model": "MODEL_NAME", "model_provider": "openai", "effort": "high",
    "input_text": "Inspect this project.", "cwd": "D:\\work\\project",
    "sandbox": "read-only", "approval_policy": "never", "approvals_reviewer": "user"
  }
}
```

The spec allows only OpenAI, a read-only sandbox, approval `never`, and reviewer
`user`; cwd must match the launch cwd. Arbitrary RPCs, configuration maps, tools,
plugin options and login options are not accepted. A trusted local integration may
supply its own worker entry and guard through the Python API; these are not MCP
arguments. Existing bound jobs retain their stored identities and fail closed
without their policy provider.

## Tools and receipts

The two new tools have these exact argument bodies:

```json
{
  "job_id": "11111111-1111-4111-8111-111111111111",
  "expected_turn_id": "TURN_ID_FROM_THIS_JOB_STATUS",
  "text": "Synthetic steering: focus the answer on the offline test boundary.",
  "idempotency_key": "synthetic-steer-001"
}
```

```json
{
  "job_id": "11111111-1111-4111-8111-111111111111",
  "idempotency_key": "synthetic-steer-001"
}
```

Their discovery schemas have `type: "object"` and
`additionalProperties: false`. For `job_steer`, the properties and required keys
are exactly `job_id`, `expected_turn_id`, `text`, and `idempotency_key`, all
strings. For `job_steer_status`, they are exactly `job_id` and `idempotency_key`,
both strings. UTF-8 byte limits are enforced by the implementation.

`job_steer` accepts a nonempty UTF-8 text of at most 32 KiB and an idempotency key
of at most 255 characters. At most eight requests may remain pending. Neither
tool accepts a runtime directory, filesystem path, command, model, sandbox, tools,
or an arbitrary protocol `UserInput` object. Both MCP schemas use
`additionalProperties: false`, and runtime argument validation rejects extra keys.
The Gateway authentication boundary and exact job/control identity are the authorization scope. There is no new per-user ownership or ACL system.

The Gateway atomically publishes immutable, job-local requests. The worker alone
writes delivery state and evidence. Reusing a key with the same body returns the
same receipt identity; changing the body conflicts. Receipt reads remain separate
from submit admission and validate the job, binding and metadata integrity.
Public receipt fields do not include the text, credentials or private handles.

| State or evidence | Meaning |
| --- | --- |
| `queued` | Published locally; delivery to the runtime is not established. |
| `sending` | A durable send intent exists. While the connection remains alive, a delayed reply stays correlated to this RPC. |
| `accepted_by_runtime` | A successful native `turn/steer` reply returned the expected turn ID. |
| `rejected` | The request was refused; the fixed reason describes the failure. |
| `not_delivered` | Derived when no send record exists and the mailbox is closed or its worker is gone. |
| `delivery_uncertain` | Derived when a send intent exists but its connection or worker is lost before a durable outcome. |
| `recorded` evidence | An actual native `userMessage.clientId` exactly matched this request's generated `clientUserMessageId`. |

Acceptance does not establish that the model used the input. There is no `applied`
or `consumed` state. Uncertain requests are never automatically resent. A later
receipt can reflect the original RPC's late reply without issuing a new RPC.
Exec jobs return `steer_unsupported`; jobs without an active turn return
`no_active_turn`. A turn-ending race never starts another turn or another job.

Bound jobs may supply a trusted local `JobGuard`; launch and steer checks fail
closed when a binding exists and its guard is unavailable. Unbound standalone
jobs use the Gateway's normal authentication and job identity checks.

## Protocol and result evidence

One existing worker owns one stdio child, one reader and a writer lock. The
adapter initializes with `clientInfo` only. It starts a thread with every pinned
policy field and exactly one generated config key, `model_reasoning_effort`.
The returned model, provider, canonical cwd, sandbox, approval, reviewer and
non-null effort must match before the adapter may send `turn/start`.

Every server request receives its method-specific denial or JSON-RPC error.
Approval requests under `never` produce `policy_unexpected_request` evidence.
Authentication refresh and attestation requests fail closed; the adapter does
not log in or fall back to exec. Existing DPAPI startup environment transfer is
used without copying credentials into spec, metadata or RPC parameters.

`appserver.rpc.jsonl` is the private protocol journal. It holds correlated native
send/receive envelopes, while authentication request content is redacted.
`stdout.log` is only a readable public-tail projection and is not result proof.
The journal is bounded to 64 MiB and a frame to 1 MiB; exceeding either fails
closed with `appserver_evidence_limit`.

A local integration can use the dedicated verifier for the pinned transport. A result requires the target thread/turn's native `turn/completed` and
the last completed target `agentMessage` before it. Other turns, proactive
messages and partial deltas do not supply the final answer. Failed and interrupted
turns cannot succeed. The evidence digest covers the pinned spec, native terminal
proof, final answer digest, and ordered steer digests, delivery states and exact
recording evidence. An uncertain send sets `input_set_uncertain=true`.

Turn outcome and child shutdown are separate facts. After a normal terminal
turn, the worker closes stdin, allows two seconds, and uses the existing identity
checked process-tree termination if needed. `appserver_shutdown_forced` does not
turn a valid completed turn into legacy `nonzero_exit`. A child crash before a
terminal turn is not success. A child whose worker is gone is `unknown` with
`control_lost` and cannot be steered.

`job_stop` attempts native `turn/interrupt`, records the RPC acknowledgement
separately from the native interrupted terminal event, and verifies process-tree
termination. Its single monotonic deadline reserves two seconds of the default
ten-second budget for tree termination. Worker-loss fallback retains exact PID
and process creation-time verification.

## Live checks

The fixture suite uses a Python fake server. Actual provider policy resolution,
steer acceptance, native client IDs, and Windows pipe behavior require a live
runtime test and are not established by the fixture suite.

## Windows Codex shell selection

Gateway job launches, including app-server, and direct
Codex commands submitted through `run_command` or `start_process`, apply a
Windows-only child PATH policy. A `pwsh.exe` in a known WindowsApps alias or
package directory, including PowerShell MSIX paths and resolved links into
them, is unsafe; access errors and other indeterminate lookups are unsafe too.
A confirmed missing `pwsh.exe` leaves the directory available for other aliases.
A nonempty, regular `pwsh.exe` outside those locations is preferred
ahead of them. If no such PowerShell 7 is available, unsafe PATH entries are
removed and the child's SystemRoot `System32/WindowsPowerShell/v1.0` directory
must provide `powershell.exe` on PATH. An absent verified
candidate produces an explicit launch error. No Windows user or system
environment setting is changed. File existence and path resolution are not
proof that a shell can actually run in the Codex sandbox.

The fallback removal also hides all other executable aliases in those entries
from the Codex process and its descendants. Install a usable PowerShell 7
outside WindowsApps to preserve those aliases, or use a CLI's real executable
outside the removed directory. Moving a PowerShell 7 directory to the front can
also change which other programs in that directory take precedence. The
Gateway cannot remove one filename from a
PATH directory. Explicit job environment policy `exclude_alias` retains its
previous forced-removal behavior, including its legacy non-WindowsApps shell
candidate rule; explicit `off`, `diagnose`, and other values
retain the previous diagnose-only behavior. This is a compatibility opt-out,
not a guarantee of a usable shell. A policy value inherited from the Gateway
process does not override automatic selection. For recognized Codex commands,
duplicate case-insensitive PATH keys collapse to one, using the last explicit
value if provided, otherwise the last child value. Fully qualified `%NAME%`
entries use the child environment for expansion and are emitted in the same
expanded form used for inspection. Relative, drive-relative, root-relative,
empty and unresolved entries are preserved but never used to verify a shell;
the Gateway process's working directory is not used to resolve them.

Recognized commands are bare `codex`, `codex.exe`, `codex.cmd`, `codex.bat`,
the official native and Node entrypoints, and the npm shim under the child's
`APPDATA/npm`, in argv or simple command strings. An arbitrary absolute file
named `codex.exe` is not classified by its name alone. Shell
compound commands, variable expansions and Codex invoked inside PowerShell,
Python, or another wrapper cannot be identified as Codex-only launches and do
not receive this policy. Use a direct command for these routes. This is not a
guarantee about a future Codex version's shell lookup behavior; regression
testing must include an actual sandboxed shell after updates.
