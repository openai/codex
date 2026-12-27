import sys
from pathlib import Path

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

import asyncio

from openai_codex import (
    AsyncCodex,
    Sandbox,
)
from openai_codex.types import (
    JsonObject,
    ReasoningEffort,
    ReasoningSummary,
)

REASONING_RANK = {
    "none": 0,
    "minimal": 1,
    "low": 2,
    "medium": 3,
    "high": 4,
    "xhigh": 5,
    "max": 6,
    "ultra": 7,
}


def _pick_highest_model(models):
    visible = [m for m in models if not m.hidden]
    if not visible:
        raise RuntimeError("models response did not include visible models")

    known_names = {m.id for m in visible} | {m.model for m in visible}
    top_candidates = [m for m in visible if not (m.upgrade and m.upgrade in known_names)]
    if not top_candidates:
        raise RuntimeError("models response did not include top-level visible models")
    return max(top_candidates, key=lambda m: (m.model, m.id))


def _pick_highest_turn_effort(model) -> ReasoningEffort:
    if not model.supported_reasoning_efforts:
        raise RuntimeError(f"{model.model} did not advertise supported reasoning efforts")

    # Models can advertise new effort names that this example cannot rank.
    known = (
        option.reasoning_effort
        for option in model.supported_reasoning_efforts
        if option.reasoning_effort.value in REASONING_RANK
    )
    return max(
        known,
        key=lambda effort: REASONING_RANK[effort.value],
        default=model.default_reasoning_effort,
    )


OUTPUT_SCHEMA: JsonObject = {
    "type": "object",
    "properties": {
        "summary": {"type": "string"},
        "actions": {
            "type": "array",
            "items": {"type": "string"},
        },
    },
    "required": ["summary", "actions"],
    "additionalProperties": False,
}


async def main() -> None:
    async with AsyncCodex(config=runtime_config()) as codex:
        models = await codex.models(include_hidden=True)
        selected_model = _pick_highest_model(models.data)
        selected_effort = _pick_highest_turn_effort(selected_model)

        print("selected.model:", selected_model.model)
        print("selected.effort:", selected_effort.value)

        thread = await codex.thread_start(
            model=selected_model.model,
            config={"model_reasoning_effort": selected_effort.value},
        )

        first_turn = await thread.turn(
            "Give one short sentence about reliable production releases.",
            model=selected_model.model,
            effort=selected_effort,
        )
        first = await first_turn.run()

        print("agent.message:", first.final_response)
        print("items:", len(first.items))

        second_turn = await thread.turn(
            "Return JSON for a safe feature-flag rollout plan.",
            cwd=str(Path.cwd()),
            effort=selected_effort,
            model=selected_model.model,
            output_schema=OUTPUT_SCHEMA,
            sandbox=Sandbox.read_only,
            summary=ReasoningSummary.model_validate("concise"),
        )
        second = await second_turn.run()

        print("agent.message.params:", second.final_response)
        print("items.params:", len(second.items))


if __name__ == "__main__":
    asyncio.run(main())
