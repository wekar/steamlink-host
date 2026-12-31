//! What can be streamed: the monitors and the open windows, with small
//! preview pictures for the panel (BMP, which every browser shows).
//!
//! Windows: top-level windows that are visible, not tool windows, not cloaked
//! (other virtual desktops, suspended UWP apps), with a title; previews with
//! PrintWindow (PW_RENDERFULLCONTENT, so GPU-drawn windows work too) and of
//! monitors with a screen copy. Linux/X11: `xprop` + `xwininfo`, no previews.
//!
//! The phone's Screen view gets bigger JPEG pictures of what is picked to
//! stream (`screen_rect` + `screen_jpeg`), with the mouse pointer drawn in.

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
    use windows_sys::Win32::Foundation::POINT;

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
        let (tw, th) = thumb_size(w as u32, h as u32);
        capture_scaled(w, h, tw, th, draw).map(|px| bmp(tw, th, &px))
    }

    /// Copy `w`x`h` pixels with `draw` into a memory bitmap, shrink it to
    /// `tw`x`th`: top-down BGRA rows.
    fn capture_scaled(w: i32, h: i32, tw: u32, th: u32, draw: impl FnOnce(HDC) -> bool) -> Option<Vec<u8>> {
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let full_dc = CreateCompatibleDC(screen);
            let full = CreateCompatibleBitmap(screen, w, h);
            let old_full = SelectObject(full_dc, full);
            let drawn = draw(full_dc);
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
                result = Some(px.to_vec());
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

    /// Draw the mouse pointer into `dc`, which holds the desktop from (`x`, `y`).
    unsafe fn draw_cursor(dc: HDC, x: i32, y: i32) {
        unsafe {
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = size_of::<CURSORINFO>() as u32;
            if GetCursorInfo(&mut ci) == 0 || ci.flags & CURSOR_SHOWING == 0 || ci.hCursor.is_null() {
                return;
            }
            let mut ii: ICONINFO = std::mem::zeroed();
            let (hx, hy) = if GetIconInfo(ci.hCursor as HICON, &mut ii) != 0 {
                if !ii.hbmMask.is_null() {
                    DeleteObject(ii.hbmMask as _);
                }
                if !ii.hbmColor.is_null() {
                    DeleteObject(ii.hbmColor as _);
                }
                (ii.xHotspot as i32, ii.yHotspot as i32)
            } else {
                (0, 0)
            };
            let POINT { x: px, y: py } = ci.ptScreenPos;
            DrawIconEx(dc, px - x - hx, py - y - hy, ci.hCursor as HICON, 0, 0, 0, std::ptr::null_mut(), DI_NORMAL);
        }
    }

    /// The screen area at (`x`, `y`), `w`x`h`, with the pointer, scaled to fit
    /// `max` pixels on the longer side (never up): (width, height, BGRA).
    pub fn screen_pixels(x: i32, y: i32, w: u32, h: u32, max: u32) -> Option<(u32, u32, Vec<u8>)> {
        let s = (max as f64 / w.max(h).max(1) as f64).min(1.0);
        let (tw, th) = (((w as f64 * s) as u32).max(1), ((h as f64 * s) as u32).max(1));
        let px = capture_scaled(w as i32, h as i32, tw, th, |dc| unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let ok = BitBlt(dc, 0, 0, w as i32, h as i32, screen, x, y, SRCCOPY) != 0;
            ReleaseDC(std::ptr::null_mut(), screen);
            if ok {
                draw_cursor(dc, x, y);
            }
            ok
        })?;
        Some((tw, th, px))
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

    /// Wayland: the portal's picture (the monitor picked in its dialog).
    /// X11: a copy of the root window with the pointer drawn in.
    pub fn screen_pixels(x: i32, y: i32, w: u32, h: u32, max: u32) -> Option<(u32, u32, Vec<u8>)> {
        if steamlink_encode::portal_capture() {
            let (pw, ph, px) = steamlink_encode::portal_snapshot()?;
            return Some(super::fit(pw, ph, &px, max));
        }
        x11_pixels(x, y, w, h).map(|px| super::fit(w, h, &px, max))
    }

    #[cfg(target_os = "linux")]
    fn x11_pixels(x: i32, y: i32, w: u32, h: u32) -> Option<Vec<u8>> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xfixes::ConnectionExt as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let img = conn.get_image(ImageFormat::Z_PIXMAP, root, x as i16, y as i16, w as u16, h as u16, !0).ok()?.reply().ok()?;
        // 24-bit colour in 32-bit pixels, little-endian = BGRx.
        let bpp = conn.setup().pixmap_formats.iter().find(|f| f.depth == img.depth).map_or(0, |f| f.bits_per_pixel);
        if bpp != 32 || img.data.len() < (w * h * 4) as usize {
            return None;
        }
        let mut px = img.data;
        // The pointer: XFixes gives its picture as premultiplied ARGB.
        let cursor = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|_| conn.xfixes_get_cursor_image().ok())
            .and_then(|c| c.reply().ok());
        if let Some(c) = cursor {
            let (cx, cy) = (c.x as i32 - c.xhot as i32 - x, c.y as i32 - c.yhot as i32 - y);
            for j in 0..c.height as i32 {
                for i in 0..c.width as i32 {
                    let (dx, dy) = (cx + i, cy + j);
                    if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 {
                        continue;
                    }
                    let argb = c.cursor_image[(j * c.width as i32 + i) as usize];
                    let a = argb >> 24;
                    if a == 0 {
                        continue;
                    }
                    let d = ((dy as u32 * w + dx as u32) * 4) as usize;
                    for (k, shift) in [(0, 0), (1, 8), (2, 16)] {
                        let src = (argb >> shift) & 0xff;
                        px[d + k] = (src + px[d + k] as u32 * (255 - a) / 255).min(255) as u8;
                    }
                }
            }
        }
        Some(px)
    }

    #[cfg(not(target_os = "linux"))]
    fn x11_pixels(_x: i32, _y: i32, _w: u32, _h: u32) -> Option<Vec<u8>> {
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

#[cfg_attr(windows, allow(dead_code))]
/// Shrink BGRx pixels to fit `max` on the longer side (averaging each
/// block; never larger): (width, height, pixels).
fn fit(w: u32, h: u32, px: &[u8], max: u32) -> (u32, u32, Vec<u8>) {
    let k = (max as f64 / w.max(h).max(1) as f64).min(1.0);
    let (tw, th) = (((w as f64 * k) as u32).max(1), ((h as f64 * k) as u32).max(1));
    if (tw, th) == (w, h) {
        return (w, h, px[..(w * h * 4) as usize].to_vec());
    }
    let mut out = vec![0u8; (tw * th * 4) as usize];
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            let mut sum = [0u32; 3];
            for y in y0..y1 {
                let row = &px[((y * w + x0) * 4) as usize..((y * w + x1) * 4) as usize];
                for p in row.chunks_exact(4) {
                    sum[0] += p[0] as u32;
                    sum[1] += p[1] as u32;
                    sum[2] += p[2] as u32;
                }
            }
            let n = (y1 - y0) * (x1 - x0);
            let o = ((ty * tw + tx) * 4) as usize;
            out[o..o + 3].copy_from_slice(&[(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]);
            out[o + 3] = 255;
        }
    }
    (tw, th, out)
}

/// What is picked to stream, in desktop pixels (x, y, width, height): the
/// window, else the monitor (else the primary one).
pub fn screen_rect(window: Option<u64>, display: u32) -> Option<(i32, i32, u32, u32)> {
    #[cfg(windows)]
    if let Some(r) = window.and_then(|w| imp::bounds(w as usize as _)) {
        return Some((r.left, r.top, (r.right - r.left) as u32, (r.bottom - r.top) as u32));
    }
    #[cfg(not(windows))]
    if let Some(r) = window.and_then(steamlink_encode::displays::window_rect) {
        return Some(r);
    }
    let all = steamlink_encode::displays::list();
    all.iter()
        .find(|d| d.index == display)
        .or_else(|| all.iter().find(|d| d.primary))
        .or(all.first())
        .map(|d| (d.x, d.y, d.width, d.height))
}

/// A JPEG of the screen area, at most `max` pixels on the longer side.
pub fn screen_jpeg(x: i32, y: i32, w: u32, h: u32, max: u32) -> Option<Vec<u8>> {
    let (tw, th, px) = imp::screen_pixels(x, y, w, h, max)?;
    let mut out = Vec::with_capacity(px.len() / 10);
    jpeg_encoder::Encoder::new(&mut out, 70).encode(&px, tw as u16, th as u16, jpeg_encoder::ColorType::Bgra).ok()?;
    Some(out)
}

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

    #[test]
    fn fit_averages() {
        // 4x2 -> 2x1: each output pixel is the mean of a 2x2 block.
        let mut px = Vec::new();
        for v in [0u8, 100, 200, 40, 20, 100, 0, 80] {
            px.extend_from_slice(&[v, v, v, 0]);
        }
        let (w, h, out) = super::fit(4, 2, &px, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(out[0], 55); // (0+100+20+100)/4
        assert_eq!(out[4], 80); // (200+40+0+80)/4
        // Never larger.
        assert_eq!(super::fit(4, 2, &px, 100).0, 4);
    }
}
