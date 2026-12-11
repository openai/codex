"""Deliberately corrupt live cells while keeping their snapshots consistent."""

from copy import deepcopy
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from compare_layout import compare
import fixture_layout
import layout_assertions
from layout_profile import grid, profile
from ui_tree_previews import attach_parity
from ui_tree_review import fixture_row


def sample(rows):
    width = max(map(len, rows))
    cells = []
    glyphs = []
    for y, row in enumerate(rows):
        for x, ch in enumerate(row.ljust(width)):
            marks = {"link": "/notes", "bold": True} if ch == "N" else {}
            glyphs.append([ch, 8 * x, 20 * y + 2, 8, "visible", marks])
            cells.append(
                dict(
                    text=ch,
                    width=1,
                    modifiers="BOLD" if marks else "NONE",
                    href=marks.get("link"),
                )
            )
    case = dict(
        id="example--default",
        input="sample",
        slots={},
        width=width,
        height=len(rows),
        actual=cells,
    )
    return {"0": {"glyphs": glyphs}}, case


class FixtureLayoutTest(unittest.TestCase):
    def test_unpainted_allocation_is_independent_of_snapshot_cells(self):
        nodes, case = sample(["X   X"])
        nodes["0"]["content"] = [16, 0, 40, 20]
        nodes["0/1"] = dict(box=[24, 0, 24, 20], glyphs=[])
        case["slots"] = {"0/1": [1, 3]}
        case["expected"] = deepcopy(case["actual"])
        self.assertFalse(compare(nodes, case)["differences"])
        for slot, rule in [([0, 3], "slot-start"), ([1, 2], "slot-width")]:
            case["slots"]["0/1"] = slot
            result = compare(nodes, case)
            self.assertEqual([d[:2] for d in result["differences"]], [["0/1", rule]])
        case["slots"].clear()
        self.assertNotIn(["0/1", "slot-width"], compare(nodes, case)["assertions"])
        del case["slots"]
        with self.assertRaises(KeyError):
            compare(nodes, case)

    def test_reaccepting_terminal_cells_cannot_mask_regressions(self):
        nodes, original = sample(["A N.", "  ok", "    "])
        self.assertFalse(compare(nodes, original)["differences"])
        for rule, index, change in [
            ("bold", 2, dict(modifiers="NONE")),
            ("italic", 0, dict(modifiers="ITALIC")),
            ("underline", 3, dict(modifiers="UNDERLINED")),
            ("link", 2, dict(href=None)),
            ("link", 2, dict(href="/wrong")),
            ("link", 3, dict(href="/notes")),
            ("whitespace", 1, dict(href="/notes")),
            ("visible-text", 0, dict(text="Z")),
        ]:
            with self.subTest(rule=rule, index=index):
                case = deepcopy(original)
                case["actual"][index].update(change)
                case["expected"] = deepcopy(case["actual"])
                differences = compare(nodes, case)["differences"]
                self.assertIn(rule, [d[1] for d in differences])

    def test_continuation_start_vertical_shift_and_authored_blanks(self):
        nodes, _ = sample(["A bc", "  de", "    "])
        for rows, rule in [
            (["A bc", "de  ", "    "], "line-starts"),
            (["A bc", "    ", "  de"], "line-membership"),
            (["A bc", "  de", "   Z"], "visible-text"),
            (["Ab c", "  de", "    "], "whitespace"),
        ]:
            with self.subTest(rows=rows):
                _, case = sample(rows)
                self.assertIn(rule, [d[1] for d in compare(nodes, case)["differences"]])

    def test_missing_and_stale_inputs_are_rejected(self):
        nodes, case = sample(["A"])
        reference = dict(cell=nodes, sample=dict(input="sample", terminal=[1, 1]))
        key = case["id"]
        for refs in [
            {},
            {key: reference, "orphan": reference},
            {key: dict(reference, sample={})},
        ]:
            with self.assertRaises(ValueError):
                fixture_layout.evaluate([case], refs)

    def test_stale_capture_profile_or_grid_is_rejected(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "web-parity.json"
            for field in [*profile(), *grid()]:
                record = dict(profile=deepcopy(profile()), grid=grid(), cases={})
                record["profile" if field in profile() else "grid"][field] = "stale"
                path.write_text(json.dumps(record))
                with self.assertRaisesRegex(ValueError, "profile"):
                    fixture_layout.pinned(path)

    def test_coverage_is_tracked_per_case_path_and_rule(self):
        nodes, case = sample(["A"])
        results = {case["id"]: compare(nodes, case)}
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "assertions.json"
            path.write_text(
                layout_assertions.serialize("cell", layout_assertions.executed(results))
            )
            results[case["id"]]["assertions"][0][0] = "0/1"
            delta = layout_assertions.changes(path, "cell", results)
            self.assertEqual(delta["lost"], [(case["id"], "0", "visible-text")])
            self.assertEqual(delta["gained"], [(case["id"], "0/1", "visible-text")])

    def test_html_prefers_the_verified_capture(self):
        nodes, case = sample(["A"])
        case.update(
            actual=[],
            expected=[],
            png="",
            difference=None,
            review=dict(problems=[]),
            react_url="https://example.org/verified.png",
            parity=compare(nodes, case),
        )
        html = fixture_row(case, {"cases": {}})
        self.assertIn('src="https://example.org/verified.png"', html)
        self.assertIn("React checks", html)
        self.assertNotIn("No pinned", html)

    def test_deleted_case_cannot_hide_a_stale_inventory_entry(self):
        errors = []
        with patch.object(
            fixture_layout,
            "verify",
            return_value=({"live": {}}, {"deleted": ["lost assertion at 0: link"]}),
        ):
            attach_parity([{"id": "live"}], {"live": {"problems": []}}, errors)
        self.assertEqual(errors, ["deleted: lost assertion at 0: link"])


if __name__ == "__main__":
    unittest.main()
