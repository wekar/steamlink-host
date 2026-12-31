//! How long the picture stands still when something changes while streaming:
//! the encoder, the picture size, the monitor. Prints the longest gap between
//! frames around each change and writes each part's H.264 to `out/<n>.h264`.
//! `cargo run -p steamlink-encode --example switch_test <out folder>`

use std::time::{Duration, Instant};

use steamlink_encode::lavc::{self, LavcSource};
use steamlink_encode::{Encoder, LavcTuning, VideoSettings, displays};
use steamlink_net::stream::{CaptureSettings, MediaFrame, MediaSource};

fn main() {
    let out = std::path::PathBuf::from(std::env::args().nth(1).expect("output folder"));
    lavc::load(None).expect("load FFmpeg");
    let settings = VideoSettings { encoder: Encoder::Nvenc, bitrate_kbps: 10_000, gop: 0, ..Default::default() };
    let mut src = LavcSource::new(settings, LavcTuning::default());
    src.audio = false;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    println!("start: {:?}", src.start(tx, 1920, 1080));
    let height = |height| CaptureSettings { height, ..Default::default() };
    type Step = (&'static str, Box<dyn Fn(&mut LavcSource)>);
    let mut steps: Vec<Step> = vec![
        ("steady", Box::new(|_| {})),
        ("nvenc -> x264", Box::new(|s| drop(s.set_encoder("x264")))),
        ("x264 -> nvenc", Box::new(|s| drop(s.set_encoder("nvenc")))),
        ("720p", Box::new(move |s| s.set_capture(&height(720)))),
        ("own size", Box::new(move |s| s.set_capture(&height(0)))),
        ("amf (may not exist here)", Box::new(|s| drop(s.set_encoder("amf")))),
        ("two quick changes", Box::new(|s| {
            let _ = s.set_encoder("x264");
            let _ = s.set_encoder("nvenc");
        })),
    ];
    if displays::list().len() > 1 {
        steps.push(("monitor 2", Box::new(|s| s.set_display(1))));
        steps.push(("monitor 1", Box::new(|s| s.set_display(0))));
    }
    let mut last = Instant::now();
    for (n, (name, change)) in steps.iter().enumerate() {
        let (t, mut gap, mut frames, mut keys, mut opened) = (Instant::now(), Duration::ZERO, 0, 0, Vec::new());
        let mut part = Vec::new();
        change(&mut src);
        let returned = t.elapsed();
        while t.elapsed() < Duration::from_millis(1500) {
            match rx.try_recv() {
                Ok(MediaFrame::Video { data, keyframe, .. }) => {
                    if frames > 0 || n > 0 {
                        gap = gap.max(last.elapsed());
                    }
                    last = Instant::now();
                    frames += 1;
                    keys += keyframe as u32;
                    part.extend(data);
                }
                Ok(MediaFrame::Opened(r)) => {
                    if r.is_err() {
                        src.change_failed();
                    }
                    opened.push((r, t.elapsed()));
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_micros(300)),
            }
        }
        std::fs::write(out.join(format!("{n}.h264")), part).unwrap();
        println!("{name}: longest gap {gap:?}, {frames} frames, {keys} keyframes, call returned in {returned:?}, {opened:?}");
    }
    let t = Instant::now();
    src.stop();
    println!("stopped in {:?}", t.elapsed());
}
