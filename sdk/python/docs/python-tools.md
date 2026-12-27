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
