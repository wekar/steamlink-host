# steamlink-host

A PC host for **Steam Link devices** running the stock firmware, written in Rust for Windows and Linux.
It replaces the Steam client as the host, and replaces Sunshine/Moonlight on the box.

> **Status:** working on the real box (pairing, 1080p60 H.264 video, audio, mouse/keyboard,
> web control panel and phone remote). Still in development (beta): picture and sound can hitch
> more than with Steam's own host; that and other planned work is in [TODO.md](TODO.md).

## Encoding

By default the screen is captured and encoded **in-process** with the FFmpeg libraries
(libavfilter + libavcodec), like Steam's own encoder stages: an IDR only when the box
lost data (no encoder restart), live bitrate changes, NVENC CBR with a one-frame VBV,
4 slices per picture. The FFmpeg 9.1 shared build is loaded at run time: from next to the
executable, `--ffmpeg-dir`, or `third_party/ffmpeg-<os>` (see `tools/fetch-ffmpeg.*`).
Without it, the host falls back to an `ffmpeg` child process (`--backend cli`).

Changing the encoder or the picture size while streaming does not interrupt the picture: the
new encoder opens next to the running one and takes over between two frames. Another monitor or
window needs a new capture, which can cost a short hitch.

Encoders: `nvenc` (NVIDIA), `vaapi` (Intel/AMD on Linux), `amf`, `qsv`, `x264` (CPU).

## Build on Windows

```powershell
powershell -File tools\fetch-ffmpeg.ps1
cargo build --release
target\release\steamlink-host --web-lan
```

Without Visual Studio Build Tools, use the GNU toolchain
(`rustup toolchain install stable-x86_64-pc-windows-gnu`, plus MinGW-w64 gcc on PATH).

## Build on Ubuntu / Linux

```sh
bash tools/setup-ubuntu.sh       # packages, Rust, FFmpeg, uinput access, firewall, build
dist/steamlink-host --web-lan
```

- **Screen capture:** on X11 with x11grab; on **Wayland** through the desktop portal and
  PipeWire (`gst-launch-1.0` + `pipewiresrc`, installed by the setup script). The first
  stream shows the portal's "share your screen" dialog; the choice is remembered
  (`~/.config/steamlink-host/portal-token`). `STEAMLINK_CAPTURE=x11|portal` overrides
  the choice. On Wayland the monitor is picked in that dialog, not on the panel.
- Input goes through `/dev/uinput`; the setup script adds a udev rule and puts you in the
  `input` group (log out and in once afterwards).
- Audio comes from PulseAudio/PipeWire (`parec`). With `--audio box` the PC's speakers are
  silenced by a temporary null sink, which is removed again when the stream ends.

Quit Steam while testing: it uses the same UDP port (27036).

## Release packages

```powershell
powershell -File tools\package-windows.ps1      # dist\steamlink-host-<ver>-windows-x64.zip
```
```sh
bash tools/package-linux.sh                     # dist/steamlink-host-<ver>-linux-x64.tar.gz (with install.sh)
```

## Control panel

`http://localhost:27039` on the PC, or `https://<pc>:27039` from a phone after switching on
*Phones on the network* on the panel (works at once; or start with `--web-lan`):
the same page in both places, with live stream figures. On it you choose the monitor, the
encoder (NVIDIA / AMD / Intel / CPU), the highest quality, where the sound plays, and an
installed application that starts each time the box begins streaming. The choices are kept
in `settings.json` next to the pairing state; command line flags win over them.

The first visit asks for the computer's name (shown in the Steam Link's list). Renaming it
later makes the host a new computer for the boxes: the old pairings are removed and the
Steam Link has to be paired again (the panel warns before doing it).

## Wi-Fi or cable

The Steam Link does not tell how it is connected, so choose it on the panel under *Picture*
(or `--link wifi|cable`). It sets how fast packets are sent and which qualities are offered:

| | bitrate | sending speed | |
|---|---|---|---|
| **Wi-Fi** (default) | 7.5-10 Mbit/s | 80 Mbit/s | |
| **Cable** | up to 60 Mbit/s (30 by default) | 90 Mbit/s | the box has a 100 Mbit/s port; the rest is left for error correction and peaks |

Like Steam, a picture leaves in one go (up to 64 kB; only the rest of a larger one is spread out
at the sending speed), with 10 % repair packets, 20 % for 20 s after a lost picture. When the
stream hitches, the log has a "last minute" line with the losses and the longest gaps.

## Windows that run as administrator

Windows ignores simulated input while a program running as administrator is in front (the phone
remote says so). *Computer → Control windows that run as administrator* restarts the host with
those rights; everything that can reach the host's controls then has them too, so leave it off if
you do not need it.

## Tray icon

The host sits in the tray (notification area). Click it to open the control panel in an
app window (Edge/Chrome `--app`), or use its menu: status, *Open control panel*,
*Quit* (the touchpad remote is for the phone, on the panel). The panel opens by itself on the first run (to name the computer)
and when a Steam Link wants to pair. `--no-tray` runs without it (servers).
Release builds on Windows have no console window; started from a terminal they log
there, otherwise to `steamlink-host.log` next to `state.json`. On Linux the tray needs
`libayatana-appindicator3-1` (installed by `tools/setup-ubuntu.sh`); build without it
with `cargo build --release --no-default-features`.

## What to stream: a screen or a window

On the panel (PC or phone) under *What to stream*:

- **Screens / Windows** with preview pictures (Windows). Pick a monitor, or a single
  window: only that window goes to the TV, wherever it is, even when others cover it
  (Windows; on X11 it must stay visible). While it is minimized the picture stands still.
  The mouse and keyboard act on what is in front on the PC. Browsers may
  stop drawing a page while their window is completely covered.
  Linux X11 lists the windows (no previews); on Wayland the PC shows the portal's
  window dialog.
- **Picture size:** own size, 720p or 1080p. A smaller monitor or window is scaled up
  keeping its shape (a 5:4 monitor becomes 1350x1080); a bigger one is scaled down to what
  the Steam Link takes (1080p).
- **Shape:** the whole picture (bars on the TV if it is not 16:9) or *Fill the TV*, which
  cuts the edges to 16:9.
- **Mouse pointer:** *Keep inside* (Windows) holds the pointer inside the streamed window or
  monitor while a box streams, so it never leaves the TV picture.

On Windows a monitor is captured with Desktop Duplication; a window is drawn by Windows into a
bitmap (no border around it, no virtual display driver). A program that stays black that way (some
games) is captured with Windows.Graphics.Capture, which on Windows 10 shows a yellow border around
the window on the PC's screen.
These need the in-process encoder (FFmpeg libraries).

## Game controllers

Controllers plugged into the Steam Link (Xbox, PlayStation, most USB/Bluetooth pads) show
up on the PC as an Xbox 360 controller. On **Windows** this needs the
[ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) driver (install once); the panel
says so when it is missing. On **Linux** it is a uinput device (same access as the mouse
and keyboard). A Steam Controller is left to the box, where it works as mouse and keyboard.

## Sound

The sound goes to the box as Opus (48 kHz, 10 ms frames, like Steam), about 128 kbit/s.
Without libopus in the FFmpeg build, or with `--raw-audio`, it is raw PCM (1.5 Mbit/s).

## Security: who can use the panel

The panel can move the mouse, type and shut the PC down, so it is locked:

- **On the PC** (`http://localhost:27039`, the tray) it always opens: that is where phones
  are allowed in.
- **A phone pairs once.** Open the panel's address on the phone and tap *Ask the PC*. The PC's
  panel (it opens by itself from the tray) shows the phone's name and a 4-digit code that the
  phone shows too; check they match and click *Allow*. The phone gets a random 256-bit key
  in a cookie (HttpOnly, SameSite=Lax); the PC keeps only its SHA-256
  (`panel-access.json`). Remove a phone under *Phones* and it must pair again.
- Unpaired devices only get the pairing page. Requests from other web sites are refused
  (Origin check, also for the remote's WebSocket), and the PC is trusted only under its
  `localhost` name (no DNS-rebinding tricks).
- The panel listens on the network only with `--web-lan` or *Phones on the network: On*.
  Switching it off also ends the open connections of phones.
- **HTTPS:** on the network the panel runs on HTTPS with the PC's own certificate authority
  (made once, `panel-ca.json`; the server certificate is renewed at every start for the
  current addresses). Over plain HTTP other devices only get a setup page: download the
  certificate (`/ca.crt`), install it once (iPhone: Settings → Profile Downloaded → Install,
  then General → About → Certificate Trust Settings → turn it on; Android: Security →
  Install a certificate → CA certificate), check its fingerprint against the PC's panel
  (*Phones* card), then open `https://<pc>:27039`. The cookie is then *Secure*: it never
  travels unencrypted. The PC itself keeps `http://localhost:27039`. `--no-tls` turns HTTPS off.

**From outside your home** do not forward the port on the router. Use a VPN instead, e.g.
[Tailscale](https://tailscale.com) (free; install it on the PC and the phone, then open
`http://<pc's 100.x address>:27039`), or WireGuard on the router. Only devices in your own
VPN can reach the panel, and a phone still has to be paired. Over Tailscale,
`tailscale serve` can add HTTPS in front of the panel.

The certificate authority made by version 0.2 or later is limited to home network addresses and
this PC's own names. One made by 0.1 has no such limit and is kept; to replace it, delete
`panel-ca.json`, restart the host and install the new certificate on the phones.

## Phone remote

Open the control panel (`http://<pc>:27039`, needs `--web-lan` from another device) and
tap *Remote control*. Touchpad gestures:

| gesture | on the PC |
|---|---|
| one finger drag | move the pointer |
| quick double tap | left click (single taps do nothing, against accidental clicks) |
| quick triple tap | left **double** click: maximise a window, full-screen a YouTube video |
| double tap and hold, then drag | drag (left button held) |
| two finger drag | scroll |
| two finger double tap | right click |

The double tap's click is sent about 350 ms late, because the remote waits to see
whether a third tap follows.

## Layout

| crate | what it does |
|---|---|
| `crates/proto` | the wire messages the host sends and reads, written by hand for this project (protobuf with prost; only what is used) |
| `crates/net` | discovery and pairing (UDP 27036), streaming transport with FEC (UDP 27031), dynamic bitrate |
| `crates/encode` | capture + encoding (in-process FFmpeg `native/lavenc.c`, or the ffmpeg CLI), system audio |
| `crates/input` | input injection (SendInput on Windows, uinput on Linux) |
| `crates/app` | the `steamlink-host` binary, web control panel and phone remote |

## Licence

steamlink-host's source code is licensed under either of [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE), at your option.

The release packages also contain the FFmpeg shared libraries, loaded at run time. They are a
GPL version 3 build (with libx264 and libx265), so a release package as a whole is
distributed under the GPL version 3; `SOURCES.txt` in the package says where all sources are.
Building yourself with `tools/fetch-ffmpeg.* -Flavor lgpl` gives an LGPL FFmpeg without x264
(the CPU encoder is then not available).

## Disclaimer

Steam and Steam Link are trademarks of Valve Corporation.
This project is not affiliated with or endorsed by Valve.
It works with the hardware for interoperability only and contains no Valve code.
