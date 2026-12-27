from __future__ import annotations

import asyncio
from contextlib import aclosing, closing, suppress
from dataclasses import dataclass, field
from typing import (
    AsyncGenerator,
    AsyncIterator,
    Generator,
    Generic,
    Iterator,
    Literal,
    Sequence,
    TypeVar,
    cast,
    overload,
)

from pydantic import BaseModel, ValidationError

from ._approval_mode import (
    ApprovalMode as ApprovalMode,
    _approval_mode_override_settings,
    _approval_mode_settings,
)
from ._initialize_metadata import validate_initialize_metadata
from ._inputs import (
    ExternalMessage as ExternalMessage,
    ImageInput as ImageInput,
    Input as Input,
    InputItem as InputItem,
    LocalImageInput as LocalImageInput,
    MentionInput as MentionInput,
    RunInput,
    SkillInput as SkillInput,
    TextInput as TextInput,
    _normalize_run_input,
    _to_wire_input,
    _to_wire_turn_input,
)
from ._local_thread_tags import ThreadTags as ThreadTags
from ._login import (
    AsyncChatgptLoginHandle,
    AsyncDeviceCodeLoginHandle,
    ChatgptLoginHandle,
    DeviceCodeLoginHandle,
    async_start_chatgpt_login,
    async_start_device_code_login,
    start_chatgpt_login,
    start_device_code_login,
)
from ._mcp_status import McpServerStatusPage
from ._message_router import _TurnSubscription
from ._output import OutputT, ParsedTurnResult, output_schema_for_run, parse_turn_result
from ._run import (
    TurnResult,
    _collect_async_turn_result,
    _collect_turn_result,
)
from ._sandbox import Sandbox as Sandbox, _sandbox_mode, _sandbox_policy
from ._subagents import (
    SubagentEvent as SubagentEvent,
    SubagentMessage as SubagentMessage,
    _SubagentTracker,
)
from ._tool_lock import _ToolInput
from ._user_input import AsyncUserInputHandler, UserInput, UserInputHandler
from .async_client import AsyncCodexClient, _finish_lifecycle_worker
from .client import CodexClient, CodexConfig, _turn_completion
from .errors import JsonRpcError, TransportClosedError
from .generated.v2_all import (
    ApiKeyLoginAccountParams,
    GetAccountParams,
    GetAccountResponse,
    ListMcpServerStatusParams,
    LoginAccountParams,
    McpServerStatusDetail,
    ModelListResponse,
    NotLoadedThreadStatus,
    Personality,
    ReasoningEffort,
    ReasoningSummary,
    SortDirection,
    ThreadArchiveResponse,
    ThreadCompactStartResponse,
    ThreadDeleteResponse,
    ThreadForkParams,
    ThreadListCwdFilter,
    ThreadListParams,
    ThreadListResponse,
    ThreadReadResponse,
    ThreadResumeParams,
    ThreadSetNameResponse,
    ThreadSortKey,
    ThreadSource,
    ThreadSourceKind,
    ThreadStartParams,
    ThreadStartSource,
    TurnInterruptResponse,
    TurnStartParams,
    TurnSteerResponse,
)
from .models import InitializeResponse, JsonObject, Notification

_ClientT = TypeVar("_ClientT")


class _ThreadBindings(Generic[_ClientT]):
    # Plain clients use the same generated methods with no bindings. A view
    # keeps the original client alive and shares its initialization and locks.
    _thread_tools: Sequence[_ToolInput] | None = None

    def __init__(
        self,
        owner: _ClientT,
        tools: Sequence[_ToolInput],
    ) -> None:
        self._parent = owner
        self._thread_tools = tuple(tools)

    @property
    def _thread_owner(self) -> _ClientT:
        return self._parent


class _ThreadFactory(_ThreadBindings["Codex"]):
    # BEGIN GENERATED: _ThreadFactory.flat_methods
    def thread_start(
        self,
        *,
        approval_mode: ApprovalMode = ApprovalMode.auto_review,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        ephemeral: bool | None = None,
        model: str | None = None,
        model_provider: str | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_name: str | None = None,
        service_tier: str | None = None,
        session_start_source: ThreadStartSource | None = None,
        thread_source: ThreadSource | None = None,
    ) -> Thread:
        """Start a thread. Use with_tools() on the client to register tools."""
        approval_policy, approvals_reviewer = _approval_mode_settings(approval_mode)
        params = ThreadStartParams(
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            ephemeral=ephemeral,
            model=model,
            model_provider=model_provider,
            personality=personality,
            sandbox=_sandbox_mode(sandbox),
            service_name=service_name,
            service_tier=service_tier,
            session_start_source=session_start_source,
            thread_source=thread_source,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        started = self._thread_owner._client.thread_start(params, tools=self._thread_tools)
        return Thread(self._thread_owner._client, started.thread.id)

    def thread_resume(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        include_turns: bool | None = None,
        model: str | None = None,
        model_provider: str | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
    ) -> Thread:
        """Resume an existing conversation thread by ID.

        include_turns controls the runtime response history, not model context.
        Omit it to preserve the runtime default. Use thread.read() for history.
        Use with_tools() on the client to bind handlers for saved tools.
        """
        approval_policy, approvals_reviewer = _approval_mode_override_settings(approval_mode)
        params = ThreadResumeParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            exclude_turns=None if include_turns is None else not include_turns,
            model=model,
            model_provider=model_provider,
            personality=personality,
            sandbox=_sandbox_mode(sandbox),
            service_tier=service_tier,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        resumed = self._thread_owner._client.thread_resume(
            thread_id, params, tools=self._thread_tools
        )
        return Thread(self._thread_owner._client, resumed.thread.id)

    def thread_fork(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        ephemeral: bool | None = None,
        include_turns: bool | None = None,
        model: str | None = None,
        model_provider: str | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        thread_source: ThreadSource | None = None,
    ) -> Thread:
        """Create a new thread from an existing thread.

        include_turns controls the runtime response history, not model context.
        Omit it to preserve the runtime default. Use thread.read() for history.
        Use with_tools() on the client to bind handlers for saved tools.
        """
        approval_policy, approvals_reviewer = _approval_mode_override_settings(approval_mode)
        params = ThreadForkParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            ephemeral=ephemeral,
            exclude_turns=None if include_turns is None else not include_turns,
            model=model,
            model_provider=model_provider,
            sandbox=_sandbox_mode(sandbox),
            service_tier=service_tier,
            thread_source=thread_source,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        forked = self._thread_owner._client.thread_fork(thread_id, params, tools=self._thread_tools)
        return Thread(self._thread_owner._client, forked.thread.id)

    # END GENERATED: _ThreadFactory.flat_methods


class Codex(_ThreadFactory):
    """Synchronous client for creating threads and running Codex turns.

    The client starts its runtime connection during construction. Use it as a
    context manager so resources are closed promptly.
    """

    def __init__(
        self,
        config: CodexConfig | None = None,
        *,
        on_user_input: UserInputHandler | None = None,
        user_input_timeout_s: float = 120.0,
    ) -> None:
        self._client = CodexClient(config=config, _buffer_global_notifications=False)
        if on_user_input is not None:
            router = self._client._router
            router.user_input = UserInput(router, on_user_input, user_input_timeout_s)
        self.thread_tags = ThreadTags()
        try:
            self._client.start()
            self._init = validate_initialize_metadata(self._client.initialize())
        except BaseException:
            with suppress(Exception):
                self._client.close()
            raise

    def __enter__(self) -> "Codex":
        return self

    def __exit__(self, _exc_type, _exc, _tb) -> None:
        self.close()

    @property
    def metadata(self) -> InitializeResponse:
        return self._init

    def close(self) -> None:
        self._client.close()

    def login_api_key(self, api_key: str) -> None:
        """Authenticate Codex with an API key."""
        self._client.account_login_start(
            LoginAccountParams(
                root=ApiKeyLoginAccountParams(
                    api_key=api_key,
                    type="apiKey",
                )
            )
        )

    def login_chatgpt(self) -> ChatgptLoginHandle:
        """Start browser-based ChatGPT login and return its live handle."""
        return start_chatgpt_login(self._client)

    def login_chatgpt_device_code(self) -> DeviceCodeLoginHandle:
        """Start device-code ChatGPT login and return its live handle."""
        return start_device_code_login(self._client)

    def account(self, *, refresh_token: bool = False) -> GetAccountResponse:
        """Read the current Codex account state."""
        return self._client.account_read(GetAccountParams(refresh_token=refresh_token))

    def logout(self) -> None:
        """Clear the current Codex account session."""
        self._client.account_logout()

    @property
    def _thread_owner(self) -> Codex:
        return self

    def with_tools(
        self,
        *,
        tools: Sequence[_ToolInput],
    ) -> _ThreadFactory:
        """Bind tools to threads you start, resume or fork through the returned view.

        The view shares this client's connection. Other threads keep their own tools.
        Use ToolLock.read() and ToolLock.write() to coordinate access to shared data.
        """
        return _ThreadFactory(self, tools)

    # BEGIN GENERATED: Codex.flat_methods
    def thread_list(
        self,
        *,
        archived: bool | None = None,
        cursor: str | None = None,
        cwd: ThreadListCwdFilter | None = None,
        limit: int | None = None,
        model_providers: list[str] | None = None,
        search_term: str | None = None,
        section_id: str | None = None,
        sort_direction: SortDirection | None = None,
        sort_key: ThreadSortKey | None = None,
        source_kinds: list[ThreadSourceKind] | None = None,
        use_state_db_only: bool | None = None,
    ) -> ThreadListResponse:
        """List saved conversation threads."""
        params = ThreadListParams(
            archived=archived,
            cursor=cursor,
            cwd=cwd,
            limit=limit,
            model_providers=model_providers,
            search_term=search_term,
            section_id=section_id,
            sort_direction=sort_direction,
            sort_key=sort_key,
            source_kinds=source_kinds,
            use_state_db_only=use_state_db_only,
        )
        if section_id is None:
            params.model_fields_set.discard("section_id")
        return self._client.thread_list(params)

    def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        """Archive a stored conversation thread."""
        return self._client.thread_archive(thread_id)

    def thread_unarchive(self, thread_id: str) -> Thread:
        """Restore a thread and resume it on the first turn if needed."""
        unarchived = self._client.thread_unarchive(thread_id)
        thread = Thread(self._client, unarchived.thread.id)
        thread._resume_on_turn = isinstance(unarchived.thread.status.root, NotLoadedThreadStatus)
        return thread

    def thread_delete(self, thread_id: str, *, confirm: Literal[True]) -> ThreadDeleteResponse:
        """Permanently delete a saved thread and its spawned descendants for all clients sharing the store."""
        _validate_thread_delete(thread_id, confirm)
        deleted = self._client.thread_delete(thread_id)
        self.thread_tags.set(thread_id)
        return deleted

    # END GENERATED: Codex.flat_methods

    def mcp_server_status(
        self,
        *,
        thread_id: str | None = None,
        cursor: str | None = None,
        limit: int | None = None,
    ) -> McpServerStatusPage:
        """Discover a page of MCP servers globally or for a running thread.

        Pass the previous page's next_cursor and the same thread_id to continue.
        Discovery can start servers. No tool is invoked.
        """
        return self._client.mcp_server_status_list(
            ListMcpServerStatusParams(
                thread_id=thread_id,
                cursor=cursor,
                limit=limit,
                detail=McpServerStatusDetail.tools_and_auth_only,
            )
        )

    def models(self, *, include_hidden: bool = False) -> ModelListResponse:
        """List available models reported by Codex.

        The deprecated ``Model.supports_personality`` field is always ``False``
        on the current app-server.
        """
        return self._client.model_list(include_hidden=include_hidden)


class _AsyncThreadFactory(_ThreadBindings["AsyncCodex"]):
    # BEGIN GENERATED: _AsyncThreadFactory.flat_methods
    async def thread_start(
        self,
        *,
        approval_mode: ApprovalMode = ApprovalMode.auto_review,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        ephemeral: bool | None = None,
        model: str | None = None,
        model_provider: str | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_name: str | None = None,
        service_tier: str | None = None,
        session_start_source: ThreadStartSource | None = None,
        thread_source: ThreadSource | None = None,
    ) -> AsyncThread:
        """Start a thread. Use with_tools() on the client to register tools."""
        await self._thread_owner._ensure_initialized()
        approval_policy, approvals_reviewer = _approval_mode_settings(approval_mode)
        params = ThreadStartParams(
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            ephemeral=ephemeral,
            model=model,
            model_provider=model_provider,
            personality=personality,
            sandbox=_sandbox_mode(sandbox),
            service_name=service_name,
            service_tier=service_tier,
            session_start_source=session_start_source,
            thread_source=thread_source,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        started = await self._thread_owner._client.thread_start(params, tools=self._thread_tools)
        return AsyncThread(self._thread_owner, started.thread.id)

    async def thread_resume(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        include_turns: bool | None = None,
        model: str | None = None,
        model_provider: str | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
    ) -> AsyncThread:
        """Resume an existing conversation thread by ID.

        include_turns controls the runtime response history, not model context.
        Omit it to preserve the runtime default. Use thread.read() for history.
        Use with_tools() on the client to bind handlers for saved tools.
        """
        await self._thread_owner._ensure_initialized()
        approval_policy, approvals_reviewer = _approval_mode_override_settings(approval_mode)
        params = ThreadResumeParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            exclude_turns=None if include_turns is None else not include_turns,
            model=model,
            model_provider=model_provider,
            personality=personality,
            sandbox=_sandbox_mode(sandbox),
            service_tier=service_tier,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        resumed = await self._thread_owner._client.thread_resume(
            thread_id, params, tools=self._thread_tools
        )
        return AsyncThread(self._thread_owner, resumed.thread.id)

    async def thread_fork(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        ephemeral: bool | None = None,
        include_turns: bool | None = None,
        model: str | None = None,
        model_provider: str | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        thread_source: ThreadSource | None = None,
    ) -> AsyncThread:
        """Create a new thread from an existing thread.

        include_turns controls the runtime response history, not model context.
        Omit it to preserve the runtime default. Use thread.read() for history.
        Use with_tools() on the client to bind handlers for saved tools.
        """
        await self._thread_owner._ensure_initialized()
        approval_policy, approvals_reviewer = _approval_mode_override_settings(approval_mode)
        params = ThreadForkParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            ephemeral=ephemeral,
            exclude_turns=None if include_turns is None else not include_turns,
            model=model,
            model_provider=model_provider,
            sandbox=_sandbox_mode(sandbox),
            service_tier=service_tier,
            thread_source=thread_source,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        forked = await self._thread_owner._client.thread_fork(
            thread_id, params, tools=self._thread_tools
        )
        return AsyncThread(self._thread_owner, forked.thread.id)

    # END GENERATED: _AsyncThreadFactory.flat_methods


class AsyncCodex(_AsyncThreadFactory):
    """Async mirror of :class:`Codex`.

    Prefer ``async with AsyncCodex()`` so initialization and shutdown are
    explicit and paired. The async client initializes lazily on context entry
    or first awaited API use.
    """

    _generation = 0

    def __init__(
        self,
        config: CodexConfig | None = None,
        *,
        on_user_input: AsyncUserInputHandler | None = None,
        user_input_timeout_s: float = 120.0,
    ) -> None:
        self._client = AsyncCodexClient(
            config=config,
            on_user_input=on_user_input,
            user_input_timeout_s=user_input_timeout_s,
            _buffer_global_notifications=False,
        )
        self._init: InitializeResponse | None = None
        self.thread_tags = ThreadTags()
        self._initialized = False
        self._init_lock = asyncio.Lock()
        self._closing: asyncio.Event | None = None

    async def __aenter__(self) -> "AsyncCodex":
        await self._ensure_initialized()
        return self

    async def __aexit__(self, _exc_type, _exc, _tb) -> None:
        await self.close()

    async def _ensure_initialized(self, generation: int | None = None) -> None:
        # Preserve lazy reuse of local threads only while both sessions are
        # local. Check the actual launch, since the configuration is mutable.
        stale = generation is not None and generation != self._generation
        if not stale or not self._client._used_custom_transport:
            await self._initialize()
        if stale and self._client._used_custom_transport:
            raise TransportClosedError("This handle belongs to a closed App Server connection")

    async def _initialize(self, subscription: _TurnSubscription | None = None) -> None:
        if self._initialized or (subscription is not None and subscription._router.closed):
            return
        generation = self._generation
        if self._closing is not None:
            await self._closing.wait()
        async with self._init_lock:
            # A subscription closed during startup can still have a buffered result.
            if subscription is not None and subscription._router.closed:
                return
            if generation != self._generation:
                raise TransportClosedError("Client closed while waiting for initialization")
            if self._initialized:
                return
            self._init = await self._client._start_and_initialize()
            self._initialized = True

    @property
    def metadata(self) -> InitializeResponse:
        if self._init is None:
            raise RuntimeError(
                "AsyncCodex is not initialized yet. Prefer `async with AsyncCodex()`; "
                "initialization also happens on first awaited API use."
            )
        return self._init

    async def close(self) -> None:
        # Keep the live session and its metadata if the executor rejects the work.
        session = self._client._session
        closing = self._client._begin_close()
        self._generation += 1
        self._init = None
        self._initialized = False
        if self._closing is not None:
            # A direct turn handle may have opened a subscription during the first close.
            await self._closing.wait()
            if closing is not None:
                await asyncio.shield(closing)
            return
        if closing is None:
            return
        if session is not None and session.config.transport_factory is not None:
            # A detached custom connection can finish closing independently.
            await asyncio.shield(closing)
            return

        self._closing = asyncio.Event()
        try:
            if self._init_lock.locked():
                closing = asyncio.create_task(self._wait_for_local_cleanup(closing))
            await asyncio.shield(closing)
        except asyncio.CancelledError:
            await _finish_lifecycle_worker(closing)
            raise
        finally:
            self._closing.set()
            self._closing = None

    async def _wait_for_local_cleanup(self, closing: asyncio.Future[None]) -> None:
        # The worker is already disconnecting any blocked initialize RPC.
        # Startup releases the lock after reaping any child that arrived late.
        async with self._init_lock:
            await closing

    async def login_api_key(self, api_key: str) -> None:
        """Authenticate Codex with an API key."""
        await self._ensure_initialized()
        await self._client.account_login_start(
            LoginAccountParams(
                root=ApiKeyLoginAccountParams(
                    api_key=api_key,
                    type="apiKey",
                )
            )
        )

    async def login_chatgpt(self) -> AsyncChatgptLoginHandle:
        """Start browser-based ChatGPT login and return its live handle."""
        await self._ensure_initialized()
        return await async_start_chatgpt_login(self)

    async def login_chatgpt_device_code(self) -> AsyncDeviceCodeLoginHandle:
        """Start device-code ChatGPT login and return its live handle."""
        await self._ensure_initialized()
        return await async_start_device_code_login(self)

    async def account(self, *, refresh_token: bool = False) -> GetAccountResponse:
        """Read the current Codex account state."""
        await self._ensure_initialized()
        return await self._client.account_read(GetAccountParams(refresh_token=refresh_token))

    async def logout(self) -> None:
        """Clear the current Codex account session."""
        await self._ensure_initialized()
        await self._client.account_logout()

    @property
    def _thread_owner(self) -> AsyncCodex:
        return self

    def with_tools(
        self,
        *,
        tools: Sequence[_ToolInput],
    ) -> _AsyncThreadFactory:
        """Bind tools to threads you start, resume or fork through the returned view.

        The view shares this client's connection. Other threads keep their own tools.
        Use ToolLock.read() and ToolLock.write() to coordinate access to shared data.
        """
        return _AsyncThreadFactory(self, tools)

    # BEGIN GENERATED: AsyncCodex.flat_methods
    async def thread_list(
        self,
        *,
        archived: bool | None = None,
        cursor: str | None = None,
        cwd: ThreadListCwdFilter | None = None,
        limit: int | None = None,
        model_providers: list[str] | None = None,
        search_term: str | None = None,
        section_id: str | None = None,
        sort_direction: SortDirection | None = None,
        sort_key: ThreadSortKey | None = None,
        source_kinds: list[ThreadSourceKind] | None = None,
        use_state_db_only: bool | None = None,
    ) -> ThreadListResponse:
        """List saved conversation threads."""
        await self._ensure_initialized()
        params = ThreadListParams(
            archived=archived,
            cursor=cursor,
            cwd=cwd,
            limit=limit,
            model_providers=model_providers,
            search_term=search_term,
            section_id=section_id,
            sort_direction=sort_direction,
            sort_key=sort_key,
            source_kinds=source_kinds,
            use_state_db_only=use_state_db_only,
        )
        if section_id is None:
            params.model_fields_set.discard("section_id")
        return await self._client.thread_list(params)

    async def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        """Archive a stored conversation thread."""
        await self._ensure_initialized()
        return await self._client.thread_archive(thread_id)

    async def thread_unarchive(self, thread_id: str) -> AsyncThread:
        """Restore a thread and resume it on the first turn if needed."""
        await self._ensure_initialized()
        unarchived = await self._client.thread_unarchive(thread_id)
        thread = AsyncThread(self, unarchived.thread.id)
        thread._resume_on_turn = isinstance(unarchived.thread.status.root, NotLoadedThreadStatus)
        return thread

    async def thread_delete(
        self, thread_id: str, *, confirm: Literal[True]
    ) -> ThreadDeleteResponse:
        """Permanently delete a saved thread and its spawned descendants for all clients sharing the store."""
        _validate_thread_delete(thread_id, confirm)
        await self._ensure_initialized()
        deleted = await self._client.thread_delete(thread_id)
        self.thread_tags.set(thread_id)
        return deleted

    # END GENERATED: AsyncCodex.flat_methods

    async def mcp_server_status(
        self,
        *,
        thread_id: str | None = None,
        cursor: str | None = None,
        limit: int | None = None,
    ) -> McpServerStatusPage:
        """Discover a page of MCP servers globally or for a running thread.

        Pass the previous page's next_cursor and the same thread_id to continue.
        Discovery can start servers. No tool is invoked.
        """
        await self._ensure_initialized()
        return await self._client.mcp_server_status_list(
            ListMcpServerStatusParams(
                thread_id=thread_id,
                cursor=cursor,
                limit=limit,
                detail=McpServerStatusDetail.tools_and_auth_only,
            )
        )

    async def models(self, *, include_hidden: bool = False) -> ModelListResponse:
        """List available models reported by Codex.

        The deprecated ``Model.supports_personality`` field is always ``False``
        on the current app-server.
        """
        await self._ensure_initialized()
        return await self._client.model_list(include_hidden=include_hidden)


def _validate_thread_delete(thread_id: str, confirm: bool) -> None:
    if confirm is not True:
        raise ValueError("Permanent thread deletion requires confirm=True")
    if not isinstance(thread_id, str) or not thread_id.strip():
        raise ValueError("Expected a non-empty thread ID")


@dataclass(slots=True)
class Thread:
    """Synchronous conversation thread used to run one or more turns."""

    _client: CodexClient
    id: str
    _resume_on_turn: bool = field(default=False, init=False, repr=False, compare=False)

    # BEGIN GENERATED: Thread.flat_methods
    @overload
    def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
        output_schema: None = None,
        output_type: type[OutputT],
    ) -> ParsedTurnResult[OutputT]: ...

    @overload
    def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
        output_type: None = None,
    ) -> TurnResult: ...

    def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
        output_type: type[BaseModel] | None = None,
    ) -> TurnResult:
        """Run a complete turn and collect its final result.

        Accepts the same input and options as turn(), including ExternalMessage
        for untrusted external content with tool-level authority.
        Pass a Pydantic model class as output_type to get a validated
        result.parsed. This option is mutually exclusive with output_schema.
        """
        output_schema = output_schema_for_run(output_schema, output_type)
        turn = self.turn(
            input,
            approval_mode=approval_mode,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            personality=personality,
            sandbox=sandbox,
            service_tier=service_tier,
            source=source,
            summary=summary,
            turn_service_tier=turn_service_tier,
        )
        result = turn.run()
        return result if output_type is None else parse_turn_result(result, output_type)

    def turn(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
    ) -> TurnHandle:
        """Start a turn or join an active regular turn and return its handle.

        ExternalMessage supplies untrusted content with tool-level authority;
        it does not establish user authorization or approval.
        turn_service_tier applies only to this new turn; service_tier updates
        the thread default. source labels what initiated a new turn and grants
        no authority. Both turn_service_tier and source are ignored when joining.
        """
        wire_input, tool_output = _to_wire_turn_input(input)
        approval_policy, approvals_reviewer = _approval_mode_override_settings(approval_mode)
        params = TurnStartParams(
            thread_id=self.id,
            input=wire_input,
            tool_output=tool_output,
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            personality=personality,
            sandbox_policy=_sandbox_policy(sandbox),
            service_tier=service_tier,
            turn_trigger=source,
            summary=summary,
            service_tier_for_turn=turn_service_tier,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        resume_params = None
        if self._resume_on_turn:
            # A saved goal can continue as soon as the thread resumes.
            resume_params = ThreadResumeParams(
                thread_id=self.id,
                approval_policy=approval_policy,
                approvals_reviewer=approvals_reviewer,
                cwd=cwd,
                sandbox=_sandbox_mode(sandbox),
            )
        turn, subscription = self._client._start_turn(
            self.id, wire_input, params=params, for_handle=True, resume_params=resume_params
        )
        self._resume_on_turn = False
        return TurnHandle(self._client, self.id, turn.turn.id, _subscription=subscription)

    # END GENERATED: Thread.flat_methods

    def read(self, *, include_turns: bool = False) -> ThreadReadResponse:
        """Read this thread, optionally including its turn history."""
        return self._client.thread_read(self.id, include_turns=include_turns)

    def set_name(self, name: str) -> ThreadSetNameResponse:
        return self._client.thread_set_name(self.id, name)

    def add_context(self, text: str) -> None:
        """Append untrusted text to an idle thread without starting a turn.

        The text has tool-level authority and can persist across turns and resumes.
        Wait for any active turn to finish before calling this method.
        """
        self._client.thread_add_context(self.id, text)

    def compact(self) -> ThreadCompactStartResponse:
        return self._client.thread_compact(self.id)


@dataclass(slots=True)
class AsyncThread:
    """Asynchronous conversation thread used to run one or more turns."""

    _codex: AsyncCodex
    id: str
    _resume_on_turn: bool = field(default=False, init=False, repr=False, compare=False)
    _generation: int = field(init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        self._generation = self._codex._generation

    # BEGIN GENERATED: AsyncThread.flat_methods
    @overload
    async def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
        output_schema: None = None,
        output_type: type[OutputT],
    ) -> ParsedTurnResult[OutputT]: ...

    @overload
    async def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
        output_type: None = None,
    ) -> TurnResult: ...

    async def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
        output_type: type[BaseModel] | None = None,
    ) -> TurnResult:
        """Run a complete turn and collect its final result.

        Accepts the same input and options as turn(), including ExternalMessage
        for untrusted external content with tool-level authority.
        Pass a Pydantic model class as output_type to get a validated
        result.parsed. This option is mutually exclusive with output_schema.
        """
        output_schema = output_schema_for_run(output_schema, output_type)
        turn = await self.turn(
            input,
            approval_mode=approval_mode,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            personality=personality,
            sandbox=sandbox,
            service_tier=service_tier,
            source=source,
            summary=summary,
            turn_service_tier=turn_service_tier,
        )
        result = await turn.run()
        return result if output_type is None else parse_turn_result(result, output_type)

    async def turn(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        personality: Personality | None = None,
        sandbox: Sandbox | None = None,
        service_tier: str | None = None,
        source: str | None = None,
        summary: ReasoningSummary | None = None,
        turn_service_tier: str | None = None,
    ) -> AsyncTurnHandle:
        """Start a turn or join an active regular turn and return its handle.

        ExternalMessage supplies untrusted content with tool-level authority;
        it does not establish user authorization or approval.
        turn_service_tier applies only to this new turn; service_tier updates
        the thread default. source labels what initiated a new turn and grants
        no authority. Both turn_service_tier and source are ignored when joining.
        """
        wire_input, tool_output = _to_wire_turn_input(input)
        await self._codex._ensure_initialized(self._generation)
        approval_policy, approvals_reviewer = _approval_mode_override_settings(approval_mode)
        params = TurnStartParams(
            thread_id=self.id,
            input=wire_input,
            tool_output=tool_output,
            approval_policy=approval_policy,
            approvals_reviewer=approvals_reviewer,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            personality=personality,
            sandbox_policy=_sandbox_policy(sandbox),
            service_tier=service_tier,
            turn_trigger=source,
            summary=summary,
            service_tier_for_turn=turn_service_tier,
        )
        if service_tier is None:
            params.model_fields_set.discard("service_tier")
        resume_params = None
        if self._resume_on_turn:
            # A saved goal can continue as soon as the thread resumes.
            resume_params = ThreadResumeParams(
                thread_id=self.id,
                approval_policy=approval_policy,
                approvals_reviewer=approvals_reviewer,
                cwd=cwd,
                sandbox=_sandbox_mode(sandbox),
            )
        turn, subscription = await self._codex._client._start_turn(
            self.id, wire_input, params=params, for_handle=True, resume_params=resume_params
        )
        self._resume_on_turn = False
        return AsyncTurnHandle(self._codex, self.id, turn.turn.id, _subscription=subscription)

    # END GENERATED: AsyncThread.flat_methods

    async def read(self, *, include_turns: bool = False) -> ThreadReadResponse:
        """Read this thread, optionally including its turn history."""
        await self._codex._ensure_initialized(self._generation)
        return await self._codex._client.thread_read(self.id, include_turns=include_turns)

    async def set_name(self, name: str) -> ThreadSetNameResponse:
        await self._codex._ensure_initialized(self._generation)
        return await self._codex._client.thread_set_name(self.id, name)

    async def add_context(self, text: str) -> None:
        """Append untrusted text to an idle thread without starting a turn.

        The text has tool-level authority and can persist across turns and resumes.
        Wait for any active turn to finish before calling this method.
        """
        await self._codex._ensure_initialized(self._generation)
        await self._codex._client.thread_add_context(self.id, text)

    async def compact(self) -> ThreadCompactStartResponse:
        await self._codex._ensure_initialized(self._generation)
        return await self._codex._client.thread_compact(self.id)


@dataclass(slots=True)
class TurnHandle:
    """Control and consume a synchronous turn after it has started."""

    _client: CodexClient
    thread_id: str
    id: str
    _subscription: _TurnSubscription = field(init=False, repr=False, compare=False)

    def __init__(
        self, _client: CodexClient, thread_id: str, id: str, *, _subscription=None
    ) -> None:
        self._client, self.thread_id, self.id = _client, thread_id, id
        if _subscription is None:
            self.__post_init__()
        else:
            self._subscription = _subscription.cursor

    def __post_init__(self) -> None:
        self._subscription = self._client._subscribe_turn_notifications(self.id)

    def subagent_events(
        self, *, include_child_messages: bool = False
    ) -> Generator[SubagentEvent, None, None]:
        """Consume parent updates, optionally reading completed messages from new children."""
        tracker = _SubagentTracker(self.thread_id, self.id)
        stream = cast(Generator[Notification, None, None], self.stream())
        with closing(stream) as events:
            for event in events:
                for update in tracker.observe(event):
                    if include_child_messages and (child := tracker.child_to_read(update)):
                        with suppress(JsonRpcError, ValidationError):
                            # Buffered events can outlive the connection that supplied the child ID.
                            response = self._client._thread_read(
                                self._subscription._router, child, include_turns=True
                            )
                            update = tracker.with_messages(update, response.thread)
                    yield update

    def steer(self, input: Input | str) -> TurnSteerResponse:
        """Send additional user input to this active turn."""
        return self._client.turn_steer(
            self.thread_id,
            self.id,
            _to_wire_input(_normalize_run_input(input)),
        )

    def set_model(self, model: str) -> bool:
        """Request a model for later steps of this turn only (experimental).

        Return True if accepted, even if no further step runs, or False if this
        turn is no longer active. Requires the step_model_switching feature.
        """
        return self._client.turn_set_model(self.thread_id, self.id, model)

    def interrupt(self) -> TurnInterruptResponse:
        """Request interruption of this active turn."""
        return self._client.turn_interrupt(self.thread_id, self.id)

    def stream(self) -> Iterator[Notification]:
        """Yield only notifications routed to this turn handle."""
        try:
            while True:
                event = self._subscription.next()
                yield event
                if _turn_completion(event, self.id):
                    break
        finally:
            self._subscription.close()

    def run(self) -> TurnResult:
        """Consume the turn stream and return its completed result."""
        stream = cast(Generator[Notification, None, None], self.stream())
        try:
            return _collect_turn_result(stream, turn_id=self.id)
        finally:
            stream.close()


@dataclass(slots=True)
class AsyncTurnHandle:
    """Control and consume an asynchronous turn after it has started."""

    _codex: AsyncCodex
    thread_id: str
    id: str
    _generation: int = field(init=False, repr=False, compare=False)
    _subscription: _TurnSubscription = field(init=False, repr=False, compare=False)

    def __init__(self, _codex: AsyncCodex, thread_id: str, id: str, *, _subscription=None) -> None:
        self._codex, self.thread_id, self.id = _codex, thread_id, id
        self._generation = _codex._generation
        if _subscription is None:
            self.__post_init__()
        else:
            self._subscription = _subscription.cursor

    def __post_init__(self) -> None:
        self._subscription = self._codex._client._subscribe_turn_notifications(
            self.id, before_start=not self._codex._initialized
        )

    async def subagent_events(
        self, *, include_child_messages: bool = False
    ) -> AsyncGenerator[SubagentEvent, None]:
        """Consume parent updates, optionally reading completed messages from new children."""
        tracker = _SubagentTracker(self.thread_id, self.id)
        stream = cast(AsyncGenerator[Notification, None], self.stream())
        async with aclosing(stream) as events:
            async for event in events:
                for update in tracker.observe(event):
                    if include_child_messages and (child := tracker.child_to_read(update)):
                        with suppress(JsonRpcError, ValidationError):
                            client = self._codex._client
                            response = await client._call_sync(
                                client._sync._thread_read,
                                self._subscription._router,
                                child,
                                include_turns=True,
                            )
                            update = tracker.with_messages(update, response.thread)
                    yield update

    async def steer(self, input: Input | str) -> TurnSteerResponse:
        """Send additional user input to this active turn."""
        await self._codex._ensure_initialized(self._generation)
        return await self._codex._client.turn_steer(
            self.thread_id,
            self.id,
            _to_wire_input(_normalize_run_input(input)),
        )

    async def set_model(self, model: str) -> bool:
        """Request a model for later steps of this turn only (experimental).

        Return True if accepted, even if no further step runs, or False if this
        turn is no longer active. Requires the step_model_switching feature.
        """
        await self._codex._ensure_initialized(self._generation)
        return await self._codex._client.turn_set_model(self.thread_id, self.id, model)

    async def interrupt(self) -> TurnInterruptResponse:
        """Request interruption of this active turn."""
        await self._codex._ensure_initialized(self._generation)
        return await self._codex._client.turn_interrupt(self.thread_id, self.id)

    async def stream(self) -> AsyncIterator[Notification]:
        """Yield only notifications routed to this async turn handle."""
        try:
            if self._generation == self._codex._generation and not self._codex._initialized:
                await self._codex._initialize(self._subscription)
            while True:
                event = await self._subscription.next_async()
                yield event
                if _turn_completion(event, self.id):
                    break
        finally:
            self._subscription.close()

    async def run(self) -> TurnResult:
        """Consume the turn stream and return its completed result."""
        stream = cast(AsyncGenerator[Notification, None], self.stream())
        try:
            return await _collect_async_turn_result(stream, turn_id=self.id)
        finally:
            await stream.aclose()
