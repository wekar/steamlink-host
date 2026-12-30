#!/usr/bin/env bash
# One-time setup + build of steamlink-host on Ubuntu (20.04 or newer).
#
#   bash tools/setup-ubuntu.sh            # everything
#   bash tools/setup-ubuntu.sh --no-sudo  # skip the steps that need root
#
# What it does:
#   1. installs the build tools and the audio/X11 helpers (apt);
#   2. installs Rust with rustup if cargo is missing or too old;
#   3. downloads the FFmpeg 9.1 shared build into third_party/ffmpeg-linux
#      (in-process NVENC / VAAPI / x264 encoding);
#   4. lets your user create the virtual mouse/keyboard (/dev/uinput);
#   5. opens the Steam Link ports if the ufw firewall is on;
#   6. builds target/release/steamlink-host.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SUDO=1
[[ "${1:-}" == "--no-sudo" ]] && SUDO=0
say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

if [[ $SUDO == 1 ]]; then
    say "Packages"
    sudo apt-get update
    # build-essential/pkg-config/libasound2-dev: compiling (cpal needs ALSA headers)
    # pulseaudio-utils: pactl + parec (system audio capture, works with PipeWire too)
    # x11-xserver-utils: xrandr (monitor list); x11-utils: xprop/xwininfo (window list)
    # libgtk-3-dev + libayatana-appindicator3-1: the tray icon
    # gstreamer1.0-tools + gstreamer1.0-pipewire: Wayland screen capture (portal + PipeWire)
    sudo apt-get install -y build-essential pkg-config libasound2-dev curl xz-utils \
        pulseaudio-utils x11-xserver-utils x11-utils libgtk-3-dev libayatana-appindicator3-1 \
        gstreamer1.0-tools gstreamer1.0-pipewire gstreamer1.0-plugins-base
fi

say "Rust"
need_rust=1
if command -v cargo >/dev/null; then
    v=$(rustc --version | awk '{print $2}')
    # edition 2024 needs Rust 1.85+
    if [[ "$(printf '%s\n1.85.0\n' "$v" | sort -V | head -1)" == "1.85.0" ]]; then need_rust=0; fi
fi
if [[ $need_rust == 1 ]]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
fi
rustc --version

say "FFmpeg 9.1 (shared build, includes x264, NVENC and VAAPI)"
bash "$ROOT/tools/fetch-ffmpeg.sh"

if [[ $SUDO == 1 ]]; then
    say "Virtual mouse and keyboard (/dev/uinput)"
    echo uinput | sudo tee /etc/modules-load.d/steamlink-host.conf >/dev/null
    echo 'KERNEL=="uinput", SUBSYSTEM=="misc", GROUP="input", MODE="0660", TAG+="uaccess"' |
        sudo tee /etc/udev/rules.d/60-steamlink-host.rules >/dev/null
    sudo modprobe uinput
    sudo udevadm control --reload-rules
    sudo udevadm trigger --subsystem-match=misc --sysname-match=uinput || true
    if ! id -nG "$USER" | grep -qw input; then
        sudo usermod -aG input "$USER"
        echo "Added $USER to the 'input' group: log out and back in once for it to take effect."
    fi

    if command -v ufw >/dev/null && sudo ufw status | grep -q "Status: active"; then
        say "Firewall (ufw)"
        sudo ufw allow 27031/udp comment 'steamlink-host stream'
        sudo ufw allow 27036/udp comment 'steamlink-host discovery'
        sudo ufw allow 27036/tcp comment 'steamlink-host discovery'
        sudo ufw allow 27039/tcp comment 'steamlink-host control panel'
    fi
fi

say "Build"
cd "$ROOT"
cargo build --release
mkdir -p dist
cp target/release/steamlink-host dist/
cp -a third_party/ffmpeg-linux/lib/*.so.* dist/

if [[ "${XDG_SESSION_TYPE:-}" == "wayland" ]]; then
    echo
    echo "NOTE: Wayland session: the first stream asks (portal dialog) which monitor to share;"
    echo "      the choice is remembered. STEAMLINK_CAPTURE=x11 forces x11grab instead."
fi
cat <<EOF

Done. Run it with:
    $ROOT/dist/steamlink-host --web-lan
(the encoder is picked automatically: nvenc with the NVIDIA driver, vaapi on
 Intel/AMD; --encoder x264 encodes on the CPU)
EOF
