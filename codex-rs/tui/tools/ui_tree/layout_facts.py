"""Canonical identities for layout evidence from either renderer."""

from dataclasses import dataclass


KINDS = ("slot", "box", "content", "clip", "line", "glyph", "decoration")


@dataclass(frozen=True)
class Fact:
    path: str
    kind: str
    value: object
    line: int | None = None
    ordinal: int = 0
    source: tuple | None = None

    def key(self):
        return (
            tuple(map(int, self.path.split("/"))),
            -1 if self.line is None else self.line,
            KINDS.index(self.kind),
            self.source or (self.ordinal,),
        )


def ordered(facts):
    result = sorted(facts, key=Fact.key)
    if len({fact.key() for fact in result}) != len(result):
        raise ValueError("Duplicate layout identity")
    return result


def row_children(node, path="0"):
    if not isinstance(node, dict):
        return
    row = node.get("type") == "row" or (
        node.get("type") == "box" and node.get("props", {}).get("direction") == "row"
    )
    for i, child in enumerate(node.get("children", [])):
        key = f"{path}/{i}"
        if row and isinstance(child, dict):
            yield key
        yield from row_children(child, key)
