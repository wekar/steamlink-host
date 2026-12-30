#!/usr/bin/env bash
# Download the FFmpeg 9.1 shared build the in-process encoder is built against
# into third_party/ffmpeg-linux (headers + libraries).
#   FFMPEG_FLAVOR=lgpl bash tools/fetch-ffmpeg.sh   # without x264 (LGPL only)
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FLAVOR="${FFMPEG_FLAVOR:-gpl}"
NAME="ffmpeg-n9.1-latest-linux64-${FLAVOR}-shared-9.1"
URL="https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/${NAME}.tar.xz"
DEST="$ROOT/third_party/ffmpeg-linux"

if [[ -f "$DEST/include/libavcodec/avcodec.h" && -f "$DEST/lib/libavcodec.so.63" ]]; then
    echo "FFmpeg already in $DEST"
    exit 0
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
echo "Downloading $URL"
curl -fL --retry 3 -o "$tmp/ffmpeg.tar.xz" "$URL"
tar -xJf "$tmp/ffmpeg.tar.xz" -C "$tmp"
rm -rf "$DEST"
mkdir -p "$(dirname "$DEST")"
mv "$tmp/$NAME" "$DEST"
echo "FFmpeg installed in $DEST"
