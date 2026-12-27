"""Message framing and lifetime of a caller-supplied App Server connection."""

import json
import threading
from typing import Protocol

from ._message_router import MessageRouter
from .errors import CodexError, TransportClosedError
from .models import JsonObject


class AppServerTransport(Protocol):
    """A dedicated, already connected stream of App Server JSON-RPC messages.

    Both clients use blocking methods. One reader calls recv concurrently with
    serialized sends. close must unblock both operations, even on disconnect.
    """

    def send(self, message: str, /) -> None:
        """Send one complete JSON text message without a newline."""
        ...

    def recv(self) -> str | bytes | None:
        """Read one complete JSON message, returning None or raising on EOF."""
        ...

    def close(self) -> None:
        """Release this connection and any resources owned by the launcher."""
        ...


class TransportConnection:
    """Keep replies, pending requests and shutdown bound to one connection."""

    def __init__(self, transport: AppServerTransport, router: MessageRouter) -> None:
        self.router = router
        self._transport = transport
        self._released = threading.Event()

    def write_message(self, payload: JsonObject) -> None:
        message = json.dumps(payload)
        self.router.ensure_open()
        try:
            self._transport.send(message)
        except Exception:
            # An interrupted send may already have taken effect on the server.
            error = TransportClosedError("App Server transport send failed")
            self.close(error)
            raise error from None

    def read_message(self) -> JsonObject:
        try:
            frame = self._transport.recv()
        except Exception:
            raise TransportClosedError("App Server transport receive failed") from None
        if not frame:
            raise TransportClosedError("App Server transport disconnected")
        try:
            message = json.loads(frame)
        except (ValueError, TypeError, RecursionError):
            raise CodexError("Invalid JSON from App Server transport") from None
        if not isinstance(message, dict):
            raise CodexError("Expected a JSON object from App Server transport")
        if "id" in message and type(message["id"]) not in (int, str):
            raise CodexError("Invalid App Server request ID")
        if "method" in message:
            if not isinstance(message["method"], str) or "result" in message or "error" in message:
                raise CodexError("Invalid App Server request or notification")
        elif "id" not in message or ("result" in message) == ("error" in message):
            raise CodexError("Invalid App Server response")
        return message

    def close(self, error: BaseException | None = None) -> None:
        # Never wait for the write lock. The transport may be blocked in send.
        if self.router.fail_all(error or TransportClosedError("App Server transport closed")):
            try:
                self._transport.close()
            except Exception:
                if error is None:
                    raise TransportClosedError("App Server transport close failed") from None
            finally:
                self._released.set()
        elif error is None:
            # Explicit shutdown waits for a concurrent reader/writer to finish.
            self._released.wait()
