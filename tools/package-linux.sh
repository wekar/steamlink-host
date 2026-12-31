#!/usr/bin/env bash
# Build a release tarball for Linux: dist/steamlink-host-<version>-linux-x64.tar.gz
#   bash tools/package-linux.sh [--skip-build]
# Contents: the binary, the FFmpeg shared libraries next to it, install.sh
# (installs to ~/.local/opt/steamlink-host + a menu entry) and README.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -1)"
NAME="steamlink-host-$VERSION-linux-x64"
[[ -e third_party/ffmpeg-linux/lib/libavcodec.so ]] || bash tools/fetch-ffmpeg.sh
# The remapping keeps this PC's folder names (and user name) out of the binary.
[[ "${1:-}" == "--skip-build" ]] || CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo"$'\x1f'"--remap-path-prefix=$ROOT=steamlink-host" cargo build --release

# A fresh folder each time (nothing is deleted).
OUT="dist/$NAME-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT/$NAME"
PKG="$OUT/$NAME"
cp target/release/steamlink-host "$PKG/"
cp -a third_party/ffmpeg-linux/lib/*.so.* "$PKG/"
cp third_party/ffmpeg-linux/LICENSE.txt "$PKG/FFMPEG-LICENSE.txt"
cp README.md LICENSE-MIT LICENSE-APACHE "$PKG/"
cp crates/app/assets/icon.png "$PKG/steamlink-host.png"

# Where the sources of everything in the package are (GPL: the FFmpeg build includes x264/x265).
FFBIN=third_party/ffmpeg-linux/bin/ffmpeg
FFVER="$(LD_LIBRARY_PATH=third_party/ffmpeg-linux/lib "$FFBIN" -hide_banner -version 2>/dev/null | head -1)"
FFCFG="$(LD_LIBRARY_PATH=third_party/ffmpeg-linux/lib "$FFBIN" -hide_banner -version 2>/dev/null | grep '^configuration:')"
BUILD="$(cat third_party/ffmpeg-linux/BUILD.txt 2>/dev/null || echo ffmpeg-n9.1-latest-linux64-gpl-shared-9.1.tar.xz)"
COMMIT="$(echo "$FFVER" | sed -n 's/.*-g\([0-9a-f]\{7,\}\).*/\1/p')"
cat > "$PKG/SOURCES.txt" <<SOURCES
steamlink-host $VERSION - sources of this package
==================================================

steamlink-host (licence: MIT OR Apache-2.0, see LICENSE-MIT and LICENSE-APACHE)
  source: https://github.com/wekar/steamlink-host  (tag v$VERSION)

FFmpeg shared libraries (the *.so files; licence: GPL version 3, see FFMPEG-LICENSE.txt)
  This FFmpeg build includes GPL code (libx264, libx265 and others), so this
  package as a whole is distributed under the terms of the GPL version 3.
  steamlink-host's own source code stays MIT OR Apache-2.0.
  $FFVER
  FFmpeg source:  https://github.com/FFmpeg/FFmpeg/tree/$COMMIT
  Build scripts (they fetch and build every bundled library at pinned versions):
                  https://github.com/FFmpeg-Builds/FFmpeg-Builds
  Build file:     $BUILD
  $FFCFG

Written offer: for three years after this release, the complete corresponding
source of the FFmpeg build in this package is available on request through
https://github.com/wekar/steamlink-host/issues

Steam and Steam Link are trademarks of Valve Corporation. This project is not
affiliated with or endorsed by Valve.
SOURCES

cat > "$PKG/install.sh" <<'INSTALL'
#!/usr/bin/env bash
# Installs steamlink-host for this user: ~/.local/opt/steamlink-host, a menu
# entry, and (with sudo) the udev rule for /dev/uinput (mouse, keyboard, pads).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DEST="$HOME/.local/opt/steamlink-host"
mkdir -p "$DEST" "$HOME/.local/share/applications"
cp -a "$HERE"/. "$DEST/"
cat > "$HOME/.local/share/applications/steamlink-host.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=steamlink-host
Comment=PC host for Steam Link devices
Exec="$DEST/steamlink-host"
Icon=$DEST/steamlink-host.png
Terminal=false
Categories=Game;Network;
DESKTOP
echo "Installed to $DEST"
if [[ ! -e /etc/udev/rules.d/60-steamlink-host.rules ]]; then
    echo "Allowing your user to create the virtual mouse, keyboard and pads (/dev/uinput, needs sudo)..."
    echo uinput | sudo tee /etc/modules-load.d/steamlink-host.conf >/dev/null
    echo 'KERNEL=="uinput", SUBSYSTEM=="misc", GROUP="input", MODE="0660", TAG+="uaccess"' |
        sudo tee /etc/udev/rules.d/60-steamlink-host.rules >/dev/null
    sudo modprobe uinput || true
    sudo udevadm control --reload-rules && sudo udevadm trigger --name-match=uinput || true
    sudo usermod -aG input "$USER"
    echo "Log out and in once so the input group applies."
fi
echo "Runtime packages: sudo apt install pulseaudio-utils x11-xserver-utils x11-utils libayatana-appindicator3-1 gstreamer1.0-tools gstreamer1.0-pipewire"
INSTALL
chmod +x "$PKG/install.sh"

tar -C "$OUT" -czf "dist/$NAME.tar.gz" "$NAME" 2>/dev/null || tar -C "$OUT" -czf "$OUT.tar.gz" "$NAME"
echo "Package: $(ls -t dist/*.tar.gz | head -1)"
