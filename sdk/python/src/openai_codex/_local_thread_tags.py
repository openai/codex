"""Client-local labels for saved threads."""

from .generated.v2_all import Thread as ListedThread, ThreadListResponse


class ThreadTags:
    """In-memory tags owned by one client. No operation contacts the server."""

    def __init__(self) -> None:
        self._tags: dict[str, frozenset[str]] = {}

    def set(self, thread_id: str, *tags: str) -> None:
        """Replace the tags for a thread. Pass no tags to clear them."""
        if not isinstance(thread_id, str) or not thread_id.strip():
            raise ValueError("Expected a non-empty thread ID")
        if any(not isinstance(tag, str) or not tag.strip() for tag in tags):
            raise ValueError("Tags must be non-empty strings")
        if tags:
            self._tags[thread_id] = frozenset(tags)
        else:
            self._tags.pop(thread_id, None)

    def get(self, thread_id: str) -> frozenset[str]:
        """Return local tags without checking whether the thread still exists."""
        return self._tags.get(thread_id, frozenset())

    def find(self, tag: str, page: ThreadListResponse) -> list[ListedThread]:
        """Return exact, case-sensitive matches from one thread_list page, in order."""
        return [thread for thread in page.data if tag in self.get(thread.id)]
