from connection import config

from openai_codex import Codex

with Codex(config) as codex:
    threads = codex.thread_list(limit=1)
    print("Threads on first page:", len(threads.data))
