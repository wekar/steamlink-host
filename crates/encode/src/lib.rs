//! Screen capture + H.264 encoding through an `ffmpeg` child process.
//!
//! ffmpeg writes an Annex-B H.264 elementary stream with an access unit
//! delimiter (AUD) before every frame; we cut the stream at the AUDs and hand
//! each access unit to the stream session.
//!
//! Encoder settings follow what the box's hardware decoder wants: H.264 High,
//! no B-frames, low-latency CBR, SPS/PPS repeated on every IDR.

pub mod audio;
pub mod mute;
pub mod displays;
pub mod picture;
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(lavc)]
pub mod lavc;
#[cfg(all(lavc, target_os = "linux"))]
pub mod wayland;

/// Folder under `third_party/` with the FFmpeg development build for this OS.
pub const FFMPEG_DIR_NAME: &str = if cfg!(windows) { "ffmpeg-windows" } else { "ffmpeg-linux" };

/// Tuning of the in-process encoder that the ffmpeg CLI path does not use.
#[derive(Debug, Clone)]
pub struct LavcTuning {
    /// VBV buffer in frames at the peak rate (Steam: 1).
    pub vbv_frames: f32,
    /// Peak rate = bitrate x this (Steam: 1.2).
    pub peak_factor: f32,
    /// Slices per picture (Steam: 4); a lost packet then spoils only part of a picture.
    pub slices: u32,
    /// Encoder preset ("" = p4 for NVENC, superfast for x264).
    pub preset: String,
    pub tune: String,
}

impl Default for LavcTuning {
    fn default() -> Self {
        Self { vbv_frames: 1.0, peak_factor: 1.2, slices: 4, preset: String::new(), tune: String::new() }
    }
}

/// The in-process (libavcodec) source, if this build has it and the FFmpeg
/// libraries load (from `dir`, next to the executable or the system path).
pub fn in_process_source(
    settings: VideoSettings,
    tuning: LavcTuning,
    dir: Option<&std::path::Path>,
    audio: bool,
    audio_on_pc: bool,
) -> Result<Box<dyn MediaSource>, String> {
    #[cfg(lavc)]
    {
        lavc::load(dir)?;
        let mut m = lavc::LavcSource::new(settings, tuning);
        m.audio = audio;
        m.audio_on_pc = audio_on_pc;
        Ok(Box::new(m))
    }
    #[cfg(not(lavc))]
    {
        let _ = (settings, tuning, dir, audio, audio_on_pc);
        Err("this build has no in-process encoder (FFmpeg headers were missing at build time)".into())
    }
}

use std::io::Read;
use std::process::{Child, Command, Stdio};

use steamlink_net::stream::{AudioOut, MediaFrame, MediaSource, anyhow_like};
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Amf,
    Qsv,
    Vaapi,
    X264,
}

impl Encoder {
    /// The encoders that can exist on this OS, in the order the panel lists them.
    pub const AVAILABLE: &[Encoder] = if cfg!(windows) {
        &[Encoder::Nvenc, Encoder::Amf, Encoder::Qsv, Encoder::X264]
    } else {
        &[Encoder::Nvenc, Encoder::Vaapi, Encoder::Qsv, Encoder::X264]
    };

    /// Whether each of [`Encoder::AVAILABLE`] can work on this PC: `None` if it
    /// can (or it was not checked: no in-process FFmpeg), else why not. The
    /// encoders are tried once, on the first call; later calls are free.
    pub fn support() -> &'static [(Encoder, Option<String>)] {
        static SUPPORT: std::sync::OnceLock<Vec<(Encoder, Option<String>)>> = std::sync::OnceLock::new();
        SUPPORT.get_or_init(|| {
            Self::AVAILABLE
                .iter()
                .map(|&e| {
                    #[cfg(lavc)]
                    let why = lavc::probe(e).err().filter(|m| m != "FFmpeg not loaded");
                    #[cfg(not(lavc))]
                    let why = None;
                    if let Some(w) = &why {
                        tracing::info!(encoder = e.name(), "encoder not usable on this PC: {w}");
                    }
                    (e, why)
                })
                .collect()
        })
    }

    /// Why this encoder cannot work on this PC, if it cannot.
    pub fn unsupported_reason(self) -> Option<&'static str> {
        Self::support().iter().find(|(e, _)| *e == self).and_then(|(_, w)| w.as_deref())
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
            Self::Qsv => "qsv",
            Self::Vaapi => "vaapi",
            Self::X264 => "x264",
        }
    }
}

impl std::fmt::Display for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for Encoder {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "nvenc" => Self::Nvenc,
            "amf" => Self::Amf,
            "qsv" => Self::Qsv,
            "vaapi" => Self::Vaapi,
            "x264" => Self::X264,
            _ => return Err(format!("unknown encoder {s:?} (nvenc, amf, qsv, vaapi, x264)")),
        })
    }
}

#[derive(Debug, Clone)]
pub struct VideoSettings {
    pub encoder: Encoder,
    /// Which monitor to capture (0 = first).
    pub display: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Keyframe interval in frames.
    pub gop: u32,
    /// Capture this window instead of the monitor (see `CaptureSettings`).
    pub window: Option<u64>,
    /// Output height, 0 = the source's own size.
    pub height: u32,
    /// Crop to 16:9 to fill the TV.
    pub fill: bool,
    pub ffmpeg: String,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            encoder: if cfg!(windows) { Encoder::Nvenc } else { Encoder::Vaapi },
            display: 0,
            fps: 60,
            bitrate_kbps: 20_000,
            gop: 60,
            window: None,
            height: 0,
            fill: false,
            ffmpeg: "ffmpeg".into(),
        }
    }
}

pub struct FfmpegSource {
    pub settings: VideoSettings,
    /// Also capture system audio.
    pub audio: bool,
    /// Keep the PC's own speakers playing while streaming.
    pub audio_on_pc: bool,
    child: Option<Child>,
    audio_capture: Option<audio::AudioCapture>,
    /// Where frames go while a stream runs.
    tx: Option<mpsc::UnboundedSender<MediaFrame>>,
    /// Largest picture the box accepts.
    max: (u32, u32),
    /// Picture size of the running capture.
    running: Option<(u32, u32)>,
}

impl FfmpegSource {
    pub fn new(settings: VideoSettings) -> Self {
        Self { settings, audio: true, audio_on_pc: false, child: None, audio_capture: None, tx: None, max: (1920, 1080), running: None }
    }

    fn args(&self, width: u32, height: u32) -> Vec<String> {
        let s = &self.settings;
        let b = format!("{}k", s.bitrate_kbps);
        // VBV of 4 frames: room for detail without big latency.
        let vbv = format!("{}k", (s.bitrate_kbps / s.fps.max(1)).max(100) * 4);
        let mut a: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()];

        // Capture (+ scaling to what the box asked for).
        if cfg!(windows) {
            // Hardware encoders take the D3D11 frames as they are (the monitor's
            // own size); x264 needs them in system memory.
            let scale = if s.encoder == Encoder::X264 {
                format!(",hwdownload,format=bgra,scale={width}:{height}")
            } else {
                String::new()
            };
            a.extend([
                "-filter_complex".into(),
                format!("ddagrab=output_idx={}:framerate={}:draw_mouse=1{scale}", s.display, s.fps),
            ]);
        } else {
            let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
            let mon = displays::list().into_iter().find(|d| d.index == s.display);
            let (x, y, w, h) = mon.map_or((0, 0, width, height), |d| (d.x, d.y, d.width, d.height));
            a.extend([
                "-f".into(),
                "x11grab".into(),
                "-framerate".into(),
                s.fps.to_string(),
                "-video_size".into(),
                format!("{w}x{h}"),
                "-i".into(),
                format!("{display}+{x},{y}"),
                "-vf".into(),
                if s.encoder == Encoder::Vaapi {
                    format!("format=nv12,hwupload,scale_vaapi={width}:{height}")
                } else {
                    format!("scale={width}:{height}")
                },
            ]);
            if s.encoder == Encoder::Vaapi {
                a.splice(3..3, ["-vaapi_device".into(), "/dev/dri/renderD128".into()]);
            }
        }

        let common = |a: &mut Vec<String>| {
            a.extend(["-b:v".into(), b.clone(), "-maxrate".into(), b.clone(), "-bufsize".into(), vbv.clone()]);
            a.extend(["-bf".into(), "0".into(), "-g".into(), s.gop.to_string()]);
        };
        match s.encoder {
            Encoder::Nvenc => {
                // p5 + low-latency tuning: much sharper than p1/ull at the same bitrate,
                // a few ms slower (no B-frames, no lookahead, so still low latency).
                a.extend(["-c:v", "h264_nvenc", "-preset", "p5", "-tune", "ll", "-zerolatency", "1"].map(String::from));
                a.extend(["-rc", "cbr", "-spatial-aq", "1", "-aq-strength", "8", "-profile:v", "high"].map(String::from));
                a.extend(["-forced-idr", "1", "-delay", "0", "-rc-lookahead", "0"].map(String::from));
                common(&mut a);
            }
            Encoder::Amf => {
                a.extend(["-c:v", "h264_amf", "-usage", "ultralowlatency", "-rc", "cbr", "-profile:v", "high"].map(String::from));
                common(&mut a);
            }
            Encoder::Qsv => {
                a.extend(["-c:v", "h264_qsv", "-preset", "veryfast", "-low_delay_brc", "1", "-profile:v", "high"].map(String::from));
                common(&mut a);
            }
            Encoder::Vaapi => {
                a.extend(["-c:v", "h264_vaapi", "-rc_mode", "CBR", "-profile:v", "high"].map(String::from));
                common(&mut a);
            }
            Encoder::X264 => {
                a.extend(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "high"].map(String::from));
                a.extend(["-pix_fmt", "yuv420p", "-x264-params", "nal-hrd=cbr:repeat-headers=1"].map(String::from));
                common(&mut a);
            }
        }
        // AUD before each frame (our frame boundary); drop SEI and CBR filler.
        a.extend([
            "-bsf:v".into(),
            "h264_metadata=aud=insert,filter_units=remove_types=6|12".into(),
            "-an".into(),
            "-f".into(),
            "h264".into(),
            "-".into(),
        ]);
        a
    }
}

impl MediaSource for FfmpegSource {
    fn start(&mut self, tx: mpsc::UnboundedSender<MediaFrame>, width: u32, height: u32) -> anyhow_like::Result<(u32, u32)> {
        self.stop();
        self.max = (width, height);
        let (width, height) = self.picture_size();
        let args = self.args(width, height);
        info!(encoder = ?self.settings.encoder, "starting {} {}", self.settings.ffmpeg, args.join(" "));
        let mut cmd = Command::new(&self.settings.ffmpeg);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn()?;
        let mut stdout = child.stdout.take().expect("piped");
        self.child = Some(child);
        self.tx = Some(tx.clone());
        self.restart_audio();
        self.running = Some((width, height));
        let video_tx = tx;
        // Reader thread: raw pipe chunks. Splitter thread: cuts frames at AUDs and,
        // so a frame does not wait for the next one, also sends the last frame
        // once the pipe has been quiet for 2 ms (ffmpeg writes a frame at once).
        let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 16];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if chunk_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
            warn!("ffmpeg video stream ended");
        });
        std::thread::spawn(move || {
            let tx = video_tx;
            let mut splitter = AccessUnits::default();
            let send = |au: Vec<u8>| {
                let keyframe = contains_idr(&au);
                tx.send(MediaFrame::Video { data: au, keyframe, taken: std::time::Instant::now() }).is_ok()
            };
            loop {
                match chunk_rx.recv_timeout(std::time::Duration::from_millis(2)) {
                    Ok(chunk) => {
                        for au in splitter.push(&chunk) {
                            if !send(au) {
                                return;
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(au) = splitter.flush()
                            && !send(au)
                        {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        Ok((width, height))
    }

    fn set_display(&mut self, index: u32) {
        self.settings.display = index;
        self.restart_and_report();
    }

    fn set_capture(&mut self, c: &steamlink_net::stream::CaptureSettings) {
        if c.window.is_some() || c.height != 0 || c.fill {
            warn!("window capture and picture size need the in-process encoder (FFmpeg libraries); the ffmpeg CLI keeps the monitor");
        }
    }

    fn set_encoder(&mut self, name: &str) -> Result<bool, String> {
        self.settings.encoder = name.parse()?;
        self.restart_and_report();
        Ok(self.tx.is_some())
    }

    fn request_keyframe(&mut self) {
        // The ffmpeg CLI cannot be told to make an IDR, but a fresh encoder starts with one.
        info!("keyframe requested: restarting the encoder");
        self.restart_video();
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.settings.bitrate_kbps = kbps;
        self.restart_video();
    }

    fn set_audio(&mut self, out: AudioOut) {
        self.audio = out != AudioOut::Pc;
        self.audio_on_pc = out != AudioOut::Box;
        if self.child.is_some() {
            self.restart_audio();
        }
    }

    fn stop(&mut self) {
        self.running = None;
        self.tx = None;
        self.audio_capture = None;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
            info!("capture stopped");
        }
    }
}

impl FfmpegSource {
    /// The picture we stream: the monitor's own size (hardware encoders take
    /// the captured frames as they are), or the box's size for x264.
    fn picture_size(&self) -> (u32, u32) {
        if self.settings.encoder == Encoder::X264 || !cfg!(windows) {
            return self.max;
        }
        displays::list()
            .into_iter()
            .find(|d| d.index == self.settings.display)
            .map_or(self.max, |d| (d.width, d.height))
    }

    /// Restart ffmpeg and tell the stream about it.
    fn restart_and_report(&mut self) {
        let Some(tx) = self.tx.clone() else { return };
        let r = self.restart_video().ok_or_else(|| "ffmpeg could not be started".to_owned());
        let _ = tx.send(MediaFrame::Opened(r));
    }

    /// Restart ffmpeg with the current settings, keeping audio running.
    fn restart_video(&mut self) -> Option<(u32, u32)> {
        let tx = self.tx.clone()?;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let audio = self.audio_capture.take();
        let max = self.max;
        let r = MediaSource::start(self, tx, max.0, max.1).ok();
        if audio.is_some() {
            drop(self.audio_capture.take());
            self.audio_capture = audio;
        }
        r
    }

    /// (Re)start audio capture with the current settings; dropping the old
    /// capture also gives the PC its sound back.
    fn restart_audio(&mut self) {
        self.audio_capture = None;
        if let (true, Some(tx)) = (self.audio, self.tx.clone()) {
            self.audio_capture = Some(audio::AudioCapture::start(tx, !self.audio_on_pc));
        }
    }
}

impl Drop for FfmpegSource {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Splits an Annex-B byte stream into access units at AUD NAL units.
#[derive(Default)]
pub struct AccessUnits {
    buf: Vec<u8>,
}

impl AccessUnits {
    /// Hand out the buffered (last, complete) access unit.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        let starts_with_aud = self.buf.len() > 5
            && (self.buf.starts_with(&[0, 0, 0, 1]) && self.buf[4] & 0x1f == 9
                || self.buf.starts_with(&[0, 0, 1]) && self.buf[3] & 0x1f == 9);
        (starts_with_aud && self.buf.len() > 8).then(|| std::mem::take(&mut self.buf))
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        // Positions of AUD start codes (00 00 00 01 09 / 00 00 01 09).
        let mut starts = Vec::new();
        let b = &self.buf;
        let mut i = 0;
        while i + 3 < b.len() {
            if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 && b[i + 3] & 0x1f == 9 {
                let s = if i > 0 && b[i - 1] == 0 { i - 1 } else { i };
                starts.push(s);
                i += 3;
            } else {
                i += 1;
            }
        }
        if starts.len() >= 2 {
            for w in starts.windows(2) {
                out.push(self.buf[w[0]..w[1]].to_vec());
            }
            let last = *starts.last().unwrap();
            self.buf.drain(..last);
        }
        out
    }
}

/// Drop NAL units of the given types (e.g. 6 = SEI, 12 = filler) from an
/// Annex-B access unit; the box does not need them.
pub fn strip_nals(au: &[u8], drop: &[u8]) -> Vec<u8> {
    // Start offsets of every start code (00 00 01, with an optional leading 00).
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(if i > 0 && au[i - 1] == 0 { i - 1 } else { i });
            i += 3;
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        return au.to_vec();
    }
    let mut out = Vec::with_capacity(au.len());
    out.extend_from_slice(&au[..starts[0]]);
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(au.len());
        let unit = &au[s..end];
        let header = unit.iter().skip_while(|&&b| b == 0).nth(1).copied().unwrap_or(0);
        if !drop.contains(&(header & 0x1f)) {
            out.extend_from_slice(unit);
        }
    }
    out
}

/// Does this access unit contain an IDR slice (NAL type 5)?
pub fn contains_idr(au: &[u8]) -> bool {
    au.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1f == 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_sei_and_filler() {
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x06, 9, 9, 0, 0, 0, 1, 0x65, 7, 0, 0, 1, 0x0c, 0xff];
        assert_eq!(strip_nals(&au, &[6, 12]), vec![0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x65, 7]);
    }

    #[test]
    fn splits_at_aud() {
        let mut s = AccessUnits::default();
        let au1 = [0, 0, 0, 1, 9, 0x10, 0, 0, 0, 1, 0x65, 1, 2];
        let au2 = [0, 0, 0, 1, 9, 0x30, 0, 0, 1, 0x41, 3];
        assert!(s.push(&au1).is_empty());
        let got = s.push(&au2);
        assert_eq!(got, vec![au1.to_vec()]);
        assert!(contains_idr(&got[0]));
        let got = s.push(&au1);
        assert_eq!(got, vec![au2.to_vec()]);
        assert!(!contains_idr(&got[0]));
    }
}

/// Is the screen captured through the Wayland portal (not x11grab)?
#[cfg(target_os = "linux")]
pub fn portal_capture() -> bool {
    #[cfg(lavc)]
    return wayland::wanted();
    #[cfg(not(lavc))]
    false
}

/// The newest screen picture for the phone's Screen view on Wayland:
/// (width, height, BGRx), see `wayland::snapshot`.
#[cfg(target_os = "linux")]
pub fn portal_snapshot() -> Option<(u32, u32, Vec<u8>)> {
    #[cfg(lavc)]
    return wayland::snapshot();
    #[cfg(not(lavc))]
    None
}
