import sys
from pathlib import Path

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

import asyncio

from openai_codex import AsyncCodex
from openai_codex.types import (
    AgentMessageDeltaNotification,
    ItemCompletedNotification,
    TurnCompletedNotification,
)


async def main() -> None:
    async with AsyncCodex(config=runtime_config()) as codex:
        thread = await codex.thread_start()
        steer_turn = await thread.turn("Count from 1 to 40 with commas, then one summary sentence.")

        # Wait for the server to mark the turn active before steering or interrupting.
        steer_result = None
        steer_event_count = 0
        steer_completed_status = None
        steer_preview = ""
        async for event in steer_turn.stream():
            steer_event_count += 1
            if event.method == "turn/started":
                steer_result = await steer_turn.steer("Keep it brief and stop after 10 numbers.")
            elif isinstance(event.payload, ItemCompletedNotification):
                root = event.payload.item.root
                if root.type == "agentMessage":
                    steer_preview = root.text
            elif isinstance(event.payload, TurnCompletedNotification):
                steer_completed_status = event.payload.turn.status.value

        if steer_result is None or steer_completed_status is None:
            raise RuntimeError("expected turn/started and turn/completed")

        interrupt_turn = await thread.turn(
            "Count from 1 to 200 with commas, then one summary sentence."
        )

        interrupt_result = None
        interrupt_event_count = 0
        interrupt_completed_status = None
        interrupt_deltas = []
        async for event in interrupt_turn.stream():
            interrupt_event_count += 1
            if event.method == "turn/started":
                interrupt_result = await interrupt_turn.interrupt()
            elif isinstance(event.payload, AgentMessageDeltaNotification):
                interrupt_deltas.append(event.payload.delta)
            elif isinstance(event.payload, TurnCompletedNotification):
                interrupt_completed_status = event.payload.turn.status.value

        if interrupt_result is None or interrupt_completed_status is None:
            raise RuntimeError("expected turn/started and turn/completed")
        interrupt_preview = "".join(interrupt_deltas).strip()

        print("steer.result:", steer_result.model_dump(mode="json", by_alias=True))
        print("steer.final.status:", steer_completed_status)
        print("steer.events.count:", steer_event_count)
        print("steer.assistant.preview:", steer_preview)
        print("interrupt.result:", interrupt_result.model_dump(mode="json", by_alias=True))
        print("interrupt.final.status:", interrupt_completed_status)
        print("interrupt.events.count:", interrupt_event_count)
        print("interrupt.assistant.preview:", interrupt_preview)


if __name__ == "__main__":
    asyncio.run(main())
