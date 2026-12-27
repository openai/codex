# Python SDK examples

To try the published package, follow the [getting started guide](../docs/getting-started.md).
These scripts use the SDK in this checkout. Some features may be missing
from your installed version.

## Run an example

Use Python 3.10 or later and [uv](https://docs.astral.sh/uv/).
From the repository root, install the SDK and its runtime.
The pinned runtime version comes from the SDK package dependency.

```bash
cd sdk/python
uv sync --group dev
```

If you need to [sign in](../docs/getting-started.md#2-sign-in), run the
login script with `uv run python login.py` from `sdk/python`. Examples that
run turns send prompts using your account and can read files in the working directory.

Ask Codex for a one-sentence greeting.

```bash
uv run python examples/01_quickstart_constructor/sync.py
```

For the async version, run this from the same `sdk/python` directory.

```bash
uv run python examples/01_quickstart_constructor/async.py
```

Look for the server version, an item count, and the greeting after `Text:`.
If a script names a model you can't use, [list available models](04_models_and_metadata/)
and update the script's `model=` argument.

## Run the notebook

After setup, open the [walkthrough](../notebooks/sdk_walkthrough.ipynb)
from `sdk/python`. This command starts JupyterLab with the SDK available
to the Python kernel.

```bash
uv run --with jupyterlab jupyter lab notebooks/sdk_walkthrough.ipynb
```

## Find an example

For step-by-step instructions, [choose a guide by task](../docs/README.md).
Each folder has `sync.py` for `Codex` and `async.py` for `AsyncCodex`,
except example 09, which has only `sync.py`.

### Start and manage conversations

- [01. Run your first prompt](01_quickstart_constructor/)
- [02. Inspect the turn ID, status, reply, and items](02_turn_run/)
- [05. Resume a thread by ID](05_existing_thread/)
- [06. Read, name, archive, restore, fork, and compact a thread](06_thread_lifecycle_and_controls/)
- [09. Compare a sync turn](09_async_parity/sync.py) with [its async equivalent](01_quickstart_constructor/async.py)
- [11. Build an interactive chat loop](11_cli_mini_app/)
- [Limit a job to your Python functions](../docs/python-tools.md#limit-a-job-to-your-functions) with a separate Codex CLI 0.179.0 or newer.
- [List threads on a remote App Server](#remote-app-server)

### Follow a turn and handle errors

- [03. Stream text and check the final status](03_turn_stream_events/)
- [14. Steer or interrupt a running turn](14_turn_controls/). If you see
  `no active turn to interrupt`, [run the notebook](#run-the-notebook).
  Its last cell waits for `turn/started` before requesting an interrupt.
- [10. Retry on overload and handle errors](10_error_handling_and_retry/)

### Choose a model or check your account

- [04. List models and inspect the runtime version](04_models_and_metadata/)
- [13. Choose a model and a supported reasoning effort](13_model_select_and_turn_params/)
- [15. Cancel a browser login and inspect account state](15_login_and_account/)

### Send images or external messages

- [07. Send an image as a data URL](07_image_and_text/)
- [08. Send an image from a local file](08_local_image_and_text/)
- [16. Pass an untrusted notification after the user defines the task](16_external_message/)

### Get structured output

- [12. Request JSON with `output_schema` and parse it yourself](12_turn_params_kitchen_sink/)
- [17. Validate a reply with a Pydantic model](17_structured_output/) using
  `output_type` in this checkout. If Markdown fences surround the JSON, the
  example removes them and validates it again. It keeps the original text.

See the [API reference](../docs/api-reference.md) for method signatures and the
[FAQ](../docs/faq.md) for help with errors.

## Remote App Server

Use the [remote example](remote_app_server/) to check a connection without
sending a prompt. Run the [checkout setup](#run-an-example) on your client
machine. The `dev` group includes `websockets`.

On a trusted host with Python and the Codex CLI on your `PATH`, create a
private capability token and start the server on loopback.

```bash
umask 077
demo=$(mktemp -d)
python -c 'import secrets; print(secrets.token_urlsafe(32))' > "$demo/token"
echo "$demo/token"
codex app-server --listen ws://127.0.0.1:4500 \
  --ws-auth capability-token --ws-token-file "$demo/token"
```

If the server runs on your client machine, set `CODEX_SERVER_TOKEN_FILE`
to the printed path in another terminal and skip the SSH and `scp` commands.

For a remote host, keep this tunnel open on your client machine. Replace
`my-host` with your SSH host.

```bash
ssh -o ExitOnForwardFailure=yes -N -L 127.0.0.1:4500:127.0.0.1:4500 my-host
```

Check that the tunnel started before sending credentials. In another terminal
on the client, replace `my-host` and `/path/to/token` with the SSH host and
the path the server printed.

```bash
umask 077
export CODEX_SERVER_TOKEN_FILE="$(mktemp)"
scp my-host:/path/to/token "$CODEX_SERVER_TOKEN_FILE"
```

From `sdk/python` in the terminal where you set `CODEX_SERVER_TOKEN_FILE`,
run either script.

```bash
uv run python examples/remote_app_server/sync.py
uv run python examples/remote_app_server/async.py
```

Each script prints `Threads on first page: 0` or `Threads on first page: 1`.
Both request at most one thread.

The example gives the WebSocket three seconds to close normally. If a blocked
send prevents the closing handshake, it shuts down the socket to release the
sender and reader. The independently managed server keeps running.

Keep plaintext WebSockets on loopback. When finished, stop the server and
any SSH tunnel. Remove the token file and any copy on the client.
