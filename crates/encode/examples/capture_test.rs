//! Smoke test of window capture, scaling and live switches:
//! 1 s a window (HWND) at 1080p, then monitor 1 scaled to 1080p, then the
//! encoder switched to x264. Prints the picture size and the longest gap
//! between frames around each switch; writes the H.264 to `out`.
//! `cargo run -p steamlink-encode --example capture_test <hwnd> <out.h264>`

use std::io::Write;
use std::time::{Duration, Instant};

use steamlink_encode::lavc::{self, LavcSource};
use steamlink_encode::{Encoder, LavcTuning, VideoSettings};
use steamlink_net::stream::{MediaFrame, MediaSource};

fn main() {
    let hwnd: u64 = std::env::args().nth(1).expect("hwnd").parse().expect("hwnd number");
    let mut out = std::fs::File::create(std::env::args().nth(2).expect("output file")).expect("create output");
    lavc::load(None).expect("load FFmpeg");
    let settings = VideoSettings { encoder: Encoder::Nvenc, bitrate_kbps: 10_000, gop: 0, window: Some(hwnd), height: 1080, ..Default::default() };
    let mut src = LavcSource::new(settings, LavcTuning::default());
    src.audio = false;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let size = src.start(tx, 1920, 1080).expect("start");
    println!("window at 1080p: picture {size:?}");

    let t0 = Instant::now();
    let mut last = Instant::now();
    let mut gap = Duration::ZERO;
    let mut frames = 0;
    let mut step = 0;
    while t0.elapsed() < Duration::from_secs(4) {
        let phase = t0.elapsed().as_secs_f32();
        if step == 0 && phase > 1.5 {
            println!("  {frames} frames, longest gap {gap:?}");
            src.set_display(1);
            println!("monitor 1 at 1080p");
            (frames, gap, step) = (0, Duration::ZERO, 1);
        }
        if step == 1 && phase > 2.7 {
            println!("  {frames} frames, longest gap {gap:?}");
            let r = src.set_encoder("x264");
            println!("encoder -> x264: {r:?}");
            (frames, gap, step) = (0, Duration::ZERO, 2);
        }
        match rx.try_recv() {
            Ok(MediaFrame::Video { data, .. }) => {
                frames += 1;
                gap = gap.max(last.elapsed());
                last = Instant::now();
                out.write_all(&data).unwrap();
            }
            Ok(MediaFrame::Opened(r)) => println!("  opened: {r:?}"),
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    println!("  {frames} frames, longest gap {gap:?}");
    src.stop();
}
