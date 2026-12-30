//! Linux input injection through a uinput virtual mouse + keyboard.
//! Needs write access to /dev/uinput (e.g. a udev rule or the `input` group).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;

use tracing::warn;

use super::{Button, Event, Injector, hid_to_set1};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

// ioctl numbers (asm-generic): _IOW('U', n, int) and friends.
const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564;
const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565;
const UI_SET_RELBIT: libc::Ioctl = 0x4004_5566;
const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503;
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
struct InputEvent {
    time: libc::timeval,
    kind: u16,
    code: u16,
    value: i32,
}

pub struct Device(File);

impl Device {
    fn open() -> std::io::Result<Self> {
        let f = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = f.as_raw_fd();
        let ioctl = |req, arg: libc::c_ulong| -> std::io::Result<()> {
            if unsafe { libc::ioctl(fd, req, arg) } < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        };
        for ev in [EV_KEY, EV_REL] {
            ioctl(UI_SET_EVBIT, ev as _)?;
        }
        for key in 1..=248u16 {
            ioctl(UI_SET_KEYBIT, key as _)?;
        }
        for b in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            ioctl(UI_SET_KEYBIT, b as _)?;
        }
        for r in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
            ioctl(UI_SET_RELBIT, r as _)?;
        }
        let mut name = [0u8; 80];
        name[..14].copy_from_slice(b"steamlink-host");
        let setup = UinputSetup {
            id: InputId { bustype: 0x03, vendor: 0x1209, product: 0x5354, version: 1 },
            name,
            ff_effects_max: 0,
        };
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        ioctl(UI_DEV_CREATE, 0)?;
        Ok(Self(f))
    }

    fn emit(&mut self, events: &[(u16, u16, i32)]) {
        let mut buf = Vec::new();
        for &(kind, code, value) in events.iter().chain(&[(EV_SYN, 0, 0)]) {
            let ev = InputEvent { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, kind, code, value };
            let bytes = unsafe {
                std::slice::from_raw_parts(&ev as *const _ as *const u8, std::mem::size_of::<InputEvent>())
            };
            buf.extend_from_slice(bytes);
        }
        let _ = self.0.write_all(&buf);
    }
}

/// Linux keycodes equal set-1 scancodes except for the "extended" keys.
fn linux_key(hid: u32) -> Option<u16> {
    let (scan, ext) = hid_to_set1(hid)?;
    if !ext {
        return Some(scan);
    }
    Some(match scan {
        0x48 => 103, // up
        0x50 => 108, // down
        0x4B => 105, // left
        0x4D => 106, // right
        0x47 => 102, // home
        0x4F => 107, // end
        0x49 => 104, // page up
        0x51 => 109, // page down
        0x52 => 110, // insert
        0x53 => 111, // delete
        0x1C => 96,  // keypad enter
        0x1D => 97,  // right ctrl
        0x35 => 98,  // keypad /
        0x37 => 99,  // print screen
        0x38 => 100, // right alt
        0x5B => 125, // left meta
        0x5C => 126, // right meta
        0x5D => 127, // menu
        _ => return None,
    })
}

thread_local! {
    static DEVICE: std::cell::RefCell<Option<Device>> = const { std::cell::RefCell::new(None) };
}

pub fn inject(inj: &mut Injector, ev: Event) {
    DEVICE.with(|d| {
        let mut d = d.borrow_mut();
        if d.is_none() {
            match Device::open() {
                Ok(dev) => *d = Some(dev),
                Err(e) => {
                    if !inj.warned {
                        inj.warned = true;
                        warn!("cannot open /dev/uinput for input injection: {e}");
                    }
                    return;
                }
            }
        }
        let dev = d.as_mut().unwrap();
        match ev {
            Event::MoveRelative { dx, dy } => dev.emit(&[(EV_REL, REL_X, dx), (EV_REL, REL_Y, dy)]),
            Event::MoveAbsolute { .. } => {} // the box sends relative motion in practice
            Event::Button { button, down } => {
                let code = match button {
                    Button::Left => BTN_LEFT,
                    Button::Right => BTN_RIGHT,
                    Button::Middle => BTN_MIDDLE,
                    Button::X1 => BTN_SIDE,
                    Button::X2 => BTN_EXTRA,
                };
                dev.emit(&[(EV_KEY, code, down as i32)]);
            }
            Event::Wheel { vertical, horizontal } => {
                dev.emit(&[(EV_REL, REL_WHEEL, vertical / 120), (EV_REL, REL_HWHEEL, horizontal / 120)])
            }
            Event::Key { hid_usage, down } => {
                if let Some(k) = linux_key(hid_usage) {
                    dev.emit(&[(EV_KEY, k, down as i32)]);
                }
            }
        }
    });
}
