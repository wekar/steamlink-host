#!/usr/bin/env bash
# Download the FFmpeg 9.1 shared build the in-process encoder is built against
# into third_party/ffmpeg-linux (headers + libraries).
#   FFMPEG_FLAVOR=lgpl bash tools/fetch-ffmpeg.sh   # without x264 (LGPL only)
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# A fixed build, checked against its SHA-256. To update: pick a month-end
# "autobuild-..." release (those are kept for years) and change all the values,
# here and in fetch-ffmpeg.ps1.
FLAVOR="${FFMPEG_FLAVOR:-gpl}"
TAG="autobuild-2026-11-30-12-45"
case "$FLAVOR" in
    gpl) SHA256="85073619134aceab23f39b27e60fc7fed27a59e15b40ad12555b172bf4b595a5" ;;
    lgpl) SHA256="aa4a7da5ba80ffa819dd4eed785a40a5b3e28b513d72e48670208ec8f2afbbfc" ;;
    *) echo "FFMPEG_FLAVOR must be gpl or lgpl" >&2; exit 1 ;;
esac
NAME="ffmpeg-n9.1-7-gb19b76de55-linux64-${FLAVOR}-shared-9.1"
URL="https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/${TAG}/${NAME}.tar.xz"
DEST="$ROOT/third_party/ffmpeg-linux"

if [[ -f "$DEST/include/libavcodec/avcodec.h" && -f "$DEST/lib/libavcodec.so.63" ]]; then
    echo "FFmpeg already in $DEST"
    exit 0
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
echo "Downloading $URL"
curl -fL --retry 3 -o "$tmp/ffmpeg.tar.xz" "$URL"
echo "$SHA256  $tmp/ffmpeg.tar.xz" | sha256sum -c - || { echo "The download is not the expected file" >&2; exit 1; }
tar -xJf "$tmp/ffmpeg.tar.xz" -C "$tmp"
rm -rf "$DEST"
mkdir -p "$(dirname "$DEST")"
mv "$tmp/$NAME" "$DEST"
echo "$TAG/$NAME.tar.xz (SHA-256 $SHA256)" > "$DEST/BUILD.txt"
echo "FFmpeg installed in $DEST"
