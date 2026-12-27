# Configure Codex for a project

Choose the directory Codex should work in, the access it needs, and
the model it should use. You can leave the model unset to use your
Codex configuration.

[Install the SDK and sign in](getting-started.md) before you start.

## Review a project without editing it

Save this as `inspect_project.py`. Run `python inspect_project.py .` from
a project you're comfortable sharing with Codex. You can also pass a
different directory in place of `.`.

```python
import sys
from pathlib import Path

from openai_codex import ApprovalMode, Codex, Sandbox

project = Path(sys.argv[1]).resolve(strict=True)
if not project.is_dir():
    raise SystemExit("Pass a project directory")

with Codex() as codex:
    thread = codex.thread_start(
        cwd=str(project),
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    result = thread.run("Where are the tests? Name one file and explain what it checks.")
    print(result.final_response)
```

You should see a file path and an explanation if Codex can find tests.
`cwd` sets the working directory. It doesn't confine reads to that directory.
The read-only sandbox blocks writes, and `deny_all` prevents requests for
more access.

For a task that needs edits, choose `Sandbox.workspace_write`. This permits
writes in the workspace and configured writable roots even with `deny_all`.
If you omit `approval_mode`, new threads use automatic review for requests
outside the sandbox. See [sandbox and approvals](faq.md#how-do-i-choose-sandbox-access).

## Choose a model and reasoning effort

Save this as `choose_model.py` and run `python choose_model.py`. Copy a
model name from the first column when prompted. The second column lists
the reasoning efforts that model advertises.

```python
from openai_codex import ApprovalMode, Codex, Sandbox

with Codex() as codex:
    models = {m.model: m for m in codex.models().data}
    for name, model in models.items():
        print(name, [o.reasoning_effort.value for o in model.supported_reasoning_efforts])
    selected = models.get(input("Model: ").strip())
    if selected is None:
        raise SystemExit("Choose a model from the list")

    thread = codex.thread_start(
        model=selected.model,
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    result = thread.run("Explain a Python slice.", effort=selected.default_reasoning_effort)
    print(result.final_response)
```

Use `model.model` when you pass the name to `thread_start()`. The example
uses the selected model's default effort. To choose another, pass the
`reasoning_effort` value from one of its supported options.

## Where settings apply

| Where you set it                        | What it controls                                                                                                                                         |
| --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Codex(config=CodexConfig(...))`        | How the client connects. For the default local runtime, `cwd` sets the process directory and `env` adds to or overrides the inherited environment.       |
| `codex.thread_start(...)`               | The conversation's project, model, instructions, and permissions.                                                                                        |
| `thread.run(...)` or `thread.turn(...)` | Options for the request. Changes to `sandbox`, `approval_mode`, and `service_tier` persist on the thread. Use `turn_service_tier` for a single new turn. |

Both clients accept [`CodexConfig`](api-reference.md#codexconfig). If you
[connect to a remote App Server](../examples/README.md#remote-app-server),
use a path on the server for `thread_start(cwd=...)`. Keep
credentials out of scripts and logs. To isolate a separate conversation,
[start a new thread or fork a saved one](threads.md).
