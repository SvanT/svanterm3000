# Download the official libghostty-vt Windows build into native/vendor/,
# verified against a pinned SHA-256. build.rs links against it and copies the
# DLL next to the executable.
#
# Pinned: libghostty-vt 1.0.2, x86_64-windows-gnu, ReleaseFast. The checksum
# matches https://release.files.ghostty.org/libghostty-vt/1.0.2/SHA256SUMS
# (which is minisign-signed with the Ghostty release key
# RWQlAjJC23149WL2sEpT/l0QKy7hMIFhYdQOFy0Z7z7PbneUgvlsnYcV).
$ErrorActionPreference = "Stop"
$version = "1.0.2"
$name = "ghostty-vt-$version-x86_64-windows-gnu"
$sha256 = "f16ec4c167631e7feb24b9793d1f4b8e9b922e959c900dee984b111bb94a8fa8"
$url = "https://release.files.ghostty.org/libghostty-vt/$version/$name.zip"

$vendor = Join-Path $PSScriptRoot "..\vendor"
$target = Join-Path $vendor $name
if (Test-Path (Join-Path $target "bin\ghostty-vt.dll")) {
  Write-Host "libghostty-vt $version already in $target"
  exit 0
}

New-Item -ItemType Directory -Force $vendor | Out-Null
$zip = Join-Path $vendor "$name.zip"
Write-Host "Downloading $url"
Invoke-WebRequest -Uri $url -OutFile $zip
$actual = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
if ($actual -ne $sha256) {
  Remove-Item $zip
  throw "Checksum mismatch for $name.zip: expected $sha256, got $actual"
}
Expand-Archive -Path $zip -DestinationPath $vendor -Force
Remove-Item $zip
Write-Host "libghostty-vt $version ready in $target"
