# Build a release zip for Windows: dist\steamlink-host-<version>-windows-x64.zip
#   powershell -File tools\package-windows.ps1 [-SkipBuild]
# Contents: steamlink-host.exe, the FFmpeg DLLs it loads at run time, the
# MinGW runtime DLLs the exe needs (GNU toolchain builds), README and licences.
# The FFmpeg flavour is whatever tools\fetch-ffmpeg.ps1 installed (gpl = with
# x264; use -Flavor lgpl there for a build without GPL code), or the one in
# the FFMPEG_DIR environment variable.
param([switch]$SkipBuild)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
$name = "steamlink-host-$version-windows-x64"
$ffmpeg = if ($env:FFMPEG_DIR) { $env:FFMPEG_DIR } else { Join-Path $root "third_party\ffmpeg-windows" }
if (-not (Test-Path "$ffmpeg\bin\avcodec-*.dll")) { & powershell -File tools\fetch-ffmpeg.ps1 }

if (-not $SkipBuild) {
    # Keep this PC's folder names (and user name) out of the exe.
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
    $oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
    $env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$cargoHome=cargo$([char]0x1f)--remap-path-prefix=$root=steamlink-host"
    try { cargo build --release } finally { $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
$exe = Join-Path $target "release\steamlink-host.exe"

# A fresh folder each time (named after the version and time).
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$out = Join-Path $root "dist\$name-$stamp"
New-Item -ItemType Directory $out -Force | Out-Null
Copy-Item $exe $out
Copy-Item "$ffmpeg\bin\*.dll" $out
Copy-Item "$ffmpeg\LICENSE.txt" (Join-Path $out "FFMPEG-LICENSE.txt")
Copy-Item README.md, LICENSE-MIT, LICENSE-APACHE $out

# Where the sources of everything in the package are (GPL: the FFmpeg build includes x264/x265).
$ffver = & "$ffmpeg\bin\ffmpeg.exe" -hide_banner -version 2>&1 | Select-Object -First 1
$ffcfg = & "$ffmpeg\bin\ffmpeg.exe" -hide_banner -version 2>&1 | Select-String "^configuration:" | ForEach-Object { $_.Line }
$build = if (Test-Path "$ffmpeg\BUILD.txt") { (Get-Content "$ffmpeg\BUILD.txt" -Raw).Trim() } else { "ffmpeg-n9.1-latest-win64-gpl-shared-9.1.zip" }
$commit = if ("$ffver" -match "-g([0-9a-f]{7,})") { $Matches[1] } else { "" }
@"
steamlink-host $version - sources of this package
==================================================

steamlink-host (licence: MIT OR Apache-2.0, see LICENSE-MIT and LICENSE-APACHE)
  source: https://github.com/wekar/steamlink-host  (tag v$version)

FFmpeg shared libraries (the *.dll files; licence: GPL version 3, see FFMPEG-LICENSE.txt)
  This FFmpeg build includes GPL code (libx264, libx265 and others), so this
  package as a whole is distributed under the terms of the GPL version 3.
  steamlink-host's own source code stays MIT OR Apache-2.0.
  $ffver
  FFmpeg source:  https://github.com/FFmpeg/FFmpeg/tree/$commit
  Build scripts (they fetch and build every bundled library at pinned versions):
                  https://github.com/FFmpeg-Builds/FFmpeg-Builds
  Build file:     $build
  $ffcfg

Written offer: for three years after this release, the complete corresponding
source of the FFmpeg build in this package is available on request through
https://github.com/wekar/steamlink-host/issues

Steam and Steam Link are trademarks of Valve Corporation. This project is not
affiliated with or endorsed by Valve.
"@ | Set-Content -Encoding utf8 (Join-Path $out "SOURCES.txt")

# MinGW runtime DLLs the exe imports (libwinpthread, libgcc_s), if any.
$objdump = Get-Command objdump -ErrorAction SilentlyContinue
if ($objdump) {
    $dlls = & objdump -p $exe | Select-String "DLL Name: (lib\S+\.dll)" | ForEach-Object { $_.Matches[0].Groups[1].Value }
    foreach ($d in $dlls) {
        $src = Get-Command $d -ErrorAction SilentlyContinue
        if ($src) { Copy-Item $src.Source $out; Write-Host "runtime: $d" }
        else { Write-Warning "$d is needed but was not found on PATH" }
    }
} else {
    Write-Warning "objdump not found: MinGW runtime DLLs were not checked"
}

$new = "$out.zip"
Compress-Archive -Path "$out\*" -DestinationPath $new

# Only the newest package stays: remove the older Windows packages, except one
# that a running steamlink-host was started from.
$running = @(Get-Process steamlink-host -ErrorAction SilentlyContinue | ForEach-Object { $_.Path } | Where-Object { $_ } | Split-Path -Parent)
Get-ChildItem (Join-Path $root "dist") | Where-Object {
    $_.Name -match '^steamlink-host-[0-9.]+-windows-x64(-\d{8}-\d{6})?(\.zip)?$' -and $_.FullName -ne $out -and $_.FullName -ne $new
} | ForEach-Object {
    if ($running -contains $_.FullName) { Write-Warning "still running, kept: $($_.FullName)" }
    else { Write-Host "old package removed: $($_.Name)"; Remove-Item -LiteralPath $_.FullName -Recurse -Force }
}
$zip = Join-Path $root "dist\$name.zip"
Move-Item -LiteralPath $new $zip
Write-Host "Package: $zip"
