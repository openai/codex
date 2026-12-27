# Get started with the Codex Python SDK

Ask Codex about a Python function, follow up in the same conversation, and
resume it from a second script. You'll need Python 3.10 or later and access
to Codex through ChatGPT or an OpenAI API key.

## 1. Install the SDK

Use the same virtual environment for the installation and the scripts.
If you need a new environment, open a terminal in your project directory.
On macOS or Linux, run these commands.

```bash
python3 -m venv .venv
source .venv/bin/activate
```

On Windows, use PowerShell.

```powershell
py -m venv .venv
.\.venv\Scripts\Activate.ps1
```

Install the package in the active environment. The SDK installs a matching
Codex runtime, so you don't need a separate CLI.

```bash
python -m pip install openai-codex
```

## 2. Sign in

If you've already signed in to Codex on this machine, the SDK can reuse your
credentials. Skip to [your first conversation](#3-run-two-turns).

Otherwise, choose one of the methods below. Save the code as `login.py` and
run `python login.py`. Codex saves your login for later runs.

### ChatGPT in a browser

Open the printed URL, finish signing in, and return to the terminal.
`login.wait()` waits for that login attempt to finish.

```python
from openai_codex import Codex

with Codex() as codex:
    login = codex.login_chatgpt()
    print(login.auth_url)
    completed = login.wait()
    if not completed.success:
        raise RuntimeError(completed.error or "Login failed")
    print("Signed in")
```

### ChatGPT with a device code

On a machine without a browser, use device login. Open the verification
URL on another device and enter the code. Keep the code private.

```python
from openai_codex import Codex

with Codex() as codex:
    login = codex.login_chatgpt_device_code()
    print(login.verification_url, login.user_code)
    completed = login.wait()
    if not completed.success:
        raise RuntimeError(completed.error or "Login failed")
    print("Signed in")
```

### OpenAI API key

Set `OPENAI_API_KEY` in your environment. The script reads the key from
there and saves it in Codex's credential store. Keep it out of source code.

```python
import os

from openai_codex import Codex

with Codex() as codex:
    codex.login_api_key(os.environ["OPENAI_API_KEY"])
    print("Signed in")
```

## 3. Run two turns

Save this script as `ask.py`. A **thread** holds the conversation. Each
`thread.run()` below sends a prompt and waits for Codex to finish a **turn**.
The second prompt can refer to the function in the first one.

```python
from openai_codex import ApprovalMode, Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    print("Thread:", thread.id)
    first = thread.run("What does this Python function do? def first(items): return items[0]")
    print(first.final_response)
    second = thread.run("Which exception does it raise for an empty list?")
    print(second.final_response)
```

Run the script in a directory Codex can read. The read-only sandbox blocks
writes, and `deny_all` prevents requests for more access. These prompts
count toward your usage.

```bash
python ask.py
```

You should see a thread ID and two replies. The first should explain that
the function returns the first item. The second should name `IndexError`.
Save the thread ID for the next step.

`with Codex()` closes the client when the block ends. Each `run()` returns
a `TurnResult`. If `final_response` is `None`, [check the turn status and
items](faq.md#why-is-final_response-none).

## 4. Resume the conversation

Save this as `resume.py` and run `python resume.py` in the same environment.
If you set `CODEX_HOME`, keep its value so Codex can find the saved thread.
Paste the ID from `ask.py` at the prompt.

```python
from openai_codex import Codex

thread_id = input("Thread ID: ").strip()
with Codex() as codex:
    thread = codex.thread_resume(thread_id)
    result = thread.run("Rewrite that function to return None for an empty list.")
    print(result.final_response)
```

Codex can now suggest a change without you repeating the function.
To try a different solution in a separate conversation, use
[`thread_fork()`](faq.md#when-should-i-start-resume-or-fork-a-thread).

## Stream progress in an async app

Use `await thread.run(...)` if you only need the result. To display text as it
arrives, use `await thread.turn(...)` and iterate over the handle's stream.
Save this standalone example as `stream.py` and run `python stream.py`.

```python
import asyncio

from openai_codex import ApprovalMode, AsyncCodex, Sandbox


async def main() -> None:
    async with AsyncCodex() as codex:
        thread = await codex.thread_start(
            sandbox=Sandbox.read_only,
            approval_mode=ApprovalMode.deny_all,
        )
        turn = await thread.turn("Explain Python list indexing in two sentences.")
        async for event in turn.stream():
            if event.method == "item/agentMessage/delta":
                print(event.payload.delta, end="", flush=True)
            elif event.method == "turn/completed":
                print("\nStatus:", event.payload.turn.status.value)
                if event.payload.turn.error:
                    print(event.payload.turn.error.message)


asyncio.run(main())
```

The text can arrive in several pieces. Keep reading until `turn/completed`
to see whether the turn completed, failed, or was interrupted.

## Developing from this repository

To use the SDK from source, install [uv](https://docs.astral.sh/uv/).
Run these commands from the repository root.

```bash
cd sdk/python
uv sync --group dev
```

When a guide says `python script.py`, run `uv run python script.py` from
`sdk/python` to use the SDK in this checkout. Replace `script.py` with
the path to your script. You can also [run an example](../examples/README.md#run-an-example)
from the repository.

## Choose your next task

- [Configure a project and choose a model](configuration.md).
- [Manage saved threads](threads.md) or [steer and stop a turn](turns.md).
- [Send images and untrusted notifications](inputs.md).
- [Validate a structured reply](structured-output.md) and
  [test your app without calling a model](testing.md).
- [Find a runnable example](../examples/README.md) for your task or
  [work through the notebook](../notebooks/sdk_walkthrough.ipynb).
- Check the [API reference](api-reference.md) or run
  `python -m pydoc openai_codex` for help with your installed version.
