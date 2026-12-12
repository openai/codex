"""Build the sandboxed V8 archive and bindings that Cargo links together."""

import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
BAZEL = [sys.executable, str(ROOT / ".github/scripts/run_bazel.py")]
UNIX_PLATFORMS = {
    "aarch64-apple-darwin": "macos_arm64",
    "x86_64-apple-darwin": "macos_amd64",
    "aarch64-unknown-linux-gnu": "linux_arm64",
    "x86_64-unknown-linux-gnu": "linux_amd64",
    "aarch64-unknown-linux-musl": "linux_arm64_musl",
    "x86_64-unknown-linux-musl": "linux_amd64_musl",
}
WINDOWS_TARGETS = ("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc")


def build_outputs(target: str) -> set[Path]:
    bazel = BAZEL
    flags = ["-c", "opt"]
    if target in WINDOWS_TARGETS:
        # Cargo uses the stock MSVC CRT, including on native ARM64.
        labels = [
            "//third_party/v8:rusty_v8_native_windows_archive_for_target",
            "//third_party/v8:rusty_v8_native_windows_binding_for_target",
        ]
        flags.extend(
            [
                "--config=ci-windows-msvc",
                f"--platforms=@rules_rs//rs/platforms:{target}",
                "--spawn_strategy=local",
                "--jobs=16",
            ]
        )
        if bash := os.environ.get("CODEX_V8_GIT_BASH"):
            bazel = [
                bash,
                ".github/scripts/run-bazel-ci.sh",
                "--windows-msvc-host-platform",
                "--",
            ]
        else:
            if not os.environ.get("INCLUDE") or not os.environ.get("LIB"):
                raise RuntimeError(f"Use a Visual Studio developer shell for {target}.")
            flags.append("--host_platform=//:local_windows_msvc")
    elif target in UNIX_PLATFORMS:
        suffix = target.replace("-", "_")
        labels = [f"//third_party/v8:rusty_v8_sandbox_release_pair_{suffix}"]
        flags.append(f"--platforms=@llvm//platforms:{UNIX_PLATFORMS[target]}")
    else:
        raise RuntimeError(
            f"Unsupported Bazel V8 target {target}. Use V8_FROM_SOURCE=1 or supply a native pair."
        )

    # Rebuild even if the paths exist. Another configuration can reuse them.
    subprocess.run(
        [*bazel, "build", *flags, "--remote_download_toplevel", "--", *labels],
        cwd=ROOT,
        check=True,
        stdout=sys.stderr,
    )
    files = subprocess.check_output(
        [*bazel, "cquery", *flags, "--output=files", "--", f"set({' '.join(labels)})"],
        cwd=ROOT,
        text=True,
    )
    root = subprocess.check_output(
        [*BAZEL, "info", "execution_root"], cwd=ROOT, text=True
    )
    # The Windows CI wrapper also forwards Bazel diagnostics on stdout.
    return {
        Path(root.strip()) / line
        for line in files.splitlines()
        if line.startswith("bazel-out/")
    }


def cargo_env(target: str) -> dict[str, str]:
    for flag in ("V8_FROM_SOURCE", "RUSTY_V8_SKIP_DOWNLOAD"):
        if os.environ.get(flag) in {"true", "1", "yes"}:
            raise RuntimeError(f"Unset {flag} to link the Bazel V8 pair.")

    outputs = build_outputs(target)
    suffix = ".lib" if target in WINDOWS_TARGETS else ".a"
    pair = {path.suffix: path for path in outputs}
    if (
        len(outputs) != 2
        or pair.keys() != {suffix, ".rs"}
        or not all(path.is_file() and path.stat().st_size for path in outputs)
    ):
        raise RuntimeError(
            f"Expected one native archive and one generated binding for {target}, got {outputs}"
        )

    # rusty_v8 tracks this digest even when the archive path stays unchanged.
    digest = hashlib.sha256()
    with pair[suffix].open("rb") as archive:
        for chunk in iter(lambda: archive.read(1024 * 1024), b""):
            digest.update(chunk)
    return {
        "RUSTY_V8_ARCHIVE": str(pair[suffix]),
        "RUSTY_V8_SRC_BINDING_PATH": str(pair[".rs"]),
        "RUSTY_V8_ARCHIVE_SHA256": digest.hexdigest(),
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target")
    try:
        values = cargo_env(parser.parse_args().target)
    except (RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
    with Path(os.environ["GITHUB_ENV"]).open("a", encoding="utf-8") as env:
        for key, value in values.items():
            print(f"{key}={value}", file=env)
