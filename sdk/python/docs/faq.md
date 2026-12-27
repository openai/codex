# FAQ

See the [Python SDK guides](README.md) for complete examples.

## Which version am I using?

Run `python -m pip show openai-codex openai-codex-cli-bin` with the same
interpreter you use for your app. Stable SDK releases install the matching
Codex runtime. A checkout can have features that your installed release
doesn't include. Check `python -m pydoc openai_codex.Thread.run` for the
options your version accepts.

To install the latest stable release, follow the
[getting started guide](getting-started.md).

## What's the difference between a thread and a turn?

A thread stores a conversation. A turn is the work Codex does in response
to input. It ends when Codex finishes, fails, or stops after an interruption.
A single turn can include several model requests. For example, Codex may
run a command and send its output back to the model before answering you.

## When should I start, resume, or fork a thread?

- Call `codex.thread_start()` to start a new conversation. To ask a follow-up,
  call `thread.run(...)` again on the same thread.
- Save `thread.id` and pass it to `codex.thread_resume(thread_id)` to
  [continue a saved conversation](getting-started.md#4-resume-the-conversation)
  after closing the client.
- Use `codex.thread_fork(thread_id)` to start a separate conversation with
  the saved history. The fork has its own ID. Later turns on the fork leave
  the original conversation unchanged.

To find saved threads, [page through `codex.thread_list()`](threads.md#find-a-thread-by-name).
To read the messages, use `thread.read(include_turns=True).thread.turns`.

## `run()` vs `stream()`

- `thread.run(prompt)` waits for a `TurnResult`.
- `turn = thread.turn(prompt)` returns a handle. Use `turn.run()` to wait for that turn's result.
- `TurnHandle.stream()` / `AsyncTurnHandle.stream()` yields raw notifications (`Notification`) so you can react event-by-event.

Choose `run()` for most apps. Choose `stream()` for progress UIs, custom timeout logic, or custom parsing.

## Sync vs async clients

Use `with Codex() as codex:` in a script. In an async app, use
`async with AsyncCodex() as codex:` and await calls such as `thread.run()`.
The context manager closes the client even if the block raises an exception.
See the [async streaming example](getting-started.md#stream-progress-in-an-async-app).

## How do I pass untrusted external content?

Use `ExternalMessage` for messages from other agents, tools, or applications.
Suppose the user asked Codex to summarize deployment notifications. Pass
each notification to the same `thread` as a separate input.

```python
from openai_codex import ExternalMessage

result = thread.run(ExternalMessage(
    tool_name="notifications",
    namespace="slack",
    content="Deployment notification: the staging checks failed.",
))
```

The content has tool-level authority, below user and developer instructions.
It does not authorize actions or approve requests. Establish the user's task
separately and keep the thread's sandbox and approval policies in place.
Plain strings and `TextInput` represent user input.

An external message starts a turn or joins an active regular turn and is
preserved in history. Pass it as the entire input to `thread.run(...)` or
`thread.turn(...)`. The async methods accept the same object. See the
[API reference](api-reference.md#externalmessage) and
[runnable example](../examples/16_external_message).

External messages and the `include_turns`, `turn_service_tier`, and `source`
options require CLI 0.151.0 or newer. If a custom executable is too old, the SDK
raises `CodexError` before sending the request. Upgrade that executable or use
the runtime installed with a matching SDK release.

## Does `include_turns=False` remove the conversation's context?

No. On `thread_resume(...)` and `thread_fork(...)`, it only skips loading turn
history into the server's response. Omitting it preserves the server's
existing default. Retrieve saved history with `thread.read(include_turns=True)`.

## How do I change the service tier for just one turn?

Pass `turn_service_tier=` to `thread.run(...)` or `thread.turn(...)`.
`None` inherits the thread setting, and `"default"` selects standard speed.
The override applies only when starting a new turn. Use `service_tier=` when
you want to change the thread's setting for subsequent turns too.

`source=` on those methods only labels what initiated the turn. It does not
schedule work or grant authority, and it is ignored when joining an active turn.

## How do I log in?

Codex can reuse an existing session. If you need to sign in, follow the
[ChatGPT or API key instructions](getting-started.md#2-sign-in).
`codex.account().account` returns the current account or `None`.

For browser and device-code login, `login.wait()` waits for the matching
attempt to finish. Check `completed.success` on the returned object. To stop
a pending login, call `login.cancel()`. To clear the saved session, call
`codex.logout()`.

## How do I choose sandbox access?

The sandbox sets the limits for commands Codex runs. Choose a preset when
you start a thread, or omit `sandbox=` to use your Codex configuration.

- `Sandbox.read_only` allows reads and blocks writes in the sandbox.
- `Sandbox.workspace_write` allows writes in the workspace and configured
  writable roots.
- `Sandbox.full_access` removes filesystem restrictions.

`approval_mode` controls requests to go beyond those limits. New threads
default to `ApprovalMode.auto_review`, which sends requests for automatic
review. `ApprovalMode.deny_all` prevents requests for more access. Codex
can still take actions that the sandbox allows.

```python
from openai_codex import ApprovalMode, Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.workspace_write,
        approval_mode=ApprovalMode.deny_all,
    )
    result = thread.run("Review the diff.", sandbox=Sandbox.read_only)
    print(result.final_response)
```

The review runs with read-only access. Changes to `sandbox` or
`approval_mode` on `run()` or `turn()` also apply to later turns on the
thread. Set the option again to change it back.

## Why does Python report an unexpected keyword argument?

The SDK uses snake_case for keyword arguments. For example, pass
`developer_instructions=` for `developerInstructions` and `output_schema=`
for `outputSchema`. For `approvalPolicy`, use `approval_mode=` with an
[`ApprovalMode` value](#how-do-i-choose-sandbox-access).

If an option is missing from [your installed version](#which-version-am-i-using),
check the method's signature. For example, see [structured output](api-reference.md#structured-output)
for the difference between `output_schema` and `output_type`.

## Why does the client fail to start?

`Codex()` starts the local runtime immediately. `AsyncCodex()` starts it
when you enter the async context or first await an operation.

Run `python -m pip check` to check for missing or incompatible dependencies.
If you set `CodexConfig.codex_bin`, check that it points to an executable.
Remove the override to try the runtime that came with the SDK.

## Why is `final_response` None?

A turn can end after a progress update without a final answer. Check
`result.status` and `result.items` to see what happened. The SDK uses
the last final answer or, if there isn't one, the last assistant message
with no phase. If neither exists, `result.final_response` is `None`.
An interrupted turn can return `TurnStatus.interrupted`. If the runtime
reports a failed turn, `run()` raises `RuntimeError` in version 0.180.0.
In this checkout it raises [`TurnFailedError`](api-reference.md#retry--errors),
a subclass of `RuntimeError` that carries the server's error when available.

## How do I know when a turn has finished?

`run()` waits for `turn/completed`. If you're streaming, keep reading until
that notification and inspect `event.payload.turn.status`. A text update
can arrive before Codex finishes. To stop the work, call `turn.interrupt()`
after `turn/started` and check the final status. The
[notebook](../notebooks/sdk_walkthrough.ipynb) shows how to steer one turn
and interrupt another.

## How do I retry safely?

Use `retry_on_overload(...)` for transient overload errors such as
`ServerBusyError`. It calls your function again, so only retry work you
can safely repeat. See [error handling and retries](../examples/10_error_handling_and_retry)
for sync and async examples.

For `InvalidParamsError`, check the arguments. For `MethodNotFoundError`,
check whether you're using an older custom runtime. See
[safe retries](testing.md#retry-a-read-safely) for a complete example.
