"""Offline verification of every Rust-discovered variant against pinned React paint."""

import argparse
import json
from pathlib import Path

from compare_layout import compare
import layout_assertions as assertions
import layout_expectations as expectations
from layout_profile import grid, profile


FIXTURES = Path(__file__).resolve().parents[2] / "tests/fixtures/ui_tree"
DIRECTORY = FIXTURES / "fixture-layout"


def pinned(path):
    record = json.loads(path.read_bytes(), object_pairs_hook=expectations.unique)
    if record["profile"] != profile() or record["grid"] != grid():
        raise ValueError("Stale React capture profile. Refresh web-parity.json.")
    return record["cases"]


def evaluate(cases, references):
    samples = {
        c["id"]: dict(input=c["input"], terminal=[c["width"], c["height"]])
        for c in cases
    }
    if not samples or samples.keys() != references.keys():
        missing = sorted(samples.keys() - references.keys())
        extra = sorted(references.keys() - samples.keys())
        raise ValueError(f"React reference mismatch. Missing {missing}, extra {extra}")
    results = {}
    for case in cases:
        key = case["id"]
        reference = references[key]
        if reference["sample"] != samples[key]:
            raise ValueError(
                f"{key}: refresh React after changing the input or viewport"
            )
        results[key] = compare(reference["cell"], case)
    return samples, results


def verify(cases, directory=DIRECTORY, proposals=None):
    samples, results = evaluate(cases, pinned(directory.parent / "web-parity.json"))
    changes = assertions.changes(
        directory / "cell-assertions.json", "cell", results, proposals
    )
    path = directory / "cell-exceptions.json"
    delta, pruned = expectations.compare(path, "cell", samples, results)
    if proposals is not None:
        (proposals / "observations.json").write_text(
            json.dumps(delta, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )
        if pruned and not delta["added"]:
            (proposals / path.name).write_text(pruned, encoding="utf-8")
    print(
        f"{sum(r['checks'] for r in results.values())} React checks across {len(results)} variants."
    )
    problems = {}

    def report(key, message):
        problems.setdefault(key, []).append(message)

    for change, rows in changes.items():
        for key, node, rule in rows:
            report(key, f"{change} assertion at {node}: {rule}")
    for change in ("added", "removed"):
        for key, kind, node, rule, *detail in delta[change]:
            reason = (
                detail[0]
                if kind == "unsupported"
                else f"React {detail[0]!r}, terminal {detail[1]!r}"
            )
            report(key, f"{change} {kind} at {node}: {rule}, {reason}")
    return results, problems


def main():
    from ui_tree_previews import capture_files, read_captures

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--captures", type=Path, required=True)
    parser.add_argument("--write-proposals", type=Path)
    args = parser.parse_args()
    if args.write_proposals:
        args.write_proposals.mkdir(parents=True, exist_ok=False)
    cases, errors = read_captures(capture_files(args.captures, None))
    if errors:
        raise SystemExit("\n".join(errors))
    _, problems = verify(cases, proposals=args.write_proposals)
    for key, messages in problems.items():
        for message in messages:
            print(f"{key}: {message}")
    if problems:
        raise SystemExit(
            "React parity changed. Review the observations and assertion inventory."
        )


if __name__ == "__main__":
    main()
