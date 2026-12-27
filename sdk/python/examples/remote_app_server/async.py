import asyncio

from connection import config

from openai_codex import AsyncCodex


async def main() -> None:
    async with AsyncCodex(config) as codex:
        threads = await codex.thread_list(limit=1)
        print("Threads on first page:", len(threads.data))


if __name__ == "__main__":
    asyncio.run(main())
