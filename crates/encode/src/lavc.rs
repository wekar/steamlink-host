//! In-process capture + H.264 encoding with libavfilter/libavcodec
//! (`native/lavenc.c`). The FFmpeg DLLs are loaded at run time.
//!
//! Encoder settings chosen like Steam's own host uses them (measured):
//! - NVENC: CBR, peak 1.2x the bitrate, a VBV of one frame at the peak rate,
//!   no B-frames, 1 reference frame, 4 slices, no periodic IDR — an IDR only
//!   when the box lost data (forced per picture, no encoder restart);
//! - x264: superfast + zerolatency, VBV max = bitrate, half a second of buffer;
//! - bitrate changes reconfigure the running encoder instead of restarting it.
//!
//! Changes while streaming do not stop the picture: another encoder or picture
//! size opens next to the running one and takes over between two frames
//! (`lav_prepare` + `lav_swap`); another monitor or window gets its own worker,
//! which ends the old one when its first picture is ready. Only when Windows
//! refuses a second capture of the same monitor is the old one ended first.
//! All of it runs outside the stream task; the outcome arrives there as
//! [`MediaFrame::Opened`]. A capture that breaks off is opened again.

use std::ffi::{CStr, CString, c_char, c_float, c_int};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use steamlink_net::stream::{AudioOut, MediaFrame, MediaSource, anyhow_like};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{Encoder, LavcTuning, VideoSettings, audio, displays, strip_nals};

#[repr(C)]
struct LavConfig {
    encoder: *const c_char,
    source: *const c_char,
    graph: *const c_char,
    input_format: *const c_char,
    input_url: *const c_char,
    input_options: *const c_char,
    hwdevice: *const c_char,
    hwdevice_path: *const c_char,
    fps: c_int,
    bitrate_kbps: c_int,
    gop: c_int,
    vbv_frames: c_float,
    peak_factor: c_float,
    slices: c_int,
    preset: *const c_char,
    tune: *const c_char,
}

#[repr(C)]
struct LavEnc {
    _private: [u8; 0],
}

#[repr(C)]
struct LavStage {
    _private: [u8; 0],
}

/// `lav_next`: the encoder could not be opened (the capture is fine).
const LAV_NO_ENCODER: c_int = -100_000;

unsafe extern "C" {
    fn lav_load(dir: *const c_char) -> c_int;
    fn lav_error() -> *const c_char;
    fn lav_probe(name: *const c_char, err: *mut c_char, errlen: c_int) -> c_int;
    fn lav_open(cfg: *const LavConfig, err: *mut c_char, errlen: c_int) -> *mut LavEnc;
    fn lav_last_error(e: *mut LavEnc) -> *const c_char;
    fn lav_request_idr(e: *mut LavEnc);
    fn lav_set_bitrate(e: *mut LavEnc, kbps: c_int);
    fn lav_next(
        e: *mut LavEnc,
        data: *mut *const u8,
        size: *mut c_int,
        keyframe: *mut c_int,
        width: *mut c_int,
        height: *mut c_int,
        stage: *mut c_int,
    ) -> c_int;
    fn lav_age(e: *mut LavEnc) -> i64;
    fn lav_prepare(e: *mut LavEnc, cfg: *const LavConfig, err: *mut c_char, errlen: c_int) -> *mut LavStage;
    fn lav_discard(s: *mut LavStage);
    fn lav_swap(e: *mut LavEnc, s: *mut LavStage);
    fn lav_reap(e: *mut LavEnc) -> c_int;
    fn lav_close(e: *mut LavEnc);
    fn lav_opus_open(channels: c_int, kbps: c_int, err: *mut c_char, errlen: c_int) -> *mut LavOpus;
    fn lav_opus_encode(o: *mut LavOpus, pcm: *const i16, samples: c_int, out: *mut u8, out_cap: c_int) -> c_int;
    fn lav_opus_close(o: *mut LavOpus);
}

#[repr(C)]
struct LavOpus {
    _private: [u8; 0],
}

/// Opus encoder for the box's audio (FFmpeg's libopus, 10 ms frames).
pub struct OpusEncoder {
    enc: *mut LavOpus,
    channels: usize,
}

// Used from one thread at a time (the stream task).
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn new(channels: u32, kbps: u32) -> Result<Self, String> {
        let mut err = [0 as c_char; 256];
        let enc = unsafe { lav_opus_open(channels as c_int, kbps as c_int, err.as_mut_ptr(), err.len() as c_int) };
        if enc.is_null() {
            return Err(unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned());
        }
        Ok(Self { enc, channels: channels as usize })
    }
}

impl steamlink_net::stream::AudioEncoder for OpusEncoder {
    fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>> {
        let samples = pcm.len() / self.channels.max(1);
        let mut out = vec![0u8; 1500];
        let n = unsafe { lav_opus_encode(self.enc, pcm.as_ptr(), samples as c_int, out.as_mut_ptr(), out.len() as c_int) };
        if n <= 0 {
            return None;
        }
        out.truncate(n as usize);
        Some(out)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        unsafe { lav_opus_close(self.enc) };
    }
}

/// Load the FFmpeg libraries: from `dir`, next to the executable, from the
/// development copy in `third_party/ffmpeg-<os>` (when the executable runs from
/// the build's `target` folder), or from the system path.
pub fn load(dir: Option<&Path>) -> Result<(), String> {
    let mut dirs: Vec<PathBuf> = dir.map(Path::to_path_buf).into_iter().collect();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let project = exe_dir.ancestors().find(|d| d.file_name().is_some_and(|n| n == "target")).and_then(Path::parent);
        let dev = project.map(|p| p.join("third_party").join(crate::FFMPEG_DIR_NAME));
        dirs.push(exe_dir.clone());
        dirs.extend(dev.map(|d| d.join(if cfg!(windows) { "bin" } else { "lib" })));
    }
    dirs.push(PathBuf::new());
    let mut last = String::new();
    for d in dirs {
        let c = CString::new(d.to_string_lossy().as_bytes()).unwrap_or_default();
        if unsafe { lav_load(c.as_ptr()) } == 0 {
            if !d.as_os_str().is_empty() {
                info!(dir = %d.display(), "FFmpeg libraries loaded");
            }
            return Ok(());
        }
        last = unsafe { CStr::from_ptr(lav_error()) }.to_string_lossy().into_owned();
    }
    Err(last)
}

/// Try to open the encoder once on this PC (FFmpeg must be loaded).
/// `Err` says why it cannot work here.
pub fn probe(encoder: Encoder) -> Result<(), String> {
    let name = CString::new(encoder_ffmpeg_name(encoder)).unwrap_or_default();
    let mut err = [0 as c_char; 512];
    if unsafe { lav_probe(name.as_ptr(), err.as_mut_ptr(), err.len() as c_int) } == 0 {
        Ok(())
    } else {
        Err(unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned())
    }
}

fn encoder_ffmpeg_name(e: Encoder) -> &'static str {
    match e {
        Encoder::Nvenc => "h264_nvenc",
        Encoder::Amf => "h264_amf",
        Encoder::Qsv => "h264_qsv",
        Encoder::Vaapi => "h264_vaapi",
        Encoder::X264 => "libx264",
    }
}

#[derive(Debug, Default)]
struct Capture {
    /// Windows: the capture filter.
    source: String,
    /// Filters between the capture and the encoder.
    graph: String,
    input_format: String,
    input_url: String,
    input_options: String,
    hwdevice: String,
    hwdevice_path: String,
    size: (u32, u32),
}

impl Capture {
    /// Both take their frames from the same place.
    fn same_source(&self, o: &Self) -> bool {
        (&self.source, &self.input_format, &self.input_url, &self.input_options)
            == (&o.source, &o.input_format, &o.input_url, &o.input_options)
    }
}

/// A running capture + encoder, closed when the last user lets go.
struct Handle(*mut LavEnc);
// The setters, `lav_prepare`, `lav_swap` and `lav_reap` may run on any thread
// (atomics in C); `lav_next` runs on the worker thread only.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { lav_close(self.0) };
    }
}

/// What to capture and how to encode it.
#[derive(Clone)]
struct Job {
    settings: VideoSettings,
    tuning: LavcTuning,
    max: (u32, u32),
}

/// One capture thread, as the others see it.
#[derive(Clone)]
struct Worker {
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    /// Its pictures are the ones being streamed.
    live: Arc<AtomicBool>,
    handle: Arc<Mutex<Option<Arc<Handle>>>>,
    /// When its last picture came.
    last: Arc<Mutex<Instant>>,
    /// What it runs now (also what it opens again after a break).
    job: Arc<Mutex<Job>>,
}

impl Worker {
    fn new(job: Job) -> Self {
        Self {
            stop: Default::default(),
            finished: Default::default(),
            live: Default::default(),
            handle: Default::default(),
            last: Arc::new(Mutex::new(Instant::now())),
            job: Arc::new(Mutex::new(job)),
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// End it and wait until its capture is closed. A thread stuck in the
    /// system (e.g. an unanswered sharing dialog) is left to end by itself.
    fn retire(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let t = Instant::now();
        while !self.finished.load(Ordering::SeqCst) {
            // A minimized window gives no pictures: do not wait for the next one.
            let idle = self.live.load(Ordering::SeqCst) && self.last.lock().unwrap().elapsed() > Duration::from_millis(200);
            if idle && t.elapsed() > Duration::from_millis(100) {
                return;
            }
            if t.elapsed() > Duration::from_secs(3) {
                warn!("a capture thread does not end");
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Shared by the source, its workers and the threads that prepare an encoder.
#[derive(Default)]
struct Shared {
    bitrate: AtomicU32,
    /// Counts the changes: only the newest one may take effect.
    change: AtomicU64,
    /// The settings of the pictures being streamed.
    active: Mutex<Option<Job>>,
}

pub struct LavcSource {
    pub settings: VideoSettings,
    pub tuning: LavcTuning,
    pub audio: bool,
    pub audio_on_pc: bool,
    audio_capture: Option<audio::AudioCapture>,
    tx: Option<mpsc::UnboundedSender<MediaFrame>>,
    max: (u32, u32),
    workers: Vec<Worker>,
    shared: Arc<Shared>,
}

impl Job {
    fn encoder_name(&self) -> &'static str {
        encoder_ffmpeg_name(self.settings.encoder)
    }

    /// How to capture the chosen monitor, and the picture size it produces.
    /// `portal` (Wayland): the running portal capture's pipe and frame size.
    fn capture(&self, portal: Option<(i32, (u32, u32))>) -> Capture {
        let s = &self.settings;
        let mut c = Capture::default();
        let mon = displays::list().into_iter().find(|d| d.index == s.display);
        if cfg!(windows) {
            return self.capture_windows(mon);
        }
        let (src, crop) = if let Some((fd, (w, h))) = portal {
            // Wayland: BGRx frames from the portal capture's pipe, already cropped and sized.
            c.input_format = "rawvideo".into();
            c.input_url = format!("pipe:{fd}");
            c.input_options = format!("video_size={w}x{h}:pixel_format=bgr0:framerate={}", s.fps);
            ((w, h), None)
        } else {
            let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
            c.input_format = "x11grab".into();
            let src = match s.window.filter(|&w| w != 0) {
                // X11: one window (x11grab follows it).
                Some(id) => {
                    c.input_url = display;
                    c.input_options = format!("framerate={}:window_id={id}:draw_mouse=1", s.fps);
                    displays::window_size(id).unwrap_or(self.max)
                }
                // X11: the monitor's rectangle of the X screen.
                None => {
                    let (x, y, w, h) = mon.map_or((0, 0, self.max.0, self.max.1), |d| (d.x, d.y, d.width, d.height));
                    c.input_url = format!("{display}+{x},{y}");
                    c.input_options = format!("framerate={}:video_size={w}x{h}:draw_mouse=1", s.fps);
                    (w, h)
                }
            };
            (src, Some(crate::picture::geometry(src, s.height, s.fill, self.max)))
        };
        let mut pre = String::new();
        let size = match crop {
            Some(g) => {
                if g.cropped() {
                    let (l, t, r, b) = g.crop;
                    pre += &format!("crop={}:{}:{l}:{t},", src.0 - l - r, src.1 - t - b);
                }
                if g.size != (src.0 - g.crop.0 - g.crop.2, src.1 - g.crop.1 - g.crop.3) {
                    pre += &format!("scale={}:{}:flags=bicubic,", g.size.0, g.size.1);
                }
                g.size
            }
            None => src,
        };
        c.graph = match s.encoder {
            // NVENC takes the X server's BGR0 pixels directly.
            Encoder::Nvenc => pre.trim_end_matches(',').to_owned(),
            Encoder::Vaapi => {
                c.hwdevice = "vaapi".into();
                c.hwdevice_path = std::env::var("STEAMLINK_VAAPI_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
                format!("{pre}format=nv12,hwupload")
            }
            _ => format!("{pre}format=yuv420p"),
        };
        c.size = size;
        c
    }

    /// Windows: Desktop Duplication for a monitor. A window is taken itself, also
    /// while others cover it, see [`WindowBy`]. `STEAMLINK_CAPTURE=wgc` uses
    /// Windows.Graphics.Capture for monitors too.
    /// Cropping happens in the capture; scaling, when needed, with CUDA for
    /// NVENC, else on the CPU (the D3D11 scaler cannot take Desktop
    /// Duplication frames on every GPU).
    fn capture_windows(&self, mon: Option<displays::Display>) -> Capture {
        let s = &self.settings;
        let mut c = Capture::default();
        let monitors = displays::list();
        let inside = |d: &displays::Display, x: i32, y: i32| {
            x >= d.x && y >= d.y && x < d.x + d.width as i32 && y < d.y + d.height as i32
        };
        // The monitor to grab from and the rectangle of it, in desktop coordinates.
        let (out, rect) = match s.window.and_then(displays::window_rect) {
            Some((x, y, w, h)) => {
                let (cx, cy) = (x + w as i32 / 2, y + h as i32 / 2);
                match monitors.iter().find(|d| inside(d, cx, cy)).cloned() {
                    Some(m) => {
                        let (l, t) = (x.max(m.x), y.max(m.y));
                        let r = (x + w as i32).min(m.x + m.width as i32);
                        let b = (y + h as i32).min(m.y + m.height as i32);
                        (Some(m), (l, t, (r - l).max(2) as u32, (b - t).max(2) as u32))
                    }
                    // Minimized (parked at -32000) or off every screen: the whole monitor.
                    None => (mon.clone(), mon.as_ref().map_or((0, 0, self.max.0, self.max.1), |d| (d.x, d.y, d.width, d.height))),
                }
            }
            None => (mon.clone(), mon.as_ref().map_or((0, 0, self.max.0, self.max.1), |d| (d.x, d.y, d.width, d.height))),
        };
        let by = s.window.filter(|&w| displays::window_rect(w).is_some()).map(window_by);
        let itself = by.is_some_and(|b| b != WindowBy::Crop);
        let src = match s.window.and_then(displays::window_size).filter(|_| itself) {
            Some((w, h)) => (w.max(2) & !1, h.max(2) & !1),
            None => (rect.2 & !1, rect.3 & !1),
        };
        let g = crate::picture::geometry(src, s.height, s.fill, self.max);
        let tail = |scaled: bool| -> String {
            match (scaled, s.encoder) {
                (false, Encoder::X264) => "hwdownload,format=bgra,format=yuv420p".into(),
                (false, _) => String::new(),
                // NVIDIA: scaled on the GPU with CUDA (the frames go through system memory
                // once; there is no D3D11 -> CUDA mapping in FFmpeg).
                (true, Encoder::Nvenc) => format!("hwdownload,format=bgra,hwupload_cuda,scale_cuda={}:{}", g.size.0, g.size.1),
                (true, enc) => {
                    let fmt = if enc == Encoder::X264 { "yuv420p" } else { "nv12" };
                    format!("hwdownload,format=bgra,scale={}:{}:flags=bicubic,format={fmt}", g.size.0, g.size.1)
                }
            }
        };
        if let (Some(hwnd), Some(WindowBy::Drawing)) = (s.window, by) {
            let (l, t, r, b) = g.crop;
            let (w, h) = (src.0 - l - r, src.1 - t - b);
            c.source = format!("window={hwnd}:{l}:{t}:{w}:{h}");
            // These pictures are in system memory already.
            c.graph = match (g.size != (w, h), s.encoder) {
                (false, Encoder::Nvenc) => String::new(),
                (false, Encoder::X264) => "format=yuv420p".into(),
                (false, _) => "format=nv12".into(),
                (true, _) => tail(true).replace("hwdownload,format=bgra,", ""),
            };
            c.size = g.size;
            return c;
        }
        if itself || std::env::var("STEAMLINK_CAPTURE").as_deref() == Ok("wgc") {
            let target = match (s.window.filter(|_| itself), displays::hmonitor(s.display)) {
                (Some(hwnd), _) => format!("hwnd={hwnd}"),
                (None, Some(hmon)) => format!("hmonitor={hmon}"),
                (None, None) => format!("monitor_idx={}", s.display),
            };
            let (l, t, r, b) = g.crop;
            c.source = format!(
                "gfxcapture={target}:width={}:height={}:resize_mode=scale:scale_mode=bicubic:max_framerate={}:capture_cursor=1:capture_border=1\
                 :crop_left={l}:crop_top={t}:crop_right={r}:crop_bottom={b}",
                g.size.0,
                g.size.1,
                s.fps,
            );
            c.graph = tail(false);
            c.size = g.size;
            return c;
        }
        let index = out.as_ref().map_or(s.display, |d| d.index);
        let (mx, my, mw, mh) = out.as_ref().map_or((0, 0, src.0, src.1), |d| (d.x, d.y, d.width, d.height));
        let (l, t, r, b) = g.crop;
        let (ox, oy) = (rect.0 - mx + l as i32, rect.1 - my + t as i32);
        let (cw, ch) = (src.0 - l - r, src.1 - t - b);
        let region = if (ox, oy, cw, ch) == (0, 0, mw, mh) {
            String::new()
        } else {
            format!(":offset_x={ox}:offset_y={oy}:video_size={cw}x{ch}")
        };
        c.source = format!("ddagrab=output_idx={index}:framerate={}:draw_mouse=1{region}", s.fps);
        c.graph = tail(g.size != (cw, ch));
        c.size = g.size;
        c
    }

    /// Call `f` with the C configuration for `cap`.
    fn with_config<T>(&self, cap: &Capture, kbps: u32, f: impl FnOnce(&LavConfig) -> T) -> Result<T, String> {
        let c = |s: &str| CString::new(s).map_err(|e| e.to_string());
        let (s, t) = (&self.settings, &self.tuning);
        let encoder = c(self.encoder_name())?;
        let source = c(&cap.source)?;
        let graph = c(&cap.graph)?;
        let input_format = c(&cap.input_format)?;
        let input_url = c(&cap.input_url)?;
        let input_options = c(&cap.input_options)?;
        let hwdevice = c(&cap.hwdevice)?;
        let hwdevice_path = c(&cap.hwdevice_path)?;
        let preset = c(&t.preset)?;
        let tune = c(&t.tune)?;
        Ok(f(&LavConfig {
            encoder: encoder.as_ptr(),
            source: source.as_ptr(),
            graph: graph.as_ptr(),
            input_format: input_format.as_ptr(),
            input_url: input_url.as_ptr(),
            input_options: input_options.as_ptr(),
            hwdevice: hwdevice.as_ptr(),
            hwdevice_path: hwdevice_path.as_ptr(),
            fps: s.fps as c_int,
            bitrate_kbps: kbps as c_int,
            gop: s.gop as c_int,
            vbv_frames: t.vbv_frames,
            peak_factor: t.peak_factor,
            slices: t.slices as c_int,
            preset: preset.as_ptr(),
            tune: tune.as_ptr(),
        }))
    }

    /// Open the capture and get its first picture.
    fn open(&self, kbps: u32) -> Result<(Running, Picture), OpenError> {
        loop {
            let r = self.open_as_set(kbps);
            // Try the next way to get at a window.
            let window = self.settings.window.filter(|&w| cfg!(windows) && displays::window_rect(w).is_some());
            let (Err(OpenError::Capture(e)), Some(w)) = (&r, window) else { return r };
            let next = match window_by(w) {
                WindowBy::Drawing => WindowBy::Wgc,
                WindowBy::Wgc => WindowBy::Crop,
                WindowBy::Crop => return r,
            };
            warn!(?next, "this window needs another way to be captured: {e}");
            *OTHER_WAY.lock().unwrap() = Some((w, next));
        }
    }

    fn open_as_set(&self, kbps: u32) -> Result<(Running, Picture), OpenError> {
        #[cfg(target_os = "linux")]
        let wayland = if crate::wayland::wanted() {
            let s = &self.settings;
            Some(crate::wayland::WaylandCapture::start(s.fps, self.max, s.window.is_some(), s.height, s.fill).map_err(OpenError::Capture)?)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let portal = wayland.as_ref().map(|w| (w.fd(), w.size));
        #[cfg(not(target_os = "linux"))]
        let portal = None;
        let cap = self.capture(portal);
        let mut err = [0 as c_char; 512];
        let e = self.with_config(&cap, kbps, |c| unsafe { lav_open(c, err.as_mut_ptr(), err.len() as c_int) }).map_err(OpenError::Capture)?;
        if e.is_null() {
            return Err(OpenError::Capture(c_text(&err)));
        }
        let run = Running {
            handle: Arc::new(Handle(e)),
            #[cfg(target_os = "linux")]
            _wayland: wayland,
        };
        let first = run.next()?;
        info!(encoder = self.encoder_name(), kbps, capture = ?cap, tuning = ?self.tuning, "in-process capture started");
        Ok((run, first))
    }
}

/// How a window's picture is taken on Windows, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowBy {
    /// Windows draws it into a bitmap. Leaves no trace on the PC's screen.
    Drawing,
    /// Windows.Graphics.Capture, for programs that stay black otherwise (some
    /// games). Windows 10 shows a yellow border around the window on the PC.
    Wgc,
    /// The part of the monitor where the window is (so the capture has to
    /// follow it, and what covers it is seen).
    Crop,
}

/// The last window that needed something else than [`WindowBy::Drawing`].
static OTHER_WAY: Mutex<Option<(u64, WindowBy)>> = Mutex::new(None);

pub fn window_by(window: u64) -> WindowBy {
    if let Some((_, by)) = OTHER_WAY.lock().unwrap().filter(|(w, _)| *w == window) {
        return by;
    }
    match std::env::var("STEAMLINK_CAPTURE").as_deref() {
        Ok("wgc") => WindowBy::Wgc,
        Ok("ddagrab") => WindowBy::Crop,
        _ => WindowBy::Drawing,
    }
}

fn c_text(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
}

#[derive(Debug)]
enum OpenError {
    /// The screen could not be captured.
    Capture(String),
    /// The encoder does not open.
    Encoder(String),
}

impl OpenError {
    fn text(self) -> String {
        match self {
            Self::Capture(s) | Self::Encoder(s) => s,
        }
    }
}

struct Picture {
    data: Vec<u8>,
    keyframe: bool,
    taken: Instant,
    size: (u32, u32),
    /// Changes when another encoder took over.
    stage: c_int,
}

/// An open capture. Fields drop in this order: the reader before its pipe.
struct Running {
    handle: Arc<Handle>,
    #[cfg(target_os = "linux")]
    _wayland: Option<crate::wayland::WaylandCapture>,
}

impl Running {
    fn next(&self) -> Result<Picture, OpenError> {
        let (mut data, mut size, mut key, mut w, mut h, mut stage) = (std::ptr::null(), 0, 0, 0, 0, 0);
        let r = unsafe { lav_next(self.handle.0, &mut data, &mut size, &mut key, &mut w, &mut h, &mut stage) };
        if r < 0 {
            let msg = unsafe { CStr::from_ptr(lav_last_error(self.handle.0)) }.to_string_lossy().into_owned();
            return Err(if r == LAV_NO_ENCODER { OpenError::Encoder(msg) } else { OpenError::Capture(msg) });
        }
        let au = unsafe { std::slice::from_raw_parts(data, size as usize) };
        let age = Duration::from_micros(unsafe { lav_age(self.handle.0) }.max(0) as u64);
        let taken = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        Ok(Picture { data: strip_nals(au, &[6, 12]), keyframe: key != 0, taken, size: (w as u32, h as u32), stage })
    }
}

impl LavcSource {
    pub fn new(settings: VideoSettings, tuning: LavcTuning) -> Self {
        let shared = Arc::new(Shared::default());
        shared.bitrate.store(settings.bitrate_kbps, Ordering::SeqCst);
        Self {
            settings,
            tuning,
            audio: true,
            audio_on_pc: false,
            audio_capture: None,
            tx: None,
            max: (1920, 1080),
            workers: Vec::new(),
            shared,
        }
    }

    fn stop_video(&mut self) {
        self.shared.change.fetch_add(1, Ordering::SeqCst);
        for w in &self.workers {
            w.stop.store(true, Ordering::SeqCst);
        }
        for w in self.workers.drain(..) {
            w.retire();
        }
        *self.shared.active.lock().unwrap() = None;
    }

    /// Bring the streamed picture in line with the settings, without stopping
    /// it where possible. The outcome is sent as [`MediaFrame::Opened`].
    fn apply(&mut self) {
        let Some(tx) = self.tx.clone() else { return };
        let job = Job { settings: self.settings.clone(), tuning: self.tuning.clone(), max: self.max };
        let change = self.shared.change.fetch_add(1, Ordering::SeqCst) + 1;
        self.workers.retain(|w| !w.finished.load(Ordering::SeqCst));
        // Changes still being opened are overtaken by this one.
        for w in self.workers.iter().filter(|w| !w.live.load(Ordering::SeqCst)) {
            w.stop.store(true, Ordering::SeqCst);
        }
        let shared = self.shared.clone();
        #[cfg(target_os = "linux")]
        let portal = crate::wayland::wanted();
        #[cfg(not(target_os = "linux"))]
        let portal = false;
        let live = self.workers.iter().rfind(|w| w.live.load(Ordering::SeqCst) && !w.stopping()).cloned();
        if let Some(w) = live.filter(|_| !portal) {
            let same = w.job.lock().unwrap().capture(None).same_source(&job.capture(None));
            let handle = w.handle.lock().unwrap().clone();
            if let Some(h) = handle.filter(|_| same) {
                spawn("encoder-switch", move || swap_encoder(&w, &h, job, change, &shared, &tx));
                return;
            }
        }
        let olds = self.workers.clone();
        let me = Worker::new(job);
        self.workers.push(me.clone());
        spawn("video-encoder", move || {
            capture_thread(&me, olds, portal, &shared, &tx);
            *me.handle.lock().unwrap() = None;
            me.finished.store(true, Ordering::SeqCst);
        });
    }

    fn restart_audio(&mut self) {
        self.audio_capture = None;
        if let (true, Some(tx)) = (self.audio, self.tx.clone()) {
            self.audio_capture = Some(audio::AudioCapture::start(tx, !self.audio_on_pc));
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        warn!("no thread for {name}: {e}");
    }
}

/// Open another encoder for the running capture and let it take over.
fn swap_encoder(w: &Worker, h: &Arc<Handle>, job: Job, change: u64, shared: &Shared, tx: &mpsc::UnboundedSender<MediaFrame>) {
    let t = Instant::now();
    let mut err = [0 as c_char; 512];
    let kbps = shared.bitrate.load(Ordering::SeqCst);
    let stage = job.with_config(&job.capture(None), kbps, |c| unsafe { lav_prepare(h.0, c, err.as_mut_ptr(), err.len() as c_int) });
    let stage = match stage {
        Ok(s) if !s.is_null() => s,
        r => {
            if shared.change.load(Ordering::SeqCst) == change {
                let _ = tx.send(MediaFrame::Opened(Err(r.err().unwrap_or_else(|| c_text(&err)))));
            }
            return;
        }
    };
    {
        // Under the lock, so an older change cannot overtake a newer one.
        let mut current = w.job.lock().unwrap();
        if shared.change.load(Ordering::SeqCst) != change || w.stopping() {
            drop(current);
            return unsafe { lav_discard(stage) };
        }
        info!(encoder = job.encoder_name(), ready_after = ?t.elapsed(), "encoder switched while streaming");
        *current = job;
        unsafe { lav_swap(h.0, stage) };
    }
    // Free the old encoder here, not on the thread that must deliver pictures.
    for _ in 0..200 {
        if unsafe { lav_reap(h.0) } != 0 || w.stopping() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Capture until told to stop: take over from `olds` with the first picture,
/// and open the capture again when it breaks off (a changed display mode, the
/// secure desktop, a graphics driver restart).
fn capture_thread(me: &Worker, mut olds: Vec<Worker>, portal: bool, shared: &Shared, tx: &mpsc::UnboundedSender<MediaFrame>) {
    let retire = |olds: &mut Vec<Worker>| olds.drain(..).for_each(|w| w.retire());
    let mut previous = shared.active.lock().unwrap().clone();
    // The portal hands out one session at a time.
    if portal {
        retire(&mut olds);
    }
    let mut reported = false;
    let mut frames = 0u64;
    while !me.stopping() {
        let job = me.job.lock().unwrap().clone();
        let (run, first) = match job.open(shared.bitrate.load(Ordering::SeqCst)) {
            Ok(r) => r,
            // The old capture may be what is in the way.
            Err(OpenError::Capture(_)) if !olds.is_empty() => {
                retire(&mut olds);
                continue;
            }
            Err(e) => {
                let e = e.text();
                if !std::mem::replace(&mut reported, true) && !me.stopping() {
                    warn!("could not start capture: {e}");
                    let _ = tx.send(MediaFrame::Opened(Err(e)));
                }
                if !olds.is_empty() || portal {
                    return; // the old one is still streaming (or sharing was refused)
                }
                match previous.take() {
                    Some(p) => *me.job.lock().unwrap() = p,
                    None => {
                        // The window may be gone: take its monitor instead.
                        me.job.lock().unwrap().settings.window = None;
                        (0..10).take_while(|_| !me.stopping()).for_each(|_| std::thread::sleep(Duration::from_millis(100)));
                    }
                }
                continue;
            }
        };
        if me.stopping() {
            return;
        }
        *me.handle.lock().unwrap() = Some(run.handle.clone());
        // It may have changed while this one was opening.
        unsafe { lav_set_bitrate(run.handle.0, shared.bitrate.load(Ordering::SeqCst) as c_int) };
        retire(&mut olds);
        me.live.store(true, Ordering::SeqCst);
        (previous, reported) = (None, false);
        let mut stage = -1;
        let mut picture: Result<Picture, OpenError> = Ok(first);
        loop {
            match picture {
                Ok(p) => {
                    if me.stopping() {
                        break;
                    }
                    if p.stage != stage {
                        stage = p.stage;
                        info!(size = ?p.size, "encoding");
                        *shared.active.lock().unwrap() = Some(me.job.lock().unwrap().clone());
                        let _ = tx.send(MediaFrame::Opened(Ok(p.size)));
                    }
                    frames += 1;
                    *me.last.lock().unwrap() = Instant::now();
                    if tx.send(MediaFrame::Video { data: p.data, keyframe: p.keyframe, taken: p.taken }).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    warn!("capture broke off, opening it again: {}", e.text());
                    break;
                }
            }
            picture = run.next();
        }
        *me.handle.lock().unwrap() = None;
        drop(run);
        if !me.stopping() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    info!(frames, "video encoder stopped");
}

impl MediaSource for LavcSource {
    fn start(&mut self, tx: mpsc::UnboundedSender<MediaFrame>, width: u32, height: u32) -> anyhow_like::Result<(u32, u32)> {
        self.stop();
        self.max = (width, height);
        self.tx = Some(tx);
        self.restart_audio();
        let job = Job { settings: self.settings.clone(), tuning: self.tuning.clone(), max: self.max };
        let size = job.capture(None).size;
        self.apply();
        Ok(size)
    }

    fn stop(&mut self) {
        self.stop_video();
        self.tx = None;
        self.audio_capture = None;
    }

    fn set_audio(&mut self, out: AudioOut) {
        self.audio = out != AudioOut::Pc;
        self.audio_on_pc = out != AudioOut::Box;
        if self.tx.is_some() {
            self.restart_audio();
        }
    }

    fn set_capture(&mut self, c: &steamlink_net::stream::CaptureSettings) {
        self.settings.window = c.window;
        self.settings.height = c.height;
        self.settings.fill = c.fill;
        self.apply();
    }

    fn set_display(&mut self, index: u32) {
        self.settings.display = index;
        self.settings.window = None;
        self.apply();
    }

    fn set_encoder(&mut self, name: &str) -> Result<bool, String> {
        let encoder: Encoder = name.parse()?;
        if encoder != self.settings.encoder {
            // A preset of one encoder (p4) means nothing to another (superfast).
            self.tuning.preset.clear();
        }
        self.settings.encoder = encoder;
        self.apply();
        Ok(self.tx.is_some())
    }

    fn change_failed(&mut self) {
        if let Some(job) = self.shared.active.lock().unwrap().clone() {
            self.settings = VideoSettings { bitrate_kbps: self.settings.bitrate_kbps, ..job.settings };
            self.tuning = job.tuning;
        }
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.settings.bitrate_kbps = kbps;
        self.shared.bitrate.store(kbps, Ordering::SeqCst);
        for w in &self.workers {
            if let Some(h) = w.handle.lock().unwrap().as_ref() {
                unsafe { lav_set_bitrate(h.0, kbps as c_int) };
            }
        }
    }

    fn opus_encoder(&self, channels: u32) -> Option<Box<dyn steamlink_net::stream::AudioEncoder>> {
        match OpusEncoder::new(channels, 128) {
            Ok(e) => Some(Box::new(e)),
            Err(e) => {
                warn!("no Opus audio ({e}), sending raw PCM");
                None
            }
        }
    }

    fn request_keyframe(&mut self) {
        for w in &self.workers {
            if let Some(h) = w.handle.lock().unwrap().as_ref() {
                unsafe { lav_request_idr(h.0) };
            }
        }
    }
}

impl Drop for LavcSource {
    fn drop(&mut self) {
        self.stop();
    }
}
