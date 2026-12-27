"""Bridge one Codex stdio connection to the in-process MCP app."""

import os
import sys
from urllib.parse import urlsplit


async def _run() -> None:
    try:
        import anyio
        import httpx
        from mcp.client.streamable_http import streamable_http_client
        from mcp.server.stdio import stdio_server
    except ImportError as exc:
        raise SystemExit(
            'McpHost requires "mcp>=1.26,<2" in the trusted_python environment'
        ) from exc

    url = sys.argv[1]
    endpoint = urlsplit(url)
    if endpoint.scheme != "http" or endpoint.hostname != "127.0.0.1" or not endpoint.port:
        raise SystemExit("Expected a loopback MCP endpoint")

    async def forward(source, destination):
        async for item in source:
            if isinstance(item, Exception):
                raise item
            await destination.send(item)
        tasks.cancel_scope.cancel()

    # Only this child connects to the host. Never send its bearer or messages
    # through a proxy, even when the CLI loads proxy overrides from .env.
    async with stdio_server() as (stdin, stdout):
        try:
            async with (
                httpx.AsyncClient(
                    headers={"Authorization": os.environ.pop("CODEX_MCP_HOST_AUTH")},
                    trust_env=False,
                    timeout=httpx.Timeout(30.0, read=300.0),
                ) as client,
                streamable_http_client(url, http_client=client) as (incoming, outgoing, _),
                stdout,
                anyio.create_task_group() as tasks,
            ):
                tasks.start_soon(forward, stdin, outgoing)
                tasks.start_soon(forward, incoming, stdout)
        finally:
            # Signal EOF to Codex before stdio_server waits for its blocking
            # stdin reader. Otherwise each side waits for the other on failure.
            os.close(sys.stdout.fileno())


if __name__ == "__main__":
    import asyncio

    asyncio.run(_run())
