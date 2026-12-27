# Control a running turn

Use `thread.run(prompt)` if your app can wait for an answer. Use
`thread.turn(prompt)` to display text as it arrives, send a correction,
or stop the work. Both methods send the prompt. Calling both with the
same prompt submits it twice.

[Install the SDK and sign in](getting-started.md) before running this
example. For an async app, see [stream progress with AsyncCodex](getting-started.md#stream-progress-in-an-async-app).

## Show progress and respond to a user action

Save this as `watch.py`. The command-line argument simulates the user
changing or stopping the request as soon as Codex starts work.

```python
import argparse

from openai_codex import ApprovalMode, Codex, InvalidRequestError, Sandbox

parser = argparse.ArgumentParser()
parser.add_argument("action", choices=["watch", "steer", "stop"])
action = parser.parse_args().action

with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    turn = thread.turn("Write ten tests for def first(items): return items[0]")
    for event in turn.stream():
        if event.method == "turn/started":
            try:
                if action == "steer":
                    turn.steer("Show only the test for an empty list.")
                elif action == "stop":
                    turn.interrupt()
            except InvalidRequestError as exc:
                print("Request rejected:", exc.message)
        elif event.method == "item/agentMessage/delta":
            print(event.payload.delta, end="", flush=True)
        elif event.method == "turn/completed":
            outcome = event.payload.turn
            print("\nStatus:", outcome.status.value)
            if outcome.error:
                print(outcome.error.message)
```

Each command starts a new conversation. Try one at a time.

| Command                 | What to look for                                                                                 |
| ----------------------- | ------------------------------------------------------------------------------------------------ |
| `python watch.py watch` | The text appears in pieces, followed by the final status.                                        |
| `python watch.py steer` | Codex gets a second instruction on the active turn. It may have started answering the first one. |
| `python watch.py stop`  | The final status is `interrupted` if Codex stops in time. A fast turn can finish first.          |

## Know when the work stops

Wait for `turn/started` before sending a control request. A turn can still
finish between that event and the request. If the runtime rejects the
request, read the final status before deciding whether to start another turn.

A text update can be a progress message. Keep reading until
`turn/completed`. If you stop reading the stream, your app stops receiving
updates. To ask Codex to stop working, call `turn.interrupt()`.

If you need a record after the stream ends, inspect the saved
[thread history](threads.md#continue-or-branch-from-the-same-point).
For a failed turn or a closed connection, see [error handling](testing.md).
