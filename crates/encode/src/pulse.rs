//! Linux system audio through PulseAudio or PipeWire (pipewire-pulse), using
//! the stock `pactl` / `parec` tools.
//!
//! - audio on the box and the PC: record the default output's monitor;
//! - audio on the box only: add a null sink ("steamlink-host"), make it the
//!   default output (moving playing streams there) and record its monitor.
//!   The PC's speakers hear nothing; everything is put back afterwards.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use steamlink_net::stream::MediaFrame;
use tokio::sync::mpsc;
use tracing::{info, warn};

const SINK: &str = "steamlink_host";
/// 10 ms of 48 kHz stereo s16.
const CHUNK_BYTES: usize = 480 * 2 * 2;

fn pactl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("pactl").args(args).output().map_err(|e| format!("pactl: {e}"))?;
    if !out.status.success() {
        return Err(format!("pactl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Move every playing stream to `sink`.
fn move_streams(sink: &str) {
    if let Ok(list) = pactl(&["list", "short", "sink-inputs"]) {
        for id in list.lines().filter_map(|l| l.split_whitespace().next()) {
            let _ = pactl(&["move-sink-input", id, sink]);
        }
    }
}

struct NullSink {
    module: String,
    previous: String,
}

impl NullSink {
    fn create() -> Result<Self, String> {
        // A sink left over from a crash.
        if let Ok(mods) = pactl(&["list", "short", "modules"]) {
            for l in mods.lines().filter(|l| l.contains("module-null-sink") && l.contains(&format!("sink_name={SINK}"))) {
                if let Some(id) = l.split_whitespace().next() {
                    let _ = pactl(&["unload-module", id]);
                }
            }
        }
        let previous = pactl(&["get-default-sink"])?;
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SINK}"),
            "sink_properties=device.description=steamlink-host",
        ])?;
        pactl(&["set-default-sink", SINK])?;
        move_streams(SINK);
        info!(previous, "PC speakers silenced while streaming (sound goes to the box only)");
        Ok(Self { module, previous })
    }
}

impl Drop for NullSink {
    fn drop(&mut self) {
        let _ = pactl(&["set-default-sink", &self.previous]);
        move_streams(&self.previous);
        let _ = pactl(&["unload-module", &self.module]);
        info!("PC speakers back");
    }
}

/// Record until `stop` is set. Errors if PulseAudio/PipeWire tools are missing.
pub fn capture(tx: &mpsc::UnboundedSender<MediaFrame>, mute_pc: bool, stop: &AtomicBool) -> Result<(), String> {
    pactl(&["info"])?;
    let sink = if mute_pc { Some(NullSink::create()?) } else { None };
    let device = if sink.is_some() { format!("{SINK}.monitor") } else { "@DEFAULT_MONITOR@".to_owned() };
    let mut child = Command::new("parec")
        .args([
            "--device",
            &device,
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=10",
            "--raw",
            "--client-name=steamlink-host",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("parec: {e} (install pulseaudio-utils)"))?;
    info!(device, "audio capture (PulseAudio/PipeWire)");
    let mut out = child.stdout.take().expect("piped");
    let tx = tx.clone();
    // parec blocks while the output is idle, so read on another thread and
    // stop by killing parec.
    let reader = std::thread::spawn(move || {
        let mut buf = vec![0u8; CHUNK_BYTES];
        while out.read_exact(&mut buf).is_ok() {
            let pcm = buf.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            if tx.send(MediaFrame::Audio { pcm }).is_err() {
                break;
            }
        }
    });
    let mut failed = None;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(Some(status)) = child.try_wait() {
            failed = Some(format!("parec exited ({status})"));
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    drop(sink);
    match failed {
        Some(e) => {
            warn!("{e}");
            Err(e)
        }
        None => {
            info!("audio capture stopped");
            Ok(())
        }
    }
}
