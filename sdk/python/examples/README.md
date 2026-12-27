# Python SDK Examples

Each example folder contains runnable versions:

- `sync.py` (public sync surface: `Codex`)
- `async.py` (public async surface: `AsyncCodex`)

All examples intentionally use only public SDK exports from `openai_codex`
and `openai_codex.types`.

Examples use plain strings for text-only turns and typed input objects for
multimodal or structured input lists.

Use `ExternalMessage` for untrusted content from another agent, tool, or
application. It retains tool-level authority and does not grant user
authorization or approval; example 16 establishes the user's task first.

## Prerequisites

- Python `>=3.10`
- Install the SDK for the same Python interpreter you will use to run examples

Install the published SDK:

```bash
python -m pip install openai-codex
```

The SDK installs its pinned `openai-codex-cli-bin` runtime dependency.
The pinned runtime version comes from the SDK package dependency.

## Run From A Checkout

Contributors using these checked-in scripts should install development
dependencies from `sdk/python`:

```bash
uv sync --group dev
source .venv/bin/activate
```

The examples bootstrap local SDK imports from `sdk/python/src`. If the pinned
runtime is not already installed, the bootstrap installs the matching runtime
package for the active interpreter and cleans up temporary files afterward.

## Run examples

From `sdk/python`:

```bash
python examples/<example-folder>/sync.py
python examples/<example-folder>/async.py
```

The checked-in examples use the local SDK source tree automatically.

## Recommended first run

```bash
python examples/01_quickstart_constructor/sync.py
python examples/01_quickstart_constructor/async.py
```

## Index

- `01_quickstart_constructor/`
  - first run / sanity check
- `02_turn_run/`
  - inspect full turn output fields
- `03_turn_stream_events/`
  - stream a turn with a small curated event view
- `04_models_and_metadata/`
  - discover visible models for the connected runtime
- `05_existing_thread/`
  - resume a real existing thread (created in-script)
- `06_thread_lifecycle_and_controls/`
  - thread lifecycle + control calls
- `07_image_and_text/`
  - image data URL + text multimodal turn
- `08_local_image_and_text/`
  - local image + text multimodal turn using a generated temporary sample image
- `09_async_parity/`
  - parity-style sync flow (see async parity in other examples)
- `10_error_handling_and_retry/`
  - overload retry pattern + typed error handling structure
- `11_cli_mini_app/`
  - interactive chat loop
- `12_turn_params_kitchen_sink/`
  - structured output with a curated advanced `turn(...)` configuration
- `13_model_select_and_turn_params/`
  - list models, pick highest model + highest supported reasoning effort, run turns, print message and usage
- `14_turn_controls/`
  - separate `steer()` and `interrupt()` demos with concise summaries
- `15_login_and_account/`
  - browser-login handle lifecycle, cancellation, and account inspection
- `16_external_message/`
  - process an untrusted external notification within a user-authorized task
- `17_structured_output/`
  - validate a Pydantic result, remove a Markdown code fence on failure, and keep the original text

## Remote App Server

On a trusted host, create a private capability token and start the CLI on loopback.

```bash
umask 077
demo=$(mktemp -d)
python -c 'import secrets; print(secrets.token_urlsafe(32))' > "$demo/token"
echo "$demo/token"
codex app-server --listen ws://127.0.0.1:4500 \
  --ws-auth capability-token --ws-token-file "$demo/token"
```

Keep this tunnel open in another terminal. Replace `my-host` with the SSH host.

```bash
ssh -o ExitOnForwardFailure=yes -N -L 127.0.0.1:4500:127.0.0.1:4500 my-host
```

Check the tunnel started before sending credentials. From `sdk/python`, use the
token path printed above. For local tests skip SSH and set `CODEX_SERVER_TOKEN_FILE`
to the original path instead of copying the file.

```bash
python -m pip install 'websockets>=15,<17'
umask 077
export CODEX_SERVER_TOKEN_FILE="$(mktemp)"
scp my-host:/path/to/token "$CODEX_SERVER_TOKEN_FILE"
python examples/remote_app_server/sync.py
python examples/remote_app_server/async.py
```

The example gives the WebSocket three seconds to close normally. If a blocked
send prevents the closing handshake, it shuts down the socket to release the
sender and reader. The independently managed server keeps running.

Keep plaintext WebSockets on loopback. When finished, stop the server and
tunnel and remove both token files.
