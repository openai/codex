# Manage saved conversations

A thread ID lets your app return to a conversation after the Python
process exits. Save the ID with the task it belongs to. In a multi-user
app, check that the caller can access that task before you load its history.

[Install the SDK and sign in](getting-started.md). These examples use
the same local Codex storage. If you set `CODEX_HOME`, use the same
value in each process.

## Save a conversation

Save this as `start.py` and run `python start.py`. Copy the printed ID.

```python
from openai_codex import ApprovalMode, Codex, Sandbox

with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    result = thread.run("Review this Python function: def first(items): return items[0]")
    thread.set_name("Review first(items)")
    print(thread.id)
    print(result.final_response)
```

For a one-off task that you won't resume, pass `ephemeral=True` to
`thread_start()`. Codex won't save that thread to disk.

## Continue or branch from the same point

Resume to add a turn to the original conversation. Fork to try a
different answer without changing the original. A fork copies the
conversation history up to that point. It doesn't copy the workspace.

Save this as `compare.py`, run `python compare.py`, and paste the ID from
`start.py`. The script forks **before** it asks either follow-up, so
each turn starts with the same review.

```python
from openai_codex import Codex

thread_id = input("Thread ID: ").strip()
with Codex() as codex:
    original = codex.thread_resume(thread_id)
    alternate = codex.thread_fork(thread_id)
    for thread, prompt in [
        (original, "Show a version that returns None for an empty list."),
        (alternate, "Show a version that raises ValueError for an empty list."),
    ]:
        reply = thread.run(prompt)
        print(thread.id, reply.final_response)
        history = thread.read(include_turns=True).thread.turns
        print("Saved turns:", len(history))
```

Expect two different IDs. On the first run, each history should contain
the initial review and one follow-up. Run the script again with the
original ID and the new fork will also inherit the original's previous
follow-up.

`thread.read(include_turns=True)` returns history to your app. The
`include_turns` option on resume and fork controls how much history the
runtime returns when opening the thread. Setting it to `False` leaves
the conversation available to Codex.

## Find a thread by name

Save this as `find_threads.py` and run `python find_threads.py`.
It prints the IDs and names of matching conversations. The loop passes
each page's cursor back unchanged and stops when there are no more pages.

```python
from openai_codex import Codex

with Codex() as codex:
    cursor = None
    while True:
        page = codex.thread_list(search_term="Review first", limit=10, cursor=cursor)
        for saved in page.data:
            print(saved.id, saved.name)
        cursor = page.next_cursor
        if cursor is None:
            break
```

By default, the runtime lists unarchived threads from interactive sources.
If the list is empty, check the name, storage directory, and
[thread filters](api-reference.md#thread-settings-and-filters).

## Archive or restore a thread

Call `codex.thread_archive(thread_id)` to remove a thread from the active
list. Use `codex.thread_list(archived=True)` to list archived threads.
`codex.thread_unarchive(thread_id)` restores a thread and returns a handle.

For a long conversation, `thread.compact()` requests context compaction.
The call starts the work. It doesn't wait for compaction to finish.
See the [sync and async lifecycle scripts](../examples/06_thread_lifecycle_and_controls/).
