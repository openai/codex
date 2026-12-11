"""Compare painted text and independently observed row allocations with React."""

from dataclasses import dataclass
from itertools import groupby
from math import ceil, floor

from layout_facts import Fact, ordered, row_children
from layout_profile import CELL_WIDTH, LINE_HEIGHT


@dataclass(frozen=True)
class Glyph:
    text: str
    row: int
    column: int
    marks: dict


def terminal_glyphs(case):
    width = case["width"]
    cells = case["actual"]
    if len(cells) != width * case["height"]:
        raise ValueError(f"{case['id']}: incomplete cell buffer")
    index = 0
    while index < len(cells):
        row, column = divmod(index, width)
        cell = cells[index]
        span = max(1, cell["width"])
        if column + span > width:
            raise ValueError(f"{case['id']}: glyph crosses row boundary")
        modifiers = cell["modifiers"].split(" | ")
        marks = dict(
            bold="BOLD" in modifiers,
            italic="ITALIC" in modifiers,
            underline="UNDERLINED" in modifiers,
            link=cell["href"],
        )
        yield Glyph(cell["text"], row, column, marks)
        index += span


def browser_glyphs(nodes, limits):
    for path, node in nodes.items():
        if "limit" in node:
            limits.append([path, "structure", node["limit"]])
        uncertain = set()
        for text, x, y, width, visibility, *styles in node["glyphs"]:
            if visibility in ("unpainted", "hidden"):
                continue
            if visibility in ("partial", "clamp-edge"):
                uncertain.add(visibility)
                continue
            if visibility != "visible":
                raise ValueError(f"{path}: invalid visibility {visibility}")
            marks = styles[0] if styles else {}
            if marks.get("icon"):
                # The web link affordance occupies space but has no terminal glyph.
                uncertain.add("link icon")
                continue
            if (
                abs(x / CELL_WIDTH - round(x / CELL_WIDTH)) > 0.1
                or abs(width - CELL_WIDTH) > 0.5
            ):
                uncertain.add("fractional or non-cell glyph")
            yield Glyph(text, int(y // LINE_HEIGHT), round(x / CELL_WIDTH), marks)
        for reason in sorted(uncertain):
            limits.append([path, "exact-grid", reason])


def spans(ink, prop):
    # Offsets count visible non-space graphemes, so a soft break doesn't
    # split a link. Keep the actual text in each diagnostic.
    result = []
    for value, group in groupby(
        enumerate(ink), key=lambda item: item[1].marks.get(prop)
    ):
        run = list(group)
        if value:
            result.append([run[0][0], "".join(g.text for _, g in run), value])
    return result


def lines(ink):
    return [
        [row, "".join(g.text for g in glyphs)]
        for row, glyphs in groupby(ink, key=lambda g: g.row)
    ]


def gaps(glyphs):
    # Only compare separators bounded by ink on the same line on both sides.
    # Trailing buffer padding cannot establish an authored space.
    previous = None
    pending = []
    for glyph in glyphs:
        if glyph.text.isspace():
            pending.append(glyph)
            continue
        if previous is not None:
            yield pending if previous.row == glyph.row else None
        pending = []
        previous = glyph


def compare_slots(nodes, case, assertions, differences, limits):
    # Measure relative to the parent's content edge. Adjacent boxes may have
    # identical labels, so pairing by text or by paint order is insufficient.
    slots = case["slots"]
    for path in sorted(set(row_children(case.get("input"))) - slots.keys()):
        limits.append([path, "row-slot", "no unique terminal slot"])
    for fact in ordered(Fact(path, "slot", value) for path, value in slots.items()):
        path = fact.path
        start, width = fact.value
        parent = path.rsplit("/", 1)[0]
        if path not in nodes or parent not in nodes:
            limits.append([path, "row-slot", "missing browser box"])
            continue
        x, _, pixels, _ = nodes[path]["box"]
        origin = nodes[parent]["content"][0]
        for rule, expected, actual in (
            ("slot-start", (x - origin) / CELL_WIDTH, start),
            ("slot-width", pixels / CELL_WIDTH, width),
        ):
            assertions.append([path, rule])
            if not floor(expected) <= actual <= ceil(expected):
                differences.append([path, rule, expected, actual])


def compare(nodes, case):
    differences, assertions, limits = [], [], []
    if "0" not in nodes:
        raise ValueError(f"{case['id']}: missing browser root")
    if len(nodes) > 1:
        limits.append(
            ["0", "ownership", "painted cells do not identify their layout node"]
        )
    compare_slots(nodes, case, assertions, differences, limits)
    web = sorted(browser_glyphs(nodes, limits), key=lambda g: (g.row, g.column))
    terminal = list(terminal_glyphs(case))
    a, b = ([g for g in side if not g.text.isspace()] for side in (web, terminal))

    def check(rule, expected, actual):
        assertions.append(["0", rule])
        if expected != actual:
            differences.append(["0", rule, expected, actual])

    check("visible-text", "".join(g.text for g in a), "".join(g.text for g in b))
    for prop in ("bold", "italic", "underline", "link"):
        check(prop, spans(a, prop), spans(b, prop))

    # A wrap mismatch remains observable even when a platform-specific
    # affordance makes it a known difference for this viewport.
    check("line-membership", lines(a), lines(b))

    # Preserve continuation alignment even with fractional first columns.
    def starts(ink):
        return [next(group).column for _, group in groupby(ink, key=lambda g: g.row)]

    check("line-starts", starts(a), starts(b))
    if not any(rule == "exact-grid" for _, rule, _ in limits):
        check("ink-columns", [g.column for g in a], [g.column for g in b])
    if [g.text for g in a] == [g.text for g in b]:
        spaces = ([], [])
        for i, pair in enumerate(zip(gaps(web), gaps(terminal), strict=True)):
            if None in pair:
                continue
            if not pair[0] and a[i + 1].column > a[i].column + 1:
                # Anonymous space between boxes is measured as geometry.
                continue
            for side, gap in zip(spaces, pair, strict=True):
                if gap:
                    side.append(
                        [
                            i,
                            len(gap),
                            [
                                spans(gap, p)
                                for p in ("bold", "italic", "underline", "link")
                            ],
                        ]
                    )
        check("whitespace", *spaces)
    else:
        limits.append(
            [
                "0",
                "whitespace",
                "different visible graphemes prevent pairing separators",
            ]
        )
    return dict(
        assertions=assertions,
        checks=len(assertions),
        differences=differences,
        unsupported=limits,
    )
