"""Stage the pinned rusty_v8 crate for prebuilt V8 or Cargo metadata."""

import argparse
import hashlib
import io
import json
import os
import re
import subprocess
import tarfile
import tomllib
from pathlib import Path

from rusty_v8_module_bazel import SHA256_RE, string_field


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--metadata-only",
        action="store_true",
        help="Write a separate Cargo config for metadata commands that do not build V8.",
    )
    metadata_only = parser.parse_args().metadata_only
    root = Path(os.environ["GITHUB_WORKSPACE"]).resolve()
    # The public export moves public/.github to the checkout root.
    if Path(__file__).resolve().parents[2] not in (root, root / "public"):
        raise SystemExit("expected a CI checkout")

    lock = tomllib.loads((root / "codex-rs/Cargo.lock").read_text())
    (crate,) = [p for p in lock["package"] if p["name"] == "v8"]
    config_path = root / ".cargo/config.toml"
    if metadata_only:
        # Keep the projection unchanged. The caller passes this file to Cargo
        # explicitly, even when no source replacement is necessary.
        config_path = Path(os.environ["RUNNER_TEMP"]) / "v8-metadata.toml"
        config_path.touch(exist_ok=False)
    if crate["source"] == "registry+https://github.com/rust-lang/crates.io-index":
        print("Using v8 from crates.io without a Cargo source replacement")
        return

    if not metadata_only:
        for name in ("RUSTY_V8_ARCHIVE", "RUSTY_V8_SRC_BINDING_PATH"):
            if not Path(os.environ[name]).is_file():
                raise SystemExit(f"missing prebuilt V8 input: {name}")
    if os.environ.get("V8_FROM_SOURCE"):
        raise SystemExit("source builds need the full rusty_v8 checkout")

    pin = re.fullmatch(
        r"git\+(https://github\.com/[\w-]+/rusty_v8\.git)\?rev=([a-f0-9]{40})#\2",
        crate["source"],
    )
    if pin is None:
        raise SystemExit("expected a pinned rusty_v8 Git revision in Cargo.lock")
    repo, rev = pin.groups()
    url = f"{repo.removesuffix('.git')}/archive/{rev}.tar.gz"
    module = (root / "MODULE.bazel").read_text()
    archives = re.findall(r"(?ms)^http_archive\(\n.*?^\)", module)
    name = "v8_crate_" + crate["version"].replace(".", "_")
    (archive,) = [block for block in archives if string_field(block, "name") == name]
    checksum = string_field(archive, "sha256")
    if f'"{url}"' not in archive or not SHA256_RE.fullmatch(checksum or ""):
        raise SystemExit(f"expected a checksum for {url} in MODULE.bazel")

    data = subprocess.check_output(["curl", "-fsSL", "--retry", "3", url])
    if hashlib.sha256(data).hexdigest() != checksum:
        raise SystemExit(f"rusty_v8 source checksum mismatch for {url}")
    # sccache hashes CARGO_MANIFEST_DIR, so keep the path stable across jobs.
    vendor = Path(os.environ["RUNNER_TEMP"]) / "rusty-v8-source"
    vendor.mkdir(mode=0o700)
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as source:
        source.extractall(vendor, filter="data")
    package = vendor / f"rusty_v8-{rev}"
    files = {
        path.relative_to(package).as_posix(): hashlib.sha256(
            path.read_bytes()
        ).hexdigest()
        for path in package.rglob("*")
        if path.is_file()
    }
    (package / ".cargo-checksum.json").write_text(
        json.dumps({"package": None, "files": files})
    )

    # Scope the override to this CI checkout, including nested Cargo invocations
    # from cargo-chef and nextest. Leave the lockfile and user config untouched.
    with config_path.open("a", encoding="utf-8") as config:
        config.write(
            f'\n[source.rusty-v8-git]\ngit = "{repo}"\nrev = "{rev}"\n'
            'replace-with = "rusty-v8-prebuilt"\n\n'
            f"[source.rusty-v8-prebuilt]\ndirectory = {json.dumps(str(vendor))}\n"
        )
    print(f"Using verified rusty_v8 source at {rev} without Git submodules")


if __name__ == "__main__":
    main()
