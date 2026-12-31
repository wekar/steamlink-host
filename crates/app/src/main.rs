//! steamlink-host: PC host for the stock Steam Link firmware.

// Release builds with the tray are a window-less app on Windows (no console
// window); run from a terminal they still log there (see `init_logging`).
#![cfg_attr(all(windows, not(debug_assertions), feature = "tray"), windows_subsystem = "windows")]

mod access;
mod admin;
mod apps;
mod autostart;
mod confine;
mod prefs;
mod sources;
mod tls;
#[cfg(feature = "tray")]
mod tray;
mod web;

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use steamlink_net::discovery::HostInfo;
use steamlink_net::remote::{self, HostContext};
use steamlink_net::store::Store;
use steamlink_encode::{Encoder, FfmpegSource, VideoSettings};
use steamlink_net::stream::{self, AudioOut, BoxLink, StreamConfig};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "PC host for Steam Link devices (not affiliated with Valve)")]
struct Args {
    /// Name shown in the box's computer list (default: this computer's name).
    #[arg(long)]
    name: Option<String>,
    /// Where pairing keys are kept (default: the user's config dir).
    #[arg(long)]
    state: Option<PathBuf>,
    /// Also read PINs from this file (each time it changes). Useful when
    /// steamlink-host runs without a console.
    #[arg(long)]
    pin_file: Option<PathBuf>,
    /// Video encoder: nvenc, amf, qsv, vaapi or x264 (default: nvenc on Windows;
    /// on Linux nvenc with the NVIDIA driver, else vaapi, else x264).
    #[arg(long)]
    encoder: Option<Encoder>,
    /// Monitor to stream (0 = first; default: the one chosen on the panel).
    #[arg(long)]
    display: Option<u32>,
    /// Stream resolution.
    #[arg(long, default_value_t = 1920)]
    width: u32,
    #[arg(long, default_value_t = 1080)]
    height: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Forward error correction for video, in percent of extra packets
    /// (repairs lost packets without a hitch; 0 turns it off).
    #[arg(long, default_value_t = 5)]
    fec: u32,
    /// Wait for this process to end first (used when the host restarts itself).
    #[arg(long, hide = true)]
    wait_for: Option<u32>,
    /// How the Steam Link box is connected: wifi or cable (default: wifi, or
    /// the panel's choice). Sets the sending speed and the highest bitrate.
    #[arg(long)]
    link: Option<BoxLink>,
    /// Highest video bitrate in kbit/s (default: 10000 on wifi, 30000 on
    /// cable, or the panel's choice; at most 10000 / 60000).
    #[arg(long)]
    bitrate: Option<u32>,
    /// Lowest bitrate the dynamic bitrate may choose (below ~7.5 Mbit/s 1080p60 stutters).
    #[arg(long, default_value_t = 7500)]
    min_bitrate: u32,
    /// Keep the bitrate at --bitrate instead of following the network
    /// (Steam-style dynamic bitrate between --min-bitrate and --bitrate).
    #[arg(long)]
    fixed_bitrate: bool,
    /// Encoder backend: lavc (in-process FFmpeg libraries: IDR on demand,
    /// live bitrate changes), cli (an ffmpeg child process) or auto.
    #[arg(long, default_value = "auto")]
    backend: Backend,
    /// Folder with the FFmpeg DLLs (avcodec, avfilter, avutil) for the lavc backend.
    #[arg(long)]
    ffmpeg_dir: Option<PathBuf>,
    /// Frames between regular keyframes; 0 = only when the box lost data (like Steam).
    #[arg(long, default_value_t = 0)]
    gop: u32,
    /// lavc: encoder VBV buffer in frames at the peak rate (Steam: 1). Larger
    /// gives sharper keyframes but bigger bursts on the network.
    #[arg(long, default_value_t = 1.0)]
    vbv_frames: f32,
    /// lavc: slices per picture (Steam: 4).
    #[arg(long, default_value_t = 4)]
    slices: u32,
    /// lavc: encoder preset (default p4 for nvenc, superfast for x264).
    #[arg(long, default_value = "")]
    preset: String,
    /// Where the sound plays while streaming: box (TV only, PC muted),
    /// pc (PC only, the box gets picture only) or both (default: box, or the panel's choice).
    #[arg(long)]
    audio: Option<AudioOut>,
    /// Port of the web control panel (also used by `steamlink-host ctl ...`).
    #[arg(long, default_value_t = CONTROL_PORT)]
    control_port: u16,
    /// Open the control panel to the local network (e.g. for a phone).
    /// A phone must still be paired (approved on the PC) before it can use it.
    #[arg(long)]
    web_lan: bool,
    /// Send the sound as raw PCM (~1.5 Mbit/s) instead of Opus.
    #[arg(long)]
    raw_audio: bool,
    /// Serve the control panel on plain HTTP only (no HTTPS for phones).
    #[arg(long)]
    no_tls: bool,
    /// No tray icon (e.g. on a headless server).
    #[arg(long)]
    no_tray: bool,
    /// Path of the ffmpeg executable.
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: String,
}

const CONTROL_PORT: u16 = 27039;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Backend {
    Auto,
    Lavc,
    Cli,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    // `steamlink-host ctl <command...>`: send a command to the running host.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("ctl") {
        return web::ctl(CONTROL_PORT, &argv[2..]).await;
    }
    let args = Args::parse();
    if let Some(pid) = args.wait_for {
        admin::wait_for(pid);
    }
    // 1 ms timer resolution (Windows defaults to 15.6 ms), for packet pacing.
    // Per-monitor DPI awareness: real pixel coordinates for windows, monitors
    // and the pointer clip on scaled displays.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Media::timeBeginPeriod(1);
        // Ahead of whatever else keeps the PC busy (Steam does it too): a late
        // picture or sound is a hitch.
        use windows_sys::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};
        SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    #[cfg(target_os = "linux")]
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") {
        tracing::info!(
            "Wayland session: the screen is shared through the desktop portal (the first stream asks \
             which monitor to share). Needs the in-process encoder and gst-launch-1.0 with pipewiresrc."
        );
    }
    let store = Store::load_or_create(args.state.clone().unwrap_or_else(Store::default_path))?;
    tracing::info!(path = %store.path().display(), paired = store.devices.len(), "state loaded");
    let prefs = prefs::PrefsFile::load(store.path().with_file_name("settings.json"));
    if prefs.prefs.admin == Some(true) && !admin::is_admin() && args.wait_for.is_none() {
        match admin::restart(true) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!("not running as administrator: {e}"),
        }
    }
    let access = Arc::new(Mutex::new(access::Access::load(store.path().with_file_name("panel-access.json"))));
    let ca_path = store.path().with_file_name("panel-ca.json");
    // Command line flags first, then what was chosen on the panel, then defaults.
    let p = prefs.prefs.clone();
    let mut args = args;
    args.display = args.display.or(p.display);
    args.bitrate = args.bitrate.or(p.bitrate);
    args.audio = args.audio.or_else(|| p.audio.as_deref().and_then(|a| a.parse().ok()));
    args.encoder = args.encoder.or_else(|| p.encoder.as_deref().and_then(|e| e.parse().ok()));
    let display = args.display.unwrap_or(0);
    let link = args.link.or_else(|| p.link.as_deref().and_then(|l| l.parse().ok())).unwrap_or_default();
    let bitrate = args.bitrate.unwrap_or(link.default_kbps()).min(link.max_kbps());
    let audio_out = args.audio.unwrap_or(AudioOut::Box);
    let encoder = args.encoder.unwrap_or_else(default_encoder);
    let name = args.name.clone().or(p.name.clone()).unwrap_or_else(computer_name);
    let info = HostInfo::new(name, store.host_client_id);

    let (session_tx, session_rx) = mpsc::unbounded_channel();
    let (pin_tx, pin_rx) = mpsc::unbounded_channel();
    let status = Arc::new(Mutex::new(steamlink_net::status::HostStatus {
        hostname: info.hostname.clone(),
        setup_needed: args.name.is_none() && p.name.is_none(),
        audio: web::audio_name(audio_out).into(),
        encoder: encoder.name().into(),
        display,
        out_height: p.out_height.unwrap_or(0),
        fill: p.fill.unwrap_or(false),
        confine: p.confine.unwrap_or(false) && confine::SUPPORTED,
        link: link.name().into(),
        bitrate_max_kbps: bitrate,
        bitrate_kbps: bitrate,
        ..Default::default()
    }));
    let ctx = Arc::new(HostContext { info: Mutex::new(info), store: Mutex::new(store), sessions: session_tx, status: status.clone() });
    ctx.refresh_paired();

    spawn_stdin_pins(pin_tx.clone());
    if let Some(path) = args.pin_file.clone() {
        tokio::spawn(watch_pin_file(path, pin_tx.clone()));
    }

    let settings = VideoSettings {
        encoder,
        display,
        fps: args.fps,
        bitrate_kbps: bitrate,
        gop: args.gop,
        window: None,
        height: p.out_height.unwrap_or(0),
        fill: p.fill.unwrap_or(false),
        ffmpeg: args.ffmpeg.clone(),
    };
    let media = make_media(&args, settings);
    tracing::info!(audio = ?audio_out, %encoder, "audio output and encoder");
    let cfg = StreamConfig {
        width: args.width,
        height: args.height,
        audio_channels: 2,
        fec_percent: args.fec,
        bitrate_kbps: bitrate,
        link,
        adaptive_bitrate: !args.fixed_bitrate,
        min_bitrate_kbps: args.min_bitrate,
        opus_audio: !args.raw_audio,
    };
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    // Phones reach the panel only after pairing (see access.rs), so the network
    // bind is safe; it is still opt-in (--web-lan or the panel's switch).
    let lan = args.web_lan || p.web_lan == Some(true);
    let (lan_tx, lan_rx) = mpsc::unbounded_channel();
    let (inject_tx, mut inject_rx) = mpsc::unbounded_channel::<Inject>();
    let prefs = Arc::new(Mutex::new(prefs));
    tokio::spawn(launch_on_stream(status.clone(), prefs.clone()));
    confine::spawn(status.clone());
    #[cfg(windows)]
    tokio::spawn(follow_window(status.clone(), cmd_tx.clone()));
    let quit = Arc::new(tokio::sync::Notify::new());
    let panel = web::Panel {
        quit: quit.clone(),
        status: status.clone(),
        pins: pin_tx.clone(),
        commands: cmd_tx,
        inject: inject_tx.clone(),
        prefs,
        host: ctx.clone(),
        access,
        port: args.control_port,
        lan: false,
        lan_switch: lan_tx,
        tls: None,
    };
    // HTTPS is for phones; a panel only on localhost does not need it.
    let no_tls = args.no_tls;
    let make_tls = move || {
        if no_tls {
            return None;
        }
        let ips: Vec<std::net::IpAddr> = if_addrs::get_if_addrs().unwrap_or_default().into_iter().map(|i| i.ip()).filter(|ip| ip.is_ipv4()).collect();
        tls::setup(ca_path.clone(), &computer_name(), &ips)
    };
    tokio::spawn(web::serve(lan, lan_rx, make_tls, panel));
    // Input from the box and from the phone remote go to one injector thread.
    tokio::spawn(async move {
        while let Some(ev) = input_rx.recv().await {
            let _ = inject_tx.send(match ev {
                stream::InputEvent::Control { msg_type, body } => Inject::Box { msg_type, body },
                stream::InputEvent::Pad(p) => Inject::Pad(p),
            });
        }
    });
    let pad_status = status.clone();
    std::thread::spawn(move || {
        let mut injector = steamlink_input::Injector::new();
        let mut pads = steamlink_input::gamepad::Pads::new();
        let mut names = std::collections::BTreeMap::new();
        while let Some(cmd) = inject_rx.blocking_recv() {
            match cmd {
                Inject::Box { msg_type, body } => injector.handle(msg_type, &body),
                Inject::Command(c) => remote_command(&mut injector, &c),
                Inject::Pad(ev) => {
                    use steamlink_net::hid::PadEvent;
                    match ev {
                        PadEvent::Connected { device, name } => {
                            pads.connect(device, &name);
                            names.insert(device, name);
                        }
                        PadEvent::State { device, state } => {
                            pads.update(device, steamlink_input::gamepad::PadInput { buttons: state.buttons, axes: state.axes });
                            continue;
                        }
                        PadEvent::Removed { device } => {
                            pads.remove(device);
                            names.remove(&device);
                        }
                    }
                    let mut s = pad_status.lock().unwrap();
                    s.controllers = names.values().cloned().collect();
                    s.controller_problem = pads.problem.clone();
                }
            }
        }
    });

    #[cfg(feature = "tray")]
    if !args.no_tray {
        tray::spawn(status.clone(), args.control_port, quit.clone());
    }
    let r: anyhow::Result<()> = tokio::select! {
        _ = quit.notified() => {
            tracing::info!("quitting");
            Ok(())
        }
        r = remote::run(ctx, pin_rx) => r.map(drop).map_err(Into::into),
        r = stream::run(session_rx, media, cfg, input_tx, cmd_rx, status) => r.map(drop).map_err(Into::into),
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("stopping");
            Ok(())
        }
    };
    r
}

/// Log to the console; a window-less Windows build started without one
/// (from the tray / Explorer) logs to `steamlink-host.log` in the config dir.
fn init_logging() {
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE};
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if (h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE) && AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            let path = Store::default_path().with_file_name("steamlink-host.log");
            let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
            if let Ok(file) = std::fs::File::create(&path) {
                tracing_subscriber::fmt().with_env_filter(filter()).with_ansi(false).with_writer(Mutex::new(file)).init();
                return;
            }
        }
    }
    tracing_subscriber::fmt().with_env_filter(filter()).init();
}

/// The video/audio source: in-process FFmpeg libraries if they load, else the ffmpeg CLI.
fn make_media(args: &Args, mut settings: VideoSettings) -> Box<dyn stream::MediaSource> {
    let out = args.audio.unwrap_or(AudioOut::Box);
    let audio = out != AudioOut::Pc;
    let audio_on_pc = out != AudioOut::Box;
    if args.backend != Backend::Cli {
        let tuning = steamlink_encode::LavcTuning {
            vbv_frames: args.vbv_frames,
            slices: args.slices,
            preset: args.preset.clone(),
            ..Default::default()
        };
        match steamlink_encode::in_process_source(settings.clone(), tuning, args.ffmpeg_dir.as_deref(), audio, audio_on_pc) {
            Ok(m) => {
                tracing::info!("encoder backend: in-process FFmpeg");
                // Find out which encoders this PC can use, before the panel asks.
                std::thread::spawn(|| steamlink_encode::Encoder::support());
                return m;
            }
            Err(e) if args.backend == Backend::Lavc => tracing::error!("cannot use the lavc backend: {e}"),
            Err(e) => tracing::warn!("in-process FFmpeg unavailable ({e}), using the ffmpeg CLI"),
        }
    }
    // The CLI cannot make an IDR on demand: keep a regular keyframe every second.
    if settings.gop == 0 {
        settings.gop = settings.fps;
    }
    let mut m = FfmpegSource::new(settings);
    m.audio = audio;
    m.audio_on_pc = audio_on_pc;
    tracing::info!("encoder backend: ffmpeg CLI");
    Box::new(m)
}

/// Start the chosen application each time a box starts streaming.
async fn launch_on_stream(status: steamlink_net::status::SharedStatus, prefs: Arc<Mutex<prefs::PrefsFile>>) {
    let mut was_streaming = false;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let streaming = status.lock().unwrap().session.as_ref().is_some_and(|s| s.phase == "streaming");
        if streaming && !was_streaming {
            let app = prefs.lock().unwrap().prefs.launch_app.clone();
            if let Some(app) = app {
                if let Err(e) = apps::launch(&app) {
                    tracing::warn!(app, "{e}");
                }
            }
        }
        was_streaming = streaming;
    }
}

/// Windows: the streamed window is cut out of the monitor picture, so follow it
/// when it moves or changes size; when it is closed, go back to the monitor.
#[cfg(windows)]
async fn follow_window(status: steamlink_net::status::SharedStatus, commands: mpsc::UnboundedSender<stream::Command>) {
    let mut last: Option<(u64, (i32, i32, u32, u32))> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (window, height, fill, display) = {
            let s = status.lock().unwrap();
            (s.window, s.out_height, s.fill, s.display)
        };
        let Some(w) = window else {
            last = None;
            continue;
        };
        if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(w as usize as _) } != 0 {
            continue; // Windows does not draw it: the picture stands still until it is opened
        }
        match steamlink_encode::displays::window_rect(w) {
            Some(mut rect) => {
                if steamlink_encode::lavc::window_by(w) != steamlink_encode::lavc::WindowBy::Crop {
                    (rect.0, rect.1) = (0, 0); // captured wherever it is: only its size counts
                }
                if let Some((lw, lrect)) = last
                    && lw == w
                    && lrect != rect
                {
                    tracing::info!(?rect, "the streamed window changed");
                    let _ = commands.send(stream::Command::SetCapture(stream::CaptureSettings { window: Some(w), height, fill }));
                }
                last = Some((w, rect));
            }
            None => {
                tracing::info!("the streamed window is gone, back to the monitor");
                {
                    let mut s = status.lock().unwrap();
                    (s.window, s.window_title) = (None, None);
                }
                let _ = commands.send(stream::Command::SetDisplay(display));
                last = None;
            }
        }
    }
}

/// Something for the input injector.
pub enum Inject {
    /// An input message from the box.
    Box { msg_type: u8, body: Vec<u8> },
    /// A phone remote command (see `web::remote_socket`).
    Command(String),
    /// A game controller on the box.
    Pad(steamlink_net::hid::PadEvent),
}

fn remote_command(inj: &mut steamlink_input::Injector, cmd: &str) {
    use steamlink_input::{Button, Event};
    let (op, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
    let mut nums = rest.split_whitespace().map(|n| n.parse::<i32>().unwrap_or(0));
    let button = |b: &str| match b {
        "r" => Button::Right,
        "m" => Button::Middle,
        _ => Button::Left,
    };
    match op {
        "m" => inj.inject(Event::MoveRelative { dx: nums.next().unwrap_or(0), dy: nums.next().unwrap_or(0) }),
        "w" => inj.inject(Event::Wheel { vertical: nums.next().unwrap_or(0), horizontal: nums.next().unwrap_or(0) }),
        "b" => {
            let (b, state) = rest.split_once(' ').unwrap_or((rest, ""));
            inj.inject(Event::Button { button: button(b), down: state == "down" });
        }
        "c" => {
            inj.inject(Event::Button { button: button(rest), down: true });
            inj.inject(Event::Button { button: button(rest), down: false });
        }
        "t" => inj.type_text(rest),
        "k" => match steamlink_input::key_by_name(rest) {
            Some(k) => inj.tap_key(k),
            None => tracing::debug!(key = rest, "unknown remote key"),
        },
        _ => tracing::debug!(cmd, "unknown remote command"),
    }
}

fn spawn_stdin_pins(tx: mpsc::UnboundedSender<String>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if !line.trim().is_empty() && tx.send(line).is_err() {
                break;
            }
        }
    });
}

async fn watch_pin_file(path: PathBuf, tx: mpsc::UnboundedSender<String>) {
    let mut last = std::fs::read_to_string(&path).ok();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = std::fs::read_to_string(&path).ok();
        if now != last {
            if let Some(pin) = now.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                let _ = tx.send(pin.to_owned());
            }
            last = now;
        }
    }
}

fn default_encoder() -> Encoder {
    if cfg!(windows) || std::path::Path::new("/proc/driver/nvidia/version").exists() {
        Encoder::Nvenc
    } else if std::path::Path::new("/dev/dri/renderD128").exists() {
        Encoder::Vaapi
    } else {
        Encoder::X264
    }
}

fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_owned()))
        .unwrap_or_else(|| "steamlink-host".into())
}
