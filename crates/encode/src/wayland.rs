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
//! Set `STEAMLINK_CAPTURE=x11` to use x11grab anyway (XWayland only sees X11
//! windows), or `STEAMLINK_CAPTURE=portal` to force the portal.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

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
                    match portal(window).await {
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
        let g = crate::picture::geometry(portal_size.unwrap_or(max), height, fill, max);
        let size = g.size;
        info!(node, ?portal_size, ?size, window, "portal screen capture");
        let (l, t, r, b) = g.crop;
        let crop = if g.cropped() { format!("! videocrop left={l} top={t} right={r} bottom={b} ") } else { String::new() };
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

async fn portal(window: bool) -> Result<PortalResult, String> {
    let e = |what: &str| {
        let what = what.to_owned();
        move |err: ashpd::Error| format!("screen sharing portal: {what}: {err}")
    };
    let token_file = token_path(window);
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
        }
    }
    let stream = streams.streams().first().ok_or("screen sharing portal: no stream")?;
    let node = stream.pipe_wire_node_id();
    let size = stream.size().filter(|&(w, h)| w > 0 && h > 0).map(|(w, h)| (w as u32, h as u32));
    let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await.map_err(e("open PipeWire"))?;
    Ok((session, fd, node, size))
}
