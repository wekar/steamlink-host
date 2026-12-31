//! Wayland screen capture: the desktop portal's ScreenCast + PipeWire.
//!
//! 1. The portal (`org.freedesktop.portal.ScreenCast`, through ashpd) asks the
//!    user once which monitor to share; its restore token is kept in
//!    `~/.config/steamlink-host/portal-token`, so later streams start without
//!    the dialog. The cursor is drawn into the picture (`EMBEDDED`).
//! 2. `gst-launch-1.0` reads the PipeWire stream (`pipewiresrc`, packages
//!    gstreamer1.0-pipewire + gstreamer1.0-tools) and writes fixed-size BGRx
//!    frames at a fixed rate to a pipe.
//! 3. The in-process encoder reads that pipe as `rawvideo` (see
//!    `LavcSource::capture`), the same pixels x11grab gives.
//!
//! The phone's Screen view uses [`snapshot`]: a second portal session with its
//! own restore token (so it never uses up the stream's), started on the
//! first picture asked for and closed 10 s after the last one.
//!
//! Set `STEAMLINK_CAPTURE=x11` to use x11grab anyway (XWayland only sees X11
//! windows), or `STEAMLINK_CAPTURE=portal` to force the portal.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use tracing::{info, warn};

/// Capture through the portal instead of x11grab?
pub fn wanted() -> bool {
    match std::env::var("STEAMLINK_CAPTURE").as_deref() {
        Ok("portal") => true,
        Ok("x11") => false,
        _ => std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland"),
    }
}

/// A running portal capture: frames come out of [`WaylandCapture::fd`].
pub struct WaylandCapture {
    child: Child,
    stdout: ChildStdout,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    /// Size of the frames in the pipe.
    pub size: (u32, u32),
}

impl WaylandCapture {
    /// Start sharing a monitor, or with `window` a window (picked in the
    /// portal's dialog each time). The picture is cropped/scaled like
    /// [`crate::picture::geometry`]; `max` is the largest the box takes.
    pub fn start(fps: u32, max: (u32, u32), window: bool, height: u32, fill: bool) -> Result<Self, String> {
        Self::start_with(fps, window, token_path(window), move |portal_size| {
            let g = crate::picture::geometry(portal_size.unwrap_or(max), height, fill, max);
            (g.size, g.cropped().then_some(g.crop))
        })
    }

    /// `layout`: from the portal's picture size, the frame size and an
    /// optional crop (left, top, right, bottom).
    #[allow(clippy::type_complexity)]
    fn start_with(
        fps: u32,
        window: bool,
        token_file: PathBuf,
        layout: impl FnOnce(Option<(u32, u32)>) -> ((u32, u32), Option<(u32, u32, u32, u32)>),
    ) -> Result<Self, String> {
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("portal".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => return drop(ready_tx.send(Err(format!("no runtime for the portal: {e}")))),
                };
                rt.block_on(async move {
                    match portal(window, token_file).await {
                        Ok((session, fd, node, size)) => {
                            let _ = ready_tx.send(Ok((fd, node, size)));
                            // Keep the session open while the capture runs.
                            let _ = stop_rx.await;
                            let _ = session.close().await;
                        }
                        Err(e) => drop(ready_tx.send(Err(e))),
                    }
                });
            })
            .map_err(|e| e.to_string())?;
        // The user may have to pick a monitor in the portal's dialog first.
        let (fd, node, portal_size) = match ready_rx.recv_timeout(Duration::from_secs(120)) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("the screen sharing dialog was not answered".into()),
        };
        let (size, crop) = layout(portal_size);
        info!(node, ?portal_size, ?size, window, "portal screen capture");
        let crop = match crop {
            Some((l, t, r, b)) => format!("! videocrop left={l} top={t} right={r} bottom={b} "),
            None => String::new(),
        };
        let pipeline = format!(
            "pipewiresrc fd=3 path={node} always-copy=true do-timestamp=true ! videorate ! video/x-raw,framerate={fps}/1 \
             {crop}! videoconvert ! videoscale ! video/x-raw,format=BGRx,width={w},height={h} ! fdsink fd=1 sync=false",
            w = size.0,
            h = size.1
        );
        let raw: RawFd = fd.as_raw_fd();
        let mut cmd = Command::new("gst-launch-1.0");
        cmd.arg("-q").args(pipeline.split_whitespace()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        // The PipeWire remote becomes the child's fd 3 (dup2 also clears close-on-exec).
        unsafe {
            cmd.pre_exec(move || if libc::dup2(raw, 3) < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start gst-launch-1.0 ({e}); install gstreamer1.0-tools and gstreamer1.0-pipewire"))?;
        drop(fd); // the child has its copy
        let stdout = child.stdout.take().ok_or("no pipe from gst-launch-1.0")?;
        Ok(Self { child, stdout, stop: Some(stop_tx), thread: Some(thread), size })
    }

    /// The pipe the BGRx frames arrive on (for FFmpeg's `pipe:<fd>`).
    pub fn fd(&self) -> RawFd {
        self.stdout.as_raw_fd()
    }
}

impl Drop for WaylandCapture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn token_path(window: bool) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("steamlink-host").join(if window { "portal-token-window" } else { "portal-token" })
}

type PortalResult = (ashpd::desktop::Session<Screencast>, OwnedFd, u32, Option<(u32, u32)>);

async fn portal(window: bool, token_file: PathBuf) -> Result<PortalResult, String> {
    let e = |what: &str| {
        let what = what.to_owned();
        move |err: ashpd::Error| format!("screen sharing portal: {what}: {err}")
    };
    // A window is picked anew each time (the user chose "pick a window").
    let token = if window {
        None
    } else {
        std::fs::read_to_string(&token_file).ok().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
    };
    let proxy = Screencast::new().await.map_err(e("not available"))?;
    let session = proxy.create_session(Default::default()).await.map_err(e("create session"))?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(if window { SourceType::WINDOW } else { SourceType::MONITOR })
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await
        .map_err(e("select sources"))?
        .response()
        .map_err(e("select sources"))?;
    let streams = proxy
        .start(&session, None, Default::default())
        .await
        .map_err(e("start"))?
        .response()
        .map_err(e("start (was sharing refused?)"))?;
    if let Some(t) = streams.restore_token() {
        if let Some(dir) = token_file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(err) = std::fs::write(&token_file, t) {
            warn!("cannot save the portal token: {err}");
        } else {
            steamlink_net::store::restrict(&token_file);
        }
    }
    let stream = streams.streams().first().ok_or("screen sharing portal: no stream")?;
    let node = stream.pipe_wire_node_id();
    let size = stream.size().filter(|&(w, h)| w > 0 && h > 0).map(|(w, h)| (w as u32, h as u32));
    let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await.map_err(e("open PipeWire"))?;
    Ok((session, fd, node, size))
}

/// Longest side of the Screen view's pictures.
const SNAP_MAX: u32 = 1280;
/// The capture stops this long after the last picture was asked for.
const SNAP_IDLE: Duration = Duration::from_secs(10);
/// After a failed start (dialog refused), wait this long before asking again.
const SNAP_RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Snap {
    latest: Mutex<Option<(u32, u32, Arc<Vec<u8>>)>>,
    last_use: Mutex<Option<Instant>>,
    failed: Mutex<Option<Instant>>,
    running: AtomicBool,
}

static SNAP: OnceLock<Arc<Snap>> = OnceLock::new();

/// The newest picture of the screen for the phone's Screen view (BGRx, at
/// most `SNAP_MAX` on the longer side), or None while the capture starts.
/// The first call opens the portal (the PC may show its dialog once).
pub fn snapshot() -> Option<(u32, u32, Vec<u8>)> {
    let s = SNAP.get_or_init(Default::default).clone();
    *s.last_use.lock().unwrap() = Some(Instant::now());
    let retry_ok = s.failed.lock().unwrap().is_none_or(|t| t.elapsed() > SNAP_RETRY);
    if retry_ok && !s.running.swap(true, Ordering::SeqCst) {
        let s2 = s.clone();
        if std::thread::Builder::new().name("screen-view".into()).spawn(move || snap_run(s2)).is_err() {
            s.running.store(false, Ordering::SeqCst);
        }
    }
    s.latest.lock().unwrap().as_ref().map(|(w, h, px)| (*w, *h, px.to_vec()))
}

fn snap_run(s: Arc<Snap>) {
    let fit = |size: Option<(u32, u32)>| {
        let (w, h) = size.unwrap_or((1920, 1080));
        let k = (SNAP_MAX as f64 / w.max(h).max(1) as f64).min(1.0);
        let even = |v: f64| ((v as u32) & !1).max(2);
        ((even(w as f64 * k), even(h as f64 * k)), None)
    };
    match WaylandCapture::start_with(10, false, token_path(false).with_file_name("portal-token-screen"), fit) {
        Err(e) => {
            warn!("no picture for the phone's Screen view: {e}");
            *s.failed.lock().unwrap() = Some(Instant::now());
        }
        Ok(mut cap) => {
            *s.failed.lock().unwrap() = None;
            let (w, h) = cap.size;
            let mut buf = vec![0u8; (w * h * 4) as usize];
            while s.last_use.lock().unwrap().is_some_and(|t| t.elapsed() < SNAP_IDLE) {
                if let Err(e) = cap.stdout.read_exact(&mut buf) {
                    warn!("Screen view capture ended: {e}");
                    break;
                }
                *s.latest.lock().unwrap() = Some((w, h, Arc::new(buf.clone())));
            }
            info!("Screen view capture stopped");
        }
    }
    *s.latest.lock().unwrap() = None;
    s.running.store(false, Ordering::SeqCst);
}
