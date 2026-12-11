#!/usr/bin/env bash
set -euo pipefail

build=(python3 .github/scripts/run_bazel.py build --config=release
  --macos_minimum_os=14.0 //codex-rs/voice-host:codex-voice-host //third_party/voice:native_runtime)

log=$(mktemp "${TMPDIR:-/tmp}/macos-voice.XXXXXX")
trap 'rm -f "$log"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if "${build[@]}" 2>&1 | tee "$log"; then
  exit 0
else
  status=("${PIPESTATUS[@]}")
fi
[[ ${status[1]} == 0 ]] || exit "${status[1]}"
[[ ${status[0]} == 1 ]] || exit "${status[0]}"

# Bazel can wrap a failed repository download in a plain IOException.
# Require an analysis abort, not just a warning from a recovered download.
if ! LC_ALL=C awk -v reference=" and referenced by '(@@?[-a-zA-Z0-9._+~]+)?//[^'[:space:]]+'$" '
  {
    gsub(sprintf("%c", 27) "\\[[0-9;]*m", "")
    sub(/\r$/, "")
  }
  /^Error in download_and_extract: / || /^ERROR: .*no such package / {
    # Bazel appends a target label for explicit dependencies, not the fetch itself.
    if (/^ERROR:/) sub(reference, "")
    if (!/java\.io\.IOException: Error downloading \[https:\/\/github\.com\/[^ ]+\.tar\.gz\] to .+: (Unknown host: github\.com|java\.net\.SocketTimeoutException: Read timed out)$/) other = 1
    if (/^Error in download_and_extract: /) fetch = 1
    next
  }
  /^ERROR: Analysis of target .* failed; build aborted: Analysis failed$/ { aborted = 1; next }
  /^ERROR: .*\/repo\/http\.bzl:[0-9]+:[0-9]+: An error occurred during the fetch of repository / { next }
  /^ERROR: .*\/BUILD(\.bazel)?:[0-9]+:[0-9]+: Analysis failed$/ { next }
  /^ERROR: Build did NOT complete successfully$/ { next }
  /^(ERROR:|FATAL:|Error in |error(\[[^]]+\])?:)/ { other = 1 }
  END { exit !(fetch && aborted && !other) }
' "$log"; then
  exit 1
fi

delay=$((30 + RANDOM % 31))
echo "GitHub archive download failed during voice build analysis; retrying once in ${delay}s."
sleep "$delay"
"${build[@]}"
