import sys
from dataclasses import replace
from pathlib import Path

from app_server_harness import AppServerHarness

from openai_codex import Codex
from openai_codex.types import McpServerConnectionStatus, McpServerStatusPage


def test_thread_inventory_uses_stable_api(tmp_path):
    root = Path(__file__).resolve().parents[3]
    fixture = Path("scripts/mcp_conformance/server.py")
    if (root / "public" / fixture).is_file():
        root /= "public"
    servers = {
        "docs": {"command": sys.executable, "args": [str(root / fixture), "--mode", "2025-06-18"]},
        "offline": {"command": sys.executable, "enabled": False},
    }
    with AppServerHarness(tmp_path) as harness:
        config = replace(harness.app_server_config(), experimental_api=False)
        with Codex(config) as codex:
            assert codex.mcp_server_status() == McpServerStatusPage((), None)
            thread = codex.thread_start(ephemeral=True, config={"mcp_servers": servers})
            first = codex.mcp_server_status(thread_id=thread.id, limit=1)
            second = codex.mcp_server_status(thread_id=thread.id, cursor=first.next_cursor)
            assert first.next_cursor is not None and second.next_cursor is None
            (docs,) = first.data
            (offline,) = second.data
            assert docs.name == "docs" and "echo" in docs.tools
            assert offline.name == "offline"
            assert offline.runtime_status is McpServerConnectionStatus.disabled
        assert harness.responses.requests() == []
