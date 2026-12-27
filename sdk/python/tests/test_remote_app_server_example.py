"""Exercise the remote example when its optional WebSocket dependency is installed."""

import select
import socket
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest


def test_remote_close_unblocks_a_stalled_websocket_send(monkeypatch) -> None:
    pytest.importorskip("websockets", minversion="15")
    from websockets.client import ClientProtocol
    from websockets.exceptions import ConnectionClosed
    from websockets.protocol import OPEN
    from websockets.uri import parse_uri

    monkeypatch.syspath_prepend(str(Path(__file__).parents[1] / "examples" / "remote_app_server"))
    from connection import RemoteConnection

    protocol = ClientProtocol(parse_uri("ws://127.0.0.1/"), state=OPEN)
    sender, peer = socket.socketpair()
    with ThreadPoolExecutor(max_workers=2) as pool, sender, peer:
        sender.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
        connection = RemoteConnection(sender, protocol, close_timeout=1)
        sending = pool.submit(connection.send, "x" * 2**20)
        # Wait for a partial write. Leave the peer open without reading.
        assert select.select([peer], [], [], 5)[0]
        assert not sending.done()
        pool.submit(connection.close).result(timeout=8)
        with pytest.raises(ConnectionClosed):
            sending.result(timeout=5)
