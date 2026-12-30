# Download the FFmpeg 9.1 shared build the in-process encoder is built against
# into third_party\ffmpeg-windows (headers, import libraries and DLLs).
#   powershell -File tools\fetch-ffmpeg.ps1 [-Flavor lgpl]   # lgpl = without x264
param([string]$Flavor = "gpl")
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$name = "ffmpeg-n9.1-latest-win64-$Flavor-shared-9.1"
$url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/$name.zip"
$dest = Join-Path $root "third_party\ffmpeg-windows"
if (Test-Path (Join-Path $dest "bin\avcodec-63.dll")) { Write-Host "FFmpeg already in $dest"; exit 0 }
$tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
try {
    Write-Host "Downloading $url"
    Invoke-WebRequest $url -OutFile "$tmp\ffmpeg.zip"
    Expand-Archive "$tmp\ffmpeg.zip" $tmp
    if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
    New-Item -ItemType Directory (Split-Path $dest) -Force | Out-Null
    Move-Item "$tmp\$name" $dest
    Write-Host "FFmpeg installed in $dest"
} finally { Remove-Item -Recurse -Force $tmp }
