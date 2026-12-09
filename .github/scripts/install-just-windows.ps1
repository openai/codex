$ErrorActionPreference = 'Stop'
$version = '1.51.0'
switch ($env:RUNNER_ARCH) {
  'X64' {
    $arch = 'x86_64'
    $sha256 = '09d1138b6845e73f04bff5e26be3f57663bddca25e36fe6241d28a5aa310b64e'
  }
  'ARM64' {
    $arch = 'aarch64'
    $sha256 = '12bf56b5b3463e20a1dbb61e3d14748efaefb49231223ef465fbec4d442e2d20'
  }
  default { throw "Unsupported just runner architecture: $env:RUNNER_ARCH" }
}
$asset = "just-$version-$arch-pc-windows-msvc.zip"
$archive = Join-Path $env:RUNNER_TEMP $asset
$destination = Join-Path $env:RUNNER_TEMP 'install-just'
$url = "https://github.com/casey/just/releases/download/$version/$asset"
curl.exe --fail --location --silent --show-error --retry 5 --retry-all-errors --output $archive $url
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
  throw "SHA-256 mismatch for $asset"
}
Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force
& (Join-Path $destination 'just.exe') --version
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Add-Content -LiteralPath $env:GITHUB_PATH -Value $destination
