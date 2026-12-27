# OpenAI Codex Python SDK

Build Python applications that start Codex threads, run turns, stream progress,
and control workspace access.

## Install

Use Python 3.10 or later. The SDK installs a matching Codex runtime.

```bash
python -m pip install openai-codex
```

## Quickstart

The SDK reuses your Codex login. If needed, [sign in first](https://github.com/openai/codex/blob/main/sdk/python/docs/getting-started.md#2-sign-in).

Save this as `ask.py` in a repository you want Codex to read.
Run `python ask.py` to print a summary.

```python
from openai_codex import ApprovalMode, Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    result = thread.run("Explain this repository in three bullets.")
    print(result.final_response)
```

`thread.run(...)` returns a `TurnResult` containing the final response,
collected items, and token usage.

## Call a Python function

Pass a function to `codex.with_tools(tools=[lookup_owner])`, then start a
thread on the returned view. The function runs with your application's
permissions. [Register a function and verify that Codex called it](https://github.com/openai/codex/blob/main/sdk/python/docs/python-tools.md).

## Structured output

This example uses `output_type` from the source checkout. If your installed
version lacks that parameter, [request JSON with `output_schema`](https://github.com/openai/codex/blob/main/sdk/python/examples/README.md#get-structured-output)
and parse the reply yourself.

Pass a Pydantic model class to `thread.run()` to request a JSON response and
validate it locally. The original reply stays available as `final_response`.

```python
from pydantic import BaseModel

from openai_codex import Codex, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


with Codex() as codex:
    thread = codex.thread_start(sandbox=Sandbox.read_only)
    result = thread.run("Review the current diff.", output_type=Review)
    print(result.parsed.issues)
```

See [structured output](https://github.com/openai/codex/blob/main/sdk/python/docs/api-reference.md#structured-output)
for supported models and error handling.

## Built-in help

Run `python -m pydoc openai_codex` to see the methods in your installed
version.

## Documentation

- [Choose a guide by task](https://github.com/openai/codex/tree/main/sdk/python/docs)
- [Getting started](https://github.com/openai/codex/blob/main/sdk/python/docs/getting-started.md)
- [API reference](https://github.com/openai/codex/blob/main/sdk/python/docs/api-reference.md)
- [Untrusted external messages](https://github.com/openai/codex/blob/main/sdk/python/docs/api-reference.md#externalmessage)
- [FAQ](https://github.com/openai/codex/blob/main/sdk/python/docs/faq.md)
- [Examples](https://github.com/openai/codex/blob/main/sdk/python/examples/README.md)

The package is licensed under the
[repository Apache License 2.0](https://github.com/openai/codex/blob/main/LICENSE).
