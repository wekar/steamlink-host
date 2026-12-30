//! Game controllers through Steam's remote HID protocol (control message 106).
//!
//! The box lists its controllers (`FromBox` `Devices`):
//! Valve devices (Steam Controller) as raw hidraw devices, every other pad
//! (Xbox, PlayStation, ...) through SDL as a "generic gamepad". We open the
//! generic gamepads (`Open` with the box's own device info; the answer's
//! `result` is the device handle, -1 = failed), start their input reports and
//! decode them. Steam Controllers are left alone, so they keep working as the
//! box's mouse/keyboard.
//!
//! A report is either `full` or `delta`: a bitmap (one bit per
//! byte of the full report, `ceil(size / 8)` bytes) followed by the bytes that
//! changed, in order; `delta_crc` is the CRC-32 (IEEE) of the new full
//! report. When we lose track we ask for a full report.
//!
//! The box's SDL gamepad report is either
//! V1, 27 bytes: 6 x i16 axes + 15 button bytes (0/1), or V2, 72 bytes
//! (the full state): 6 x i16 axes at 0, buttons as a u32 bit
//! mask at 0x10. Axes and buttons are numbered like SDL3's (see [`axis`], [`button`]).

use std::collections::{HashMap, HashSet};

use prost::Message;
use steamlink_proto::hid::from_box::Event as FromCmd;
use steamlink_proto::hid::to_box::{self as to, Command as ToCmd};
use steamlink_proto::hid::{DeviceInfo, FromBox, ToBox};
use tracing::{debug, info, warn};

/// How many bytes of report we ask for (the V2 state).
pub const REPORT_LEN: u32 = 72;

/// SDL3 gamepad axes: sticks -32768..32767 (Y grows downwards), triggers 0..32767.
pub mod axis {
    pub const LEFT_X: usize = 0;
    pub const LEFT_Y: usize = 1;
    pub const RIGHT_X: usize = 2;
    pub const RIGHT_Y: usize = 3;
    pub const LEFT_TRIGGER: usize = 4;
    pub const RIGHT_TRIGGER: usize = 5;
}

/// SDL3 gamepad buttons (bit numbers of [`PadState::buttons`]).
pub mod button {
    pub const SOUTH: u32 = 0; // A
    pub const EAST: u32 = 1; // B
    pub const WEST: u32 = 2; // X
    pub const NORTH: u32 = 3; // Y
    pub const BACK: u32 = 4;
    pub const GUIDE: u32 = 5;
    pub const START: u32 = 6;
    pub const LEFT_STICK: u32 = 7;
    pub const RIGHT_STICK: u32 = 8;
    pub const LEFT_SHOULDER: u32 = 9;
    pub const RIGHT_SHOULDER: u32 = 10;
    pub const DPAD_UP: u32 = 11;
    pub const DPAD_DOWN: u32 = 12;
    pub const DPAD_LEFT: u32 = 13;
    pub const DPAD_RIGHT: u32 = 14;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PadState {
    pub buttons: u32,
    pub axes: [i16; 6],
}

impl PadState {
    pub fn pressed(&self, b: u32) -> bool {
        self.buttons & (1 << b) != 0
    }
}

#[derive(Debug, Clone)]
pub enum PadEvent {
    Connected { device: u32, name: String },
    State { device: u32, state: PadState },
    Removed { device: u32 },
}

struct OpenPad {
    path: String,
    last: Vec<u8>,
    state: Option<PadState>,
}

/// Remote HID state of one streaming session.
#[derive(Default)]
pub struct Hid {
    next_request: u32,
    /// request id -> path of the device being opened, and its name.
    opening: HashMap<u32, (String, String)>,
    open: HashMap<u32, OpenPad>,
    /// Paths opened or being opened (so a repeated device list does not reopen them).
    claimed: HashSet<String>,
}

impl Hid {
    /// Handle one `CRemoteHIDMsg.data` from the box. Returns the
    /// `CHIDMessageToRemote` bodies to send back and the controller events.
    pub fn on_message(&mut self, data: &[u8]) -> (Vec<Vec<u8>>, Vec<PadEvent>) {
        let (mut out, mut events) = (Vec::new(), Vec::new());
        let msg = match FromBox::decode(data) {
            Ok(m) => m,
            Err(e) => {
                warn!("bad remote HID message: {e}");
                return (out, events);
            }
        };
        match msg.event {
            Some(FromCmd::Devices(list)) => {
                let paths: HashSet<String> = list.devices.iter().filter_map(|d| d.path.clone()).collect();
                for d in &list.devices {
                    debug!(path = ?d.path, vendor = ?d.vendor_id, product = ?d.product_id, name = ?d.product,
                        generic = ?d.generic_gamepad, "box HID device");
                }
                // Pads that disappeared from the list.
                let gone: Vec<u32> = self.open.iter().filter(|(_, p)| !paths.contains(&p.path)).map(|(&d, _)| d).collect();
                for device in gone {
                    self.close(device, &mut events);
                }
                self.claimed.retain(|p| paths.contains(p));
                for d in list.devices {
                    let Some(path) = d.path.clone() else { continue };
                    if d.generic_gamepad != Some(true) || self.claimed.contains(&path) {
                        continue;
                    }
                    let name = d.product.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "Gamepad".into());
                    out.push(self.open_device(d, path, name));
                }
            }
            Some(FromCmd::Answer(r)) => {
                let Some((path, name)) = r.request_id.and_then(|id| self.opening.remove(&id)) else { return (out, events) };
                match r.result {
                    Some(h) if h >= 0 => {
                        let device = h as u32;
                        info!(device, %name, "controller connected");
                        self.open.insert(device, OpenPad { path, last: Vec::new(), state: None });
                        out.push(self.request(ToCmd::StartReports(to::StartReports {
                            device: Some(device),
                            length: Some(REPORT_LEN),
                        })));
                        events.push(PadEvent::Connected { device, name });
                    }
                    other => warn!(%name, result = ?other, "the box could not open the controller"),
                }
            }
            Some(FromCmd::Reports(reports)) => {
                for dr in reports.devices {
                    let Some(device) = dr.device else { continue };
                    let mut want_full = false;
                    let Some(pad) = self.open.get_mut(&device) else { continue };
                    for r in dr.reports {
                        if let Some(full) = r.full {
                            pad.last = full;
                        } else if let Some(delta) = r.delta {
                            let size = r.delta_size.unwrap_or(0) as usize;
                            match apply_delta(&pad.last, size, &delta) {
                                Some(new) if r.delta_crc.is_none_or(|c| c == crc32(&new)) => pad.last = new,
                                _ => {
                                    want_full = true;
                                    continue;
                                }
                            }
                        } else {
                            continue;
                        }
                        if let Some(state) = parse_report(&pad.last)
                            && pad.state != Some(state)
                        {
                            pad.state = Some(state);
                            events.push(PadEvent::State { device, state });
                        }
                    }
                    if want_full {
                        debug!(device, "lost track of the controller's reports, asking for a full one");
                        out.push(self.request(ToCmd::FullReport(to::FullReport { device: Some(device) })));
                    }
                }
            }
            Some(FromCmd::Closed(c)) => {
                if let Some(device) = c.device {
                    self.close(device, &mut events);
                }
            }
            Some(FromCmd::AllClosed(_)) => {
                let all: Vec<u32> = self.open.keys().copied().collect();
                for device in all {
                    self.close(device, &mut events);
                }
                self.claimed.clear();
            }
            None => {}
        }
        (out, events)
    }

    /// The pads still open, for clean-up when the session ends.
    pub fn open_devices(&self) -> Vec<u32> {
        self.open.keys().copied().collect()
    }

    fn open_device(&mut self, info: DeviceInfo, path: String, name: String) -> Vec<u8> {
        info!(%name, %path, "opening controller");
        self.claimed.insert(path.clone());
        let id = self.next_id();
        self.opening.insert(id, (path, name));
        Self::encode(id, ToCmd::Open(to::Open { info: Some(info) }))
    }

    fn close(&mut self, device: u32, events: &mut Vec<PadEvent>) {
        if let Some(p) = self.open.remove(&device) {
            info!(device, "controller removed");
            self.claimed.remove(&p.path);
            events.push(PadEvent::Removed { device });
        }
    }

    fn next_id(&mut self) -> u32 {
        self.next_request += 1;
        self.next_request
    }

    fn request(&mut self, cmd: ToCmd) -> Vec<u8> {
        let id = self.next_id();
        Self::encode(id, cmd)
    }

    fn encode(id: u32, cmd: ToCmd) -> Vec<u8> {
        ToBox { request_id: Some(id), command: Some(cmd) }.encode_to_vec()
    }
}

/// Rebuild a full report from the previous one and a delta.
pub fn apply_delta(prev: &[u8], size: usize, delta: &[u8]) -> Option<Vec<u8>> {
    if size == 0 || prev.len() != size {
        return None;
    }
    let map_len = size.div_ceil(8);
    let (map, mut bytes) = (delta.get(..map_len)?, &delta[map_len..]);
    let mut new = prev.to_vec();
    for (i, b) in new.iter_mut().enumerate() {
        if map[i / 8] & (1 << (i % 8)) != 0 {
            let (&first, rest) = bytes.split_first()?;
            *b = first;
            bytes = rest;
        }
    }
    Some(new)
}

/// An SDL gamepad report (V1 or V2, see the module docs).
pub fn parse_report(r: &[u8]) -> Option<PadState> {
    if r.len() < 12 {
        return None;
    }
    let mut axes = [0i16; 6];
    for (i, a) in axes.iter_mut().enumerate() {
        *a = i16::from_le_bytes([r[i * 2], r[i * 2 + 1]]);
    }
    let buttons = if r.len() == 27 {
        r[12..27].iter().enumerate().fold(0u32, |m, (i, &b)| if b != 0 { m | 1 << i } else { m })
    } else if r.len() >= 0x14 {
        u32::from_le_bytes([r[0x10], r[0x11], r[0x12], r[0x13]])
    } else {
        return None;
    };
    Some(PadState { buttons, axes })
}

/// CRC-32 (IEEE 802.3, reflected 0xEDB88320), as the box's `CRC32_ProcessSingleBuffer`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamlink_proto::hid::InputReport;
    use steamlink_proto::hid::from_box::{self as from, DeviceReports};

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn delta_roundtrip() {
        let prev = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let mut next = prev.clone();
        next[1] = 20;
        next[9] = 99;
        // bitmap: bits 1 and 9 -> [0b0000_0010, 0b0000_0010], then the changed bytes
        let delta = [0b10, 0b10, 20, 99];
        assert_eq!(apply_delta(&prev, 10, &delta), Some(next));
        assert_eq!(apply_delta(&prev, 10, &[0b10, 0b10, 20]), None);
    }

    #[test]
    fn parses_v1_and_v2() {
        let mut v1 = vec![0u8; 27];
        v1[0..2].copy_from_slice(&(-1000i16).to_le_bytes());
        v1[12] = 1; // SOUTH
        v1[12 + 14] = 1; // DPAD_RIGHT
        let s = parse_report(&v1).unwrap();
        assert_eq!(s.axes[axis::LEFT_X], -1000);
        assert!(s.pressed(button::SOUTH) && s.pressed(button::DPAD_RIGHT) && !s.pressed(button::EAST));

        let mut v2 = vec![0u8; 72];
        v2[8..10].copy_from_slice(&32767i16.to_le_bytes());
        v2[0x10..0x14].copy_from_slice(&(1u32 << button::START).to_le_bytes());
        let s = parse_report(&v2).unwrap();
        assert_eq!(s.axes[axis::LEFT_TRIGGER], 32767);
        assert!(s.pressed(button::START));
    }

    #[test]
    fn opens_generic_pads_and_decodes_reports() {
        let mut hid = Hid::default();
        let list = FromBox {
            event: Some(FromCmd::Devices(from::Devices {
                devices: vec![
                    DeviceInfo { path: Some("sdl://0".into()), generic_gamepad: Some(true), product: Some("Xbox".into()), ..Default::default() },
                    DeviceInfo { path: Some("/dev/hidraw0".into()), vendor_id: Some(0x28de), ..Default::default() },
                ],
            })),
        };
        let (out, _) = hid.on_message(&list.encode_to_vec());
        assert_eq!(out.len(), 1, "only the generic gamepad is opened");
        let open = ToBox::decode(out[0].as_slice()).unwrap();
        let rid = open.request_id.unwrap();
        // Same list again: nothing new.
        assert!(hid.on_message(&list.encode_to_vec()).0.is_empty());

        let resp = FromBox {
            event: Some(FromCmd::Answer(from::Answer { request_id: Some(rid), result: Some(1), data: None })),
        };
        let (out, ev) = hid.on_message(&resp.encode_to_vec());
        assert!(matches!(ev.as_slice(), [PadEvent::Connected { device: 1, .. }]));
        let start = ToBox::decode(out[0].as_slice()).unwrap();
        assert!(matches!(start.command, Some(ToCmd::StartReports(_))));

        let mut full = vec![0u8; 72];
        full[0x10] = 1; // SOUTH
        let mut next = full.clone();
        next[0x10] = 0b11; // SOUTH + EAST
        let delta = {
            let mut d = vec![0u8; 9];
            d[0x10 / 8] |= 1 << (0x10 % 8);
            d.push(0b11);
            d
        };
        let reports = FromBox {
            event: Some(FromCmd::Reports(from::Reports {
                devices: vec![DeviceReports {
                    device: Some(1),
                    reports: vec![
                        InputReport { full: Some(full), ..Default::default() },
                        InputReport {
                            delta: Some(delta),
                            delta_size: Some(72),
                            delta_crc: Some(crc32(&next)),
                            ..Default::default()
                        },
                    ],
                }],
            })),
        };
        let (out, ev) = hid.on_message(&reports.encode_to_vec());
        assert!(out.is_empty());
        let states: Vec<u32> = ev.iter().filter_map(|e| if let PadEvent::State { state, .. } = e { Some(state.buttons) } else { None }).collect();
        assert_eq!(states, vec![0b1, 0b11]);
    }
}
