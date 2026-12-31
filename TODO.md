# TODO

steamlink-host is beta software; this is the list of planned work.

- [x] Choose the encoder (and monitor, sound, quality, name, an app to start) on the
  control panel; the choices are kept in `settings.json`.
- [x] Tray icon (Windows/Linux) that opens the control panel as an app window.
- [x] Game controllers (remote HID, message 106) as a virtual Xbox 360 pad. Steam Controller: later.
- [x] Opus audio instead of raw PCM.
- [x] Wayland capture (portal + PipeWire through gst-launch).
- [x] Stream a window, picture size (upscale/downscale), fill/crop, keep the pointer inside
  (ScreenSelector features), all on the panel.
- [x] Encoder switch without interruption: the new encoder opens before the old one closes.
- [x] Release packages for Windows and Linux (`tools/package-*`), start with the computer.
- [x] Control panel security: phones pair with the PC (approve on the PC), device token in
  an HttpOnly cookie; remote access through a VPN (Tailscale/WireGuard), never an open port.
- [ ] Picture and sound still hitch more than with Steam's own host, also when no picture is
  lost on the way (seen on Wi-Fi with a 25 fps video). To compare next: the rhythm of the
  pictures, lost sound packets, sound and picture timestamps.
- [ ] Steam Controller as a pad (raw Valve HID reports).
