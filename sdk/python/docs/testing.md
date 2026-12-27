# Handle errors and test your app

A rejected request, a failed turn, and a reply your app can't parse need
different responses. Check what happened before sending another prompt.

| What you observe                             | What to do                                                                                    |
| -------------------------------------------- | --------------------------------------------------------------------------------------------- |
| `InvalidParamsError` or `TypeError`          | Check the arguments and [installed version](faq.md#which-version-am-i-using).                 |
| `ServerBusyError`                            | Retry only an operation you can safely repeat. Limit the number of attempts.                  |
| `TransportClosedError`                       | Open a new client. [Check saved history](threads.md) before repeating work that may have run. |
| `run()` raises `TurnFailedError`             | [Inspect the turn error](api-reference.md#retry--errors) before repeating the request.        |
| `run()` raises `RuntimeError`                | Check for a missing completion event. Version 0.180.0 also uses this error for failed turns.  |
| A stream ends with `failed` or `interrupted` | Inspect [the completion event](turns.md#know-when-the-work-stops) before using partial text.  |
| A completed result has no text               | Check [the turn items](faq.md#why-is-final_response-none).                                    |
| A reply doesn't match a schema               | Handle [validation errors](structured-output.md) before using the data.                       |

## Retry a read safely

[Install the SDK and sign in](getting-started.md). Save the following
as `list_models.py` and run `python list_models.py`. It prints the model
names available to the client.

```python
from openai_codex import Codex, ServerBusyError, retry_on_overload

with Codex() as codex:
    try:
        page = retry_on_overload(codex.models, max_attempts=3)
    except ServerBusyError:
        raise SystemExit("Model list unavailable. Try again later.")
    for model in page.data:
        print(model.model)
```

Pass the method itself so the helper can call it again. Three attempts
include the first call. Listing models is safe to repeat. Retrying a
whole turn can repeat commands, edits, or other side effects.

The helper sleeps between attempts and expects a synchronous function.
For async code, check `is_retryable_error(exc)` and use
`await asyncio.sleep(...)` between attempts. The
[async example](../examples/10_error_handling_and_retry/async.py)
implements that loop.

## Test a reply without a model call

Install the SDK and save [`review.py`](structured-output.md#request-json-and-check-the-reply).
You don't need credentials for this test. Save `test_review.py` next
to it. The tests call the same parser your app uses, with fixed inputs.

```python
import unittest

from pydantic import ValidationError

from review import parse_review


class ReviewTests(unittest.TestCase):
    def test_valid_review(self):
        review = parse_review('{"summary":"OK","issues":[]}')
        self.assertEqual(review.issues, [])

    def test_missing_reply(self):
        with self.assertRaisesRegex(ValueError, "no review"):
            parse_review(None)

    def test_invalid_reply(self):
        for text in (
            "bad JSON",
            '{"summary":"OK","issues":1}',
            '{"summary":"OK"}',
            '{"summary":"OK","issues":[],"extra":true}',
        ):
            with self.subTest(text=text), self.assertRaises(ValidationError):
                parse_review(text)
```

Run the tests from that directory.

```bash
python -m unittest discover -v -p test_review.py
```

Expect three passing tests. They check how your app handles reply data. Run
`python review.py` separately to exercise sign-in, the runtime, and
the model's response.
