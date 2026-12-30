//! Turns the box's input messages (control channel, msg 54-59) into local
//! mouse and keyboard events.
//!
//! The box sends SDL scancodes, which are USB HID usage ids; Windows wants
//! PS/2 set-1 scancodes, hence the table below.

use prost::Message;
use steamlink_proto::session::{Key, MouseButton, MouseMotion, MouseWheel};
use tracing::debug;

pub const MOUSE_MOTION: u8 = 54;
pub const MOUSE_WHEEL: u8 = 55;
pub const MOUSE_DOWN: u8 = 56;
pub const MOUSE_UP: u8 = 57;
pub const KEY_DOWN: u8 = 58;
pub const KEY_UP: u8 = 59;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    MoveRelative { dx: i32, dy: i32 },
    /// 0..1 across the streamed screen.
    MoveAbsolute { x: f32, y: f32 },
    Button { button: Button, down: bool },
    /// Positive = up / right, in Windows wheel units (120 per notch).
    Wheel { vertical: i32, horizontal: i32 },
    Key { hid_usage: u32, down: bool },
}

/// Named keys for the phone remote, as USB HID usages.
pub fn key_by_name(name: &str) -> Option<u32> {
    Some(match name {
        "Enter" => 40,
        "Escape" => 41,
        "Backspace" => 42,
        "Tab" => 43,
        "Space" => 44,
        "Delete" => 76,
        "Home" => 74,
        "End" => 77,
        "PageUp" => 75,
        "PageDown" => 78,
        "ArrowRight" => 79,
        "ArrowLeft" => 80,
        "ArrowDown" => 81,
        "ArrowUp" => 82,
        "Meta" | "Win" => 227,
        "Alt" => 226,
        "Control" => 224,
        "Shift" => 225,
        f if f.len() >= 2 && f.starts_with('F') => {
            let n: u32 = f[1..].parse().ok()?;
            if !(1..=12).contains(&n) {
                return None;
            }
            57 + n
        }
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Decode one control message; `None` for anything that is not mouse/keyboard input.
pub fn decode(msg_type: u8, body: &[u8]) -> Option<Event> {
    let button = |b: i32| match b {
        1 => Some(Button::Left),
        2 => Some(Button::Right),
        16 => Some(Button::Middle),
        32 => Some(Button::X1),
        64 => Some(Button::X2),
        _ => None,
    };
    Some(match msg_type {
        MOUSE_MOTION => {
            let m = MouseMotion::decode(body).ok()?;
            match (m.dx, m.dy) {
                (None, None) => MoveAbsolute { x: m.x?, y: m.y? },
                (dx, dy) => MoveRelative { dx: dx.unwrap_or(0), dy: dy.unwrap_or(0) },
            }
        }
        MOUSE_WHEEL => {
            let m = MouseWheel::decode(body).ok()?;
            let amount = m.amount.unwrap_or(1.0);
            let notch = (120.0 * amount) as i32;
            match m.direction {
                120 => Event::Wheel { vertical: notch, horizontal: 0 },
                -120 => Event::Wheel { vertical: -notch, horizontal: 0 },
                3 => Event::Wheel { vertical: 0, horizontal: -notch },
                4 => Event::Wheel { vertical: 0, horizontal: notch },
                _ => return None,
            }
        }
        MOUSE_DOWN => Event::Button { button: button(MouseButton::decode(body).ok()?.button)?, down: true },
        MOUSE_UP => Event::Button { button: button(MouseButton::decode(body).ok()?.button)?, down: false },
        KEY_DOWN => Event::Key { hid_usage: Key::decode(body).ok()?.scancode, down: true },
        KEY_UP => Event::Key { hid_usage: Key::decode(body).ok()?.scancode, down: false },
        _ => return None,
    })
}

use Event::{MoveAbsolute, MoveRelative};

/// USB HID usage -> (PS/2 set-1 scancode, extended).
pub fn hid_to_set1(usage: u32) -> Option<(u16, bool)> {
    const LETTERS: [u16; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, 0x10, 0x13,
        0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    Some(match usage {
        4..=29 => (LETTERS[(usage - 4) as usize], false),
        30..=38 => ((usage - 30 + 2) as u16, false), // 1..9
        39 => (0x0B, false),                         // 0
        40 => (0x1C, false),
        41 => (0x01, false),
        42 => (0x0E, false),
        43 => (0x0F, false),
        44 => (0x39, false),
        45 => (0x0C, false),
        46 => (0x0D, false),
        47 => (0x1A, false),
        48 => (0x1B, false),
        49 | 50 => (0x2B, false),
        51 => (0x27, false),
        52 => (0x28, false),
        53 => (0x29, false),
        54 => (0x33, false),
        55 => (0x34, false),
        56 => (0x35, false),
        57 => (0x3A, false),
        58..=67 => ((usage - 58 + 0x3B) as u16, false), // F1..F10
        68 => (0x57, false),
        69 => (0x58, false),
        70 => (0x37, true),
        71 => (0x46, false),
        72 => (0x45, false), // Pause (approximation)
        73 => (0x52, true),
        74 => (0x47, true),
        75 => (0x49, true),
        76 => (0x53, true),
        77 => (0x4F, true),
        78 => (0x51, true),
        79 => (0x4D, true),
        80 => (0x4B, true),
        81 => (0x50, true),
        82 => (0x48, true),
        83 => (0x45, false),
        84 => (0x35, true),
        85 => (0x37, false),
        86 => (0x4A, false),
        87 => (0x4E, false),
        88 => (0x1C, true),
        89 => (0x4F, false),
        90 => (0x50, false),
        91 => (0x51, false),
        92 => (0x4B, false),
        93 => (0x4C, false),
        94 => (0x4D, false),
        95 => (0x47, false),
        96 => (0x48, false),
        97 => (0x49, false),
        98 => (0x52, false),
        99 => (0x53, false),
        100 => (0x56, false),
        101 => (0x5D, true),
        224 => (0x1D, false),
        225 => (0x2A, false),
        226 => (0x38, false),
        227 => (0x5B, true),
        228 => (0x1D, true),
        229 => (0x36, false),
        230 => (0x38, true),
        231 => (0x5C, true),
        _ => return None,
    })
}

/// Injects events into the local desktop.
pub struct Injector {
    warned: bool,
}

impl Default for Injector {
    fn default() -> Self {
        Self::new()
    }
}

impl Injector {
    pub fn new() -> Self {
        Self { warned: false }
    }

    pub fn handle(&mut self, msg_type: u8, body: &[u8]) {
        if let Some(ev) = decode(msg_type, body) {
            debug!(?ev, "input");
            self.inject(ev);
        }
    }

    /// Press and release a key.
    pub fn tap_key(&mut self, hid_usage: u32) {
        self.inject(Event::Key { hid_usage, down: true });
        self.inject(Event::Key { hid_usage, down: false });
    }

    /// Type text as it is (any language), independent of the keyboard layout.
    #[cfg(windows)]
    pub fn type_text(&mut self, text: &str) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
        let mut inputs = Vec::new();
        for unit in text.encode_utf16() {
            for up in [false, true] {
                let mut flags = KEYEVENTF_UNICODE;
                if up {
                    flags |= KEYEVENTF_KEYUP;
                }
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: 0, wScan: unit, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
                });
            }
        }
        if !inputs.is_empty() {
            unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
        }
    }

    /// Type text (ASCII only on Linux: uinput has no Unicode input).
    #[cfg(not(windows))]
    pub fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            if let Some((usage, shift)) = ascii_to_hid(c) {
                if shift {
                    self.inject(Event::Key { hid_usage: 225, down: true });
                }
                self.tap_key(usage);
                if shift {
                    self.inject(Event::Key { hid_usage: 225, down: false });
                }
            }
        }
    }

    #[cfg(windows)]
    pub fn inject(&mut self, ev: Event) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

        let mouse = |dx: i32, dy: i32, data: i32, flags: u32| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
            },
        };
        let inputs: Vec<INPUT> = match ev {
            Event::MoveRelative { dx, dy } => vec![mouse(dx, dy, 0, MOUSEEVENTF_MOVE)],
            Event::MoveAbsolute { x, y } => {
                let ax = (x.clamp(0.0, 1.0) * 65535.0) as i32;
                let ay = (y.clamp(0.0, 1.0) * 65535.0) as i32;
                vec![mouse(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE)]
            }
            Event::Button { button, down } => {
                let (flags, data) = match (button, down) {
                    (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (Button::X1, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
                    (Button::X2, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
                };
                vec![mouse(0, 0, data, flags)]
            }
            Event::Wheel { vertical, horizontal } => {
                let mut v = Vec::new();
                if vertical != 0 {
                    v.push(mouse(0, 0, vertical, MOUSEEVENTF_WHEEL));
                }
                if horizontal != 0 {
                    v.push(mouse(0, 0, horizontal, MOUSEEVENTF_HWHEEL));
                }
                v
            }
            Event::Key { hid_usage, down } => {
                let Some((scan, extended)) = hid_to_set1(hid_usage) else {
                    debug!(hid_usage, "unmapped key");
                    return;
                };
                let mut flags = KEYEVENTF_SCANCODE;
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                vec![INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT { wVk: 0, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
                    },
                }]
            }
        };
        if inputs.is_empty() {
            return;
        }
        let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 && !self.warned {
            self.warned = true;
            tracing::warn!("SendInput was blocked (is a window of a higher-privileged program in front?)");
        }
    }

    #[cfg(target_os = "linux")]
    pub fn inject(&mut self, ev: Event) {
        linux::inject(self, ev)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn inject(&mut self, _ev: Event) {
        if !self.warned {
            self.warned = true;
            tracing::warn!("input injection is not supported on this platform");
        }
    }
}

pub mod gamepad;

#[cfg(target_os = "linux")]
mod linux;

/// US-layout ASCII -> (HID usage, needs shift).
#[cfg_attr(windows, allow(dead_code))]
fn ascii_to_hid(c: char) -> Option<(u32, bool)> {
    Some(match c {
        'a'..='z' => (c as u32 - 'a' as u32 + 4, false),
        'A'..='Z' => (c as u32 - 'A' as u32 + 4, true),
        '1'..='9' => (c as u32 - '1' as u32 + 30, false),
        '0' => (39, false),
        ' ' => (44, false),
        '\n' => (40, false),
        '\t' => (43, false),
        '-' => (45, false),
        '_' => (45, true),
        '=' => (46, false),
        '+' => (46, true),
        '[' => (47, false),
        '{' => (47, true),
        ']' => (48, false),
        '}' => (48, true),
        '\\' => (49, false),
        '|' => (49, true),
        ';' => (51, false),
        ':' => (51, true),
        '\'' => (52, false),
        '"' => (52, true),
        '`' => (53, false),
        '~' => (53, true),
        ',' => (54, false),
        '<' => (54, true),
        '.' => (55, false),
        '>' => (55, true),
        '/' => (56, false),
        '?' => (56, true),
        '!' => (30, true),
        '@' => (31, true),
        '#' => (32, true),
        '$' => (33, true),
        '%' => (34, true),
        '^' => (35, true),
        '&' => (36, true),
        '*' => (37, true),
        '(' => (38, true),
        ')' => (39, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_real_mouse_motion() {
        // From the live box (msg 54).
        let hex = "080115bf9a083a1d00000000200128ffffffffffffffffff01";
        let b: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        assert_eq!(decode(MOUSE_MOTION, &b), Some(Event::MoveRelative { dx: 1, dy: -1 }));
    }

    #[test]
    fn maps_keys() {
        assert_eq!(hid_to_set1(4), Some((0x1E, false))); // a
        assert_eq!(hid_to_set1(39), Some((0x0B, false))); // 0
        assert_eq!(hid_to_set1(82), Some((0x48, true))); // up
    }
}
