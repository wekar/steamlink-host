# Download the FFmpeg 9.1 shared build the in-process encoder is built against
# into third_party\ffmpeg-windows (headers, import libraries and DLLs).
#   powershell -File tools\fetch-ffmpeg.ps1 [-Flavor lgpl]   # lgpl = without x264
# A fixed build, checked against its SHA-256. To update: pick a month-end
# "autobuild-..." release (those are kept for years) and change all the values,
# here and in fetch-ffmpeg.sh.
param([ValidateSet("gpl", "lgpl")][string]$Flavor = "gpl")
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$tag = "autobuild-2026-11-30-12-45"
$sha256 = @{
    gpl  = "65b78c3dd8e2885e1ac98f8ff39ae04fde4d88e9373fe30f24b87a4644ff3df4"
    lgpl = "6a8af335105d39a89a4314b03d913e5e2d37a54301ba3c88e9d4a02b04fdced7"
}[$Flavor]
$name = "ffmpeg-n9.1-7-gb19b76de55-win64-$Flavor-shared-9.1"
$url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/$tag/$name.zip"
$dest = Join-Path $root "third_party\ffmpeg-windows"
if (Test-Path (Join-Path $dest "bin\avcodec-63.dll")) { Write-Host "FFmpeg already in $dest"; exit 0 }
$tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
try {
    Write-Host "Downloading $url"
    $ProgressPreference = "SilentlyContinue"  # its progress bar makes the download many times slower
    Invoke-WebRequest $url -OutFile "$tmp\ffmpeg.zip" -UseBasicParsing
    $got = (Get-FileHash "$tmp\ffmpeg.zip" -Algorithm SHA256).Hash
    if ($got -ne $sha256) { throw "The download is not the expected file (SHA-256 $got, expected $sha256)" }
    Expand-Archive "$tmp\ffmpeg.zip" $tmp
    if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
    New-Item -ItemType Directory (Split-Path $dest) -Force | Out-Null
    Move-Item "$tmp\$name" $dest
    "$tag/$name.zip (SHA-256 $sha256)" | Set-Content -Encoding ascii (Join-Path $dest "BUILD.txt")
    Write-Host "FFmpeg installed in $dest"
} finally { Remove-Item -Recurse -Force $tmp }
