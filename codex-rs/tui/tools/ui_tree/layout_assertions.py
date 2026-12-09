"""Pin the checks that actually ran, including repeated checks on one path."""

from collections import Counter, defaultdict
import json

from layout_expectations import encode, unique


def executed(results):
    counts = Counter()
    for case, result in results.items():
        if len(result["assertions"]) != result["checks"]:
            raise ValueError(f"{case}: assertion count does not match the trace")
        counts.update((case, path, rule) for path, rule in result["assertions"])
    return counts


def serialize(profile, counts):
    # Many nodes execute exactly the same rules. Keep rule names readable
    # and group those nodes, with one line per case. Repetitions matter.
    by_path = defaultdict(list)
    for case, path, rule in counts.elements():
        by_path[case, path].append(rule)
    groups = defaultdict(lambda: defaultdict(list))
    for (case, path), rules in sorted(by_path.items()):
        groups[tuple(sorted(rules))][case].append(path)
    sections = []
    for rules, cases in sorted(groups.items()):
        rows = ",\n".join(
            f"        {encode(case)}: {encode(paths)}" for case, paths in cases.items()
        )
        sections.append(
            '    {\n      "rules": '
            + encode(rules)
            + ',\n      "cases": {\n'
            + rows
            + "\n      }\n    }"
        )
    return (
        '{\n  "profile": '
        + encode(profile)
        + ',\n  "groups": [\n'
        + ",\n".join(sections)
        + "\n  ]\n}\n"
    )


def read(path, profile):
    record = json.loads(path.read_bytes(), object_pairs_hook=unique)
    if record["profile"] != profile:
        raise ValueError(f"{path}: expected assertion profile {profile}")
    expected = Counter()
    for group in record["groups"]:
        for case, paths in group["cases"].items():
            expected.update(
                (case, path, rule) for path in paths for rule in group["rules"]
            )
    return expected


def changes(path, profile, results, proposals=None):
    current = executed(results)
    if proposals is not None:
        target = proposals / path.name
        if target.resolve() == path.resolve():
            raise ValueError(
                "Write proposed assertion changes outside the baseline directory"
            )
        proposals.mkdir(parents=True, exist_ok=True)
        target.write_text(serialize(profile, current), encoding="utf-8")
    expected = read(path, profile)
    return dict(
        lost=sorted((expected - current).elements()),
        gained=sorted((current - expected).elements()),
    )


def review(base, candidate):
    """Summarize checked-in changes for reviewers even after verification passes."""
    from html import escape

    totals = dict(lost=0, gained=0)
    print("### UI Tree assertion coverage\n")
    relative = "fixture-layout/cell-assertions.json"
    previous = base / relative
    profile = "cell"
    before = read(previous, profile) if previous.exists() else Counter()
    after = read(candidate / relative, profile)
    lost, gained = before - after, after - before
    totals["lost"] += lost.total()
    totals["gained"] += gained.total()
    print(
        f"`{relative}` lost **{lost.total()}** checks and gained **{gained.total()}**.\n"
    )
    if lost:
        print(
            "<details><summary>Lost assertions by case, path and rule</summary>\n<pre>"
        )
        for (case, path, rule), count in sorted(lost.items()):
            copies = f" × {count}" if count > 1 else ""
            print(escape(f"{case}  {path}  {rule}{copies}"))
        print("</pre>\n</details>\n")
    return totals


if __name__ == "__main__":
    import argparse
    from pathlib import Path

    parser = argparse.ArgumentParser(
        description="Compare checked-in UI Tree assertion inventories for PR review"
    )
    parser.add_argument("base", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("manifest", type=Path)
    args = parser.parse_args()
    counts = review(args.base, args.candidate)
    if args.manifest.exists():
        manifest = json.loads(args.manifest.read_bytes())
        manifest["assertion_changes"] = counts
        # Keep the verified preview manifest intact if advisory reporting fails.
        temporary = args.manifest.with_suffix(".tmp")
        temporary.write_text(
            json.dumps(manifest, sort_keys=True) + "\n", encoding="utf-8"
        )
        temporary.replace(args.manifest)
