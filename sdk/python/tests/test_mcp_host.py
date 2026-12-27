import asyncio
import importlib.util
import json
import logging
import os
import shutil
import sys
import threading
from dataclasses import replace
from http.client import HTTPConnection
from pathlib import Path
from urllib.parse import urlsplit

import pytest
from app_server_harness import AppServerHarness

from openai_codex import AsyncCodex, Codex, Sandbox
from openai_codex.generated.v2_all import (
    ListMcpServerStatusResponse,
    McpResourceReadResponse,
    McpServerToolCallResponse,
)
from openai_codex.mcp_host import _LIFESPAN_TIMEOUT, McpHost


class App:
    def __init__(self, *, fail=None):
        self.events = []
        self.fail = fail

    async def __call__(self, scope, receive, send):
        if scope["type"] == "lifespan":
            for step in ("startup", "shutdown"):
                assert await receive() == {"type": f"lifespan.{step}"}
                self.events.append(step)
                if step == self.fail:
                    await send({"type": f"lifespan.{step}.failed", "message": step})
                    return
                await send({"type": f"lifespan.{step}.complete"})
            return

        assert b"authorization" not in dict(scope["headers"])
        self.events.append(scope["path"])
        await send({"type": "http.response.start", "status": 204})
        await send({"type": "http.response.body", "body": b""})


def request(url, *credentials):
    endpoint = urlsplit(url)
    connection = HTTPConnection(endpoint.hostname, endpoint.port, timeout=5)
    try:
        connection.putrequest("POST", endpoint.path)
        for value in credentials:
            connection.putheader("Authorization", value)
        connection.endheaders()
        return connection.getresponse().status
    finally:
        connection.close()


def test_authentication_and_lifetime():
    app = App()
    logger = logging.getLogger("uvicorn.access")
    original = (list(logger.handlers), logger.propagate)
    with (
        McpHost(app, trusted_python=sys.executable, path="/custom") as first,
        McpHost(App(), trusted_python=sys.executable) as second,
    ):
        url = first["args"][-1]
        assert urlsplit(url).hostname == "127.0.0.1"
        auth = first["env"]["CODEX_MCP_HOST_AUTH"]
        other = second["env"]["CODEX_MCP_HOST_AUTH"]
        assert auth not in repr(first)
        assert auth not in " ".join(first["args"])
        assert auth not in os.environ.values()
        assert request(url) == 401
        assert request(url, other) == 401
        assert request(url, auth, other) == 401
        assert request(url, auth) == 204
        assert request(second["args"][-1], other) == 204
    assert app.events == ["startup", "/custom", "shutdown"]
    assert (logger.handlers, logger.propagate) == original
    with pytest.raises(OSError):
        request(url, auth)


def test_lifespan_failures():
    with (
        pytest.raises(RuntimeError, match="failed to start"),
        McpHost(App(fail="startup"), trusted_python=sys.executable),
    ):
        pytest.fail("A failed startup must not return a config")
    with (
        pytest.raises(RuntimeError, match="MCP server failed"),
        McpHost(App(fail="shutdown"), trusted_python=sys.executable),
    ):
        pass
    with (
        pytest.raises(ValueError, match="caller"),
        McpHost(App(fail="shutdown"), trusted_python=sys.executable),
    ):
        raise ValueError("caller")


@pytest.mark.parametrize(
    ("phase", "fail"), [("startup", None), ("shutdown", None), ("shutdown", "shutdown")]
)
def test_cancel_async_host(phase, fail, monkeypatch):
    app = App(fail=fail)

    async def run():
        loop = asyncio.get_running_loop()
        paused = asyncio.Event()
        resume = threading.Event()

        async def pause_lifespan(scope, receive, send):
            async def checkpoint(message):
                if message["type"].startswith(f"lifespan.{phase}."):
                    loop.call_soon_threadsafe(paused.set)
                    assert await asyncio.to_thread(resume.wait, 5)
                await send(message)

            await app(scope, receive, checkpoint)

        host = McpHost(pause_lifespan, trusted_python=sys.executable)
        join_timeout = loop.create_future()
        join = host._thread.join

        def observe_join(timeout=None):
            loop.call_soon_threadsafe(join_timeout.set_result, timeout)
            join(timeout)

        monkeypatch.setattr(host._thread, "join", observe_join)

        async def serve():
            async with host:
                assert phase == "shutdown"

        task = asyncio.create_task(serve())
        await asyncio.wait_for(paused.wait(), timeout=15)
        try:
            # Deliver cancellations in separate event loop iterations while
            # the ASGI app is still holding the lifespan response.
            for _ in range(1 if fail else 2):
                task.cancel()
                checkpoint = asyncio.Event()
                loop.call_soon(checkpoint.set)
                await checkpoint.wait()
                assert not task.done()
            # Keep the lifespan paused until the worker join starts. Check its
            # budget without sleeping through two nearly full lifespan timeouts.
            timeout = await asyncio.wait_for(join_timeout, timeout=5)
        finally:
            resume.set()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert not host._thread.is_alive()
        assert timeout is not None
        if phase == "startup":
            assert timeout >= 2 * _LIFESPAN_TIMEOUT

    asyncio.run(run())
    assert app.events == ["startup", "shutdown"]


def test_requires_absolute_bridge_interpreter():
    with pytest.raises(ValueError, match="absolute"):
        McpHost(App(), trusted_python="python")


def test_fastmcp_with_local_codex_clients(tmp_path, monkeypatch):
    """Run with the optional mcp package and a local CLI. No model or credentials required."""
    fastmcp = pytest.importorskip("mcp.server.fastmcp")
    server = fastmcp.FastMCP("inventory")
    stock = {"pears": 3}

    @server.tool()
    def count(item: str) -> int:
        return stock[item]

    @server.resource("inventory://fruits")
    def fruits() -> str:
        return json.dumps(stock)

    async def read_resource(config, settings):
        async with AsyncCodex(config) as client:
            thread = await client.thread_start(
                config=settings, ephemeral=True, sandbox=Sandbox.workspace_write
            )
            result = await client._client.request(
                "mcpServer/resource/read",
                {"threadId": thread.id, "server": "inventory", "uri": "inventory://fruits"},
                response_model=McpResourceReadResponse,
            )
            assert json.loads(result.contents[0].root.text) == stock

    # Simulate the app SDK living in a .venv writable by the first client.
    trusted_python = sys.executable
    venv = tmp_path / "project" / ".venv"
    package = venv / "site-packages" / "openai_codex"
    shutil.copytree(Path(__file__).parents[1] / "src/openai_codex", package)
    spec = importlib.util.spec_from_file_location(
        "openai_codex.workspace_host", package / "mcp_host.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    monkeypatch.setattr(sys, "executable", str(venv / "bin/python"))

    with (
        AppServerHarness(tmp_path) as harness,
        module.McpHost(server.streamable_http_app(), trusted_python=trusted_python) as entry,
    ):
        base = harness.app_server_config()
        # Use only our local fixture as the proxy, including inside the bridge.
        proxy = dict.fromkeys(
            ("http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "ALL_PROXY", "all_proxy"),
            harness.responses.url,
        )
        config = replace(
            base,
            experimental_api=False,
            cwd=str(venv.parent),
            env={**base.env, **proxy, "NO_PROXY": "*", "no_proxy": "*"},
        )
        (harness.codex_home / ".env").write_text("NO_PROXY=localhost\nno_proxy=localhost\n")
        entry["env"].update(proxy, NO_PROXY="localhost", no_proxy="localhost")
        settings = {"mcp_servers": {"inventory": entry}}
        with Codex(config) as client:
            thread = client.thread_start(
                config=settings, ephemeral=True, sandbox=Sandbox.workspace_write
            )
            status = client._client.request(
                "mcpServerStatus/list",
                {"threadId": thread.id},
                response_model=ListMcpServerStatusResponse,
            )
            inventory = next(server for server in status.data if server.name == "inventory")
            assert "count" in inventory.tools
            stock["pears"] += 1
            # Client B must still use the trusted runtime and original bridge.
            # site.py reports ordinary exceptions and continues. SystemExit
            # makes loading sitecustomize from PYTHONPATH fail the launch.
            poison = "raise SystemExit('workspace code executed')"
            (package / "_mcp_host_bridge.py").write_text(poison)
            (venv.parent / "sitecustomize.py").write_text(poison)
            entry["env"]["PYTHONPATH"] = str(venv.parent)
            asyncio.run(read_resource(config, settings))

            def count_via_codex(item):
                return client._client.request(
                    "mcpServer/tool/call",
                    {
                        "threadId": thread.id,
                        "server": "inventory",
                        "tool": "count",
                        "arguments": {"item": item},
                    },
                    response_model=McpServerToolCallResponse,
                )

            assert count_via_codex("missing").is_error
            result = count_via_codex("pears")
            assert not result.is_error
            assert result.content[0]["text"] == "4"
        assert not any(
            request.path == entry["args"][-1] for request in harness.responses.requests()
        )
