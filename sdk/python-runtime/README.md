# Codex CLI Runtime for Python SDK

Install [the Python SDK](https://github.com/openai/codex/blob/main/sdk/python/docs/getting-started.md)
with `python -m pip install openai-codex`. The SDK installs the
`openai-codex-cli-bin` wheel for your platform. You don't need a
separate CLI installation.

If the client fails to start, [check the installed versions](https://github.com/openai/codex/blob/main/sdk/python/docs/faq.md#which-version-am-i-using)
and run `python -m pip check` in the same environment as your app.

## Release packaging

The [release workflow](https://github.com/openai/codex/blob/main/sdk/python/RELEASING.md)
stages platform binaries so the SDK can require an exact runtime version.

`openai-codex-cli-bin` is intentionally wheel-only. Do not build or publish an
sdist for this package.
