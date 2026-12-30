//! Keep the mouse pointer inside what is streamed (the window or the monitor)
//! while a box is streaming, so it never wanders off the TV picture.
//! Windows: ClipCursor, renewed every 300 ms (Windows drops the clip on some
//! focus changes, and the window may move). Linux: not available.

use steamlink_net::status::SharedStatus;

#[cfg(windows)]
pub fn spawn(status: SharedStatus) {
    use std::time::Duration;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;

    std::thread::Builder::new()
        .name("confine".into())
        .spawn(move || {
            let mut clipped = false;
            loop {
                std::thread::sleep(Duration::from_millis(300));
                let (want, window, display) = {
                    let s = status.lock().unwrap();
                    let streaming = s.session.as_ref().is_some_and(|x| x.phase == "streaming");
                    (s.confine && streaming, s.window, s.display)
                };
                let rect = if !want {
                    None
                } else if let Some(w) = window {
                    crate::sources::bounds(w as usize as _)
                } else {
                    steamlink_encode::displays::list().into_iter().find(|d| d.index == display).map(|d| RECT {
                        left: d.x,
                        top: d.y,
                        right: d.x + d.width as i32,
                        bottom: d.y + d.height as i32,
                    })
                };
                match rect {
                    Some(r) => {
                        unsafe { ClipCursor(&r) };
                        clipped = true;
                    }
                    None if clipped => {
                        unsafe { ClipCursor(std::ptr::null()) };
                        clipped = false;
                    }
                    None => {}
                }
            }
        })
        .expect("spawn confine thread");
}

#[cfg(not(windows))]
pub fn spawn(_status: SharedStatus) {}

/// Whether this platform can confine the pointer.
pub const SUPPORTED: bool = cfg!(windows);
