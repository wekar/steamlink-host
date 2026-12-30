//! The monitors that can be streamed. Windows: numbered like ffmpeg's
//! `ddagrab=output_idx` (the outputs of the first DXGI adapter). Linux (X11):
//! the monitors `xrandr --listmonitors` reports, as rectangles of the X screen.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Display {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
}

#[cfg(windows)]
pub fn list() -> Vec<Display> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let Ok(adapter) = factory.EnumAdapters1(0) else { return out };
        let mut i = 0;
        while let Ok(output) = adapter.EnumOutputs(i) {
            if let Ok(d) = output.GetDesc() {
                let r = d.DesktopCoordinates;
                let name = String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0').trim_start_matches(r"\\.\").to_owned();
                out.push(Display {
                    index: i,
                    name,
                    width: (r.right - r.left) as u32,
                    height: (r.bottom - r.top) as u32,
                    x: r.left,
                    y: r.top,
                    primary: r.left == 0 && r.top == 0,
                });
            }
            i += 1;
        }
    }
    out
}

/// The HMONITOR of a monitor from [`list`] (for Windows.Graphics.Capture).
#[cfg(windows)]
pub fn hmonitor(index: u32) -> Option<u64> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
    let d = list().into_iter().find(|d| d.index == index)?;
    let h = unsafe { MonitorFromPoint(POINT { x: d.x + d.width as i32 / 2, y: d.y + d.height as i32 / 2 }, MONITOR_DEFAULTTONULL) };
    (!h.is_invalid()).then_some(h.0 as usize as u64)
}

#[cfg(not(windows))]
pub fn hmonitor(_index: u32) -> Option<u64> {
    None
}

/// Where a window is on the desktop as it is seen (without the invisible
/// resize border / shadow), in physical pixels: x, y, width, height.
#[cfg(windows)]
pub fn window_rect(hwnd: u64) -> Option<(i32, i32, u32, u32)> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let hwnd = HWND(hwnd as usize as *mut core::ffi::c_void);
    let mut r = RECT::default();
    let dwm = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut core::ffi::c_void, size_of::<RECT>() as u32)
    };
    if dwm.is_err() {
        unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    (w > 0 && h > 0).then_some((r.left, r.top, w as u32, h as u32))
}

#[cfg(windows)]
pub fn window_size(hwnd: u64) -> Option<(u32, u32)> {
    window_rect(hwnd).map(|(_, _, w, h)| (w, h))
}

/// Where an X11 window is (`xwininfo -id`): x, y, width, height.
#[cfg(not(windows))]
pub fn window_rect(id: u64) -> Option<(i32, i32, u32, u32)> {
    let out = std::process::Command::new("xwininfo").args(["-id", &id.to_string()]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |name: &str| text.lines().find_map(|l| l.trim().strip_prefix(name)).and_then(|v| v.trim().parse::<i64>().ok());
    let (w, h) = (field("Width:")?, field("Height:")?);
    let (x, y) = (field("Absolute upper-left X:").unwrap_or(0), field("Absolute upper-left Y:").unwrap_or(0));
    (w > 0 && h > 0).then_some((x as i32, y as i32, w as u32, h as u32))
}

#[cfg(not(windows))]
pub fn window_size(id: u64) -> Option<(u32, u32)> {
    window_rect(id).map(|(_, _, w, h)| (w, h))
}

#[cfg(not(windows))]
pub fn list() -> Vec<Display> {
    let Ok(out) = std::process::Command::new("xrandr").arg("--listmonitors").output() else {
        return Vec::new();
    };
    parse_xrandr(&String::from_utf8_lossy(&out.stdout))
}

/// Parses `xrandr --listmonitors`:
/// ` 0: +*DP-1 1920/527x1080/296+0+0  DP-1`
#[cfg_attr(windows, allow(dead_code))]
fn parse_xrandr(text: &str) -> Vec<Display> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let mut parts = line.split_whitespace();
        let (Some(idx), Some(name), Some(geo)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let Ok(index) = idx.trim_end_matches(':').parse::<u32>() else { continue };
        let primary = name.contains('*');
        let name = name.trim_start_matches(['+', '*']).to_owned();
        // WIDTH/mm x HEIGHT/mm +X +Y
        let num = |s: &str| s.split('/').next().and_then(|n| n.parse::<i64>().ok());
        let Some((w, rest)) = geo.split_once('x') else { continue };
        let mut it = rest.splitn(3, '+');
        let (Some(h), Some(x), Some(y)) = (it.next(), it.next(), it.next()) else { continue };
        let (Some(w), Some(h), Ok(x), Ok(y)) = (num(w), num(h), x.parse::<i32>(), y.parse::<i32>()) else { continue };
        out.push(Display { index, name, width: w as u32, height: h as u32, x, y, primary });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn xrandr_monitors() {
        let m = super::parse_xrandr("Monitors: 2\n 0: +*DP-1 1920/527x1080/296+0+0  DP-1\n 1: +HDMI-1 1280/338x1024/270+1920+0  HDMI-1\n");
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].width, m[0].height, m[0].x, m[0].primary), (1920, 1080, 0, true));
        assert_eq!((m[1].name.as_str(), m[1].width, m[1].height, m[1].x, m[1].y), ("HDMI-1", 1280, 1024, 1920, 0));
    }
}
