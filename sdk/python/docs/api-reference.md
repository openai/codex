# OpenAI Codex Python SDK - API Reference

This reference describes `openai_codex` in this checkout. See
[Getting started](getting-started.md) to run the published package or
[check your installed version](faq.md#which-version-am-i-using).
The [guides](README.md) show complete scripts for common tasks.

If you use `openai-codex==0.180.0`, [run the SDK from source](getting-started.md#developing-from-this-repository)
to use `transport_factory`, `on_user_input`, `TurnResult.diff`, or `TurnFailedError`.

Jump to [client configuration](#codexconfig), [threads](#thread--asyncthread),
[turn options](#turn-options), [inputs](#inputs), [structured output](#structured-output),
or [errors](#retry--errors).

Turn streams are routed by turn ID so one client can consume multiple active turns concurrently.
Thread starts default to `ApprovalMode.auto_review`; turn starts accept an optional `approval_mode` override.

## Package Entry

```python
from openai_codex import (
    Codex,
    AsyncCodex,
    CodexConfig,
    AgentDefinition,
    AppServerTransport,
    ApprovalMode,
    Sandbox,
    ChatgptLoginHandle,
    DeviceCodeLoginHandle,
    AsyncChatgptLoginHandle,
    AsyncDeviceCodeLoginHandle,
    Thread,
    AsyncThread,
    TurnHandle,
    AsyncTurnHandle,
    ParsedTurnResult,
    TurnResult,
    OutputParseError,
    Input,
    InputItem,
    RunInput,
    TextInput,
    ImageInput,
    LocalImageInput,
    SkillInput,
    MentionInput,
    ExternalMessage,
)
from openai_codex.types import (
    Account,
    AccountLoginCompletedNotification,
    CancelLoginAccountResponse,
    CancelLoginAccountStatus,
    GetAccountResponse,
    InitializeResponse,
    Personality,
    ReasoningEffort,
    ThreadItem,
    ThreadTokenUsage,
    TurnError,
    TurnStatus,
)
```

- Version: `openai_codex.__version__`
- Requires Python >= 3.10
- Public Codex protocol value and event types live in `openai_codex.types`

## Named subagent roles

Use `CodexConfig.agents` to give every thread on a client the same set of named
roles. The parent sees each role's `description` when choosing a subagent.
The child receives `instructions` as developer instructions. Omit `instructions`,
`model`, or `reasoning_effort` to use Codex's usual defaults for that setting.

```python
from openai_codex import AgentDefinition, Codex, CodexConfig
from openai_codex.types import ReasoningEffort

config = CodexConfig(
    agents={
        "reviewer": AgentDefinition(
            description="Review Python changes for correctness.",
            instructions="Find edge cases and cite the affected lines.",
            model="gpt-5.4",
            reasoning_effort=ReasoningEffort.high,
        )
    }
)

with Codex(config=config) as codex:
    thread = codex.thread_start()
    result = thread.run("Ask the reviewer subagent to review the changes in this directory.")
    print(result.final_response)
```

`AsyncCodex(config=config)` accepts the same configuration. Codex decides whether
to delegate. Defining roles leaves disabled subagents and managed settings
in place.

Names may contain ASCII letters, digits, hyphens, and underscores. Avoid reserved
keys in the CLI's `[agents]` table such as `enabled` and `max_depth`. At startup
the SDK adds one `agents.<name>.config_file` override per role after
`config_overrides`. **Use a distinct name to keep an existing role's restrictions.**
A same-named definition replaces the previous role file for this client. If the
old file disabled tools or skills, the child can regain access to those that
the parent permits. Other roles and the caller's `CODEX_HOME` are preserved.
Thread settings like `config={"agents": {"max_depth": 2}}` keep the client's
roles. Put dotted overrides at the top level of `config`. They take precedence
over the same nested setting.

The SDK keeps role files in a private temporary directory in the host user's
cache until the client closes. The cache must be outside the launch workspace
and sandbox-writable temporary directories (`/tmp` and `TMPDIR` on Unix,
`TEMP` and `TMP` on Windows). Keep it outside thread workspaces and additional
writable roots as well. Full-access commands can modify these files. Use the standard
launcher or set `codex_bin`. Named roles require a local SDK launch and cannot be
combined with `launch_args_override` or `transport_factory`.

## Connecting to a separately managed App Server

By default the SDK launches the pinned CLI over stdio. A zero-argument
`transport_factory` can launch a process or open a fresh, dedicated
`AppServerTransport` to an existing server. Omit local launch settings
(`codex_bin`, `launch_args_override`, `config_overrides`, `cwd`, `env`, `agents`).
Thread paths refer to the server host.

Both clients accept `CodexConfig(transport_factory=open_connection, experimental_api=False)`.
The [runnable example](../examples/README.md#remote-app-server) opens an authenticated
WebSocket over SSH. Connect only to a trusted server and keep credentials out of
URLs, arguments and logs.

- The SDK handles `initialize` and `initialized`. Both clients use blocking methods,
  which `AsyncCodex` runs off the event loop. Set timeouts in your factory and adapter.
- `send(message: str)` sends one JSON object. `recv()` returns one JSON string or
  bytes, or `None` on EOF. One reader runs concurrently with serialized writes.
  The SDK declines command and file-change approval requests on custom connections.
  Use a dedicated thread to avoid deciding another subscriber's approvals.
- The SDK calls `close()` once, including on initialization failure or disconnect.
  Unblock reads and writes and release only the resources your launcher owns.
  Clean up partial resources yourself if the factory raises.
- The SDK does not reconnect or replay requests. If you stop awaiting an RPC,
  its worker can still be waiting for a response or shutdown. To interrupt
  a turn, use `handle.interrupt()`.
  After a send failure or disconnect, check server state with a fresh client before retrying.
  Handles stay with their original connection. Use a new sync client after
  closing a custom connection. Reopening an async client creates a fresh
  session. Explicitly resume the desired thread before sending further input.

## Codex (sync)

```text
Codex(config: CodexConfig | None = None, *, on_user_input=None, user_input_timeout_s=120.0)
```

`Codex()` starts the runtime immediately. Use [`CodexConfig`](#codexconfig)
to configure the runtime or [`on_user_input`](#answering-agent-questions-experimental)
to answer questions during a turn. The method lists below show common options.
See [thread settings and filters](#thread-settings-and-filters) for additional keywords.

Properties/methods:

- `metadata -> InitializeResponse`
- `close() -> None`
- `login_api_key(api_key: str) -> None`
- `login_chatgpt() -> ChatgptLoginHandle`
- `login_chatgpt_device_code() -> DeviceCodeLoginHandle`
- `account(*, refresh_token: bool = False) -> GetAccountResponse`
- `logout() -> None`
- [`with_tools(*, tools)`](#python-tools) binds functions to threads you start, resume or fork through the returned view.
- `thread_start(*, approval_mode=ApprovalMode.auto_review, base_instructions=None, config=None, cwd=None, developer_instructions=None, ephemeral=None, model=None, model_provider=None, personality=None, sandbox: Sandbox | None = None) -> Thread`
- `thread_list(*, archived=None, cursor=None, cwd=None, limit=None, model_providers=None, search_term=None, section_id=None, sort_direction=None, sort_key=None, source_kinds=None, use_state_db_only=None) -> ThreadListResponse`
- `thread_resume(thread_id: str, *, approval_mode=None, base_instructions=None, config=None, cwd=None, developer_instructions=None, include_turns: bool | None = None, model=None, model_provider=None, personality=None, sandbox: Sandbox | None = None, service_tier=None) -> Thread`
- `thread_fork(thread_id: str, *, approval_mode=None, base_instructions=None, config=None, cwd=None, developer_instructions=None, ephemeral=None, include_turns: bool | None = None, model=None, model_provider=None, sandbox: Sandbox | None = None, service_tier=None) -> Thread`
- `thread_archive(thread_id: str) -> ThreadArchiveResponse`
- `thread_unarchive(thread_id: str) -> Thread`
- `thread_delete(thread_id: str, *, confirm: Literal[True]) -> ThreadDeleteResponse`
- [`thread_tags -> ThreadTags`](#tag-and-delete-saved-threads)
- `models(*, include_hidden: bool = False) -> ModelListResponse`
- `mcp_server_status(*, thread_id=None, cursor=None, limit=None) -> McpServerStatusPage`

Use a context manager to close the client when your script finishes.
This prints the runtime version without starting a turn.

```python
from openai_codex import Codex

with Codex() as codex:
    print(codex.metadata.serverInfo.version)
```

`thread_resume(...)` and `thread_fork(...)` accept `include_turns` to control
whether the server loads turn history into its response. `False` skips that
work; `True` requests it. Omitting the option, or passing `None`, preserves the
server's default behavior. This does not remove history from the model's
context. Both methods return a thread handle; use `thread.read(include_turns=True)`
to retrieve its history.

### CodexConfig

Pass `CodexConfig` to `Codex` or `AsyncCodex` to choose how the client
connects to the App Server. By default, the SDK launches the bundled
runtime with the current process environment.

| Option                                          | Effect                                                                                                                                 |
| ----------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `cwd`                                           | Sets the runtime process's working directory. To choose a project per thread, set [`thread_start(cwd=...)`](configuration.md) instead. |
| `env`                                           | Adds or replaces environment variables in the child process. The runtime inherits other variables from Python.                         |
| `codex_bin`                                     | Selects a specific Codex executable. Check [runtime compatibility](#turn-options) before overriding the installed version.             |
| `config_overrides`                              | Passes a tuple of `key=value` strings as separate `--config` arguments.                                                                |
| `launch_args_override`                          | Replaces the entire launch command, including the executable and arguments.                                                            |
| `transport_factory`                             | Opens a [dedicated connection](#connecting-to-a-separately-managed-app-server). Omit local launch options.                             |
| `agents`                                        | Defines [named subagent roles](#named-subagent-roles) for a local launch. Omit `transport_factory` and `launch_args_override`.         |
| `client_name`, `client_title`, `client_version` | Identify your client when it connects to the runtime.                                                                                  |
| `experimental_api`                              | Requests experimental protocol features during startup. Defaults to `True`.                                                            |

### Thread settings and filters

The sync and async clients accept the same thread options. For a working
example, [find a saved thread by name](threads.md#find-a-thread-by-name).

- `thread_start()` also accepts `service_tier`, `service_name`,
  `session_start_source`, and `thread_source`. Use `service_tier` to set
  the thread's default [service tier](#turn-options).
- `thread_fork()` also accepts `thread_source`. Use `ephemeral=True` on
  start or fork to keep the new thread out of saved history.
- `thread_list()` returns a page with `data` and `next_cursor`. Pass
  `search_term` to match part of a title, `section_id` to select a
  section, or `sort_direction` to change the order. Use
  `use_state_db_only=True` for indexed metadata without scanning local
  history files for repairs.

The sync and async methods omit `section_id` and `service_tier` when you
pass `None`. For example, `codex.thread_list(section_id=None)` applies no
section filter.

If you build a generated request model directly, setting either field to
`None` sends an explicit JSON `null`. In `ThreadListParams`, `section_id=None`
selects only threads outside any section. In `ThreadStartParams`,
`ThreadResumeParams`, `ThreadForkParams`, or `TurnStartParams`,
`service_tier=None` clears the service tier. Omit the field to leave it unchanged.

Use `python -m pydoc openai_codex.Codex.thread_list` to check the
signature in your installation.

### Answering agent questions (experimental)

Pass `on_user_input` to answer `item/tool/requestUserInput` on active turns. Use
`request.thread_id`, `turn_id`, and `item_id` to route prompts to the right user.
Approval and MCP handlers are separate.

```python
from openai_codex import Codex, CodexConfig
from openai_codex.types import ToolRequestUserInputParams


def ask(request: ToolRequestUserInputParams) -> dict[str, str] | None:
    answers = {}
    for question in request.questions:
        if question.is_secret:
            return None
        print(question.question)
        for option in question.options or []:
            print(option.label, "-", option.description)
        answers[question.id] = input("Your answer (use the exact label to select an option): ")
    return answers


with Codex(CodexConfig(experimental_api=False), on_user_input=ask) as codex:
    thread = codex.thread_start()
    result = thread.run("Use request_user_input to ask which language to greet me in.")
    print(result.final_response)
```

Return one nonblank string per question ID. Use exact option labels or write in
an answer when `is_other` is true or there are no options. The model decides
whether to ask. CLI 0.153.4 and 0.179.0 require options for model questions and
add a write-in choice. Answers can reach the model and history, even for
`is_secret` questions. Avoid logging answers or collecting credentials.

Sync callbacks run on worker threads. With `AsyncCodex`, pass an async callback
that awaits your UI on the turn's event loop. Return `None` to skip. Exceptions,
invalid answers, requests beyond 16 concurrent callbacks and timeouts also send
empty answers. Set `user_input_timeout_s` to change the 120-second deadline.
The SDK cancels async callbacks and ignores late answers. Give blocking UI
operations their own timeout because Python cannot stop running sync callbacks.

Opting in enables `features.default_mode_request_user_input` on thread start,
resume and fork. The SDK requires CLI 0.149.0 or newer, checks the effective
thread flag before each turn (including on unversioned checkouts), and raises
`CodexError` if unavailable. Both tested releases support Default mode with
either `experimental_api` setting. Omitting the callback preserves existing behavior.

### Deprecated personality selection

`thread_start(...)`, `thread_resume(...)`, and the thread's `run(...)` and
`turn(...)` still accept `personality` for compatibility. The current app-server
accepts `Personality.friendly` and `Personality.pragmatic`, but they no longer
select a style; model instructions define the tone.

Python `None` or omitting the option leaves it unset. Explicit `Personality.none`
(wire value `"none"`) strips the literal `# Personality` section the next time
Codex prepares instructions from the model catalog, such as when starting a
thread or switching models. It does not change explicitly supplied base
instructions or rewrite an existing thread's instructions when resuming or
starting a turn. Either legacy value can replace a previous `Personality.none`
setting for future model instructions. The old `features.personality` flag is
ignored.

Models returned by `models(...)` still expose `supports_personality` for
compatibility. This field is deprecated and always `False` on the current
app-server; it describes selectable personality, not the separate
`Personality.none` opt-out.

## AsyncCodex (async parity)

```text
AsyncCodex(config: CodexConfig | None = None, *, on_user_input=None, user_input_timeout_s=120.0)
```

`AsyncCodex()` starts the runtime when you enter the context or first
await an operation. To [answer agent questions](#answering-agent-questions-experimental),
pass an async callback to `on_user_input`. Use `async with` so the client
closes even if a call raises an exception.

```python
import asyncio

from openai_codex import AsyncCodex


async def main() -> None:
    async with AsyncCodex() as codex:
        print(codex.metadata.serverInfo.version)


asyncio.run(main())
```

Properties/methods:

- `metadata -> InitializeResponse`
- `close() -> Awaitable[None]`
- `login_api_key(api_key: str) -> Awaitable[None]`
- `login_chatgpt() -> Awaitable[AsyncChatgptLoginHandle]`
- `login_chatgpt_device_code() -> Awaitable[AsyncDeviceCodeLoginHandle]`
- `account(*, refresh_token: bool = False) -> Awaitable[GetAccountResponse]`
- `logout() -> Awaitable[None]`
- [`with_tools(*, tools)`](#python-tools) binds functions to threads you start, resume or fork through the returned view.
- `thread_start(*, approval_mode=ApprovalMode.auto_review, base_instructions=None, config=None, cwd=None, developer_instructions=None, ephemeral=None, model=None, model_provider=None, personality=None, sandbox: Sandbox | None = None) -> Awaitable[AsyncThread]`
- `thread_list(*, archived=None, cursor=None, cwd=None, limit=None, model_providers=None, search_term=None, section_id=None, sort_direction=None, sort_key=None, source_kinds=None, use_state_db_only=None) -> Awaitable[ThreadListResponse]`
- `thread_resume(thread_id: str, *, approval_mode=None, base_instructions=None, config=None, cwd=None, developer_instructions=None, include_turns: bool | None = None, model=None, model_provider=None, personality=None, sandbox: Sandbox | None = None, service_tier=None) -> Awaitable[AsyncThread]`
- `thread_fork(thread_id: str, *, approval_mode=None, base_instructions=None, config=None, cwd=None, developer_instructions=None, ephemeral=None, include_turns: bool | None = None, model=None, model_provider=None, sandbox: Sandbox | None = None, service_tier=None) -> Awaitable[AsyncThread]`
- `thread_archive(thread_id: str) -> Awaitable[ThreadArchiveResponse]`
- `thread_unarchive(thread_id: str) -> Awaitable[AsyncThread]`
- `thread_delete(thread_id: str, *, confirm: Literal[True]) -> Awaitable[ThreadDeleteResponse]`
- [`thread_tags -> ThreadTags`](#tag-and-delete-saved-threads)
- `models(*, include_hidden: bool = False) -> Awaitable[ModelListResponse]`
- `mcp_server_status(*, thread_id=None, cursor=None, limit=None) -> Awaitable[McpServerStatusPage]`

The [deprecated personality selection](#deprecated-personality-selection)
notes also apply to the async methods and model results.

See [stream progress in an async app](getting-started.md#stream-progress-in-an-async-app).

## Python tools

Pass functions or bound methods to `codex.with_tools(tools=[...])`.
Use the returned view to start, resume or fork a thread. It shares the
client's connection. Threads you start directly on `codex` don't inherit
the view's tools. Create a new view after switching clients.

Plain functions can run concurrently. To let reads overlap while writes
run alone, [register tools with a shared `ToolLock`](python-tools.md#share-reads-and-run-writes-one-at-a-time).

The SDK uses each function's name, docstring and parameter annotations to
describe the tool to the model.
Python tools require a local App Server and the experimental API, which
the SDK enables by default (`CodexConfig(experimental_api=True)`).
If you use `transport_factory`, the SDK rejects tool registration because a
shared server can forward calls from another client.

**Tools run with your application's permissions.** The Codex sandbox and
approval settings don't restrict Python callbacks. Treat arguments as
untrusted input, check authorization inside the function, and return only
data you want the model to see.

```python
from openai_codex import Codex


def lookup_owner(component: str) -> str:
    """Return the team that owns a component."""
    return {"search": "retrieval", "login": "identity"}.get(component, "unknown")


with Codex() as codex:
    thread = codex.with_tools(tools=[lookup_owner]).thread_start()
    print(thread.run("Use lookup_owner to find who owns search.").final_response)
```

See [Call a Python function from Codex](python-tools.md) to verify the call,
then use the tool again in a new client.

### Define inputs and return values

Give each tool a unique name and use named parameters. The SDK reserves
`exec_command` and `shell_command` for built-in tools. Pydantic
validates arguments against the annotations before the function runs. Use
`list[T]` for arrays. The SDK rejects `Iterable[T]` because Pydantic would
defer validation until the function reads the items.

If you use Pydantic aliases, give each parameter a unique string alias.
Keep alias validation enabled and avoid combining aliases with `**kwargs`
or `extra="allow"`. The SDK rejects these combinations because an extra
argument could overwrite a validated value.

Return text or a JSON-serializable value. A plain function's return value
is data, so returning `{"is_error": True}` still counts as a successful
call. Invalid arguments, exceptions, and results the SDK can't serialize
produce a failed tool call. Exception details stay local.

### Run async functions

Both clients run synchronous functions on worker threads. For an
`async def` tool, use `AsyncCodex`. Keep the event loop that registered the
function running, including when you resume or fork a thread. Interrupting
the turn or closing the client requests cancellation of pending async
calls. A synchronous function that has already started can keep running.

### Isolated jobs

Use `from openai_codex import isolated_tools` to [run one text prompt with only your functions](python-tools.md#limit-a-job-to-your-functions).

- `isolated_tools.run(input, *, tools, base_instructions, developer_instructions, config=None) -> TurnResult`
- `await isolated_tools.run_async(input, *, tools, base_instructions, developer_instructions, config=None) -> TurnResult`

Pass at least one Python function or bound method. Use nonblank strings for
the prompt and both instructions. Each call opens a local client and requests
`isolatedDynamicTools` on a new ephemeral thread. The SDK requires App Server
to confirm isolation, an empty environment list and no instruction files
before it sends the prompt. It closes the client when the job ends.

Set `CodexConfig.codex_bin` to a compatible CLI (0.179.0 or newer).
Keep `experimental_api=True`. The job rejects custom transports, launch
arguments, `config_overrides` and named agents. It uses the CLI's normal
authentication and managed policies. You can't resume, fork or delegate
a review from the job.

`run_async()` accepts sync and async functions. Canceling the job requests
cancellation of async functions. A running sync function can still finish
and change application state. The SDK discards its late result.

### Resume or fork a thread with tools

The runtime can save tool names and input schemas with a thread. Each
client keeps its own Python functions. On a new client, call
`bound = codex.with_tools(tools=[lookup_owner])`. Then call
`bound.thread_resume(thread_id)` or `bound.thread_fork(thread_id)`.
Both methods use the saved declarations. To change the input schema or
add a tool, start a new thread.

Resuming a live thread on the same client replaces only the handlers you
supply. A call to a saved tool without a handler fails.

## Hosting an MCP server in your app

`openai_codex.mcp_host.McpHost(app, *, trusted_python, path="/mcp")` runs an existing
Streamable HTTP ASGI app in a background thread. Its tools and resources can
use data already in your Python process. Pass the returned entry under a fresh
server name in the thread's `mcp_servers` configuration.

Use a local CLI. The example assumes you have signed in to Codex and installed
`mcp>=1.26,<2` in your application environment. That package includes Uvicorn.

**Choose a trusted interpreter for the bridge.** It runs with the host's
permissions. Its executable, environment and packages must stay outside every
client's writable roots. A project-local `.venv` in a writable workspace is
unsafe, including when another client can change it before the next launch.
The host cannot infer the permissions of future clients.

For example, if clients cannot write to `~/.venvs`, create a bridge environment
there. On Windows, use `Scripts/python.exe` in place of `bin/python`.

```sh
python -m venv ~/.venvs/codex-mcp
~/.venvs/codex-mcp/bin/python -m pip install "mcp>=1.26,<2"
```

```python
from pathlib import Path

from mcp.server.fastmcp import FastMCP

from openai_codex import Codex, CodexConfig
from openai_codex.mcp_host import McpHost

inventory = FastMCP("inventory")
stock = {"pears": 3}


@inventory.tool()
def count(item: str) -> int:
    return stock.get(item, 0)


python = Path.home() / ".venvs/codex-mcp/bin/python"
with McpHost(inventory.streamable_http_app(), trusted_python=python) as entry:
    with Codex(CodexConfig(experimental_api=False)) as codex:
        thread = codex.thread_start(config={"mcp_servers": {"inventory": entry}})
        print(thread.run("Use inventory to count the pears.").final_response)
```

With `AsyncCodex`, use `async with McpHost(...)`, then `async with AsyncCodex(...)`
and await `thread_start` and `run`. Multiple clients can share a live host. Close
them before leaving its context. Create a fresh FastMCP server for a new host
because FastMCP's Streamable HTTP session manager can start only once.

Codex starts a private stdio bridge with the specified interpreter in isolated
mode (`-I`). The SDK captures the bridge code when you import `mcp_host`, so
later clients do not reload a script from the workspace. The bridge connects
directly to the app on an ephemeral
`127.0.0.1` port. It ignores proxy settings for that connection and leaves the
client's environment alone. The server runs in your app. Only the transport
runs in the child process.

The host checks a fresh bearer credential on every HTTP request and removes it
before calling the app. Use an app that does not need its own Authorization
header. The entry contains the credential for the bridge. Keep it in memory,
never log or persist it, and discard it on exit. The context shuts down the
app and releases the port.

## Login handles

### ChatgptLoginHandle / AsyncChatgptLoginHandle

- `login_id: str`
- `auth_url: str`
- `wait() -> AccountLoginCompletedNotification`
- `cancel() -> CancelLoginAccountResponse`

Async handle methods return awaitables.

### DeviceCodeLoginHandle / AsyncDeviceCodeLoginHandle

- `login_id: str`
- `verification_url: str`
- `user_code: str`
- `wait() -> AccountLoginCompletedNotification`
- `cancel() -> CancelLoginAccountResponse`

Async handle methods return awaitables.

Async callers can call `wait()` again after a timeout or cancellation. All
waiters on the same handle share the result. After reconnecting, an old
handle can still return a completed result but cannot cancel a login on
the new connection. API-key login completes synchronously and does not
return a handle.

## MCP server status

Use `mcp_server_status()` to inspect configured servers before running a turn.
Discovery can start MCP servers and fetch their tool catalogs. It does not call
tools or request a model response.

```python
from openai_codex import Codex

with Codex() as codex:
    cursor = None
    while True:
        page = codex.mcp_server_status(cursor=cursor, limit=10)
        for server in page.data:
            print(server.name, server.auth_status.value, server.tools)
            if server.tool_discovery_failed:
                print("Tool discovery failed")
        cursor = page.next_cursor
        if cursor is None:
            break
```

Pass a running thread's ID to inspect its configuration and connection states.
Keep the same `thread_id` when passing `next_cursor` to the next call. Each entry
represents one registration, so the same name can appear in different environments.

```python
import asyncio
from openai_codex import AsyncCodex

async def main():
    async with AsyncCodex() as codex:
        thread = await codex.thread_start(ephemeral=True)
        page = await codex.mcp_server_status(thread_id=thread.id)
        for server in page.data:
            print(server.name, server.environment_id, server.runtime_status)

asyncio.run(main())
```

`McpServerStatusPage`, `McpServerStatus`, `McpAuthStatus` and
`McpServerConnectionStatus` are available from `openai_codex.types`.

- `runtime_status` is `None` for global queries or when the runtime has no current
  connection state. A cached catalog can be available before a connection starts.
- `tools` is a sorted tuple of names. If it's empty, check `tool_discovery_failed`.
  `True` means discovery failed. `False` means the runtime reported no discovery
  error, which also happens for disabled servers. A failed request raises a
  `CodexError` instead of returning an empty page.
- `capabilities` lists the standard MCP capabilities advertised by the server
  when available. Codex 0.179.0 reports capabilities and discovery errors.
  Older runtimes including 0.153.4 omit both fields, so the SDK returns
  `None` for `capabilities` and `tool_discovery_failed` there.

The SDK omits URLs, tool schemas, free-form metadata and raw failure messages
because they can include credentials. Treat server and tool names, environment
IDs and opaque cursors as untrusted data.

## Thread / AsyncThread

`Thread` and `AsyncThread` share the same shape and intent.

After `thread = codex.thread_unarchive(thread_id)`, you can call `thread.turn(...)`
or `thread.run(...)` right away. You can also read the saved conversation with
`thread.read(include_turns=True)` without resuming it.

If the thread is still unloaded, the first turn resumes it. A saved goal can
continue as soon as the thread resumes, so the SDK applies any `cwd`, `sandbox`,
and `approval_mode` you pass to that turn when it resumes the thread. To set
other options before the first turn, call `codex.thread_resume(thread.id, ...)`
yourself. To [rebind saved Python tools](#resume-or-fork-a-thread-with-tools),
resume with `codex.with_tools(tools=[lookup_owner]).thread_resume(thread.id)`.
With `AsyncCodex`, await each call.

### Thread

- `run(input: RunInput, *, approval_mode=None, cwd=None, effort=None, model=None, output_schema=None, personality=None, sandbox: Sandbox | None = None, service_tier=None, source=None, summary=None, turn_service_tier=None, output_type=None) -> TurnResult`
- `turn(input: RunInput, *, approval_mode=None, cwd=None, effort=None, model=None, output_schema=None, personality=None, sandbox: Sandbox | None = None, service_tier=None, source=None, summary=None, turn_service_tier=None) -> TurnHandle`
- `read(*, include_turns: bool = False) -> ThreadReadResponse`
- `set_name(name: str) -> ThreadSetNameResponse`
- `add_context(text: str) -> None`
- `compact() -> ThreadCompactStartResponse`

### AsyncThread

- `run(input: RunInput, *, approval_mode=None, cwd=None, effort=None, model=None, output_schema=None, personality=None, sandbox: Sandbox | None = None, service_tier=None, source=None, summary=None, turn_service_tier=None, output_type=None) -> Awaitable[TurnResult]`
- `turn(input: RunInput, *, approval_mode=None, cwd=None, effort=None, model=None, output_schema=None, personality=None, sandbox: Sandbox | None = None, service_tier=None, source=None, summary=None, turn_service_tier=None) -> Awaitable[AsyncTurnHandle]`
- `read(*, include_turns: bool = False) -> Awaitable[ThreadReadResponse]`
- `set_name(name: str) -> Awaitable[ThreadSetNameResponse]`
- `add_context(text: str) -> Awaitable[None]`
- `compact() -> Awaitable[ThreadCompactStartResponse]`

`run(...)` accepts the same inputs as `turn(...)` and also accepts
[`output_type`](#structured-output). It consumes notifications until
completion and returns a `TurnResult` with these fields.

- `id: str`
- `status: TurnStatus`
- `error: TurnError | None`
- `started_at: int | None`
- `completed_at: int | None`
- `duration_ms: int | None`
- `final_response: str | None`
- `items: list[ThreadItem]`
- `diff: str | None`
- `usage: ThreadTokenUsage | None`

`final_response` is `None` when the turn finishes without a final-answer or
phase-less assistant message item.

Use `turn(...)` when you need low-level turn control (`stream()`, `steer()`,
`interrupt()`) before collecting the turn result.

### Structured output

If your installed version lacks `output_type`, you can still
[request JSON with `output_schema`](../examples/README.md#get-structured-output)
and parse the text yourself.

On both `Thread.run()` and `AsyncThread.run()`, pass a Pydantic `BaseModel`
subclass as `output_type`. A successful call returns a `ParsedTurnResult[Review]`
for `output_type=Review`. It has every field of `TurnResult`, including the
original `final_response`, plus `parsed` of type `Review`.

```python
from pydantic import BaseModel

from openai_codex import ApprovalMode, Codex, OutputParseError, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    try:
        result = thread.run("Review the current diff.", output_type=Review)
    except OutputParseError as exc:
        print(exc.result.id, exc.result.status)
    else:
        print(result.parsed.summary)
```

See [Validate structured output](structured-output.md) for the equivalent
JSON Schema example and local tests.

Use a model with a fixed set of fields and an object at the root. The SDK
requests [strict structured output](https://platform.openai.com/docs/guides/structured-outputs#supported-schemas).
It marks every field as required, removes defaults from the schema and forbids
extra keys, including in nested objects. Use a nullable type such as
`str | None` when a value can be absent. The API only supports a subset of
JSON Schema. For example, arbitrary dictionary keys are unsupported.

The schema and parser both use Python field names, even for fields with aliases.
The SDK checks JSON syntax, including invalid numbers such as `NaN`, then runs
Pydantic's strict JSON validation. Local validation applies model defaults for
omitted fields and rejects extra keys.
An interrupted turn, missing final response or invalid output raises
`OutputParseError`. Its `result` contains the original turn. For invalid JSON
or model values, `validation_error` contains the underlying error and may include
response text. If a worker process sends a pickled `OutputParseError`, the
receiver gets the same turn. The receiver's `validation_error` is `None` or a
`ValueError` with the original error message.
Turn failures and async cancellation propagate unchanged.
The SDK never starts another turn to repair output.

Omit `output_type` to keep receiving a plain `TurnResult`. You can still pass
`output_schema` to `run()` or `turn()` to supply your own JSON Schema without
local parsing. Passing both options raises `ValueError` before the turn starts.

#### Repair invalid output once

If you know how to correct a formatting error, catch `OutputParseError` and
call `repair()` with the same model class you passed to `run()`. For example,
a reply might contain a valid review inside a Markdown code fence.

This snippet uses an `AsyncThread` and the `Review` model above. See
[example 17](../examples/17_structured_output/) for complete sync and async scripts.

````python
def unwrap_json(text: str, _error: ValueError | RecursionError) -> str:
    if not (text.startswith("```json\n") and text.endswith("\n```")):
        raise ValueError("Expected a fenced JSON block")
    return text.removeprefix("```json\n").removesuffix("\n```")


try:
    result = await thread.run("Review the current diff.", output_type=Review)
except OutputParseError as exc:
    result = exc.repair(Review, unwrap_json)

print(result.parsed.summary)
````

Both clients call the callback synchronously with the original text and
validation error. Return a JSON string. The SDK applies the same strict
validation and returns a `ParsedTurnResult[Review]`. Only `parsed` reflects
the correction. The original `final_response`, items, usage and thread history
stay intact. The SDK makes no model request and reruns no tools. Keep the
callback free of side effects.

Each invalid response allows one attempt. If the callback raises or returns
invalid output, `repair()` raises `OutputParseError` with the original
`result` and `validation_error`. Its `repair_error` holds the callback or
validation exception, which may contain sensitive text. For a missing reply
or interrupted turn, `repair()` raises the original error without calling
the callback.

In a process pool, call `repair()` in the worker that ran the turn. Pickling
omits the model class and `repair_error`. Calling `repair()` on the unpickled
error raises it again without calling the callback.

### Turn options

These options have the same behavior on sync and async `run(...)` and `turn(...)`:

| Option                                    | Behavior                                                                                                                                                                                                     |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `personality: Personality \| None = None` | `Personality.friendly` and `Personality.pragmatic` are deprecated and no longer select a style. See [deprecated personality selection](#deprecated-personality-selection).                                   |
| `service_tier: str \| None = None`        | Sets the thread's service tier for this and subsequent turns.                                                                                                                                                |
| `turn_service_tier: str \| None = None`   | Overrides the tier for a newly started turn only. `None` inherits the thread setting; `"default"` selects standard speed. Does not change the thread default and is ignored when input joins an active turn. |
| `source: str \| None = None`              | Labels the caller that initiated a new turn, such as `"review_ui"`. This is metadata; it does not schedule work or grant authority. Ignored when input joins an active turn.                                 |

`ExternalMessage`, `turn_service_tier`, `source`, and explicit `include_turns`
on resume/fork require Codex CLI 0.151.0 or newer. The SDK raises `CodexError`
before sending these options to an older runtime, which would otherwise ignore
them. Published SDK releases install a matching runtime automatically.
If you set `CodexConfig.codex_bin`, choose a compatible executable. The SDK
checks the experimental schema of an unversioned local build before sending
these options. If you use `launch_args_override` or `transport_factory`, the
server must report a supported version.

### File changes reported during a turn

Both sync and async `run()` return the last aggregate unified diff reported for
the turn. Each `turn/diff/updated` notification replaces the previous snapshot.
`result.diff` is `None` if `run()` collected no update and `""` if the last
update was empty.

```python
from openai_codex import Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(sandbox=Sandbox.workspace_write)
    result = thread.run("Use apply_patch to fix typos in README.md.")
    if result.diff is not None:
        print(result.diff, end="")
```

The SDK doesn't scan the workspace. Edits made by shell commands or other
tools may be missing. To follow each snapshot as it arrives, use `stream()`
and read `event.payload.diff` on `turn/diff/updated` notifications.

## Tag and delete saved threads

Each `Codex` or `AsyncCodex` instance has its own in-memory `thread_tags`.
These methods are synchronous even on `AsyncCodex`. They send nothing to
the server or model, leave thread names alone and write nothing to disk.
Use a separate client for each user and store. To keep tags across restarts,
save them in your application under the user, store and thread ID, then
restore them with `set`.

- `thread_tags.set(thread_id, *tags)` replaces the tags. Use nonblank strings.
  Duplicates collapse. Pass only the ID to clear its tags.
- `thread_tags.get(thread_id)` returns a `frozenset` of local tags, even if
  another client has deleted the thread.
- `thread_tags.find(tag, page)` returns matching entries from a
  `thread_list()` page in server order. Matching is exact and case-sensitive.
  Use fresh pages from the same client. Follow `page.next_cursor` even if
  there are no matches on a page. Missing IDs might be on another page,
  filtered out or archived, so searching never removes tags.

This example uses a temporary store and runs one model turn with
`OPENAI_API_KEY`. It deletes the new conversation by its ID.

```python
import os
from tempfile import TemporaryDirectory

from openai_codex import Codex, CodexConfig

with TemporaryDirectory() as home:
    config = CodexConfig(
        env={"CODEX_HOME": home, "CODEX_SQLITE_HOME": home},
        config_overrides=('cli_auth_credentials_store="file"',),
        experimental_api=False,
    )
    with Codex(config) as codex:
        codex.login_api_key(os.environ["OPENAI_API_KEY"])
        thread = codex.thread_start(ephemeral=False)
        thread.run("Reply with OK.")
        codex.thread_tags.set(thread.id, "demo", "temporary")
        page = codex.thread_list()
        print([t.id for t in codex.thread_tags.find("demo", page)])
        codex.thread_delete(thread.id, confirm=True)
```

Use `thread_archive` to hide a conversation you might restore with
`thread_unarchive`. Rewinding a conversation removes recent turns while
keeping the thread. **Deletion is permanent.** `thread_delete` asks the
server to remove saved history, including spawned descendants, for all
clients sharing the store. It can close loaded threads. It does not undo
file changes. Check ownership and stop active work before passing the
exact ID from the server. Tags provide no authorization.

After the server acknowledges deletion, the client clears local tags for
the requested ID. Errors propagate without an automatic retry. If the
response is lost or an async call is cancelled, deletion may still have
happened. Refresh the listing before retrying. Clear stale tags for known
deleted IDs, including descendants, with `thread_tags.set(thread_id)`.

## Sandbox

Use `sandbox=` to set filesystem access. Use [`approval_mode=`](faq.md#how-do-i-choose-sandbox-access)
to control requests for more access. `ApprovalMode.auto_review` sends requests
for automatic review. `ApprovalMode.deny_all` prevents those requests.
An override on a turn applies to subsequent turns on the thread.

```python
from openai_codex import Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(sandbox=Sandbox.workspace_write)
    result = thread.run("Review the diff only.", sandbox=Sandbox.read_only)
```

Presets:

- `Sandbox.read_only`: read files without allowing writes.
- `Sandbox.workspace_write`: the normal default for projects with a recorded trust decision; read files and write inside the workspace and configured writable roots.
- `Sandbox.full_access`: run without filesystem access restrictions.

When `sandbox=` is omitted, Codex uses its configured default. A sandbox
passed to `run(...)` or `turn(...)` applies to that turn and subsequent turns.

## TurnHandle / AsyncTurnHandle

A `thread.turn(...)` handle receives events from when the call sends its request.
Other handles start when they join; use `thread.read(include_turns=True)` for earlier history.

### Track subagent activity

Use `turn.subagent_events()` to follow the subagent updates that reach a parent turn.
The same method supports `async for` on an `AsyncTurnHandle`.

```python
from openai_codex import Codex, CodexConfig
from openai_codex.types import CollabAgentStatus

with Codex(CodexConfig(experimental_api=False)) as codex:
    thread = codex.thread_start()
    turn = thread.turn("Ask a subagent to summarize this project and wait for it.")
    for event in turn.subagent_events(include_child_messages=True):
        print(event.agent_thread_id, event.activity, event.tool, event.tool_status)
        if event.agent_status == CollabAgentStatus.completed and event.message is not None:
            print(event.message)
        for message in event.child_messages:
            print(message.turn_id, message.text)
```

Each `SubagentEvent` identifies the parent item with `item_id`. Lifecycle items
report `activity` and `agent_path`. Collaboration calls report `tool` and
`tool_status` for each target. A completed spawn call can have an
`agent_status` of `pendingInit`. The child's last reported state and any
result or error text appear in `agent_status` and `message`.

A call without a known target yields one update with `agent_thread_id=None`.
The SDK skips items without an item ID and lifecycle updates without an
agent thread ID. Other missing or unrecognized values are `None`. Identical
updates for the same item and agent are emitted once. A turn may report only
part of a lifecycle, or no subagent activity at all. The SDK does not subscribe
to child threads, so child tokens and final messages are not guaranteed.

By default, the iterator only reads parent notifications. With
`include_child_messages=True`, a reported child completion also triggers a
`thread/read` for a child observed starting on this turn. This can delay the
next event. The SDK checks the child and parent thread IDs and returns new
assistant messages in `event.child_messages` as a tuple of `SubagentMessage`
objects with `turn_id`, `item_id`, `text`, and `phase`. These are saved
messages, separate from the tool's `message`, which may contain the same text.

The SDK includes completed child turns rooted at the current parent turn.
For histories without root IDs, it accepts only a single turn. If the read
is rejected or the history is unavailable, incomplete, or ambiguous, the
parent update still arrives. The SDK does not poll for late messages.
History reads use the original turn's connection. If that connection closes,
an attempted read raises `TransportClosedError` even if the client has reconnected.

Choose one consumer per handle. `subagent_events()` consumes `stream()`,
including the parent's completion, and discards unrelated notifications.
Use `run()` when you need the parent's result or `stream()` for all notifications.
The filtered iterator ends on parent completion, including failure or
interruption. Transport errors propagate. If you stop early, use
`contextlib.closing` or `contextlib.aclosing` to release the subscription.
Closing the iterator leaves the turn running.

### TurnHandle

- `steer(input: str | Input) -> TurnSteerResponse`
- `set_model(model: str) -> bool` (experimental)
- `interrupt() -> TurnInterruptResponse`
- `stream() -> Iterator[Notification]`
- `run() -> TurnResult`

Behavior notes:

- `stream()` and `run()` consume only notifications for their own turn ID
- one `Codex` instance can stream multiple active turns concurrently

### AsyncTurnHandle

- `steer(input: str | Input) -> Awaitable[TurnSteerResponse]`
- `set_model(model: str) -> Awaitable[bool]` (experimental)
- `interrupt() -> Awaitable[TurnInterruptResponse]`
- `stream() -> AsyncIterator[Notification]`
- `run() -> Awaitable[TurnResult]`

Behavior notes:

- `stream()` and `run()` consume only notifications for their own turn ID
- one `AsyncCodex` instance can stream multiple active turns concurrently

### Switch models during a turn (experimental)

Use `set_model` to change the model for later steps of one running turn, such
as the request that follows a tool call. It leaves requests already in flight
and the model for future turns unchanged. Calling it immediately after
`thread.turn()` can change even the first request if that request hasn't
started yet. The SDK never restarts the turn, replays tools, or selects a
fallback model.

Enable `features.step_model_switching` on the thread and keep
`CodexConfig.experimental_api` enabled (the SDK default). Set `START_MODEL`
and `NEXT_MODEL` to compatible model IDs available to your provider.

```python
import os

from openai_codex import Codex

with Codex() as codex:
    thread = codex.thread_start(
        model=os.environ["START_MODEL"],
        config={"features.step_model_switching": True},
    )
    turn = thread.turn("Read README.md and summarize the installation steps.")
    if not turn.set_model(os.environ["NEXT_MODEL"]):
        print("The turn is no longer active.")
    print(turn.run().final_response)
```

With `AsyncCodex`, use `await turn.set_model(model)`. Both methods return
`True` when the runtime accepts the update. The turn may finish without
another model request. `False` means the target turn is unavailable, even
if a newer turn is running on the same thread.

The experimental `turn/settings/update` method works with CLI 0.153.4 and
0.179.0. Older versions such as 0.150.0 lack it. A runtime without the
method, a disabled capability or feature, or an incompatible model raises
a `JsonRpcError` subclass. The runtime needs catalog metadata for both
models. Provider access errors can still surface on the next request.

## Inputs

Import the following constructors from `openai_codex`. An `Input` is
one `InputItem` or a list of them. `RunInput` also accepts a string
or an [`ExternalMessage`](#externalmessage) on its own.

| InputItem                  | What to pass                                                                                              |
| -------------------------- | --------------------------------------------------------------------------------------------------------- |
| `TextInput(text)`          | A string containing the user's instructions. Wrap text this way when mixing [text and images](inputs.md). |
| `ImageInput(url)`          | An inline image data URL.                                                                                 |
| `LocalImageInput(path)`    | A string path to an image the runtime can read.                                                           |
| `SkillInput(name, path)`   | The skill name and path to its `SKILL.md` file.                                                           |
| `MentionInput(name, path)` | The name and path of a resource to mention.                                                               |

Use `ImageInput` with a base64-encoded `data:image/...` URL. HTTP and HTTPS image URLs are
deprecated; download remote images and pass their local paths with `LocalImageInput` instead.

Use a plain `str` as shorthand for a single `TextInput(...)` in
`thread.run("...")`, `thread.turn("...")`, and `turn.steer("...")`.

### Add context between turns

Use `thread.add_context(text)` to give Codex information for the next turn
without asking for a response. It appends nonblank text to the thread's model
history immediately. Each call returns `None` after the runtime accepts it.

```python
from openai_codex import Codex

with Codex() as codex:
    thread = codex.thread_start(developer_instructions="Summarize build results briefly.")
    thread.run("What should I check before deploying?")
    thread.add_context("Build 42 passed all tests.")
    thread.add_context("Staging deployment failed a health check.")
    print(thread.run("Is this build ready to deploy?").final_response)
```

With `AsyncThread`, use `await thread.add_context(text)`. Wait for each call
to finish before adding more context or starting the next turn. The SDK
raises `InvalidRequestError` if it detects an active turn. The idle check and
append are separate requests, so avoid concurrent writes or compaction on the
same thread. To send untrusted input that starts or joins a turn, use
[`ExternalMessage`](#externalmessage).

Codex receives the text as tool output named `add_context`, below user and
developer instructions. It cannot grant approval. Use `developer_instructions`
for trusted application instructions and keep external data out of that field.

The text creates no visible turn in `thread.read(include_turns=True)`, but
it can reach later model requests and persist when you resume a saved thread.
Use `thread_start(ephemeral=True)` to avoid saving the thread. Tool output
limits and context compaction can truncate or remove text. A cancelled await
or lost response can leave the append in progress. Retrying can duplicate it.

### ExternalMessage

`ExternalMessage` supplies **untrusted content** from another agent, tool, or
application. Content reaches the model with tool-level authority, below user
and developer instructions. It does not establish user authorization or
approval. Keep the thread's sandbox and approval policies appropriate for the
work the user has authorized. This snippet assumes an open `thread` with
[instructions from the user](inputs.md#summarize-an-untrusted-notification).

```python
from openai_codex import ExternalMessage

message = ExternalMessage(
    tool_name="notifications",
    namespace="slack",
    content="Deployment notification: the staging checks failed.",
)
result = thread.run(message)
```

| Field                           | Meaning                                                                                                                                                                  |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `tool_name: str`                | Required, nonempty name of the tool or application delivering the message.                                                                                               |
| `content`                       | Required text, or a sequence of structured content dictionaries or generated `FunctionCallOutputContentItem` models. Structured image content requires inline data URLs. |
| `namespace: str \| None = None` | Optional namespace for the tool name.                                                                                                                                    |

Pass one `ExternalMessage` as the complete input to `run(...)` or `turn(...)`.
It starts a turn when the thread is idle or joins an active regular turn. It
appears in saved history and item notifications as a `functionCallOutput`
item, retaining tool authority. No preceding tool call or call ID is required.
Tool names and namespaces identify the source; they are not proof of its
identity or permission to act.

When a message joins an active turn, both handles can stream or collect the
result independently. A joining handle receives previously completed items and
the latest usage, followed by live notifications. Consumed transient events such
as token deltas are discarded. Both handles collect the complete result, and
closing one stream leaves the other active.

In an async function, pass the same object to
`result = await async_thread.run(message)`.

Use `await async_thread.turn(message)` to collect a handle for streaming and
interruption. An `ExternalMessage` cannot be mixed into a user-input list.
`TurnHandle.steer(...)` accepts user input; deliver an external message to an
active turn through `thread.turn(message)`.

See the [external message examples](../examples/16_external_message) for a user
request followed by an external notification.

## Public Types

The SDK wrappers return and accept public Codex protocol models wherever possible:

```python
from openai_codex.types import (
    Account,
    AccountLoginCompletedNotification,
    CancelLoginAccountResponse,
    CancelLoginAccountStatus,
    GetAccountResponse,
    ThreadReadResponse,
    Turn,
    TurnStatus,
)
```

### Notifications and generated models

Known notifications have typed `Notification.payload` values, including
authentication recovery, thread queue/project changes, thread reversion, and
realtime item updates. The `Notification.payload` type covers every registered
event. Unknown methods and payloads that fail validation still produce
`UnknownNotification`, with the raw data in
`.params`. When an event gains a typed payload, read its named fields instead
of `.params`.

Returned models include the current CLI's thread metadata, richer turn errors,
and `functionCallOutput` history items. Code that imports generated
`HookMetadata` directly must access the handler through `.root`, inspect its
`handler_type`, and then read the fields for that handler. For example, only a
`"command"` handler has a `command` field. This reflects the app-server's
separate command, MCP tool, prompt, and agent hook variants.

## Estimate token costs by model

Use `openai_codex.costs.track_costs` before starting, resuming or forking a
thread. It observes public notifications on that client, including child turns
that don't appear in the parent stream. It sends no extra requests. Supply your
own USD rates per million tokens. These example rates are illustrative.

```python
from decimal import Decimal

from openai_codex import Codex, CodexConfig
from openai_codex.costs import ModelRates, track_costs

rates = {
    "gpt-5.4": ModelRates(
        input=Decimal("2"), cached_input=Decimal("0.25"), output=Decimal("8")
    ),
}
with Codex(CodexConfig(experimental_api=False)) as codex:
    with track_costs(codex) as costs:
        thread = codex.thread_start(model="gpt-5.4")
        result = thread.run("Summarize the project.")
    estimate = costs.estimate(thread.id, result.id, rates=rates)
    print(estimate.coverage, estimate.by_model_usd)
    print(estimate.incomplete_thread_ids, estimate.missing_model_thread_ids, estimate.missing_rates)
```

Use the same `with track_costs(codex)` inside `async with AsyncCodex(...)` and
await the thread operations. Streaming also works. Either handle for a joined
turn gives the same estimate. Count each thread and turn ID pair once.
Each scope follows one connection. Start a new scope if you restart the client.

- `by_model_usd` includes priced observations from the selected turn and linked
  children. `TurnResult.usage` keeps its existing thread-wide meaning.
- `coverage` is `"observed"` when all observed work could be priced, `"partial"`
  for a priced subset or `"unknown"` if nothing could be priced. Check
  `incomplete_thread_ids` for missing usage, unfinished work or uncertain
  attribution. `missing_model_thread_ids` and `missing_rates` identify other gaps.
- A restored usage snapshot establishes a baseline. The tracker skips ambiguous
  increments and excludes earlier turns. When a runtime omits root turn IDs, it
  can link only a newly spawned child's first turn started during its parent.
  Queuing a message, listing agents, waiting or closing an agent alone does
  not imply new child work. Keep the scope open through child completion to
  include late reports.
- Estimates use configured or requested models and reported reroutes. The SDK
  counts cached reads separately, prices cache writes as regular input and
  counts reasoning once within output. Flat rates omit tier adjustments and
  non-token fees. Even an observed estimate can miss unreported work or model
  changes. Use the billing service for actual charges.

## Retry + errors

```python
from openai_codex import (
    retry_on_overload,
    JsonRpcError,
    MethodNotFoundError,
    InvalidParamsError,
    ServerBusyError,
    TurnFailedError,
    is_retryable_error,
)
```

When a turn fails, sync and async `run()` calls raise `TurnFailedError`.
The low-level `CodexClient.stream_text()` and `AsyncCodexClient.stream_text()`
methods raise the same exception during iteration. Wrap the `for` or `async for`
loop in `try` because a turn can fail before the first delta or after partial output.

Catch `TurnFailedError` before its base classes, `CodexError` and `RuntimeError`,
to handle turn failures separately. The exception's `error` attribute holds
the server's `TurnError` or `None` if the server omitted it. When present,
`error.codex_error_info` identifies the failure and can include an HTTP status code.

- `retry_on_overload(op, *, max_attempts=3, initial_delay_s=0.25, max_delay_s=2.0, jitter_ratio=0.2)`
  retries a synchronous call on transient overload errors. It doubles the
  base delay up to `max_delay_s` and adds random variation. The limit
  includes the first attempt.
- `is_retryable_error(exc)` recognizes `ServerBusyError` and JSON-RPC
  errors that report server overload.

See [Handle errors and test your app](testing.md) for safe retries and
the difference between a rejected request and a failed turn.

## Example

```python
from openai_codex import ApprovalMode, Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    result = thread.run("Say hello in one sentence.")
    print(result.final_response)
```
