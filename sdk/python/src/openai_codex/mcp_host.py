"""Serve an existing Streamable HTTP MCP application on loopback."""

import asyncio
import os
import secrets
import socket
import threading
from concurrent.futures import Future
from pathlib import Path
from typing import TYPE_CHECKING

from .types import JsonObject

if TYPE_CHECKING:
    from starlette.types import ASGIApp

__all__ = ["McpHost"]

_LIFESPAN_TIMEOUT = 10
# Capture the bridge with the host code. A later client must never execute a
# script that an earlier workspace-write turn could have replaced on disk.
_BRIDGE = Path(__file__).with_name("_mcp_host_bridge.py").read_text(encoding="utf-8")


class _Authorization(str):
    def __repr__(self) -> str:
        return "'Bearer [redacted]'"


def _authenticated(app: "ASGIApp", authorization: bytes, stopping: threading.Event) -> "ASGIApp":
    async def handle(scope, receive, send):
        if scope["type"] == "http":
            headers = scope["headers"]
            values = [v for k, v in headers if k.lower() == b"authorization"]
            if (
                stopping.is_set()
                or len(values) != 1
                or not secrets.compare_digest(values[0], authorization)
            ):
                await send(
                    {
                        "type": "http.response.start",
                        "status": 401,
                        "headers": [(b"www-authenticate", b"Bearer")],
                    }
                )
                await send({"type": "http.response.body", "body": b""})
                return
            # The credential authenticates the local hop only.
            scope = {
                **scope,
                "headers": [(k, v) for k, v in headers if k.lower() != b"authorization"],
            }
        await app(scope, receive, send)

    return handle


class McpHost:
    """Run a Streamable HTTP ASGI app in a dedicated thread for one context.

    Supply an absolute trusted_python with mcp>=1.26,<2 installed. The
    interpreter, environment and dependencies must be outside every client's
    writable roots. Use `with` or `async with` and keep the returned entry private.
    """

    def __init__(self, app: "ASGIApp", *, trusted_python: str | Path, path: str = "/mcp") -> None:
        try:
            import uvicorn
        except ImportError as exc:
            raise ImportError(
                'McpHost requires Uvicorn. Run pip install "uvicorn>=0.31.1".'
            ) from exc

        python = Path(trusted_python)
        if not python.is_absolute() or not python.is_file() or not os.access(python, os.X_OK):
            raise ValueError("trusted_python must be an absolute path to a Python executable")

        if not path.startswith("/") or path.startswith("//") or any(c in path for c in "?#\\"):
            raise ValueError("Expected a local MCP endpoint path such as /mcp")

        ready: Future[JsonObject | None] = Future()
        stopping = threading.Event()
        token = _Authorization("Bearer " + secrets.token_urlsafe(32))

        class Server(uvicorn.Server):
            async def startup(self, sockets: list[socket.socket] | None = None) -> None:
                if not sockets:
                    raise RuntimeError("McpHost requires its bound loopback socket")
                await asyncio.wait_for(super().startup(sockets), timeout=_LIFESPAN_TIMEOUT)
                if self.started:
                    port = sockets[0].getsockname()[1]
                    ready.set_result(
                        {
                            "command": str(python),
                            "cwd": str(python.parent),
                            "args": ["-I", "-c", _BRIDGE, f"http://127.0.0.1:{port}{path}"],
                            "env": {"CODEX_MCP_HOST_AUTH": token},
                            "required": True,
                            "startup_timeout_sec": 30,
                        }
                    )

            async def on_tick(self, counter: int) -> bool:
                # Older Uvicorn skips shutdown when should_exit is set during startup.
                return stopping.is_set() or await super().on_tick(counter)

            async def shutdown(self, sockets: list[socket.socket] | None = None) -> None:
                await asyncio.wait_for(super().shutdown(sockets), timeout=_LIFESPAN_TIMEOUT)
                if self.lifespan.should_exit:
                    raise RuntimeError("ASGI application failed during shutdown")

        self._server = Server(
            uvicorn.Config(
                _authenticated(app, token.encode(), stopping),
                interface="asgi3",
                ws="none",
                proxy_headers=False,
                log_config=None,
                lifespan="on",
                workers=1,
                timeout_graceful_shutdown=2,
            )
        )
        self._ready = ready
        self._stopping = stopping
        self._thread = threading.Thread(target=self._run, name="codex-mcp-host", daemon=True)
        self._error: BaseException | None = None

    def _run(self) -> None:
        # Bind once and give the socket to Uvicorn. Running off the main thread
        # also keeps the application's signal handlers and event loop untouched.
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
                sock.bind(("127.0.0.1", 0))
                asyncio.run(self._server.serve(sockets=[sock]))
        except BaseException as exc:
            # Uvicorn can raise SystemExit on a failed lifespan startup.
            self._error = exc
        finally:
            if not self._ready.done():
                self._ready.set_result(None)

    def _wait_ready(self) -> JsonObject:
        config = self._ready.result(timeout=_LIFESPAN_TIMEOUT + 2)
        if config is None:
            raise RuntimeError("MCP server failed to start") from self._error
        return config

    def _join(self, failed: bool) -> None:
        # Cancellation during startup can leave both startup and shutdown to run.
        remaining_phases = 1 if self._ready.done() else 2
        self._thread.join(timeout=remaining_phases * _LIFESPAN_TIMEOUT + 2)
        if not failed:
            if self._thread.is_alive():
                raise TimeoutError("MCP server did not stop")
            if self._error is not None:
                raise RuntimeError("MCP server failed") from self._error

    def __enter__(self) -> JsonObject:
        self._thread.start()
        try:
            return self._wait_ready()
        except BaseException:
            self._stopping.set()
            self._join(failed=True)
            raise

    def __exit__(self, exc_type, exc, tb) -> None:
        self._stopping.set()
        self._join(failed=exc_type is not None)

    async def __aenter__(self) -> JsonObject:
        self._thread.start()
        try:
            return await asyncio.to_thread(self._wait_ready)
        except BaseException:
            await self._aclose(failed=True)
            raise

    async def __aexit__(self, exc_type, exc, tb) -> None:
        await self._aclose(failed=exc_type is not None)

    async def _aclose(self, failed: bool) -> None:
        self._stopping.set()
        joined = asyncio.create_task(asyncio.to_thread(self._join, failed))
        # asyncio.wait leaves the join running when its waiter is cancelled.
        # Drain it even through nested cancellation and keep the first cancellation
        # primary if the application also failed during shutdown.
        cancellation = None
        while not joined.done():
            try:
                await asyncio.wait({joined})
            except asyncio.CancelledError as exc:
                cancellation = cancellation or exc
        if cancellation is not None:
            raise cancellation from joined.exception()
        joined.result()
