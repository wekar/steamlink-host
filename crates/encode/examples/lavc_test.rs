//! Smoke test of the in-process encoder: capture monitor 0 for a few seconds,
//! ask for an IDR after 1 s and change the bitrate after 2 s.
//! `cargo run -p steamlink-encode --example lavc_test [nvenc|x264]`

use std::time::{Duration, Instant};

use steamlink_encode::LavcTuning;
use steamlink_encode::lavc::{self, LavcSource};
use steamlink_encode::{Encoder, VideoSettings};
use steamlink_net::stream::{MediaFrame, MediaSource};

fn main() {
    tracing_subscriber_init();
    let enc: Encoder = std::env::args().nth(1).unwrap_or("nvenc".into()).parse().unwrap();
    lavc::load(None).expect("load FFmpeg");
    let mut src = LavcSource::new(
        VideoSettings { encoder: enc, bitrate_kbps: 10_000, gop: 0, ..Default::default() },
        LavcTuning::default(),
    );
    src.audio = false;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let size = src.start(tx, 1920, 1080).expect("start");
    println!("picture {size:?}");
    let t0 = Instant::now();
    let (mut idr_sent, mut rate_sent) = (false, false);
    let mut per_sec = (0usize, 0u64);
    let mut sec = 0;
    while t0.elapsed() < Duration::from_secs(4) {
        if !idr_sent && t0.elapsed() > Duration::from_secs(1) {
            src.request_keyframe();
            idr_sent = true;
            println!("-- IDR requested at {:?}", t0.elapsed());
        }
        if !rate_sent && t0.elapsed() > Duration::from_secs(2) {
            src.set_bitrate(5_000);
            rate_sent = true;
            println!("-- bitrate 5000 at {:?}", t0.elapsed());
        }
        match rx.try_recv() {
            Ok(MediaFrame::Video { data, keyframe, .. }) => {
                per_sec.0 += 1;
                per_sec.1 += data.len() as u64;
                if keyframe {
                    println!("keyframe {} bytes at {:?}", data.len(), t0.elapsed());
                }
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
        if t0.elapsed().as_secs() > sec {
            println!("second {sec}: {} frames, {} kbit/s", per_sec.0, per_sec.1 * 8 / 1000);
            per_sec = (0, 0);
            sec = t0.elapsed().as_secs();
        }
    }
    src.stop();
}

fn tracing_subscriber_init() {}
