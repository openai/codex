#!/usr/bin/env bash
set -euo pipefail

target="${TARGET}"
packaged_dir="dist/${target}"
case "$target" in
  aarch64-apple-darwin) expected_arch="arm64" ;;
  x86_64-apple-darwin) expected_arch="x86_64" ;;
  *)
    echo "Unexpected macOS target: $target"
    exit 1
    ;;
esac

verify_signed_binary() {
  local path="$1"
  local binary="$2"
  local actual_entitlements expected_entitlements normalized_actual normalized_expected

  chmod 0755 "$path"
  lipo "$path" -verify_arch "$expected_arch"
  codesign --verify --strict --verbose=2 "$path"

  expected_entitlements="${GITHUB_WORKSPACE}/.github/scripts/macos-signing/${binary}.entitlements.plist"
  if [[ ! -f "$expected_entitlements" ]]; then
    echo "Expected entitlements file $expected_entitlements not found"
    exit 1
  fi
  actual_entitlements="$(mktemp)"
  normalized_actual="$(mktemp)"
  normalized_expected="$(mktemp)"
  codesign -d --entitlements :- "$path" >"$actual_entitlements"
  # An omitted entitlement blob is valid only when the expected plist is empty.
  python3 - "$expected_entitlements" "$actual_entitlements" <<'PY'
import plistlib
import sys
from pathlib import Path
expected, actual = map(Path, sys.argv[1:])
if not actual.stat().st_size and plistlib.loads(expected.read_bytes()) == {}:
    actual.write_bytes(expected.read_bytes())
PY
  plutil -convert xml1 -o "$normalized_actual" "$actual_entitlements"
  plutil -convert xml1 -o "$normalized_expected" "$expected_entitlements"
  diff -u "$normalized_expected" "$normalized_actual"
  rm -f "$actual_entitlements" "$normalized_actual" "$normalized_expected"
}

for binary in ${BINARIES}; do
  binary_path="${RUNNER_TEMP}/signed-binaries/${binary}"
  verify_signed_binary "$binary_path" "$binary"

  # The app-server package contains both helpers, but their standalone archives
  # are omitted above to avoid duplicate release asset names.
  if [[ "${BUNDLE}" == "app-server" && ( "$binary" == "codex-code-mode-host" || "$binary" == "codex-exec-server" ) ]]; then
    continue
  fi

  direct_archive_dir="${RUNNER_TEMP}/direct-archive-${binary}-${target}"
  rm -rf "$direct_archive_dir"
  mkdir -p "$direct_archive_dir"
  tar -xzf "${packaged_dir}/${binary}-${target}.tar.gz" -C "$direct_archive_dir"
  verify_signed_binary "${direct_archive_dir}/${binary}-${target}" "$binary"

  direct_zstd_path="${RUNNER_TEMP}/${binary}-${target}-from-zstd"
  zstd -d --stdout "${packaged_dir}/${binary}-${target}.zst" >"$direct_zstd_path"
  verify_signed_binary "$direct_zstd_path" "$binary"
done

case "${BUNDLE}" in
  primary)
    package_stem="codex-package"
    package_entrypoint="codex"
    ;;
  app-server)
    package_stem="codex-app-server-package"
    package_entrypoint="codex-app-server"
    ;;
  *)
    echo "Unexpected macOS bundle: ${BUNDLE}"
    exit 1
    ;;
esac

package_dir="${RUNNER_TEMP}/${package_stem}-${target}"
rm -rf "$package_dir"
mkdir -p "$package_dir"
tar -xzf "${packaged_dir}/${package_stem}-${target}.tar.gz" -C "$package_dir"
verify_signed_binary "${package_dir}/bin/${package_entrypoint}" "$package_entrypoint"
verify_signed_binary "${package_dir}/bin/codex-code-mode-host" "codex-code-mode-host"
verify_signed_binary "${package_dir}/bin/codex-exec-server" "codex-exec-server"

for resource in \
  "${package_dir}/codex-path/rg"
do
  chmod 0755 "$resource"
  lipo "$resource" -verify_arch "$expected_arch"
  codesign --verify --strict --verbose=2 "$resource"
  entitlements="$(mktemp)"
  codesign -d --entitlements :- "$resource" >"$entitlements"
  if [[ -s "$entitlements" ]]; then
    echo "Bundled helper $resource must not have code-signing entitlements." >&2
    plutil -p "$entitlements" >&2
    exit 1
  fi
  rm -f "$entitlements"
done

if [[ "${BUNDLE}" == "primary" ]]; then
  voice="${package_dir}/codex-resources/voice"
  [[ -f "${voice}/lib/libgstreamer-1.0.0.dylib" ]]
  export VOICE_BUILD_COMMIT="$(git rev-parse HEAD)"
  PYTHONPATH="${GITHUB_WORKSPACE}/third_party/voice" python3 - "$voice" "$target" "$package_dir" <<'PY'
import json
import sys
from pathlib import Path
from package_runtime import runtime_files
from runtime import digest

voice, target, package = map(Path, sys.argv[1:])
runtime_files(voice.resolve(strict=True), str(target), public_release=True)
manifest = json.loads((voice / "manifest.json").read_text())
assert manifest["buildCommit"] == __import__("os").environ["VOICE_BUILD_COMMIT"]
for relative, expected in manifest["sha256"].items():
    assert digest(package / relative) == expected, relative
PY
  helper="${voice}/bin/codex-voice-host"
  [[ "$("$helper" --build-commit)" == "$VOICE_BUILD_COMMIT" ]]
  while IFS= read -r -d '' library; do
    lipo "$library" -verify_arch "$expected_arch"
    codesign --verify --strict --verbose=2 "$library"
  done < <(find "$voice" -name '*.dylib' -type f -print0)
  verify_signed_binary "$helper" "codex-voice-host"
fi

if [[ "${VERIFY_DMG}" != "true" ]]; then
  exit 0
fi

dmg_path="${RUNNER_TEMP}/signed-dmg/codex-${target}.dmg"
mount_dir="${RUNNER_TEMP}/codex-dmg-mount-${target}"
if [[ ! -f "$dmg_path" ]]; then
  echo "Signed DMG $dmg_path not found"
  exit 1
fi

hdiutil verify "$dmg_path"
codesign --verify --strict --verbose=2 "$dmg_path"
xcrun stapler validate "$dmg_path"

rm -rf "$mount_dir"
mkdir -p "$mount_dir"
hdiutil attach "$dmg_path" -nobrowse -readonly -mountpoint "$mount_dir"
cleanup_mount() {
  hdiutil detach "$mount_dir" >/dev/null
}
trap cleanup_mount EXIT

for binary in ${BINARIES}; do
  verify_signed_binary "${mount_dir}/${binary}" "$binary"
done

if [[ "${BUNDLE}" == "primary" ]]; then
  [[ "$(readlink "${mount_dir}/codex")" == "bin/codex" ]]
  cmp "${mount_dir}/codex-package.json" "${package_dir}/codex-package.json"
  cmp "${mount_dir}/codex-resources/voice/manifest.json" \
    "${package_dir}/codex-resources/voice/manifest.json"
  cmp "${mount_dir}/codex-resources/voice/bin/codex-voice-host" \
    "${package_dir}/codex-resources/voice/bin/codex-voice-host"
fi

cleanup_mount
trap - EXIT
cp "$dmg_path" "dist/${target}/codex-${target}.dmg"
