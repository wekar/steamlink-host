//! What can be streamed: the monitors and the open windows, with small
//! preview pictures for the panel (BMP, which every browser shows).
//!
//! Windows: top-level windows that are visible, not tool windows, not cloaked
//! (other virtual desktops, suspended UWP apps), with a title; previews with
//! PrintWindow (PW_RENDERFULLCONTENT, so GPU-drawn windows work too) and of
//! monitors with a screen copy. Linux/X11: `xprop` + `xwininfo`, no previews.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Window {
    /// HWND (Windows) or X11 window id.
    pub id: u64,
    pub title: String,
    /// Program (exe name / WM_CLASS).
    pub app: String,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
/// Longest side of a preview picture.
const THUMB: u32 = 320;

#[cfg_attr(not(windows), allow(dead_code))]
/// A 24-bit bottom-up BMP from top-down BGRA rows.
fn bmp(w: u32, h: u32, bgra: &[u8]) -> Vec<u8> {
    let row = (w * 3).div_ceil(4) * 4;
    let size = 54 + row * h;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        let start = out.len();
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            out.extend_from_slice(&bgra[i..i + 3]);
        }
        out.resize(start + row as usize, 0);
    }
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
fn thumb_size(w: u32, h: u32) -> (u32, u32) {
    let s = THUMB as f64 / w.max(h).max(1) as f64;
    (((w as f64 * s) as u32).max(1), ((h as f64 * s) as u32).max(1))
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use super::{Window, bmp, thumb_size};

    fn text(f: impl Fn(*mut u16, i32) -> i32) -> String {
        let mut buf = [0u16; 512];
        let n = f(buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }

    fn exe_name(hwnd: HWND) -> String {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return String::new();
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            if !ok {
                return String::new();
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            path.rsplit(['\\', '/']).next().unwrap_or("").trim_end_matches(".exe").trim_end_matches(".EXE").to_owned()
        }
    }

    pub fn bounds(hwnd: HWND) -> Option<RECT> {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let ok = unsafe {
            DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS as u32, &mut r as *mut RECT as *mut _, size_of::<RECT>() as u32) == 0
                || GetWindowRect(hwnd, &mut r) != 0
        };
        (ok && r.right > r.left && r.bottom > r.top).then_some(r)
    }

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
        let out = unsafe { &mut *(lparam as *mut Vec<Window>) };
        unsafe {
            if IsWindowVisible(hwnd) == 0 || !GetWindow(hwnd, GW_OWNER).is_null() {
                return 1;
            }
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0 {
                return 1;
            }
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut _, 4);
            if cloaked != 0 {
                return 1;
            }
        }
        let title = text(|p, n| unsafe { GetWindowTextW(hwnd, p, n) });
        let class = text(|p, n| unsafe { GetClassNameW(hwnd, p, n) });
        if title.trim().is_empty() || class == "Progman" || class == "WorkerW" || class == "Shell_TrayWnd" {
            return 1;
        }
        let Some(r) = bounds(hwnd) else { return 1 };
        out.push(Window {
            id: hwnd as usize as u64,
            title,
            app: exe_name(hwnd),
            width: (r.right - r.left) as u32,
            height: (r.bottom - r.top) as u32,
            minimized: unsafe { IsIconic(hwnd) } != 0,
        });
        1
    }

    pub fn windows() -> Vec<Window> {
        let mut out: Vec<Window> = Vec::new();
        unsafe { EnumWindows(Some(collect), &mut out as *mut Vec<Window> as LPARAM) };
        out
    }

    /// Copy `w`x`h` pixels with `draw` into a memory bitmap, shrink to a preview.
    fn capture(w: i32, h: i32, draw: impl FnOnce(HDC) -> bool) -> Option<Vec<u8>> {
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let full_dc = CreateCompatibleDC(screen);
            let full = CreateCompatibleBitmap(screen, w, h);
            let old_full = SelectObject(full_dc, full);
            let drawn = draw(full_dc);
            let (tw, th) = thumb_size(w as u32, h as u32);
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = tw as i32;
            info.bmiHeader.biHeight = -(th as i32); // top-down
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let thumb_dc = CreateCompatibleDC(screen);
            let thumb = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            let mut result = None;
            if drawn && !thumb.is_null() && !bits.is_null() {
                let old_thumb = SelectObject(thumb_dc, thumb);
                SetStretchBltMode(thumb_dc, HALFTONE);
                StretchBlt(thumb_dc, 0, 0, tw as i32, th as i32, full_dc, 0, 0, w, h, SRCCOPY);
                let px = std::slice::from_raw_parts(bits as *const u8, (tw * th * 4) as usize);
                result = Some(bmp(tw, th, px));
                SelectObject(thumb_dc, old_thumb);
            }
            if !thumb.is_null() {
                DeleteObject(thumb);
            }
            DeleteDC(thumb_dc);
            SelectObject(full_dc, old_full);
            DeleteObject(full);
            DeleteDC(full_dc);
            ReleaseDC(std::ptr::null_mut(), screen);
            result
        }
    }

    /// Bring a window to the front (restored if minimized): Desktop
    /// Duplication streams what is on the screen.
    pub fn focus(id: u64) {
        let hwnd = id as usize as HWND;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }

    pub fn window_thumb(id: u64) -> Option<Vec<u8>> {
        let hwnd = id as usize as HWND;
        if unsafe { IsWindow(hwnd) == 0 || IsIconic(hwnd) != 0 } {
            return None;
        }
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if unsafe { GetWindowRect(hwnd, &mut r) } == 0 || r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        capture(r.right - r.left, r.bottom - r.top, |dc| unsafe { PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT) != 0 })
    }

    pub fn monitor_thumb(x: i32, y: i32, w: u32, h: u32) -> Option<Vec<u8>> {
        capture(w as i32, h as i32, |dc| unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let ok = BitBlt(dc, 0, 0, w as i32, h as i32, screen, x, y, SRCCOPY) != 0;
            ReleaseDC(std::ptr::null_mut(), screen);
            ok
        })
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Window;

    fn xprop(args: &[&str]) -> String {
        std::process::Command::new("xprop")
            .args(args)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    /// The quoted strings of an xprop line: `NAME(TYPE) = "a", "b"`.
    fn quoted(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = line.split_once('=').map_or("", |(_, v)| v);
        while let Some(start) = rest.find('"') {
            let after = &rest[start + 1..];
            let mut s = String::new();
            let mut chars = after.char_indices();
            let mut end = after.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, n)) = chars.next() {
                            s.push(n);
                        }
                    }
                    '"' => {
                        end = i;
                        break;
                    }
                    c => s.push(c),
                }
            }
            out.push(s);
            rest = after.get(end + 1..).unwrap_or("");
        }
        out
    }

    pub fn windows() -> Vec<Window> {
        let root = xprop(&["-root", "_NET_CLIENT_LIST"]);
        let ids: Vec<u64> = root
            .split_once('#')
            .map_or("", |(_, v)| v)
            .split(',')
            .filter_map(|s| u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok())
            .collect();
        let mut out = Vec::new();
        for id in ids {
            let props = xprop(&["-id", &id.to_string(), "_NET_WM_NAME", "WM_NAME", "WM_CLASS", "_NET_WM_STATE"]);
            let line = |name: &str| props.lines().find(|l| l.starts_with(name)).unwrap_or("");
            let title = quoted(line("_NET_WM_NAME")).pop().or_else(|| quoted(line("WM_NAME")).pop()).unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }
            let app = quoted(line("WM_CLASS")).pop().unwrap_or_default();
            let minimized = line("_NET_WM_STATE").contains("_NET_WM_STATE_HIDDEN");
            let (width, height) = steamlink_encode::displays::window_size(id).unwrap_or((0, 0));
            out.push(Window { id, title, app, width, height, minimized });
        }
        out
    }

    pub fn window_thumb(_id: u64) -> Option<Vec<u8>> {
        None
    }

    /// X11 grabs the window itself (x11grab window_id), covered or not.
    pub fn focus(_id: u64) {}

    pub fn monitor_thumb(_x: i32, _y: i32, _w: u32, _h: u32) -> Option<Vec<u8>> {
        None
    }

    #[cfg(test)]
    #[test]
    fn xprop_strings() {
        assert_eq!(quoted(r#"WM_CLASS(STRING) = "firefox", "Firefox""#), vec!["firefox", "Firefox"]);
        assert_eq!(quoted(r#"_NET_WM_NAME(UTF8_STRING) = "a \"b\" c""#), vec![r#"a "b" c"#]);
    }
}

#[cfg(windows)]
pub use imp::bounds;
pub use imp::{focus, monitor_thumb, window_thumb, windows};

/// Wayland: windows are picked in the portal's dialog, not listed here.
pub fn wayland() -> bool {
    cfg!(target_os = "linux") && std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") && std::env::var("STEAMLINK_CAPTURE").as_deref() != Ok("x11")
}

#[cfg(test)]
mod tests {
    #[test]
    fn bmp_layout() {
        let px = [1u8, 2, 3, 255, 4, 5, 6, 255]; // 2x1
        let b = super::bmp(2, 1, &px);
        assert_eq!(&b[..2], b"BM");
        assert_eq!(b.len(), 54 + 8); // row padded to 8 bytes
        assert_eq!(&b[54..60], &[1, 2, 3, 4, 5, 6]);
    }
}
