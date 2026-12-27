from __future__ import annotations

import random
import time
from threading import Event
from typing import Callable, TypeVar

from .errors import is_retryable_error

T = TypeVar("T")
_DEFAULT_JITTER_RATIO = 0.2


def retry_on_overload(
    op: Callable[[], T],
    *,
    max_attempts: int = 3,
    initial_delay_s: float = 0.25,
    max_delay_s: float = 2.0,
    jitter_ratio: float = _DEFAULT_JITTER_RATIO,
) -> T:
    """Retry helper for transient server-overload errors."""

    return _retry_on_overload(
        op,
        max_attempts=max_attempts,
        initial_delay_s=initial_delay_s,
        max_delay_s=max_delay_s,
        jitter_ratio=jitter_ratio,
    )


def _retry_on_overload(
    op: Callable[[], T],
    *,
    max_attempts: int,
    initial_delay_s: float,
    max_delay_s: float,
    jitter_ratio: float = _DEFAULT_JITTER_RATIO,
    cancelled: Event | None = None,
    before_retry: Callable[[], None] | None = None,
) -> T:
    if max_attempts < 1:
        raise ValueError("max_attempts must be >= 1")

    delay = min(initial_delay_s, max_delay_s)
    attempt = 0
    while True:
        attempt += 1
        try:
            return op()
        except Exception as exc:
            if attempt >= max_attempts:
                raise
            if not is_retryable_error(exc):
                raise

            jitter = abs(delay * jitter_ratio)
            sleep_for = random.uniform(delay - jitter, min(delay + jitter, max_delay_s))
            if cancelled is not None:
                if cancelled.wait(max(0, sleep_for)):
                    raise
            elif sleep_for > 0:
                time.sleep(sleep_for)
            delay = min(max_delay_s, delay * 2)
        if before_retry is not None:
            before_retry()
