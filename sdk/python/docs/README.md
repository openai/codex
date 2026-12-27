# Codex Python SDK

Use `openai-codex` to give a Python app access to Codex. By default, the
SDK starts a local runtime that can read files, run commands, and edit a
workspace within the permissions you set.

[Get started](getting-started.md) with Python 3.10 or later. Install the
package, sign in, and ask two questions about a function. You'll save
the conversation and resume it from another script.

To try the [offline tests](testing.md#test-a-reply-without-a-model-call),
you only need the package and Python.

## Choose a guide

| I want to                                              | Start here                                                |
| ------------------------------------------------------ | --------------------------------------------------------- |
| Choose a model and limit file access                   | [Configure Codex](configuration.md)                       |
| Connect to an App Server I manage                      | [Remote example](../examples/README.md#remote-app-server) |
| Find a conversation or try two solutions independently | [Manage threads](threads.md)                              |
| Show progress, steer a turn, or stop it                | [Control a running turn](turns.md)                        |
| Send an image or an untrusted notification             | [Choose an input](inputs.md)                              |
| Convert a reply into data my app can use               | [Validate structured output](structured-output.md)        |
| Recover from errors and test without calling a model   | [Handle errors and test your app](testing.md)             |

## Choose a client

Use `Codex` for a script or worker that can wait for a reply. Use
`AsyncCodex` in an event loop. Both clients work with **threads**, which
store conversations. Each **turn** is the work Codex does in response
to input. A turn can include several model requests.

- Use [`thread.run()`](api-reference.md#thread--asyncthread) to get the result.
- Use [`thread.turn()`](turns.md) to receive events as Codex works.
- Use [`thread_resume()`](threads.md) to continue after the client closes.

## Find code and reference material

Browse the [examples by task](../examples/README.md) or
[run the notebook](../examples/README.md#run-the-notebook). The
[API reference](api-reference.md) describes the source checkout. If an
option is missing, [check your version](faq.md#which-version-am-i-using)
or [run the checkout](getting-started.md#developing-from-this-repository).

For sign-in problems, missing replies, and other errors, see the [FAQ](faq.md).
