//! Tray icon: shows what the host is doing and opens the control panel in an
//! app window (the same page a phone gets). It opens by itself on the first
//! run (to name the computer) and when a box wants to pair.

use std::sync::Arc;
use std::time::{Duration, Instant};

use steamlink_net::status::SharedStatus;
use tokio::sync::Notify;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

/// Run the tray on its own thread. `quit` is notified when the user picks Quit.
pub fn spawn(status: SharedStatus, port: u16, quit: Arc<Notify>) {
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            if let Err(e) = run(status, port, quit) {
                tracing::warn!("no tray icon: {e}");
            }
        })
        .expect("spawn tray thread");
}

fn run(status: SharedStatus, port: u16, quit: Arc<Notify>) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    gtk::init()?;

    let state = MenuItem::new("Starting…", false, None);
    let open = MenuItem::new("Open control panel", true, None);
    let exit = MenuItem::new("Quit steamlink-host", true, None);
    let menu = Menu::new();
    menu.append_items(&[&state, &PredefinedMenuItem::separator(), &open, &PredefinedMenuItem::separator(), &exit])?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("steamlink-host")
        .with_icon(icon())
        .build()?;

    let url = format!("http://localhost:{port}");
    let mut last_text = String::new();
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    let mut opened_setup = false;
    let mut pairing_shown: Option<String> = None;
    let mut auto_opened: Option<Instant> = None;
    loop {
        pump();
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == open.id() {
                open_panel(&url);
            } else if ev.id == exit.id() {
                quit.notify_one();
                return Ok(());
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                open_panel(&url);
            }
        }
        if last_poll.elapsed() >= Duration::from_millis(700) {
            last_poll = Instant::now();
            let s = status.lock().unwrap().clone();
            let text = match (&s.session, &s.pairing_request) {
                (Some(x), _) if x.phase == "streaming" => format!("Streaming to {}", x.device),
                (Some(x), _) => format!("{}: {}", x.phase, x.device),
                (None, Some(who)) => format!("{who} wants to pair"),
                (None, None) if s.phone_request.is_some() => format!("{} asks for the panel", s.phone_request.as_deref().unwrap_or("A phone")),
                (None, None) => "Waiting for a Steam Link".into(),
            };
            if text != last_text {
                state.set_text(&text);
                let _ = tray.set_tooltip(Some(format!("{} · {text}", s.hostname)));
                last_text = text;
            }
            if s.setup_needed && !opened_setup {
                opened_setup = true;
                open_panel(&url);
            }
            // A box (PIN) or a phone (approval) wants to pair.
            let asking = s.pairing_request.clone().or(s.phone_request.clone());
            // Not more often than every 30 s: anyone on the network can ask.
            if asking.is_some() && asking != pairing_shown && auto_opened.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
                auto_opened = Some(Instant::now());
                open_panel(&url);
            }
            pairing_shown = asking;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Handle the window messages / GTK events the tray icon needs.
fn pump() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    #[cfg(target_os = "linux")]
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
}

/// Open the panel: as an app window (`--app`) when the default browser is
/// Edge or Chrome, otherwise in the default browser.
pub fn open_panel(url: &str) {
    use std::process::Command;
    tracing::info!(url, "opening the control panel");
    let app = format!("--app={url}");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let reg = |key: &str, value: Option<&str>| -> Option<String> {
            let mut c = Command::new("reg");
            c.args(["query", key]);
            match value {
                Some(v) => c.args(["/v", v]),
                None => c.arg("/ve"),
            };
            let out = c.creation_flags(CREATE_NO_WINDOW).output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.lines().find_map(|l| l.split_once("REG_SZ").map(|(_, v)| v.trim().to_owned()))
        };
        let prog_id = reg(r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice", Some("ProgId"))
            .unwrap_or_default();
        let exe = if prog_id.starts_with("MSEdgeHTM") {
            Some("msedge.exe")
        } else if prog_id.starts_with("ChromeHTML") {
            Some("chrome.exe")
        } else {
            None
        };
        let path = exe.and_then(|e| {
            reg(&format!(r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{e}"), None)
                .or_else(|| reg(&format!(r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{e}"), None))
        });
        if let Some(p) = path.filter(|p| std::path::Path::new(p.trim_matches('"')).exists()) {
            let browser = p.trim_matches('"');
            // Not with our own administrator rights, if we have them.
            let started = if crate::admin::is_admin() {
                crate::admin::start_as_user(&format!("{} {app}", crate::admin::quote(browser))).is_ok()
            } else {
                Command::new(browser).arg(&app).spawn().is_ok()
            };
            if started {
                return;
            }
        }
        // The default browser (explorer hands a URL to it).
        let _ = Command::new("explorer.exe").arg(url).spawn();
    }
    #[cfg(not(windows))]
    {
        let default = Command::new("xdg-settings")
            .args(["get", "default-web-browser"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase())
            .unwrap_or_default();
        let app_browser = ["google-chrome", "chromium", "microsoft-edge", "brave"].into_iter().find(|b| default.contains(b));
        if let Some(b) = app_browser {
            let bin = if b == "chromium" { "chromium" } else { b };
            if Command::new(bin).arg(&app).spawn().is_ok() {
                return;
            }
        }
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

/// A 32x32 rounded square in the panel's blue→violet gradient with a white "TV".
fn icon() -> Icon {
    const N: u32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Rounded square, radius 7.
            let r = 7.0;
            let cx = fx.clamp(r, N as f32 - r);
            let cy = fy.clamp(r, N as f32 - r);
            let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            let a = ((r - d + 0.5).clamp(0.0, 1.0) * 255.0) as u8;
            let t = (fx + fy) / (2.0 * N as f32);
            let (mut cr, mut cg, mut cb) = (lerp(0x3d, 0x7c, t), lerp(0x8b, 0x5c, t), lerp(0xfd, 0xff, t));
            // Screen outline 8..24 x 9..20 and a stand.
            let screen = (7..=24).contains(&x) && (8..=20).contains(&y) && !((9..=22).contains(&x) && (10..=18).contains(&y));
            let stand = (14..=17).contains(&x) && (21..=22).contains(&y) || (11..=20).contains(&x) && y == 23;
            if screen || stand {
                (cr, cg, cb) = (255, 255, 255);
            }
            rgba.extend([cr, cg, cb, a]);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("valid icon")
}

fn lerp(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t) as u8
}
