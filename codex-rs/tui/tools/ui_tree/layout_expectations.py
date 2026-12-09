"""Exact, reviewed differences and coverage limits for the offline browser comparison."""

from collections import Counter, defaultdict
from hashlib import sha256
import json


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def fingerprint(value):
    return sha256(encode(value).encode()).hexdigest()


def events(results):
    for key, result in results.items():
        for kind in ("differences", "unsupported"):
            for observation in result[kind]:
                yield [key, kind, *observation]


def expand(group, profile, inputs):
    category = group["category"]
    if category not in (
        "coverage",
        "native-units",
        "terminal-policy",
        "renderer-bug",
        "untriaged",
    ):
        raise ValueError(f"Unknown category {category}")
    if not group["reason"].strip() or not group["observations"]:
        raise ValueError("Each group needs a review reason and observations")
    for row in group["observations"]:
        if category == "coverage":
            key, paths, rule, reason = row
            if not isinstance(paths, list) or not paths or not reason.strip():
                raise ValueError("Coverage needs affected paths and a specific reason")
            for path in paths:
                yield [key, "unsupported", path, rule, reason]
        else:
            if category == "untriaged":
                *row, marker = row
                if marker != inherited(profile, inputs[row[0]], row):
                    raise ValueError(
                        "Inherited observation changed. Give new findings a category and review reason."
                    )
            key, path, rule, chrome, terminal = row
            yield [key, "differences", path, rule, chrome, terminal]


def compact(rows):
    # Only paths with the same input, rule and limitation share a line.
    coverage = defaultdict(list)
    differences = []
    for key, kind, path, rule, *detail in rows:
        if kind == "unsupported":
            coverage[key, rule, detail[0]].append(path)
        else:
            differences.append([key, path, rule, *detail])
    return sorted(
        differences
        + [
            [key, sorted(paths), rule, reason]
            for (key, rule, reason), paths in coverage.items()
        ],
        key=encode,
    )


def inherited(profile, digest, row):
    # A migration marker belongs to one historical observation. It survives
    # removing or reclassifying neighbors but cannot cover a changed witness.
    return fingerprint([profile, digest, row])[:24]


def serialize(profile, inputs, groups):
    used = {row[0] for group in groups for row in group["observations"]}
    hashes = {key: inputs[key] for key in sorted(used)}
    lines = [f"    {encode(key)}: {encode(value)}" for key, value in hashes.items()]
    sections = []
    for group in groups:
        fields = [
            f'      "{key}": {encode(group[key])}' for key in ("category", "reason")
        ]
        observations = group["observations"]
        if group["category"] == "untriaged":
            observations = [
                [*row, inherited(profile, hashes[row[0]], row)] for row in observations
            ]
        rows = ",\n".join("        " + encode(row) for row in observations)
        fields.append('      "observations": [\n' + rows + "\n      ]")
        sections.append("    {\n" + ",\n".join(fields) + "\n    }")
    return (
        '{\n  "profile": '
        + encode(profile)
        + ',\n  "inputs": {\n'
        + ",\n".join(lines)
        + '\n  },\n  "groups": [\n'
        + ",\n".join(sections)
        + "\n  ]\n}\n"
    )


def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("Duplicate baseline field or input")
    return result


def compare(path, profile, samples, results):
    record = json.loads(path.read_bytes(), object_pairs_hook=unique)
    if record["profile"] != profile or results.keys() != samples.keys() or not results:
        raise ValueError(f"{path}: wrong profile or incomplete results")
    inputs = {key: fingerprint(sample) for key, sample in samples.items()}
    expected = Counter()
    used = set()
    keep = []
    actual = Counter(map(encode, events(results)))
    for group in record["groups"]:
        surviving = []
        for row in expand(group, profile, record["inputs"]):
            key = row[0]
            used.add(key)
            if key in inputs and record["inputs"].get(key) != inputs[key]:
                raise ValueError(
                    f"{path}: {key} changed input or viewport. Review its observations again. Current input SHA256 {inputs[key]}"
                )
            item = encode(row)
            expected[item] += 1
            if expected[item] > 1:
                raise ValueError(f"{path}: Duplicate observation {item}")
            if actual[item]:
                surviving.append(row)
        if surviving:
            keep.append(dict(group, observations=compact(surviving)))
    if used != record["inputs"].keys():
        raise ValueError(
            f"{path}: expected exactly the input hashes used by the groups"
        )
    added = list(map(json.loads, (actual - expected).elements()))
    removed = list(map(json.loads, (expected - actual).elements()))
    # A changed witness is both an
    # addition and a removal, so pruning alone can never approve it.
    delta = dict(
        added=added,
        removed=removed,
        new_inputs={row[0]: inputs[row[0]] for row in added},
        differences=compact(row for row in added if row[1] == "differences"),
        coverage=compact(row for row in added if row[1] == "unsupported"),
    )
    return delta, serialize(profile, inputs, keep) if removed else None
