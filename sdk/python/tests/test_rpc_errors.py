import pickle
import sys

import pytest

from openai_codex import JsonRpcError
from openai_codex.errors import map_jsonrpc_error


@pytest.mark.parametrize(
    "error",
    [
        JsonRpcError(-32600, "raw error"),
        map_jsonrpc_error(-32700, "bad JSON"),
        map_jsonrpc_error(-32600, "bad thread", {"source": "synthetic"}),
        map_jsonrpc_error(-32601, "unknown method"),
        map_jsonrpc_error(-32602, "bad parameters"),
        map_jsonrpc_error(-32603, "internal error"),
        map_jsonrpc_error(-32000, "server error"),
        map_jsonrpc_error(-32001, "Server overloaded; retry later."),
        map_jsonrpc_error(-32000, "retry limit exceeded"),
    ],
    ids=lambda error: type(error).__name__,
)
def test_rpc_error_survives_pickling(error: JsonRpcError) -> None:
    if sys.version_info >= (3, 11):
        error.add_note("while reading a thread")

    restored = pickle.loads(pickle.dumps(error))

    assert type(restored) is type(error)
    assert (restored.code, restored.message, restored.data) == (
        error.code,
        error.message,
        error.data,
    )
    display = f"JSON-RPC error {error.code}: {error.message}"
    assert restored.args == error.args == (display,)
    assert str(restored) == str(error) == display
    if sys.version_info >= (3, 11):
        assert restored.__notes__ == error.__notes__
