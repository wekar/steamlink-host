//! Virtual game controllers: one Xbox 360 pad on the PC per controller on the box.
//!
//! * Windows: ViGEmBus (https://github.com/nefarius/ViGEmBus/releases), a
//!   kernel driver the user installs once; without it controllers are ignored
//!   with a warning.
//! * Linux: a uinput device per pad that looks like a wired Xbox 360 pad
//!   (045e:028e, xpad button and axis codes), so games and SDL map it right.
//!
//! Input uses SDL3 numbering (buttons as bits, axes: LX, LY, RX, RY, LT, RT;
//! stick Y grows downwards, triggers 0..32767), as the box reports it.

use std::collections::HashMap;

use tracing::{info, warn};

/// One controller's state, SDL3 numbering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PadInput {
    pub buttons: u32,
    pub axes: [i16; 6],
}

// SDL3 button bits.
const SOUTH: u32 = 0;
const EAST: u32 = 1;
const WEST: u32 = 2;
const NORTH: u32 = 3;
const BACK: u32 = 4;
const GUIDE: u32 = 5;
const START: u32 = 6;
const LEFT_STICK: u32 = 7;
const RIGHT_STICK: u32 = 8;
const LEFT_SHOULDER: u32 = 9;
const RIGHT_SHOULDER: u32 = 10;
const DPAD_UP: u32 = 11;
const DPAD_DOWN: u32 = 12;
const DPAD_LEFT: u32 = 13;
const DPAD_RIGHT: u32 = 14;

impl PadInput {
    fn on(&self, b: u32) -> bool {
        self.buttons & (1 << b) != 0
    }
    /// Trigger 0..32767 -> 0..255.
    fn trigger(&self, i: usize) -> u8 {
        (self.axes[i].max(0) as u32 * 255 / 32767) as u8
    }
    /// Stick Y, flipped to "up is positive" (XInput, evdev keeps SDL's down = positive).
    #[cfg_attr(not(windows), allow(dead_code))]
    fn up(&self, i: usize) -> i16 {
        (-(self.axes[i] as i32)).clamp(-32768, 32767) as i16
    }
}

/// The virtual pads, keyed by the box's device handle.
#[derive(Default)]
pub struct Pads {
    pads: HashMap<u32, backend::Pad>,
    backend: backend::Backend,
    /// Why controllers cannot work, for the control panel.
    pub problem: Option<String>,
}

impl Pads {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connect(&mut self, device: u32, name: &str) {
        match self.backend.create() {
            Ok(pad) => {
                info!(device, name, "virtual controller plugged in");
                self.pads.insert(device, pad);
                self.problem = None;
            }
            Err(e) => {
                if self.problem.as_deref() != Some(e.as_str()) {
                    warn!("cannot create a virtual controller: {e}");
                }
                self.problem = Some(e);
            }
        }
    }

    pub fn update(&mut self, device: u32, input: PadInput) {
        if let Some(p) = self.pads.get_mut(&device) {
            p.update(&input);
        }
    }

    pub fn remove(&mut self, device: u32) {
        if self.pads.remove(&device).is_some() {
            info!(device, "virtual controller unplugged");
        }
    }

    pub fn count(&self) -> usize {
        self.pads.len()
    }
}

#[cfg(windows)]
mod backend {
    use std::sync::Arc;

    use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};

    use super::*;

    #[derive(Default)]
    pub struct Backend {
        client: Option<Arc<Client>>,
    }

    pub struct Pad(Xbox360Wired<Arc<Client>>);

    impl Backend {
        pub fn create(&mut self) -> Result<Pad, String> {
            let client = match &self.client {
                Some(c) => c.clone(),
                None => {
                    let c = Arc::new(Client::connect().map_err(|e| {
                        format!("ViGEmBus is not installed ({e:?}); get it from https://github.com/nefarius/ViGEmBus/releases")
                    })?);
                    self.client = Some(c.clone());
                    c
                }
            };
            let mut t = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
            t.plugin().map_err(|e| format!("ViGEm plug-in failed: {e:?}"))?;
            t.wait_ready().map_err(|e| format!("ViGEm pad not ready: {e:?}"))?;
            Ok(Pad(t))
        }
    }

    impl Pad {
        pub fn update(&mut self, p: &PadInput) {
            use vigem_client::XButtons as B;
            let map = [
                (SOUTH, B::A),
                (EAST, B::B),
                (WEST, B::X),
                (NORTH, B::Y),
                (BACK, B::BACK),
                (GUIDE, B::GUIDE),
                (START, B::START),
                (LEFT_STICK, B::LTHUMB),
                (RIGHT_STICK, B::RTHUMB),
                (LEFT_SHOULDER, B::LB),
                (RIGHT_SHOULDER, B::RB),
                (DPAD_UP, B::UP),
                (DPAD_DOWN, B::DOWN),
                (DPAD_LEFT, B::LEFT),
                (DPAD_RIGHT, B::RIGHT),
            ];
            let raw = map.iter().filter(|(b, _)| p.on(*b)).fold(0u16, |m, (_, x)| m | x);
            let g = XGamepad {
                buttons: XButtons { raw },
                left_trigger: p.trigger(4),
                right_trigger: p.trigger(5),
                thumb_lx: p.axes[0],
                thumb_ly: p.up(1),
                thumb_rx: p.axes[2],
                thumb_ry: p.up(3),
            };
            let _ = self.0.update(&g);
        }
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;

    use super::*;

    const EV_SYN: u16 = 0;
    const EV_KEY: u16 = 1;
    const EV_ABS: u16 = 3;
    const ABS_X: u16 = 0;
    const ABS_Y: u16 = 1;
    const ABS_Z: u16 = 2;
    const ABS_RX: u16 = 3;
    const ABS_RY: u16 = 4;
    const ABS_RZ: u16 = 5;
    const ABS_HAT0X: u16 = 0x10;
    const ABS_HAT0Y: u16 = 0x11;
    // xpad's codes: BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR, BTN_SELECT,
    // BTN_START, BTN_MODE, BTN_THUMBL, BTN_THUMBR.
    const KEYS: [(u32, u16); 11] = [
        (SOUTH, 0x130),
        (EAST, 0x131),
        (WEST, 0x133),
        (NORTH, 0x134),
        (LEFT_SHOULDER, 0x136),
        (RIGHT_SHOULDER, 0x137),
        (BACK, 0x13a),
        (START, 0x13b),
        (GUIDE, 0x13c),
        (LEFT_STICK, 0x13d),
        (RIGHT_STICK, 0x13e),
    ];

    const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564;
    const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565;
    const UI_SET_ABSBIT: libc::Ioctl = 0x4004_5567;
    const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503;
    const UI_ABS_SETUP: libc::Ioctl = 0x401c_5504;
    const UI_DEV_CREATE: libc::Ioctl = 0x5501;

    #[repr(C)]
    struct InputId {
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
    }

    #[repr(C)]
    struct UinputSetup {
        id: InputId,
        name: [u8; 80],
        ff_effects_max: u32,
    }

    #[repr(C)]
    struct AbsSetup {
        code: u16,
        // struct input_absinfo
        value: i32,
        minimum: i32,
        maximum: i32,
        fuzz: i32,
        flat: i32,
        resolution: i32,
    }

    #[repr(C)]
    struct InputEvent {
        time: libc::timeval,
        kind: u16,
        code: u16,
        value: i32,
    }

    #[derive(Default)]
    pub struct Backend;

    pub struct Pad {
        file: File,
        last: Option<PadInput>,
    }

    impl Backend {
        pub fn create(&mut self) -> Result<Pad, String> {
            open().map_err(|e| format!("cannot create a uinput gamepad: {e} (is /dev/uinput writable?)"))
        }
    }

    fn open() -> std::io::Result<Pad> {
        let file = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        let ioctl = |req, arg: libc::c_ulong| -> std::io::Result<()> {
            if unsafe { libc::ioctl(fd, req, arg) } < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        };
        ioctl(UI_SET_EVBIT, EV_KEY as _)?;
        ioctl(UI_SET_EVBIT, EV_ABS as _)?;
        for (_, code) in KEYS {
            ioctl(UI_SET_KEYBIT, code as _)?;
        }
        let axes: [(u16, i32, i32, i32); 8] = [
            (ABS_X, -32768, 32767, 128),
            (ABS_Y, -32768, 32767, 128),
            (ABS_RX, -32768, 32767, 128),
            (ABS_RY, -32768, 32767, 128),
            (ABS_Z, 0, 255, 0),
            (ABS_RZ, 0, 255, 0),
            (ABS_HAT0X, -1, 1, 0),
            (ABS_HAT0Y, -1, 1, 0),
        ];
        for (code, minimum, maximum, fuzz) in axes {
            ioctl(UI_SET_ABSBIT, code as _)?;
            let s = AbsSetup { code, value: 0, minimum, maximum, fuzz, flat: 0, resolution: 0 };
            if unsafe { libc::ioctl(fd, UI_ABS_SETUP, &s) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        let mut name = [0u8; 80];
        let n = b"Microsoft X-Box 360 pad (steamlink-host)";
        name[..n.len()].copy_from_slice(n);
        let setup = UinputSetup { id: InputId { bustype: 0x03, vendor: 0x045e, product: 0x028e, version: 0x0114 }, name, ff_effects_max: 0 };
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        ioctl(UI_DEV_CREATE, 0)?;
        Ok(Pad { file, last: None })
    }

    impl Pad {
        pub fn update(&mut self, p: &PadInput) {
            let prev = self.last.unwrap_or_default();
            let mut ev: Vec<(u16, u16, i32)> = Vec::new();
            for (b, code) in KEYS {
                if p.on(b) != prev.on(b) || self.last.is_none() {
                    ev.push((EV_KEY, code, p.on(b) as i32));
                }
            }
            let hat = |neg: u32, pos: u32| p.on(pos) as i32 - p.on(neg) as i32;
            let values = [
                (ABS_X, p.axes[0] as i32),
                (ABS_Y, p.axes[1] as i32),
                (ABS_RX, p.axes[2] as i32),
                (ABS_RY, p.axes[3] as i32),
                (ABS_Z, p.trigger(4) as i32),
                (ABS_RZ, p.trigger(5) as i32),
                (ABS_HAT0X, hat(DPAD_LEFT, DPAD_RIGHT)),
                (ABS_HAT0Y, hat(DPAD_UP, DPAD_DOWN)),
            ];
            for (code, v) in values {
                ev.push((EV_ABS, code, v));
            }
            ev.push((EV_SYN, 0, 0));
            let mut buf = Vec::with_capacity(ev.len() * std::mem::size_of::<InputEvent>());
            for (kind, code, value) in ev {
                let e = InputEvent { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, kind, code, value };
                buf.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(&e as *const _ as *const u8, std::mem::size_of::<InputEvent>())
                });
            }
            let _ = self.file.write_all(&buf);
            self.last = Some(*p);
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod backend {
    use super::*;

    #[derive(Default)]
    pub struct Backend;
    pub struct Pad;

    impl Backend {
        pub fn create(&mut self) -> Result<Pad, String> {
            Err("virtual controllers are not supported on this platform".into())
        }
    }

    impl Pad {
        pub fn update(&mut self, _p: &PadInput) {}
    }
}
