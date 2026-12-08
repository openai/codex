"""Print CODEX_COMPAT_RELEASES JSON for the existing Bazel compatibility tests.

For local runs, export CODEX_COMPAT_RELEASES="$(python3 <path-to-this-script>)"
before invoking Bazel. CI resolves it once before building the test targets.
"""

import json
import re
import sys
from datetime import datetime, timedelta, timezone

from contract_releases import PACKAGE, github_read, list_releases, select_stables

STABLE_LOOKBACK_DAYS = 60

PACKAGE_DIGESTS_QUERY = """
query($latest: String!, $historical: String!, $package: String!) {
  repository(owner: "openai", name: "codex") {
    latest: release(tagName: $latest) { ...PackageAssets }
    historical: release(tagName: $historical) { ...PackageAssets }
  }
}
fragment PackageAssets on Release {
  releaseAssets(first: 1, name: $package) { nodes { name digest } }
}
"""


def main() -> None:
    target_date = datetime.now(timezone.utc) - timedelta(days=STABLE_LOOKBACK_DAYS)
    tags = select_stables(list_releases(exclude_prereleases=True), target_date)
    metadata = json.loads(
        github_read(
            [
                "gh",
                "api",
                "graphql",
                "-f",
                f"query={PACKAGE_DIGESTS_QUERY}",
                "-f",
                f"latest={tags[0]}",
                "-f",
                f"historical={tags[-1]}",
                "-f",
                f"package={PACKAGE}",
            ]
        )
    )["data"]["repository"]
    releases = {}
    for role, tag in (("latest", tags[0]), ("historical", tags[-1])):
        assets = metadata[role]["releaseAssets"]["nodes"]
        digest = next(
            (asset["digest"] for asset in assets if asset["name"] == PACKAGE), None
        )
        if not digest or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise ValueError(f"Missing SHA-256 digest for {tag}/{PACKAGE}")
        releases[role] = {"version": tag.removeprefix("rust-v"), "sha256": digest[7:]}
    print(
        f"Compatibility releases: latest={tags[0]}, "
        f"closest to {target_date.isoformat()}={tags[-1]}",
        file=sys.stderr,
    )
    print(json.dumps(releases))


if __name__ == "__main__":
    main()
