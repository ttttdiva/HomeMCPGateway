[日本語](README.md) | [English](README.en.md) | [简体中文](README.zh-CN.md)

# Home MCP Gateway

**A tunnel MCP server that lets cloud AI (ChatGPT / Claude Duet / Claude Code / claude.ai / Muse / Gemini) operate a Windows workspace through MCP tools.** (It also works for operating your own PC at home.)

The PC runs one Gateway (96 tools), and each AI service registers it as its own connector (plugin). No inbound ports need to be opened.

```text
ChatGPT        ── OpenAI Secure MCP Tunnel ──┐
Claude Duet ─┐
Claude Code ─┤                               ├─> Home MCP Gateway ─> Windows
claude.ai   ─┴─ HTTPS (e.g. Cloudflare Tunnel)┤   (files / commands / browser /
Muse           ── HTTPS (e.g. Cloudflare Tunnel)┘    desktop / Git / Android ...)
```

> **Warning:** The Gateway has **unrestricted** access to files, processes, network, and desktop with the permissions of the running Windows user. Use it only over private connections that you alone use, and never share its URLs or tokens.

## What it can do

Just ask in chat, and the AI does things like this on the Windows machine running the Gateway:

| Area | Examples |
| --- | --- |
| Files | Read/write, search, copy/move/delete, hash |
| Commands & processes | Run PowerShell / shell / Python; start, monitor, and stop processes |
| Long-running jobs | Run CLI agents such as Codex in the background, check progress, and steer them |
| Development | Git status, worktree creation, diffs, and cleanup |
| Browser | Playwright automation, attach to a signed-in Edge ([guide](docs/browser-edge-attach.ja.md)) |
| Desktop | Screenshots, screen observation and Computer Use clicks/typing ([details](docs/computer-use.ja.md)) |
| Network | HTTP requests, downloads, waiting for ports/HTTP readiness |
| X posts | Anonymous public post, long text, article, thread, image and video/GIF URL retrieval (`x_fetch_post`) |
| Android | Tap, type, screenshots, and app management over ADB |

## Common setup

Requires Windows, rustup (Rust 1.100.1), MSVC build tools, CMake, PowerShell 7 and Python 3.10+. The default server uses Rust, rmcp, Axum and Tokio. Python workers handle browser and desktop automation and persistent jobs.

```powershell
git clone https://github.com/ttttdiva/HomeMCPGateway
Set-Location HomeMCPGateway
.\scripts\setup_windows.ps1
```

Then set up only the AI services you want to use. Each one runs as an auto-starting scheduled task.

## ChatGPT

Uses OpenAI Secure MCP Tunnel (requires a workspace with Developer mode).

1. Extract the **full** Windows ZIP of [tunnel-client](https://github.com/openai/tunnel-client/releases/latest) into the repository, or point `TUNNEL_CLIENT_PATH` in `.env` at it.
2. Create a Tunnel in [OpenAI Tunnels settings](https://platform.openai.com/settings/organization/tunnels) and associate it with your ChatGPT workspace. Create a Restricted key with only **Tunnels: Read / Use** under [API keys](https://platform.openai.com/settings/organization/api-keys).
3. Create `.env` and install the task:

   ```powershell
   Copy-Item .env.example .env   # fill in CONTROL_PLANE_TUNNEL_ID and CONTROL_PLANE_API_KEY
   .\scripts\install_autostart.ps1   # registers and starts "80_HomeMCPGateway - ChatGPT"
   ```

4. In ChatGPT Developer mode, create an app with connection **Tunnel** and authentication **No authentication**. Never enter the API key into ChatGPT.

For a one-off manual connection use `.\scripts\connect_tunnel.ps1`; to restart use `Restart-Gateway.bat`.

## Gemini / Muse / Claude Duet / Claude Code (cloud)

Claude Duet can use the registered Claude custom connector to call Gateway tools directly. No separate application or repository is required.

No separate infrastructure repository is required. Select only the services you want:

```powershell
.\scripts\setup_remote_http.ps1 -Services gemini,muse,claude
```

Use `-DdnsHost mcp.example.com` or `-PublicOrigin https://mcp.example.com` for an existing HTTPS origin. Otherwise cloudflared allocates Quick Tunnel URLs (which change on restart). Dedicated locally managed named tunnels are supported too. Setup initializes credentials, installs scheduled tasks, and checks connectivity.

**For agent-assisted installation, follow the [remote HTTP setup guide](docs/remote-http-setup.ja.md#english-quick-start).** Gemini manual OAuth registration has a dedicated script. See [Gemini Tasks](docs/gemini-tasks-mcp.ja.md), [Claude](docs/claude-code-remote-mcp.md), and [Muse](docs/muse-full-gateway.md).

## Scheduled tasks

| Task name | Client | Local |
| --- | --- | --- |
| `80_HomeMCPGateway - ChatGPT` | ChatGPT | tunnel-client |
| `80_HomeMCPGateway - Claude Code` | Claude Duet / Claude Code / claude.ai | `127.0.0.1:8766` |
| `80_HomeMCPGateway - Muse` | Muse | `127.0.0.1:8765` |
| `80_HomeMCPGateway - Gemini` | Gemini Tasks | `127.0.0.1:8767` |

After changing code or `.env`, restart the relevant task with `Stop-ScheduledTask` → `Start-ScheduledTask`, then refresh the tool list on the AI side.

## More docs

- [Codex launch and WindowsApps handling](docs/codex-app-server.md) — Codex started by the Gateway runs with full access and inherits the full environment
- [Muse Workspace MCP](docs/muse-workspace-mcp.md) — a separate server that exposes only registered worktrees to Muse

## Troubleshooting

- **Tools missing or stale:** Check that the task is running, then refresh the tool list in the AI's connector.
- **ChatGPT never reaches `ready`:** Check the Tunnel ID, the Restricted key's permissions (Tunnels Read / Use), and the Tunnel–workspace association.
- **Pasted a secret by mistake:** Rotate that key/token immediately and remove it from conversations and logs.

## Tests

```powershell
.\.venv\Scripts\python.exe -m pip install -e ".[dev]"
.\.venv\Scripts\python.exe -m pytest -q
```

## fastsh integration

The optional resident fastsh runtime exposes `fastsh_run`, `fastsh_run_batch`, and `fastsh_session`. Configure `HOME_MCP_FASTSH_ENABLED` and `HOME_MCP_FASTSH_PATH` as needed.
