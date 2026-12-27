"""Connect through a local SSH forward to an independently managed App Server."""

import logging
import os
import socket
import sys
from contextlib import suppress
from pathlib import Path
from threading import Timer

from websockets.sync.client import ClientConnection, connect

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _bootstrap import ensure_local_sdk_src

ensure_local_sdk_src()

from openai_codex import AppServerTransport, CodexConfig


class RemoteConnection(ClientConnection):
    """Interrupt stalled writes if the normal close handshake cannot finish."""

    def close(self, code: int = 1000, reason: str = "") -> None:
        # A blocked send holds the WebSocket lock before close_timeout starts.
        # An independent socket shutdown interrupts that send and the reader.
        deadline = Timer(3, self._abort)
        deadline.start()
        try:
            super().close(code, reason)
        finally:
            deadline.cancel()

    def _abort(self) -> None:
        with suppress(OSError):
            self.socket.shutdown(socket.SHUT_RDWR)


def open_connection() -> AppServerTransport:
    port = int(os.environ.get("CODEX_SERVER_PORT", "4500"))
    token = Path(os.environ["CODEX_SERVER_TOKEN_FILE"]).read_text(encoding="utf-8").strip()
    if not token or not token.isprintable():
        raise ValueError("Invalid capability token")
    return connect(
        f"ws://127.0.0.1:{port}",
        additional_headers={"Authorization": f"Bearer {token}"},
        proxy=None,
        create_connection=RemoteConnection,
        logger=logging.Logger("codex-connection", level=logging.WARNING),
        open_timeout=10,
        close_timeout=3,
    )


config = CodexConfig(transport_factory=open_connection, experimental_api=False)
