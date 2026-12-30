//! System audio capture (what the PC is playing) as 48 kHz stereo 16-bit PCM.
//!
//! Windows: WASAPI loopback of the default output device (cpal opens an
//! output device as an input stream in loopback mode). Linux: the output's
//! monitor through PulseAudio/PipeWire (see `pulse.rs`), else the default
//! ALSA input.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use steamlink_net::stream::MediaFrame;
use tokio::sync::mpsc;
use tracing::{info, warn};

pub const RATE: u32 = 48_000;
/// 10 ms per packet.
const CHUNK_FRAMES: usize = 480;

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// `mute_pc`: silence the PC's speakers for as long as the capture runs.
    pub fn start(tx: mpsc::UnboundedSender<MediaFrame>, mute_pc: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            #[cfg(target_os = "linux")]
            match crate::pulse::capture(&tx, mute_pc, &flag) {
                Ok(()) => return,
                Err(_) if flag.load(Ordering::Relaxed) => return,
                Err(e) => warn!("PulseAudio/PipeWire capture unavailable ({e}), trying ALSA"),
            }
            let _mute = mute_pc.then(crate::mute::SpeakerMute::engage);
            if let Err(e) = capture(tx, &flag) {
                warn!("audio capture failed: {e}");
            }
        });
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Converts device frames (any rate, any channel count) to 48 kHz stereo and
/// emits fixed 10 ms chunks.
struct Converter {
    in_rate: u32,
    in_channels: usize,
    /// Position in input frames of the next output sample.
    pos: f64,
    prev: [f32; 2],
    out: Vec<i16>,
    tx: mpsc::UnboundedSender<MediaFrame>,
}

impl Converter {
    fn push(&mut self, data: &[f32]) {
        let ch = self.in_channels.max(1);
        let frames = data.len() / ch;
        let frame = |i: usize| -> [f32; 2] {
            let f = &data[i * ch..i * ch + ch];
            if ch == 1 { [f[0], f[0]] } else { [f[0], f[1]] }
        };
        let step = self.in_rate as f64 / RATE as f64;
        // Output samples at input positions pos, pos+step, ... (relative to this block,
        // with index -1 meaning the last frame of the previous block).
        while self.pos < frames as f64 {
            let i = self.pos.floor();
            let t = (self.pos - i) as f32;
            let i = i as isize;
            let a = if i < 1 { self.prev } else { frame(i as usize - 1) };
            let b = if i < 0 { self.prev } else { frame(i as usize) };
            for c in 0..2 {
                let v = a[c] + (b[c] - a[c]) * t;
                self.out.push((v.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
            self.pos += step;
        }
        self.pos -= frames as f64;
        if frames > 0 {
            self.prev = frame(frames - 1);
        }
        while self.out.len() >= CHUNK_FRAMES * 2 {
            let pcm: Vec<i16> = self.out.drain(..CHUNK_FRAMES * 2).collect();
            let _ = self.tx.send(MediaFrame::Audio { pcm });
        }
    }
}

pub fn capture(tx: mpsc::UnboundedSender<MediaFrame>, stop: &AtomicBool) -> Result<(), Box<dyn std::error::Error>> {
    let host = cpal::default_host();
    let device = if cfg!(windows) { host.default_output_device() } else { host.default_input_device() }
        .ok_or("no audio device")?;
    let supported = if cfg!(windows) { device.default_output_config()? } else { device.default_input_config()? };
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    info!(rate = config.sample_rate, channels = config.channels, ?format, "audio capture");

    let mut conv = Converter {
        in_rate: config.sample_rate,
        in_channels: config.channels as usize,
        pos: 0.0,
        prev: [0.0; 2],
        out: Vec::with_capacity(CHUNK_FRAMES * 4),
        tx,
    };
    let err = |e| warn!("audio stream error: {e}");
    let stream = match format {
        cpal::SampleFormat::F32 => device.build_input_stream(config.clone(), move |d: &[f32], _: &_| conv.push(d), err, None)?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            config.clone(),
            move |d: &[i16], _: &_| {
                let f: Vec<f32> = d.iter().map(|&s| s as f32 / 32768.0).collect();
                conv.push(&f)
            },
            err,
            None,
        )?,
        other => return Err(format!("unsupported sample format {other:?}").into()),
    };
    stream.play()?;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stream);
    info!("audio capture stopped");
    Ok(())
}
