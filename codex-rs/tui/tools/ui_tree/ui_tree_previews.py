#!/usr/bin/env python3
"""Rasterize UI Tree terminal captures and verify their visual digests."""

import argparse
import base64
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import sys
from zipfile import ZipFile

# The public checkout runs this script by path, including with PYTHONSAFEPATH.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from ui_tree_review import (
    color,
    write_report,
)


FONT_PATH = (
    Path(__file__).resolve().parent / "vendor" / "unifont" / "unifont-16.0.04.hex.gz"
)
FONT_SHA256 = "f9c8c7802453f47be02677176aeac2342ee96d354fad7a26cedcce48e68e1d9f"
UPPER_FONT_PATH = FONT_PATH.with_name("unifont_upper-16.0.04.hex.gz")
UPPER_FONT_SHA256 = "cb7ac49fb0e5d23fafad38c3b14cd084d07e120a8d14e5998988be8be0be37c0"
CASE_ID = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*--[a-z0-9]+(?:-[a-z0-9]+)*")


def load_font(path, sha256):
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != sha256:
        raise ValueError(f"GNU Unifont checksum mismatch: {path}")
    return {
        chr(int(key, 16)): bytes.fromhex(glyph)
        for key, glyph in (
            line.split(":")
            for line in gzip.decompress(data).decode("ascii").splitlines()
        )
    }


def terminal_image(case, font):
    from PIL import Image, ImageColor, ImageDraw

    width, height = case["width"], case["height"]
    cells = case["actual"]
    if width < 1 or height < 1 or len(cells) != width * height:
        raise ValueError(f"Invalid terminal capture for {case['id']}")
    image = Image.new("RGB", (width * 8 + 8, height * 16 + 8), "#181818")
    draw = ImageDraw.Draw(image)
    index = 0
    while index < len(cells):
        cell = cells[index]
        column, row = index % width, index // width
        span = min(max(cell["width"], 1), width - column)
        x, y = 4 + column * 8, 4 + row * 16
        fg = color(cell["fg"]) or "#eeeeee"
        bg = color(cell["bg"]) or "#181818"
        modifiers = cell["modifiers"]
        if "REVERSED" in modifiers:
            fg, bg = bg, fg
        if "DIM" in modifiers:
            fg = tuple(
                (left + right) // 2
                for left, right in zip(ImageColor.getrgb(fg), ImageColor.getrgb(bg))
            )
        draw.rectangle((x, y, x + span * 8 - 1, y + 15), fill=bg)
        # Represent a flag by its two country-code letters, one per cell.
        text = cell["text"]
        flag = span == 2 and len(text) == 2 and all("🇦" <= c <= "🇿" for c in text)
        for offset, character in enumerate(text):
            if flag:
                character = chr(ord("A") + ord(character) - ord("🇦"))
            # Joiners and variation selectors affect shaping but have no ink.
            code = ord(character)
            if (
                character in ("\u200c", "\u200d")
                or 0xFE00 <= code <= 0xFE0F
                or 0xE0100 <= code <= 0xE01EF
            ):
                continue
            if character.isspace() or "HIDDEN" in modifiers:
                continue
            bitmap = font.get(character, font["�"])
            stride = len(bitmap) // 16
            for dy in range(16):
                bits = int.from_bytes(bitmap[dy * stride : (dy + 1) * stride], "big")
                for dx in range(8 * stride):
                    slant = (15 - dy) // 6 if "ITALIC" in modifiers else 0
                    pixel = dx + slant + (offset * 8 if flag else 0)
                    if bits & (1 << (stride * 8 - dx - 1)) and pixel < span * 8:
                        draw.point((x + pixel, y + dy), fill=fg)
                        if "BOLD" in modifiers and pixel + 1 < span * 8:
                            draw.point((x + pixel + 1, y + dy), fill=fg)
        for modifier, offset in (("UNDERLINED", 14), ("CROSSED_OUT", 8)):
            if modifier in modifiers:
                draw.line((x, y + offset, x + span * 8 - 1, y + offset), fill=fg)
        index += span
    return image.resize((image.width * 2, image.height * 2), Image.Resampling.NEAREST)


def capture_files(captures, testlogs, single_output=None):
    if captures is not None:
        for path in sorted(captures.glob("*.json")):
            yield path.name, path.read_bytes()
        return

    directories = (
        [single_output]
        if single_output
        else sorted((testlogs / "codex-rs/tui").glob("tui-unit-tests/**/test.outputs"))
    )
    for outputs in directories:
        yield from capture_files(outputs / "ui-tree-review", None)
        archive = outputs / "outputs.zip"
        if archive.is_file():
            with ZipFile(archive) as files:
                for entry in files.infolist():
                    path = Path(entry.filename)
                    if path.parent.name == "ui-tree-review" and path.suffix == ".json":
                        yield path.name, files.read(entry)


def read_captures(files):
    # Compare against Rust discovery for this run, including failed variants.
    # Keep usable captures for the report even when the set is incomplete.
    expected = None
    cases = {}
    errors = []
    for name, data in files:
        try:
            value = json.loads(data)
        except ValueError as error:
            errors.append(f"Invalid {name}: {error}")
            continue
        if name == "expected.json":
            if expected is not None:
                errors.append("Duplicate expected.json")
            elif (
                not isinstance(value, list)
                or not value
                or not all(
                    isinstance(key, str) and CASE_ID.fullmatch(key) for key in value
                )
                or len(set(value)) != len(value)
            ):
                errors.append("Invalid expected.json (expected unique fixture IDs)")
            else:
                expected = set(value)
            continue
        key = value.get("id") if isinstance(value, dict) else None
        if not isinstance(key, str) or not CASE_ID.fullmatch(key):
            errors.append(f"Invalid fixture ID in {name}")
        elif key in cases:
            errors.append(f"Duplicate capture: {key}")
        else:
            cases[key] = value

    if expected is None:
        errors.append("Missing valid expected.json from fixture discovery")
    else:
        for key in sorted(expected - cases.keys()):
            errors.append(f"Missing capture: {key}")
        for key in sorted(cases.keys() - expected):
            errors.append(f"Unexpected capture: {key}")
    if not cases:
        errors.append("no terminal captures found")
    return list(cases.values()), errors


def cell_change(before, after, width, labels):
    """Describe the first changed terminal property, including invisible link targets."""
    for index, (old, new) in enumerate(zip(before, after)):
        if old == new:
            continue
        # The HTML tooltip includes Rust's debug string in "cell". It can
        # distinguish a default blank from an explicit space with identical
        # terminal semantics. Compare the decoded properties instead.
        for field in ("text", "href", "width", "fg", "bg", "modifiers"):
            if old.get(field) != new.get(field):
                a, b = (
                    json.dumps(cell.get(field), ensure_ascii=False)
                    for cell in (old, new)
                )
                return f"Cell ({index % width}, {index // width}) {field}. {labels[0]} {a}, {labels[1]} {b}"
    return None


def review_case(case, previous):
    # Both the local HTML and the trusted publisher consume these diagnostics.
    # A revision difference is reviewable even after accepting a new snapshot.
    problems = []
    record = {"problems": problems}
    if "actual" in case:
        width = case["width"]
        if case["difference"] is not None:
            problems.append(
                cell_change(
                    case["expected"], case["actual"], width, ("Expected", "actual")
                )
                or "Terminal cells differ from the fixture"
            )
        if case["digest"] != case["rendered_digest"]:
            problems.append(
                f"Stale preview digest. Expected {case['digest']}, rendered {case['rendered_digest']}"
            )
        if previous is not None:
            if previous["width"] != width or previous["height"] != case["height"]:
                record["change"] = (
                    f"Viewport changed from {previous['width']} × {previous['height']} to {width} × {case['height']}"
                )
            elif change := cell_change(
                previous["actual"], case["actual"], width, ("Base", "head")
            ):
                record["change"] = change
    if "failure" in case and case.get("difference") is None:
        # Keep full panic output in the HTML. Only send a concise reason to GitHub.
        reason = case["failure"].splitlines() or ["Fixture assertion failed"]
        problems.append(reason[0][:500] or "Fixture assertion failed")
    return record


def attach_parity(cases, records, errors):
    from fixture_layout import verify

    results, problems = verify(cases)
    for case in cases:
        case["parity"] = results[case["id"]]
    for key, issues in problems.items():
        if key not in records:
            # A deleted fixture has no preview row on which to flag stale evidence.
            errors.extend(f"{key}: {issue}" for issue in issues)
            continue
        for issue in issues:
            print(f"{key}: {issue}", file=sys.stderr)
        records[key]["problems"].extend(issues)


def main():
    from blake3 import blake3

    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--bazel-testlogs", type=Path)
    source.add_argument("--captures", type=Path)
    source.add_argument(
        "--bazel-outputs", type=Path, help="One unsharded test.outputs directory"
    )
    parser.add_argument(
        "--before", type=Path, help="Verified base cells for revision comparisons"
    )
    parser.add_argument(
        "--save-cells", type=Path, help="Save verified cells for the candidate report"
    )
    parser.add_argument("--web-references", type=Path)
    parser.add_argument("--parity", action="store_true")
    parser.add_argument("--react", type=Path, help="Verified React image manifest")
    parser.add_argument("--font", type=Path, default=FONT_PATH)
    parser.add_argument(
        "--verify", action="store_true", help="Check the captured fixture digests"
    )
    parser.add_argument("--html", type=Path)
    parser.add_argument("--status", default="terminal fixture output")
    parser.add_argument("--rendered-revision")
    parser.add_argument("--revision", required=True)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    manifest = args.output / "captures.json"
    incomplete = args.output / "incomplete.json"
    manifest.unlink(missing_ok=True)
    incomplete.unlink(missing_ok=True)
    if args.save_cells:
        args.save_cells.unlink(missing_ok=True)
    before = json.loads(args.before.read_bytes()) if args.before else {}
    cases, errors = read_captures(
        capture_files(args.captures, args.bazel_testlogs, args.bazel_outputs)
    )
    font = load_font(UPPER_FONT_PATH, UPPER_FONT_SHA256) | load_font(
        args.font, FONT_SHA256
    )
    digests = {}
    changed = []
    for case in cases:
        case_id = case["id"]
        if "actual" not in case:
            case.setdefault("failure", "Missing terminal cells")
            continue
        image = terminal_image(case, font)
        image.save(args.output / f"{case_id}.png")
        key = f"{case_id}/{case['width']}x{case['height']}/default"
        digests[case_id] = {
            "key": key,
            "digest": blake3(
                struct.pack(">II", *image.size) + image.tobytes()
            ).hexdigest(),
        }
        rendered = digests[case_id]["digest"]
        case["rendered_digest"] = rendered
        case["png"] = base64.b64encode(
            (args.output / f"{case_id}.png").read_bytes()
        ).decode("ascii")
        if args.verify and rendered != case["digest"]:
            changed.append(case_id)
            print(f"{case_id}: checked in {case['digest']}, rendered {rendered}")
    records = {}
    for case in cases:
        key = case["id"]
        if key not in digests:
            errors.append(f"Capture failed: {key}")
        record = review_case(case, before.get(key))
        if args.before and key not in before:
            record["change"] = "Added fixture variant"
        record.update(digests.get(key, {}))
        records[key] = record
        case["review"] = record
    if args.parity and not errors:
        try:
            attach_parity(cases, records, errors)
        except (KeyError, ValueError, OSError) as error:
            errors.append(f"React verification incomplete: {error}")
    commit = None
    if args.react:
        try:
            media = json.loads(args.react.read_bytes())
            if media["cases"].keys() != records.keys():
                raise ValueError("Expected one React preview per terminal capture")
            commit = media["react_commit"]
            for case in cases:
                key = case["id"]
                react = media["cases"][key]["react"]
                records[key]["react"] = react
                case["react_url"] = (
                    f"https://github.com/{os.environ['GITHUB_REPOSITORY']}/raw/{commit}/{react['blob']}.png"
                )
        except (KeyError, ValueError, OSError) as error:
            errors.append(f"React previews incomplete: {error}")
    for error in errors:
        print(error, file=sys.stderr)
    failed = bool(errors) or any(record["problems"] for record in records.values())
    review = {
        "revision": args.revision,
        "rendered_revision": args.rendered_revision,
        "cases": records,
        "errors": errors,
        "removed": sorted(before.keys() - records.keys()) if not errors else [],
        "stale_digests": changed,
        "digests_match": not changed if args.verify and not errors else None,
    }
    if commit:
        review["react_commit"] = commit
    if args.save_cells and args.verify and not failed:
        args.save_cells.write_text(
            json.dumps(
                {
                    case["id"]: {
                        key: case[key] for key in ("width", "height", "actual")
                    }
                    for case in cases
                }
            ),
            encoding="utf-8",
        )
    references = (
        json.loads(args.web_references.read_bytes()) if args.web_references else None
    )
    write_report(
        args.html or args.output / "index.html",
        cases,
        args.revision,
        args.status,
        references,
        errors=review["errors"],
        removed=review["removed"],
    )
    if changed:
        print(
            "UI Tree previews differ. Regenerate the fixture expectations with UI_TREE_REGENERATE=1 and review the PR previews."
        )
    # Incomplete evidence can explain a failure, but cannot serve as a verified
    # manifest for regeneration, a base comparison, or downstream parity tools.
    destination = incomplete if errors else manifest
    destination.write_text(json.dumps(review, sort_keys=True) + "\n", encoding="utf-8")
    return int(bool(errors) or (args.verify and failed))


if __name__ == "__main__":
    raise SystemExit(main())
