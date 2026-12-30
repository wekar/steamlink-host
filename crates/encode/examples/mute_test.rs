//! Checks that loopback capture still hears a tone while the speakers are muted.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn main() {
    let host = cpal::default_host();
    let out = host.default_output_device().unwrap();
    let cfg: cpal::StreamConfig = out.default_output_config().unwrap().into();
    let (rate, ch) = (cfg.sample_rate as f32, cfg.channels as usize);
    let mut t = 0f32;
    let tone = out
        .build_output_stream(
            cfg.clone(),
            move |d: &mut [f32], _: &_| {
                for f in d.chunks_mut(ch) {
                    let v = (t * 440.0 * std::f32::consts::TAU / rate).sin() * 0.05;
                    f.iter_mut().for_each(|s| *s = v);
                    t += 1.0;
                }
            },
            |e| eprintln!("{e}"),
            None,
        )
        .unwrap();
    tone.play().unwrap();
    for mute in [false, true] {
        let _m = mute.then(steamlink_encode::mute::SpeakerMute::engage);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let th = std::thread::spawn(move || steamlink_encode::audio::capture(tx, &s2).unwrap());
        std::thread::sleep(Duration::from_millis(800));
        stop.store(true, Ordering::Relaxed);
        th.join().unwrap();
        let mut sum = 0f64;
        let mut n = 0usize;
        while let Ok(steamlink_net::stream::MediaFrame::Audio { pcm }) = rx.try_recv() {
            for s in pcm { sum += (s as f64).powi(2); n += 1; }
        }
        println!("muted={mute} samples={n} rms={:.1}", (sum / n.max(1) as f64).sqrt());
    }
}
