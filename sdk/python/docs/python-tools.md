# Call a Python function from Codex

A tool lets Codex call your code during a turn. In this example, Codex
asks your application who owns search. The SDK runs `lookup_owner("search")`
and sends the team name back to Codex so it can answer your question.

Use Python 3.10 or later and [sign in to Codex](getting-started.md).
For the repository examples, [install the SDK from the same checkout](getting-started.md#developing-from-this-repository).
The `openai-codex` 0.180.0 release predates Python tools. If Python can't
find `with_tools()`, check that you activated the checkout's environment.

Use the local App Server that the SDK starts for you. A shared server can
forward calls from another client, so the SDK rejects Python tools when
you set `transport_factory`.

**Your function runs with your application's permissions.** The Codex
sandbox and approval settings don't restrict it. Before your function
reads or changes data, check that the user has permission. Return only
what you want the model to see.

## Register a function

Save this code as `owner.py`. Pass the function itself to `with_tools()`.
Call `thread_start()` on the returned view. The original client can still
start other threads without this tool.
Codex uses the name and docstring to decide when to call the tool. The
type annotations tell it which arguments to supply.

```python
from openai_codex import Codex


def lookup_owner(component: str) -> str:
    """Return the team responsible for a component."""
    return {"search": "retrieval", "login": "identity"}.get(component, "unknown")


with Codex() as codex:
    thread = codex.with_tools(tools=[lookup_owner]).thread_start()
    result = thread.run("Use lookup_owner to find who owns search.")
    for item in result.items:
        call = item.root
        if call.type == "dynamicToolCall":
            print(call.tool, call.success)
    print(result.final_response)
```

Run `python owner.py`. Look for `lookup_owner True` to confirm that the
tool succeeded. The answer may vary.

```text
lookup_owner True
The retrieval team owns search.
```

Codex decides whether to call a tool. If you see only an answer, check that
the prompt asks for the lookup and the docstring explains what it returns.

## Limit a job to your functions

An ordinary thread can use built-in tools and MCP servers alongside
`lookup_owner`. To give Codex only your functions, call `isolated_tools.run()`
or await `isolated_tools.run_async()`. Each call starts a fresh temporary
thread with no execution environments. Supply the base instructions for
the job and the developer instructions for using your tools. The thread
doesn't inherit instructions from `AGENTS.md`.

The CLI pinned in this checkout predates isolation. Use a trusted
[Codex CLI](https://developers.openai.com/codex/cli/) 0.179.0 or newer.
From `sdk/python`, replace `/path/to/codex` with its executable path and
run the [sync](../examples/isolated_tools/sync.py) or
[async](../examples/isolated_tools/async.py) example.

```bash
uv run python examples/isolated_tools/sync.py /path/to/codex
uv run python examples/isolated_tools/async.py /path/to/codex
```

Both examples ask who owns search. Expect `retrieval`. If App Server
doesn't confirm isolation, the SDK raises `CodexError` before sending the
question. It never retries on an ordinary thread.

You can't resume the job or delegate a review. Your functions still run
with your application's permissions. See [isolated jobs](api-reference.md#isolated-jobs)
for configuration and cancellation behavior.

## Resume a thread with the same tool

For another question in the same thread, call `thread.run()` again. To
continue in a new client, save `thread.id` and pass the function again.
The thread can store the tool's name and parameters, but the Python
function lives in your process.

Keep the import and function in `owner.py` and replace the rest of the
file with these two blocks.

```python
with Codex() as codex:
    thread = codex.with_tools(tools=[lookup_owner]).thread_start()
    print(thread.run("Use lookup_owner to find who owns search.").final_response)
    thread_id = thread.id

with Codex() as codex:
    thread = codex.with_tools(tools=[lookup_owner]).thread_resume(thread_id)
    print(thread.run("Use lookup_owner to check login too.").final_response)
```

Run `python owner.py` again. The second answer should name the identity
team. Keep the function name and parameters compatible with the saved
tool. To add a new tool, start a new thread.

## Share reads and run writes one at a time

Use one `ToolLock` for tools that share data. Save this example as
`inventory.py`. It changes only a dictionary in memory.

```python
from openai_codex import ApprovalMode, Codex, Sandbox, ToolLock

stock = {"pears": 3, "apples": 2}
lock = ToolLock()


def count(item: str) -> int:
    """Return the number of items in stock."""
    return stock.get(item, 0)


def reserve(item: str) -> bool:
    """Reserve one item if it is in stock."""
    if count(item) == 0:
        return False
    stock[item] -= 1
    return True


with Codex() as codex:
    inventory = codex.with_tools(tools=[lock.read(count), lock.write(reserve)])
    thread = inventory.thread_start(sandbox=Sandbox.read_only, approval_mode=ApprovalMode.deny_all)
    thread.run("Use count for pears and apples, then use reserve once for pears.")
    print(stock)
```

Run `python inventory.py`. If Codex reserves one pear, you'll see
`{'pears': 2, 'apples': 2}`. The two counts can overlap. A reservation
waits for earlier calls to finish and blocks later calls until it finishes.
Order follows the requests the SDK receives. Codex decides which calls to
make and whether to send them in parallel.

Reuse the same lock across tools, threads and clients in this process,
including when you resume a thread. Plain functions and direct Python
calls bypass the lock. A tool that waits for another tool on the same
lock can deadlock.

Both clients hold the lock until the function finishes, even if you interrupt
the turn. Wait for any background work on the shared data before returning.

## Troubleshoot a tool call

A turn can finish with an answer even if a tool fails. If the first
example prints `lookup_owner False`, add this loop at the end of that
script to see the error Codex received.

```python
for item in result.items:
    call = item.root
    if call.type != "dynamicToolCall" or call.success is not False:
        continue
    for block in call.content_items or []:
        if block.root.type == "inputText":
            print(block.root.text)
```

| What you see                             | What to check                                                                                                                         |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `Invalid tool arguments`                 | Check the parameter names and types. The SDK validates arguments before it calls the function.                                        |
| `Python tool failed`                     | Check the function for exceptions and make sure the return value is text or JSON-serializable. The SDK keeps exception details local. |
| `Tool is not registered for this thread` | Pass the matching function when you resume or fork a saved thread.                                                                    |

See [Python tools](api-reference.md#python-tools) for async functions,
bound methods, and argument validation.
