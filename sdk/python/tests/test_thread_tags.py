import asyncio
from dataclasses import replace

import pytest
from app_server_harness import AppServerHarness

from openai_codex import AsyncCodex, Codex, CodexConfig, InvalidRequestError, ThreadTags
from openai_codex.client import CodexClient
from openai_codex.generated.v2_all import Thread as ListedThread
from openai_codex.types import ThreadDeleteResponse, ThreadListResponse


def test_tags_filter_one_page_without_mutating_it_or_pruning_missing_ids():
    tags = ThreadTags()
    tags.set("one", "customer", "work", "work")
    tags.set("two", "Work")
    tags.set("three", "work")
    tags.set("absent", "work")
    page = ThreadListResponse(
        data=[ListedThread.model_construct(id=i) for i in ("three", "two", "one")],
        next_cursor="more",
    )

    assert tags.get("one") == {"customer", "work"}
    assert tags.find("work", page) == [page.data[0], page.data[2]]
    assert tags.find("Work", page) == [page.data[1]]
    assert tags.find("wor", page) == []
    assert ([item.id for item in page.data], page.next_cursor) == (["three", "two", "one"], "more")
    assert tags.get("absent") == {"work"}

    tags.set("one", "new")
    with pytest.raises(ValueError):
        tags.set("one", "partial", "  ")
    assert tags.get("one") == {"new"}
    tags.set("one")
    assert tags.get("one") == frozenset()


@pytest.mark.parametrize("client_type", [Codex, AsyncCodex])
def test_delete_requires_confirmation_and_clears_only_acknowledged_tags(monkeypatch, client_type):
    requests = []

    def request(self, method, params, *, router):
        if method == "initialize":
            assert params["capabilities"] == {"experimentalApi": False}
            return {"userAgent": "codex-cli/0.153.4"}
        requests.append((method, params))
        if params["threadId"] == "blocked":
            raise InvalidRequestError(-32600, "cannot delete")
        return {}

    monkeypatch.setattr(CodexClient, "start", lambda self: None)
    monkeypatch.setattr(CodexClient, "_write_message", lambda *args: None)
    monkeypatch.setattr(CodexClient, "_request_raw", request)
    config = CodexConfig(experimental_api=False)
    client = client_type(config)
    other = client_type(config)

    async def delete(thread_id, **kwargs):
        result = client.thread_delete(thread_id, **kwargs)
        return await result if isinstance(client, AsyncCodex) else result

    async def scenario():
        client.thread_tags.set("target", "work")
        client.thread_tags.set("blocked", "work")
        assert not other.thread_tags.get("target")
        other.thread_tags.set("target", "private")
        with pytest.raises(TypeError):
            await delete("target")
        for confirmation in (False, 1, "true"):
            with pytest.raises(ValueError, match="confirm=True"):
                await delete("target", confirm=confirmation)
        with pytest.raises(ValueError, match="thread ID"):
            await delete("  ", confirm=True)
        assert not requests
        with pytest.raises(InvalidRequestError, match="cannot delete"):
            await delete("blocked", confirm=True)
        assert await delete("target", confirm=True) == ThreadDeleteResponse()
        assert not client.thread_tags.get("target")
        assert client.thread_tags.get("blocked") == {"work"}
        assert other.thread_tags.get("target") == {"private"}
        assert requests == [
            ("thread/delete", {"threadId": "blocked"}),
            ("thread/delete", {"threadId": "target"}),
        ]

    asyncio.run(scenario())


def test_delete_saved_threads_with_experimental_api_off(tmp_path, monkeypatch):
    with AppServerHarness(tmp_path) as harness:
        monkeypatch.setenv("CODEX_SQLITE_HOME", str(harness.codex_home))
        config = replace(harness.app_server_config(), experimental_api=False)
        harness.responses.enqueue_assistant_message("first", response_id="first")
        harness.responses.enqueue_assistant_message("second", response_id="second")
        with Codex(config) as client:
            first = client.thread_start()
            second = client.thread_start()
            first.run("archive then delete")
            second.run("keep until later")
            client.thread_tags.set(first.id, "done")
            client.thread_archive(first.id)
            page = client.thread_list(archived=True)
            assert [t.id for t in client.thread_tags.find("done", page)] == [first.id]
            client.thread_delete(first.id, confirm=True)
            assert not client.thread_list(archived=True).data
            assert [t.id for t in client.thread_list().data] == [second.id]

        async def scenario():
            async with AsyncCodex(config) as client:
                client.thread_tags.set(second.id, "done")
                client.thread_tags.set(first.id, "done")
                page = await client.thread_list()
                assert [t.id for t in client.thread_tags.find("done", page)] == [second.id]
                await client.thread_delete(second.id, confirm=True)
                assert not (await client.thread_list()).data

        asyncio.run(scenario())
