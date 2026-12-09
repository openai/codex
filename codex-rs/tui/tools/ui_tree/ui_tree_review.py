#!/usr/bin/env python3
"""Render the Rust UI Tree acceptance cases in an HTML report."""

import argparse
from html import escape
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[4]
PALETTE = {
    "black": "#202020",
    "red": "#cd3131",
    "green": "#0dbc79",
    "yellow": "#e5e510",
    "blue": "#2472c8",
    "magenta": "#bc3fbc",
    "cyan": "#11a8cd",
    "gray": "#cccccc",
    "darkgray": "#666666",
    "lightred": "#f14c4c",
    "lightgreen": "#23d18b",
    "lightyellow": "#f5f543",
    "lightblue": "#3b8eea",
    "lightmagenta": "#d670d6",
    "lightcyan": "#29b8db",
    "white": "#ffffff",
}


def color(value):
    if re.fullmatch(r"#[0-9a-fA-F]{6}", value):
        return value
    if value.isascii() and value.isdigit() and len(value) <= 3:
        index = int(value)
        if index < 16:
            return tuple(PALETTE.values())[index]
        if index < 232:
            offsets = (0, 95, 135, 175, 215, 255)
            red, rest = divmod(index - 16, 36)
            green, blue = divmod(rest, 6)
            return f"#{offsets[red]:02x}{offsets[green]:02x}{offsets[blue]:02x}"
        if index < 256:
            return "#" + f"{8 + (index - 232) * 10:02x}" * 3
    return PALETTE.get(value.lower().replace(" ", ""))


def terminal(cells, width, difference=None):
    tiles = []
    index = 0
    while index < len(cells):
        cell = cells[index]
        span = min(max(cell["width"], 1), width - index % width)
        styles = [f"grid-column: span {span}"]
        for key, css in [("fg", "color"), ("bg", "background-color")]:
            if value := color(cell[key]):
                styles.append(f"{css}:{value}")
        if "BOLD" in cell["modifiers"]:
            styles.append("font-weight:bold")
        if "ITALIC" in cell["modifiers"]:
            styles.append("font-style:italic")
        decorations = [
            css
            for modifier, css in (
                ("UNDERLINED", "underline"),
                ("CROSSED_OUT", "line-through"),
            )
            if modifier in cell["modifiers"]
        ]
        if decorations:
            styles.append("text-decoration:" + " ".join(decorations))
        if difference is not None and index <= difference < index + span:
            styles.append("outline:2px solid #ffb020;outline-offset:-2px")
        tiles.append(
            f'<span style="{";".join(styles)}" title="{escape(cell["cell"])}">'
            f"{escape(cell['text'])}</span>"
        )
        index += span
    return (
        f'<div class="terminal" style="grid-template-columns:repeat({width},1ch)">'
        f"{''.join(tiles)}</div>"
    )


def web_reference(fixture_id, references):
    cases = references["cases"]
    reference_id = fixture_id
    if reference_id not in cases:
        reference_id = f"{fixture_id.split('--', 1)[0]}--default"
    case = cases.get(reference_id)
    if case is None:
        return "<p>No pinned web reference for this case.</p>"
    name = escape(case["name"])
    filename = escape(case["image"])
    suite = escape(case.get("suite", "test_cases"))
    base = escape(references["base_url"])
    image = f"{base.replace('/blob/', '/raw/')}/output/v2/{suite}/{filename}"
    variant_note = (
        "<p>Same React capture as the default terminal variant.</p>"
        if reference_id != fixture_id
        else ""
    )
    return (
        f'<div class="web-capture"><img src="{image}" alt="React {name}" loading="lazy"></div>'
        f"<p>{escape(case['reviewer_note'])}</p>"
        f"{variant_note}"
        f'<p><a href="{base}/json/v2/{suite}/{name}.json">Compiled source</a> · '
        f'<a href="{base}/output/v2/{suite}/{filename}">Pinned capture</a></p>'
    )


def changed(case):
    return bool(case["review"]["problems"] or case["review"].get("change"))


def fixture_row(fixture, references):
    fixture_id = escape(fixture["id"])
    failure = escape(fixture.get("failure", ""))
    if "actual" not in fixture:
        name = escape(fixture["id"])
        return f'<section id="{name}"><h2>{name}</h2><p>Capture failed</p><pre>{failure}</pre></section>'
    failure_html = (
        f"<details><summary>Full assertion</summary><pre>{failure}</pre></details>"
        if failure
        else ""
    )
    index = fixture["difference"]
    width = fixture["width"]
    record = fixture["review"]
    details = [*record["problems"]]
    if change := record.get("change"):
        details.append(change)
    diagnosis = "".join(f"<pre>{escape(detail)}</pre>" for detail in details)
    reference = ""
    if url := fixture.get("react_url"):
        reference = f'<div><h3>Pinned React reference</h3><img loading="lazy" alt="React {fixture_id}" src="{escape(url)}"></div>'
    elif references:
        reference = f"<div><h3>Pinned React reference</h3>{web_reference(fixture['id'], references)}</div>"
    if parity := fixture.get("parity"):
        details = escape(json.dumps(parity, ensure_ascii=False, indent=2))
        summary = f"{parity['checks']} React checks, {len(parity['differences'])} differences, {len(parity['unsupported'])} limits"
        diagnosis += (
            f"<details><summary>{summary}</summary><pre>{details}</pre></details>"
        )
    return f"""
<section id="{fixture_id}">
<h2>{fixture_id} · {width} × {fixture["height"]}</h2>
<div class="columns">
<div><h3>Source</h3><pre>{escape(json.dumps(fixture["input"], indent=2, ensure_ascii=False))}</pre></div>
<div><h3>Actual TUI</h3><img alt="Rasterized preview" src="data:image/png;base64,{fixture["png"]}">{terminal(fixture["actual"], width, index)}{diagnosis}{failure_html}
<details><summary>Expected TUI</summary>{terminal(fixture["expected"], width, index)}</details></div>
{reference}
</div>
</section>"""


def write_report(
    output, fixtures, revision, test_status, references=None, *, errors=(), removed=()
):
    fixtures.sort(
        key=lambda case: (
            not changed(case),
            case["id"].split("--", 1)[0],
            not case["id"].endswith("--default"),
            case["id"],
        )
    )
    problems = ""
    if errors:
        items = "".join(f"<li>{escape(error)}</li>" for error in errors)
        problems = f"<h2>Incomplete terminal captures</h2><ul>{items}</ul>"
    rows = "\n".join(fixture_row(case, references) for case in fixtures)
    first_variant = {}
    for case in fixtures:
        fixture_id = case["id"]
        stem = fixture_id.split("--", 1)[0]
        first_variant.setdefault(stem, fixture_id)
    fixture_links = "\n".join(
        f'<li><a href="#{escape(fixture_id)}">{escape(stem)}</a></li>'
        for stem, fixture_id in sorted(first_variant.items())
    )
    columns = 3 if references or any("react_url" in case for case in fixtures) else 2
    mismatches = sum(map(changed, fixtures))
    deletions = (
        "<p>Removed variants: " + escape(", ".join(removed)) + "</p>" if removed else ""
    )
    jump = (
        f'<a href="#{escape(fixtures[0]["id"])}">First change</a>' if mismatches else ""
    )
    output.write_text(
        f"""<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>UI Tree rendering review</title>
<style>
body {{font: 16px system-ui, sans-serif; max-width: 1240px; margin: auto; padding: 24px; color: #222;}}
section {{border-top: 1px solid #ddd; margin-top: 24px;}}
.columns {{display: grid; grid-template-columns: repeat({columns},minmax(0,1fr)); gap: 16px;}}
pre {{white-space: pre-wrap; overflow-wrap: anywhere; background: #f3f3f3; padding: 12px;}}
.web-capture {{max-height: 400px; overflow: auto;}}
img {{max-width: 100%; height: auto;}}
.terminal {{display: grid; width: max-content; max-width: 100%; box-sizing: border-box; overflow: auto;
white-space: pre; background: #181818; color: #eee; font: 17px/1.3 monospace; padding: 12px;}}
details {{margin-top: 12px;}}
@media (max-width: 700px) {{.columns {{grid-template-columns: 1fr;}}}}
</style>
<h1>UI Tree rendering review</h1>
{problems}
{deletions}
<p>Checkout {escape(revision)} · {len(fixtures)} fixture captures · {mismatches + len(removed)} changed · {escape(test_status)} {jump}</p>
<details><summary>Jump to a fixture</summary><ul>{fixture_links}</ul></details>
{rows}
</html>
""",
        encoding="utf-8",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="HTML report destination")
    parser.add_argument(
        "--bazel-testlogs", type=Path, help="Read existing Bazel test outputs"
    )
    parser.add_argument("--web-references", type=Path)
    args = parser.parse_args()
    revision = subprocess.check_output(
        ["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, text=True
    ).strip()
    if subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True):
        revision += " (working tree changes)"
    # Invalidate an earlier report even if the build produces no captures.
    args.output.write_text(
        "<p>UI Tree review incomplete. See the command output.</p>", encoding="utf-8"
    )
    with tempfile.TemporaryDirectory(prefix="ui-tree-review-") as directory:
        root = Path(directory)
        command = [
            "uv",
            "run",
            "--no-project",
            "--with",
            "blake3==1.0.8",
            "--with",
            "Pillow==12.1.1",
            "python",
            str(Path(__file__).with_name("ui_tree_previews.py")),
            "--verify",
            "--revision",
            revision,
            "--html",
            str(args.output),
            str(root / "previews"),
        ]
        if args.web_references:
            command.extend(["--web-references", str(args.web_references)])
        status = 0
        if args.bazel_testlogs is not None:
            command.extend(["--bazel-testlogs", str(args.bazel_testlogs)])
        else:
            command.append("--parity")
            env = dict(os.environ, UI_TREE_REVIEW_OUTPUT=directory)
            env.pop("UI_TREE_REGENERATE", None)
            status = subprocess.run(
                [
                    "just",
                    "test",
                    "-p",
                    "codex-tui",
                    "--lib",
                    "ui_tree::visual_fixture_tests::render_fixtures",
                ],
                cwd=ROOT,
                env=env,
                check=False,
            ).returncode
            command.extend(
                [
                    "--captures",
                    directory,
                    "--status",
                    "acceptance tests failed" if status else "acceptance tests passed",
                ]
            )
        report = subprocess.run(command, check=False)
        print(args.output.resolve())
        return status or report.returncode


if __name__ == "__main__":
    raise SystemExit(main())
