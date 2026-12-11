import asyncio

import pytest
from mcp.server.mcpserver.exceptions import ToolError

from mcp.server import MCPServer
from home_mcp_gateway.scoped_mcp import register_scoped_tool


def read_sample(path: str, offset: int = 0):
    """Read a sample."""


def test_native_tool_schema_and_dispatch():
    calls = []

    async def dispatch(*args):
        calls.append(args)
        return {"success": True}

    async def run():
        server = MCPServer("scoped test")
        register_scoped_tool(server, read_sample, dispatch)
        tool, = await server.list_tools()
        assert tool.name == "read_sample"
        assert set(tool.input_schema["properties"]) == {"path", "offset", "scope_token", "operation_id"}
        assert set(tool.input_schema["required"]) == {"path", "scope_token", "operation_id"}
        result = await server.call_tool("read_sample", {"path": "x", "scope_token": "a", "operation_id": "b"})
        assert not result.is_error
        assert calls == [("a", "read_sample", {"path": "x", "offset": 0}, "b")]
        with pytest.raises(ToolError):
            await server.call_tool("read_sample", {"path": "x", "operation_id": "b"})
        assert len(calls) == 1

    asyncio.run(run())
