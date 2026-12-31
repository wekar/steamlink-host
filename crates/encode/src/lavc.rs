//! In-process capture + H.264 encoding with libavfilter/libavcodec
//! (`native/lavenc.c`). The FFmpeg DLLs are loaded at run time.
//!
//! Encoder settings chosen like Steam's own host uses them (measured):
//! - NVENC: CBR, peak 1.2x the bitrate, a VBV of one frame at the peak rate,
//!   no B-frames, 1 reference frame, 4 slices, no periodic IDR — an IDR only
//!   when the box lost data (forced per picture, no encoder restart);
//! - x264: superfast + zerolatency, VBV max = bitrate, half a second of buffer;
//! - bitrate changes reconfigure the running encoder instead of restarting it.

use std::ffi::{CStr, CString, c_char, c_float, c_int};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use steamlink_net::stream::{AudioOut, MediaFrame, MediaSource, anyhow_like};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{Encoder, LavcTuning, VideoSettings, audio, displays, strip_nals};

#[repr(C)]
struct LavConfig {
    encoder: *const c_char,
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
    ) -> c_int;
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
/// development copy in `third_party/ffmpeg-<os>`, or from the system path.
pub fn load(dir: Option<&Path>) -> Result<(), String> {
    let mut dirs: Vec<PathBuf> = dir.map(Path::to_path_buf).into_iter().collect();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(exe_dir);
    }
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party").join(crate::FFMPEG_DIR_NAME);
    dirs.push(dev.join(if cfg!(windows) { "bin" } else { "lib" }));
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
    graph: String,
    input_format: String,
    input_url: String,
    input_options: String,
    hwdevice: String,
    hwdevice_path: String,
    size: (u32, u32),
}

struct Handle(*mut LavEnc);
// The setters are atomic in C; `lav_next` runs on the worker thread only, and
// `lav_close` after the worker has stopped.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

struct Worker {
    enc: Arc<Handle>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

pub struct LavcSource {
    pub settings: VideoSettings,
    pub tuning: LavcTuning,
    pub audio: bool,
    pub audio_on_pc: bool,
    audio_capture: Option<audio::AudioCapture>,
    tx: Option<mpsc::UnboundedSender<MediaFrame>>,
    max: (u32, u32),
    worker: Option<Worker>,
    /// Wayland: the portal capture feeding the encoder.
    #[cfg(target_os = "linux")]
    wayland: Option<crate::wayland::WaylandCapture>,
}

impl LavcSource {
    pub fn new(settings: VideoSettings, tuning: LavcTuning) -> Self {
        Self { settings, tuning, audio: true, audio_on_pc: false, audio_capture: None, tx: None, max: (1920, 1080), worker: None,
            #[cfg(target_os = "linux")]
            wayland: None,
        }
    }

    fn encoder_name(&self) -> &'static str {
        encoder_ffmpeg_name(self.settings.encoder)
    }

    /// How to capture the chosen monitor, and the picture size it produces.
    fn capture(&self) -> Capture {
        let s = &self.settings;
        let mut c = Capture::default();
        let mon = displays::list().into_iter().find(|d| d.index == s.display);
        if cfg!(windows) {
            return self.capture_windows(mon);
        }
        #[cfg(target_os = "linux")]
        let portal = self.wayland.as_ref();
        #[cfg(not(target_os = "linux"))]
        let portal: Option<&()> = None;
        let (src, crop) = if let Some(_p) = portal {
            // Wayland: BGRx frames from the portal capture's pipe, already cropped and sized.
            #[cfg(target_os = "linux")]
            {
                let (w, h) = _p.size;
                c.input_format = "rawvideo".into();
                c.input_url = format!("pipe:{}", _p.fd());
                c.input_options = format!("video_size={w}x{h}:pixel_format=bgr0:framerate={}", s.fps);
                ((w, h), None)
            }
            #[cfg(not(target_os = "linux"))]
            unreachable!()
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

    /// Windows: Desktop Duplication of the monitor, or of the part of it a
    /// window covers. (Windows.Graphics.Capture could take a covered window,
    /// but on Windows 10 it always draws a yellow border around what it
    /// captures; `STEAMLINK_CAPTURE=wgc` uses it anyway, e.g. on Windows 11.)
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
        let src = (rect.2 & !1, rect.3 & !1);
        let g = crate::picture::geometry(src, s.height, s.fill, self.max);
        let tail = |scaled: bool| -> String {
            match (scaled, s.encoder) {
                (false, Encoder::X264) => ",hwdownload,format=bgra,format=yuv420p".into(),
                (false, _) => String::new(),
                // NVIDIA: scaled on the GPU with CUDA (the frames go through system memory
                // once; there is no D3D11 -> CUDA mapping in FFmpeg).
                (true, Encoder::Nvenc) => format!(",hwdownload,format=bgra,hwupload_cuda,scale_cuda={}:{}", g.size.0, g.size.1),
                (true, enc) => {
                    let fmt = if enc == Encoder::X264 { "yuv420p" } else { "nv12" };
                    format!(",hwdownload,format=bgra,scale={}:{}:flags=bicubic,format={fmt}", g.size.0, g.size.1)
                }
            }
        };
        if std::env::var("STEAMLINK_CAPTURE").as_deref() == Ok("wgc") {
            let target = match (s.window, displays::hmonitor(s.display)) {
                (Some(hwnd), _) => format!("hwnd={hwnd}"),
                (None, Some(hmon)) => format!("hmonitor={hmon}"),
                (None, None) => format!("monitor_idx={}", s.display),
            };
            let (l, t, r, b) = g.crop;
            c.graph = format!(
                "gfxcapture={target}:width={}:height={}:resize_mode=scale:scale_mode=bicubic:max_framerate={}:capture_cursor=1\
                 :crop_left={l}:crop_top={t}:crop_right={r}:crop_bottom={b}{}",
                g.size.0,
                g.size.1,
                s.fps,
                tail(false)
            );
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
        c.graph = format!("ddagrab=output_idx={index}:framerate={}:draw_mouse=1{region}{}", s.fps, tail(g.size != (cw, ch)));
        c.size = g.size;
        c
    }

    fn stop_video(&mut self) {
        if let Some(w) = self.worker.take() {
            w.stop.store(true, Ordering::SeqCst);
            let _ = w.thread.join();
            unsafe { lav_close(w.enc.0) };
        }
        #[cfg(target_os = "linux")]
        {
            self.wayland = None;
        }
    }

    fn start_video(&mut self) -> anyhow_like::Result<(u32, u32)> {
        self.stop_video();
        let tx = self.tx.clone().ok_or("not streaming")?;
        #[cfg(target_os = "linux")]
        if crate::wayland::wanted() {
            let st = &self.settings;
            self.wayland = Some(crate::wayland::WaylandCapture::start(st.fps, self.max, st.window.is_some(), st.height, st.fill)?);
        }
        let cap = self.capture();
        let size = cap.size;
        let s = &self.settings;
        let t = &self.tuning;
        let encoder = CString::new(self.encoder_name())?;
        let graph_c = CString::new(cap.graph.as_str())?;
        let input_format = CString::new(cap.input_format.as_str())?;
        let input_url = CString::new(cap.input_url.as_str())?;
        let input_options = CString::new(cap.input_options.as_str())?;
        let hwdevice = CString::new(cap.hwdevice.as_str())?;
        let hwdevice_path = CString::new(cap.hwdevice_path.as_str())?;
        let preset = CString::new(t.preset.as_str())?;
        let tune = CString::new(t.tune.as_str())?;
        let cfg = LavConfig {
            encoder: encoder.as_ptr(),
            graph: graph_c.as_ptr(),
            input_format: input_format.as_ptr(),
            input_url: input_url.as_ptr(),
            input_options: input_options.as_ptr(),
            hwdevice: hwdevice.as_ptr(),
            hwdevice_path: hwdevice_path.as_ptr(),
            fps: s.fps as c_int,
            bitrate_kbps: s.bitrate_kbps as c_int,
            gop: s.gop as c_int,
            vbv_frames: t.vbv_frames,
            peak_factor: t.peak_factor,
            slices: t.slices as c_int,
            preset: preset.as_ptr(),
            tune: tune.as_ptr(),
        };
        let mut err = [0 as c_char; 512];
        let e = unsafe { lav_open(&cfg, err.as_mut_ptr(), err.len() as c_int) };
        if e.is_null() {
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned();
            return Err(msg.into());
        }
        info!(encoder = self.encoder_name(), kbps = s.bitrate_kbps, capture = ?cap, ?t, "in-process capture started");
        let enc = Arc::new(Handle(e));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let enc = enc.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("video-encoder".into())
                .spawn(move || encode_loop(&enc, &stop, tx))?
        };
        self.worker = Some(Worker { enc, stop, thread });
        Ok(size)
    }

    fn restart_audio(&mut self) {
        self.audio_capture = None;
        if let (true, Some(tx)) = (self.audio, self.tx.clone()) {
            self.audio_capture = Some(audio::AudioCapture::start(tx, !self.audio_on_pc));
        }
    }
}

fn encode_loop(enc: &Handle, stop: &AtomicBool, tx: mpsc::UnboundedSender<MediaFrame>) {
    let mut frames = 0u64;
    let mut logged_size = None;
    while !stop.load(Ordering::SeqCst) {
        let (mut data, mut size, mut key, mut w, mut h) = (std::ptr::null(), 0, 0, 0, 0);
        let r = unsafe { lav_next(enc.0, &mut data, &mut size, &mut key, &mut w, &mut h) };
        if r < 0 {
            let msg = unsafe { CStr::from_ptr(lav_last_error(enc.0)) }.to_string_lossy().into_owned();
            warn!(code = r, "video encoder stopped: {msg}");
            return;
        }
        if logged_size != Some((w, h)) {
            info!(width = w, height = h, "encoding");
            logged_size = Some((w, h));
        }
        let au = unsafe { std::slice::from_raw_parts(data, size as usize) };
        frames += 1;
        let data = strip_nals(au, &[6, 12]);
        if tx.send(MediaFrame::Video { data, keyframe: key != 0 }).is_err() {
            return;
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
        self.start_video()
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

    fn set_capture(&mut self, c: &steamlink_net::stream::CaptureSettings) -> Option<(u32, u32)> {
        self.settings.window = c.window;
        self.settings.height = c.height;
        self.settings.fill = c.fill;
        if self.worker.is_none() {
            return None;
        }
        match self.start_video() {
            Ok(size) => Some(size),
            Err(e) => {
                warn!("could not change the capture: {e}");
                None
            }
        }
    }

    fn set_display(&mut self, index: u32) -> Option<(u32, u32)> {
        self.settings.display = index;
        self.settings.window = None;
        if self.worker.is_none() {
            return None;
        }
        match self.start_video() {
            Ok(size) => Some(size),
            Err(e) => {
                warn!("could not switch display: {e}");
                None
            }
        }
    }

    fn set_encoder(&mut self, name: &str) -> Result<Option<(u32, u32)>, String> {
        let encoder: Encoder = name.parse()?;
        if encoder != self.settings.encoder {
            // A preset of one encoder (p4) means nothing to another (superfast).
            self.tuning.preset.clear();
        }
        self.settings.encoder = encoder;
        // Not streaming: the choice applies to the next stream.
        if self.tx.is_none() {
            return Ok(None);
        }
        self.start_video().map(Some).map_err(|e| e.to_string())
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.settings.bitrate_kbps = kbps;
        if let Some(w) = &self.worker {
            unsafe { lav_set_bitrate(w.enc.0, kbps as c_int) };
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
        if let Some(w) = &self.worker {
            unsafe { lav_request_idr(w.enc.0) };
        }
    }
}

impl Drop for LavcSource {
    fn drop(&mut self) {
        self.stop();
    }
}
