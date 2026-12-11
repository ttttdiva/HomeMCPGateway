# Claude Duet / Claude Code (cloud) / claude.ai — Home MCP Gateway

Run the common setup and then install the selected remote HTTP connector:

```powershell
.\scripts\setup_remote_http.ps1 -Services claude
```

See [Remote HTTP setup](remote-http-setup.ja.md) for using an existing DDNS/HTTPS origin, a dedicated named Cloudflare Tunnel, or an automatically allocated Quick Tunnel. No additional repository or AoiTalk installation is required. Claude Duet uses this same remote MCP connector directly. The local listener is 127.0.0.1:8766 and the existing full Gateway tool registry is reused.

The setup initializes separate credentials in `.local/claude-code-mcp/secrets/` and writes the current URL and Bearer header to the private `connector.txt` file. In Claude Desktop or claude.ai, open Customize > Connectors > Custom > Web, enter that URL, choose No sign in, and set the Authorization header from that file. Activate the connector in the Claude Duet session (or Claude Code/claude.ai) and verify the tool list and a read-only tool call. The desktop local-extension configuration is not the same as the remote custom connector. Do not paste credentials in chat.

The scheduled task `80_HomeMCPGateway - Claude Code` starts in the interactive Windows user session. A named or existing stable HTTPS origin preserves the connector URL across restarts; Quick Tunnel URLs rotate.

```powershell
.\.venv\Scripts\python.exe scripts/probe_remote_http.py --services claude
Get-ScheduledTask -TaskName '80_HomeMCPGateway - Claude Code'
```

The endpoint requires the private path plus Bearer token. Other AI services retain independent credentials. Existing tools and permissions are unchanged.
