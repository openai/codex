import asyncio
import sys
import traceback
from dataclasses import asdict
from unittest.mock import Mock

import pytest

from openai_codex import (
    AsyncCodex,
    Codex,
    CodexConfig,
    CodexError,
    InvalidRequestError,
    TransportClosedError,
)
from openai_codex.client import CodexClient
from openai_codex.types import (
    InitializeResponse,
    McpAuthStatus,
    McpServerConnectionStatus,
    McpServerStatus,
    McpServerStatusPage,
)

SECRET = "https://user:secret@private.example/path?token=credential"


def _server(**fields):
    return {
        "name": "docs",
        "authStatus": "unsupported",
        "tools": {},
        "resources": [],
        "resourceTemplates": [],
        **fields,
    }


@pytest.fixture
def rpc_mock(monkeypatch):
    rpc = Mock(return_value={"userAgent": "codex/0.179.0"})
    monkeypatch.setattr(CodexClient, "start", lambda self: None)
    monkeypatch.setattr(CodexClient, "_write_message", lambda *args: None)
    monkeypatch.setattr(CodexClient, "_request_raw", rpc)
    return rpc


def test_status_is_opt_in_and_drops_sensitive_metadata(rpc_mock):
    server = _server(
        environmentId="local",
        authStatus="bearerToken",
        runtimeStatus="connected",
        httpOrigin="https://private.example",
        httpUrl=SECRET,
        serverInfo={"name": "docs", "version": "1", "websiteUrl": SECRET},
        serverCapabilities={"tools": {}, "resources": {}, "experimental": {SECRET: {}}},
        toolListMeta={"url": SECRET},
        tools={
            name: {"name": name, "inputSchema": {"default": SECRET}, "_meta": {"url": SECRET}}
            for name in ("search", "read")
        },
        toolsError=None,
    )
    with Codex() as codex:
        assert [call.args[0] for call in rpc_mock.call_args_list] == ["initialize"]
        rpc_mock.return_value = {"data": [server], "nextCursor": "opaque"}
        page = codex.mcp_server_status()
    assert rpc_mock.call_args.args == ("mcpServerStatus/list", {"detail": "toolsAndAuthOnly"})
    assert page == McpServerStatusPage(
        data=(
            McpServerStatus(
                name="docs",
                environment_id="local",
                auth_status=McpAuthStatus.bearer_token,
                runtime_status=McpServerConnectionStatus.connected,
                tools=("read", "search"),
                capabilities=("resources", "tools"),
                tool_discovery_failed=False,
            ),
        ),
        next_cursor="opaque",
    )
    assert "private.example" not in repr(asdict(page))


def test_async_status_initializes_once_and_preserves_scope_across_pages(rpc_mock):
    rpc_mock.side_effect = [
        {"userAgent": "codex/0.179.0"},
        {"data": [_server(toolsError=None), _server(toolsError=SECRET)], "nextCursor": "a+b/="},
        {"data": [_server()], "nextCursor": None},
    ]

    async def read():
        codex = AsyncCodex()
        try:
            first = await codex.mcp_server_status(thread_id="t", limit=2)
            last = await codex.mcp_server_status(thread_id="t", limit=2, cursor=first.next_cursor)
            return first, last
        finally:
            await codex.close()

    first, last = asyncio.run(read())
    params = {"detail": "toolsAndAuthOnly", "threadId": "t", "limit": 2}
    init, page1, page2 = rpc_mock.call_args_list
    assert init.args[0] == "initialize"
    assert page1.args == ("mcpServerStatus/list", params)
    assert page2.args == ("mcpServerStatus/list", {**params, "cursor": "a+b/="})
    assert last.next_cursor is None
    assert [(s.tools, s.tool_discovery_failed) for s in first.data + last.data] == [
        ((), False),  # Empty catalog.
        ((), True),  # Discovery failed.
        ((), None),  # Older runtime omitted toolsError.
    ]
    assert last.data[0].runtime_status is last.data[0].capabilities is None
    assert SECRET not in repr(asdict(first))


@pytest.mark.parametrize(
    ("failure", "expected"),
    [
        (InvalidRequestError(-32600, SECRET, {"url": SECRET}), InvalidRequestError),
        (TransportClosedError(SECRET), TransportClosedError),
        ({"data": [{"httpUrl": SECRET}]}, CodexError),
    ],
)
def test_request_failures_raise_without_exposing_the_wire_payload(rpc_mock, failure, expected):
    with Codex() as codex:
        rpc_mock.side_effect = [failure]
        with pytest.raises(expected) as caught:
            codex.mcp_server_status()
    assert caught.value.__context__ is None
    assert SECRET not in "".join(traceback.format_exception(caught.value))
    if isinstance(caught.value, InvalidRequestError):
        assert (caught.value.code, caught.value.data) == (-32600, None)


def _read_status(config, use_async):
    async def read():
        async with AsyncCodex(config) as codex:
            await codex.mcp_server_status()

    if use_async:
        asyncio.run(read())
    else:
        with Codex(config) as codex:
            codex.mcp_server_status()


@pytest.mark.parametrize("use_async", [False, True])
def test_status_write_failure_survives_client_cleanup(monkeypatch, use_async):
    # Keep stdout open so the writer exercises a broken pipe before the router sees EOF.
    script = """
import json, os, sys, time
request = json.loads(sys.stdin.readline())
os.close(0)
print(json.dumps({"id": request["id"], "result": {"userAgent": "codex/0.179.0"}}), flush=True)
time.sleep(10)
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", script))

    def initialize(client):
        return client.request("initialize", {}, response_model=InitializeResponse)

    monkeypatch.setattr(CodexClient, "initialize", initialize)
    with pytest.raises(TransportClosedError) as caught:
        _read_status(config, use_async)
    assert caught.value.__context__ is None


@pytest.mark.parametrize("use_async", [False, True])
@pytest.mark.parametrize("suffix", [b"\xe2\x82", b"\xff"], ids=["truncated", "invalid"])
def test_malformed_utf8_does_not_expose_response_bytes(monkeypatch, use_async, suffix):
    # Wait for the request, then exit with a malformed UTF-8 response.
    response = SECRET.encode() + suffix
    script = f"import sys; sys.stdin.buffer.readline(); sys.stdout.buffer.write({response!r})"
    config = CodexConfig(launch_args_override=(sys.executable, "-c", script))
    monkeypatch.setattr(
        CodexClient, "initialize", lambda self: InitializeResponse(userAgent="codex/0.179.0")
    )
    with pytest.raises(CodexError, match="Invalid MCP server status response") as caught:
        _read_status(config, use_async)
    assert caught.value.__context__ is None
    assert SECRET not in "".join(traceback.format_exception(caught.value))
