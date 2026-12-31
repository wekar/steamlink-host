//! What the host is doing right now, for the web panel.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

#[derive(Debug, Clone, Default, Serialize)]
pub struct HostStatus {
    pub hostname: String,
    /// No name was chosen yet: the panel shows its first-run screen.
    pub setup_needed: bool,
    /// "box", "pc" or "both".
    pub audio: String,
    /// A box is showing a PIN and waits for it to be typed here.
    pub pairing_request: Option<String>,
    /// Result of the last pairing attempt, for the panel to show.
    pub pairing_message: Option<String>,
    pub paired: Vec<String>,
    pub session: Option<SessionStatus>,
    /// Video encoder: nvenc, amf, qsv, vaapi or x264.
    pub encoder: String,
    /// Monitor being streamed (index from the display list).
    pub display: u32,
    /// A window is streamed instead of the monitor (its id and title).
    pub window: Option<u64>,
    pub window_title: Option<String>,
    /// Output height (0 = the source's own size) and fill (crop to 16:9).
    pub out_height: u32,
    pub fill: bool,
    /// Keep the mouse pointer inside the streamed monitor/window.
    pub confine: bool,
    /// How the box is connected: "wifi" or "cable".
    pub link: String,
    /// Encoder bitrate right now (adaptive).
    pub bitrate_kbps: u32,
    /// The limit set on the panel.
    pub bitrate_max_kbps: u32,
    /// Game controllers on the box, by name.
    pub controllers: Vec<String>,
    /// Why controllers do not work (e.g. ViGEmBus missing).
    pub controller_problem: Option<String>,
    /// A phone waits for approval to use the control panel (its name).
    pub phone_request: Option<String>,
    /// A phone remote is connected.
    pub remote_active: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionStatus {
    pub box_ip: String,
    pub device: String,
    /// "connecting", "authenticated", "negotiated", "streaming", "network test".
    pub phase: String,
    pub width: u32,
    pub height: u32,
    pub video_frames: u64,
    pub video_bytes: u64,
    /// Video packets the box reported lost.
    pub packets_lost: u64,
    /// Pictures the box could not rebuild (each is a short hitch).
    pub frames_lost: u64,
    /// Unix time the session started.
    pub started: u64,
}

pub type SharedStatus = Arc<Mutex<HostStatus>>;

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
