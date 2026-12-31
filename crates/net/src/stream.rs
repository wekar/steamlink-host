//! UDP 27031: one streaming session with the box.
//!
//! Control channel (1) messages are `[u8 msg type][body]`. Types 1, 2, 6 and 7
//! travel in the clear; every other control message is encrypted
//! as `body = HMAC-MD5(key, p) || AES-CBC(key, iv = that HMAC, p)`
//! with `p = u64_le(sequence) || protobuf`, one sequence counter per direction.
//!
//! Session: Connect -> ClientHandshake -> ServerHandshake(MTU) -> AuthenticationRequest
//! (HMAC-SHA256(key, "Steam In-Home Streaming")) -> AuthenticationResponse ->
//! NegotiationInit -> NegotiationSetConfig (box, then echoed by us) ->
//! NegotiationComplete -> StartAudioData / StartVideoData -> data.
//!
//! Data channels carry `[u8 1 = DataPacket][12-byte frame header][payload]`, the
//! frame header being `u16 frame id, u32 timestamp, u16 0, u32 0`. Video
//! payloads start with a 7-byte header `u16 sequence, u8 flags, u16 0, u16 0`
//! (flags: 0x08 last packet of the frame, 0x10 keyframe). Raw audio payloads
//! are 16-bit little-endian interleaved PCM.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use prost::Message;
use steamlink_proto::session::{
    self as wire, AuthRequest, AuthResponse, Config, ConfigMsg, HelloInfo, HideCursor, NetworkTest as NetworkTestMsg, Offer,
    PcmFormat, RemoteHid, ServerHello, StartAudio, StartVideo, TargetBitrate,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::crypto;
use crate::remote::{STREAM_PORT, SessionOffer};
use crate::transport::{Header, Link, ptype};

const CHANNEL_CONTROL: u8 = 1;
const CHANNEL_AUDIO: u8 = 3;
const CHANNEL_VIDEO: u8 = 4;
const MTU: usize = 1300;
/// More video than this waiting to be sent is too late to be useful: it is
/// dropped and the picture starts again with a keyframe.
const MAX_BACKLOG: Duration = Duration::from_millis(250);
/// This much leaves at once. Steam sends every picture in one go (measured: 58 kB
/// in 2 ms, usual pictures in 0.05 ms), and on Wi-Fi that is the best way: the
/// access point passes packets that arrive together on in one transmission,
/// while packets that trickle in each need their own. Only what is beyond it
/// (a very large picture) is spread out, as it could overflow the box's buffer.
const BURST_BYTES: f64 = 64.0 * 1024.0;
/// Socket buffers, as large as Steam's.
const SOCKET_BUFFER: usize = 4 << 20;
/// How long the extra error correction stays on after a lost picture.
const FEC_BOOST_TIME: Duration = Duration::from_secs(20);
/// The box drops the session after a few seconds of silence.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Control message ids (first byte of a control-channel message).
pub mod ctrl {
    pub const AUTH_REQUEST: u8 = 1;
    pub const AUTH_RESPONSE: u8 = 2;
    pub const NEGOTIATION_INIT: u8 = 3;
    pub const NEGOTIATION_SET_CONFIG: u8 = 4;
    pub const NEGOTIATION_COMPLETE: u8 = 5;
    pub const CLIENT_HANDSHAKE: u8 = 6;
    pub const SERVER_HANDSHAKE: u8 = 7;
    pub const START_NETWORK_TEST: u8 = 8;
    pub const KEEP_ALIVE: u8 = 9;
    pub const START_AUDIO_DATA: u8 = 50;
    pub const STOP_AUDIO_DATA: u8 = 51;
    pub const START_VIDEO_DATA: u8 = 52;
    pub const STOP_VIDEO_DATA: u8 = 53;
    pub const MOUSE_MOTION: u8 = 54;
    pub const MOUSE_WHEEL: u8 = 55;
    pub const MOUSE_DOWN: u8 = 56;
    pub const MOUSE_UP: u8 = 57;
    pub const KEY_DOWN: u8 = 58;
    pub const KEY_UP: u8 = 59;
    pub const HIDE_CURSOR: u8 = 64;
    pub const QUIT_REQUEST: u8 = 83;
    pub const REMOTE_HID: u8 = 106;
    pub const SET_TARGET_BITRATE: u8 = 94;
    pub const STOP_REQUEST: u8 = 129;
}

fn is_plaintext(msg_type: u8) -> bool {
    matches!(msg_type, 1 | 2 | 6 | 7)
}

const AUTH_MESSAGE: &[u8] = b"Steam In-Home Streaming";

/// What the session needs from the rest of the host.
pub trait MediaSource: Send {
    /// Start capture; frames go to `tx` until [`MediaSource::stop`].
    /// Returns the size of the picture it will produce.
    fn start(&mut self, tx: mpsc::UnboundedSender<MediaFrame>, width: u32, height: u32) -> anyhow_like::Result<(u32, u32)>;
    fn stop(&mut self);
    /// Change where the sound plays, also in the middle of a stream.
    fn set_audio(&mut self, _out: AudioOut) {}
    /// Stream another monitor. While capturing, this and the next two return
    /// at once; the outcome comes as [`MediaFrame::Opened`].
    fn set_display(&mut self, _index: u32) {}
    /// Capture a window or change the picture size.
    fn set_capture(&mut self, _c: &CaptureSettings) {}
    /// Use another video encoder. True if an outcome will follow.
    fn set_encoder(&mut self, _name: &str) -> Result<bool, String> {
        Err("this backend cannot switch encoders".into())
    }
    /// The last change did not work: go back to the settings still streaming.
    fn change_failed(&mut self) {}
    /// An Opus encoder for the session's audio, if this source can make one.
    fn opus_encoder(&self, _channels: u32) -> Option<Box<dyn AudioEncoder>> {
        None
    }
    /// Change the video bitrate of the running encoder.
    fn set_bitrate(&mut self, _kbps: u32) {}
    /// The box lost video data and needs a keyframe as soon as possible.
    fn request_keyframe(&mut self) {}
}

/// Where the sound plays while streaming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioOut {
    /// TV only; the PC's speakers are muted while streaming.
    Box,
    /// PC only; the box gets the picture only.
    Pc,
    /// Both.
    Both,
}

impl std::str::FromStr for AudioOut {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "box" => Ok(Self::Box),
            "pc" => Ok(Self::Pc),
            "both" => Ok(Self::Both),
            o => Err(format!("unknown audio output {o:?} (box, pc, both)")),
        }
    }
}

/// Where the stream server answers a command, once.
#[derive(Debug, Clone, Default)]
pub struct Reply(Option<std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<(), String>>>>>>);

impl Reply {
    pub fn new() -> (Self, tokio::sync::oneshot::Receiver<Result<(), String>>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Self(Some(std::sync::Arc::new(std::sync::Mutex::new(Some(tx))))), rx)
    }
    fn send(&self, r: Result<(), String>) {
        if let Some(tx) = self.0.as_ref().and_then(|m| m.lock().unwrap().take()) {
            let _ = tx.send(r);
        }
    }
}

/// How the Steam Link box is connected. The box does not tell, so the user does.
///
/// A picture leaves in one go up to `BURST_BYTES`, the rest of it at `pace`.
/// `max_kbps` leaves room for the encoder's peaks (1.2x), 20 % error
/// correction and the packet headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BoxLink {
    /// 7.5 to 10 Mbit/s: what the box takes over Wi-Fi without hitches.
    #[default]
    Wifi,
    /// The box's Ethernet port is a 100 Mbit/s one (~95 Mbit/s of packets).
    Cable,
}

impl BoxLink {
    pub fn name(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Cable => "cable",
        }
    }
    /// The highest video bitrate this connection can carry.
    pub fn max_kbps(self) -> u32 {
        match self {
            Self::Wifi => 10_000,
            Self::Cable => 60_000,
        }
    }
    /// The bitrate limit when the user did not choose one.
    pub fn default_kbps(self) -> u32 {
        match self {
            Self::Wifi => 10_000,
            Self::Cable => 30_000,
        }
    }
    fn pace_bytes_per_sec(self) -> f64 {
        match self {
            Self::Wifi => 80_000_000.0 / 8.0,
            Self::Cable => 90_000_000.0 / 8.0,
        }
    }
}

impl std::str::FromStr for BoxLink {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "wifi" => Ok(Self::Wifi),
            "cable" => Ok(Self::Cable),
            o => Err(format!("unknown connection {o:?} (wifi, cable)")),
        }
    }
}

/// Commands for the running stream server.
#[derive(Debug, Clone)]
pub enum Command {
    SetAudio(AudioOut),
    SetDisplay(u32),
    SetBitrate(u32),
    /// How the box is connected; also sets the bitrate limit (kbit/s).
    SetLink(BoxLink, u32),
    /// Switch the video encoder (nvenc, amf, qsv, vaapi, x264). The reply says
    /// whether it opened; if not, the previous encoder keeps streaming.
    SetEncoder(String, Reply),
    /// What to capture (a window instead of the monitor) and at what size.
    SetCapture(CaptureSettings),
    /// Drop the box's session (it goes back to its menu).
    Disconnect,
}

/// Tiny local error alias so this crate does not depend on anyhow.
pub mod anyhow_like {
    pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
}

#[derive(Debug)]
pub enum MediaFrame {
    /// The video that follows comes from a newly opened capture or encoder and
    /// has this size; or it could not be opened (what ran before goes on).
    Opened(Result<(u32, u32), String>),
    /// One H.264 access unit, Annex-B, and when its picture was captured.
    Video { data: Vec<u8>, keyframe: bool, taken: Instant },
    /// Interleaved 16-bit PCM, 48 kHz.
    Audio { pcm: Vec<i16> },
}

/// Input events from the box, already decoded.
#[derive(Debug, Clone)]
pub enum InputEvent {
    Control { msg_type: u8, body: Vec<u8> },
    /// A game controller on the box (remote HID).
    Pad(crate::hid::PadEvent),
}

pub struct StreamConfig {
    pub width: u32,
    pub height: u32,
    pub audio_channels: u32,
    /// Forward error correction for video, in percent (0 = off).
    pub fec_percent: u32,
    /// Bitrate limit (kbit/s).
    pub bitrate_kbps: u32,
    /// How the box is connected.
    pub link: BoxLink,
    /// Follow the network between `min_bitrate_kbps` and `bitrate_kbps` (Steam's
    /// dynamic bitrate); otherwise the bitrate stays at `bitrate_kbps`.
    pub adaptive_bitrate: bool,
    /// The adaptive bitrate never goes below this.
    pub min_bitrate_kbps: u32,
    /// Offer Opus audio (what Steam sends; ~128 kbit/s instead of 1.5 Mbit/s
    /// raw PCM). Turned off by `run` if the media source has no Opus encoder.
    pub opus_audio: bool,
}

/// What the picture shows and how big it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureSettings {
    /// Capture this window (Windows HWND, X11 window id; 0 on Wayland = pick
    /// it in the portal's dialog) instead of the chosen monitor.
    pub window: Option<u64>,
    /// Output height (720, 1080, ...; 0 = the source's own size). The picture
    /// is scaled to fit, keeping its shape, and never exceeds what the box takes.
    pub height: u32,
    /// Fill a 16:9 picture by cutting off the edges instead of showing the
    /// source's own shape.
    pub fill: bool,
}

/// Compresses the 10 ms PCM chunks of [`MediaFrame::Audio`].
pub trait AudioEncoder: Send {
    /// One packet per chunk (`None` = nothing to send this time).
    fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>>;
}

/// A dynamic bitrate that behaves like Steam's, without
/// its delay probe and per-bitrate loss histogram (the histogram starts at
/// 50 Mbit/s, above anything a Steam Link uses).
///
/// - `link`, the usable bandwidth estimate, starts at the limit. While the box
///   reports lost data (and for 0.5 s after) it shrinks by up to 1.5 % a frame;
///   otherwise it creeps towards 1.2x the measured output rate (2.5 % a frame
///   when well below its long-term average, 0.6 % near it).
/// - right after a loss the target drops to 8 % of `link` and ramps back over
///   0.5 s (here: to the floor, which also makes the recovery IDR small).
/// - losses in the first 5 s and 2 s after a capture change are ignored.
///
/// FFmpeg's NVENC resets the encoder (an IDR) on every bitrate change, so the
/// new target is applied together with the loss IDR, or when it moved 8 %
/// and 2 s passed since the last change.
struct DynamicBitrate {
    enabled: bool,
    /// The lowest bitrate asked for; `min` is never above `max`.
    floor: f32,
    min: f32,
    max: f32,
    link: f32,
    long_term: f32,
    samples: std::collections::VecDeque<(Instant, u32)>,
    started: Instant,
    capture_changed: Instant,
    last_loss: Option<Instant>,
    applied: u32,
    last_apply: Instant,
}

impl DynamicBitrate {
    fn new(max_kbps: u32, min_kbps: u32, enabled: bool) -> Self {
        let max = max_kbps as f32 / 1000.0;
        let now = Instant::now();
        Self {
            enabled,
            floor: min_kbps as f32 / 1000.0,
            min: (min_kbps.min(max_kbps)) as f32 / 1000.0,
            max,
            link: max,
            long_term: max,
            samples: Default::default(),
            started: now,
            capture_changed: now,
            last_loss: None,
            applied: max_kbps,
            last_apply: now,
        }
    }

    /// A new session: start over from the limit.
    fn reset(&mut self) {
        *self = Self::new((self.max * 1000.0) as u32, (self.floor * 1000.0) as u32, self.enabled);
    }

    fn set_limit(&mut self, max_kbps: u32) {
        self.max = max_kbps as f32 / 1000.0;
        self.min = self.floor.min(self.max);
        self.link = self.link.clamp(self.min, self.max);
        self.long_term = self.long_term.clamp(self.min, self.max);
    }

    /// Output rate of the last 0.25 s, Mbit/s.
    fn measured(&self, now: Instant) -> f32 {
        let recent: Vec<_> = self.samples.iter().filter(|(t, _)| now.duration_since(*t) <= Duration::from_millis(250)).collect();
        if recent.len() < 2 {
            return 0.0;
        }
        let span = recent.last().unwrap().0.duration_since(recent[0].0).as_secs_f32().max(1.0 / 60.0);
        let bits: u32 = recent[1..].iter().map(|(_, b)| b * 8).sum();
        bits as f32 / 1e6 / span
    }

    /// 0.08 right after a loss, back to 1 after 0.5 s.
    fn after_loss(&self, now: Instant) -> f32 {
        self.last_loss.map_or(1.0, |t| (now.duration_since(t).as_secs_f32() * 2.0).clamp(0.08, 1.0))
    }

    /// Called for every video frame sent.
    fn on_frame(&mut self, bytes: usize) {
        let now = Instant::now();
        self.samples.push_back((now, bytes as u32));
        if self.samples.len() > 30 {
            self.samples.pop_front();
        }
        let meas = self.measured(now);
        self.long_term = self.long_term * 0.99683 + self.link * 0.00317;
        let ac = self.after_loss(now);
        if self.last_loss.is_some_and(|t| now.duration_since(t) < Duration::from_millis(500)) {
            self.link = (self.link * (1.0 - (1.0 - ac) * 0.015)).clamp(self.min, self.max);
        } else {
            let alpha = if self.link >= self.long_term * 0.95 { 0.006 } else { 0.025 };
            let towards = (meas * 1.2 * alpha + (1.0 - alpha) * self.link).clamp(self.min, self.max);
            if towards > self.link {
                self.link = towards;
            }
        }
    }

    /// The box lost data. Returns false if the loss is ignored.
    fn on_loss(&mut self) -> bool {
        let now = Instant::now();
        if now.duration_since(self.started) < Duration::from_secs(5)
            || now.duration_since(self.capture_changed) < Duration::from_secs(2)
        {
            return false;
        }
        self.last_loss = Some(now);
        true
    }

    fn target_kbps(&self) -> u32 {
        let t = (self.link * self.after_loss(Instant::now())).clamp(self.min, self.max);
        (t * 1000.0) as u32
    }

    /// The bitrate to switch the encoder to, if a change is due.
    /// `with_idr`: an IDR is being made anyway, so a change costs nothing extra.
    fn decide(&mut self, with_idr: bool) -> Option<u32> {
        if !self.enabled {
            return None;
        }
        let t = self.target_kbps();
        let moved = (t as f32 - self.applied as f32).abs() / self.applied.max(1) as f32;
        let due = if with_idr { moved >= 0.03 } else { moved >= 0.08 && self.last_apply.elapsed() >= Duration::from_secs(2) };
        if !due {
            return None;
        }
        self.applied = t;
        self.last_apply = Instant::now();
        Some(t)
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Phase {
    Handshake,
    Authenticated,
    Negotiated,
    Streaming,
}

struct Session {
    /// Game controllers on the box.
    hid: crate::hid::Hid,
    /// Where controller events go (set on the first one; used to unplug the
    /// pads when the session ends).
    pad_tx: Option<mpsc::UnboundedSender<InputEvent>>,
    /// Opus encoder when the box chose Opus.
    opus: Option<Box<dyn AudioEncoder>>,
    /// The box chose raw PCM.
    raw_audio: bool,
    addr: SocketAddr,
    key: Vec<u8>,
    link: Link,
    phase: Phase,
    tx_seq: u64,
    rx_seq: u64,
    last_heard: Instant,
    config: Option<Config>,
    video_seq: u16,
    video_frame: u16,
    audio_frame: u16,
    waiting_for_keyframe: bool,
    frames_sent: u64,
    video_bytes: u64,
    test: Option<NetworkTest>,
    last_keyframe_request: Option<Instant>,
    /// Unique video packet ids the box reported missing.
    video_lost: u64,
    lost_seen: std::collections::HashSet<u16>,
    /// Parity added to every video frame, in percent of its data packets.
    fec_percent: u32,
    /// The size last announced to the box.
    announced: Option<(u32, u32)>,
    last_loss: Option<Instant>,
    /// Times the box reported a picture it could not rebuild.
    frames_lost: u64,
}

/// The box measures its link by asking the host for `frames` frames of
/// `bytes` each at `interval`; it only counts the bytes that arrive.
struct NetworkTest {
    frames_left: u32,
    bytes: usize,
    interval: Duration,
    next_at: Instant,
    frame_id: u16,
    kbps: u32,
    packets_sent: u64,
    /// Unique packet ids the box reported missing.
    lost: std::collections::HashSet<u16>,
    /// Packets waiting to go out, paced at the test bitrate (no bursts).
    queue: std::collections::VecDeque<Vec<u8>>,
    budget: f64,
    last_pace: Instant,
    /// Set when the last packet went out; the result is sent a bit later.
    finished_at: Option<Instant>,
}

pub async fn run(
    mut offers: mpsc::UnboundedReceiver<SessionOffer>,
    mut media: Box<dyn MediaSource>,
    mut cfg: StreamConfig,
    input: mpsc::UnboundedSender<InputEvent>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    status: crate::status::SharedStatus,
) -> std::io::Result<()> {
    let mut last_sync = Instant::now();
    if cfg.opus_audio && media.opus_encoder(cfg.audio_channels).is_none() {
        cfg.opus_audio = false;
    }
    info!(codec = if cfg.opus_audio { "opus" } else { "raw PCM" }, "audio codec offered");
    let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, STREAM_PORT))).await?;
    let s = socket2::SockRef::from(&sock);
    if let Err(e) = s.set_send_buffer_size(SOCKET_BUFFER).and(s.set_recv_buffer_size(SOCKET_BUFFER)) {
        debug!("socket buffers stay as they are: {e}");
    }
    info!("stream server listening on UDP {STREAM_PORT}");
    let mut offer: Option<SessionOffer> = None;
    let mut session: Option<Session> = None;
    let (media_tx, mut media_rx) = mpsc::unbounded_channel::<MediaFrame>();
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    // The encoder in use, to fall back to when a switch fails.
    let mut encoder = status.lock().unwrap().encoder.clone();
    // An encoder switch whose outcome is not known yet: the previous encoder,
    // and who waits for the answer.
    let mut switching: Option<(String, Reply)> = None;
    let mut rate = DynamicBitrate::new(cfg.bitrate_kbps, cfg.min_bitrate_kbps, cfg.adaptive_bitrate);
    let mut pace = tokio::time::interval(Duration::from_millis(1));
    pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut queue = SendQueue::new();
    let mut report = Report::default();
    let mut buf = vec![0u8; 65536];

    loop {
        tokio::select! {
            Some(o) = offers.recv() => {
                info!(device = %o.device_name, ip = %o.box_ip, "session offered");
                offer = Some(o);
            }
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                let Some((h, body)) = Header::parse(&buf[..n]) else {
                    debug!(%from, "bad stream packet");
                    continue;
                };
                if h.ptype == ptype::CONNECT {
                    if session.as_ref().is_some_and(|s| s.addr == from && s.link.remote_id == h.src) {
                        // Retransmitted Connect: answer again.
                        let s = session.as_mut().unwrap();
                        s.link.note_remote_timestamp(h.timestamp);
                        let pkt = s.link.connect_ack(h.timestamp);
                        let _ = sock.send_to(&pkt, from).await;
                        continue;
                    }
                    let Some(o) = offer.as_ref().filter(|o| o.box_ip == from.ip()) else {
                        warn!(%from, "connect from a box we did not offer a session to");
                        continue;
                    };
                    if session.is_some() {
                        media.stop();
                    }
                    // Nothing of an earlier session may get into this one.
                    while media_rx.try_recv().is_ok() {}
                    queue.clear();
                    report = Report::default();
                    let local_id = loop { let id: u8 = rand::random(); if id != 0 { break id } };
                    let mut s = Session {
                        hid: Default::default(),
                        pad_tx: None,
                        opus: None,
                        raw_audio: false,
                        addr: from,
                        key: o.session_key.clone(),
                        link: Link::new(local_id, h.src, MTU),
                        phase: Phase::Handshake,
                        tx_seq: 0,
                        rx_seq: 0,
                        last_heard: Instant::now(),
                        config: None,
                        video_seq: 0,
                        video_frame: 0,
                        audio_frame: 0,
                        waiting_for_keyframe: true,
                        frames_sent: 0,
                        video_bytes: 0,
                        test: None,
                        last_keyframe_request: None,
                        video_lost: 0,
                        lost_seen: Default::default(),
                        fec_percent: cfg.fec_percent,
                        announced: None,
                        last_loss: None,
                        frames_lost: 0,
                    };
                    rate.reset();
                    media.set_bitrate(rate.applied);
                    status.lock().unwrap().bitrate_kbps = rate.applied;
                    s.link.crc = body == crate::transport::crc32c(b"Connect").to_le_bytes();
                    s.link.note_remote_timestamp(h.timestamp);
                    info!(%from, crc = s.link.crc, "box connected");
                    let pkt = s.link.connect_ack(h.timestamp);
                    let _ = sock.send_to(&pkt, from).await;
                    status.lock().unwrap().session = Some(crate::status::SessionStatus {
                        box_ip: from.ip().to_string(),
                        device: o.device_name.clone(),
                        phase: "connecting".into(),
                        width: cfg.width,
                        height: cfg.height,
                        started: crate::status::unix_now(),
                        ..Default::default()
                    });
                    session = Some(s);
                    continue;
                }
                let Some(s) = session.as_mut().filter(|s| s.addr == from && h.src == s.link.remote_id) else {
                    debug!(%from, ptype = h.ptype, "packet for no session");
                    if h.ptype != ptype::DISCONNECT {
                        // Tell the box this connection is gone so it stops retrying.
                        let mut l = Link::new(h.dst, h.src, MTU);
                        l.crc = h.crc;
                        let _ = sock.send_to(&l.disconnect(), from).await;
                    }
                    continue;
                };
                s.last_heard = Instant::now();
                s.link.note_remote_timestamp(h.timestamp);
                let was = s.phase;
                let out = s.on_packet(h, body, &cfg, &input, media.as_mut(), &media_tx);
                if was == Phase::Handshake && s.phase != Phase::Handshake {
                    // The offer's key is used up: a second connection with it could
                    // only be someone replaying recorded packets.
                    offer = None;
                }
                if h.channel == CHANNEL_VIDEO && h.ptype == ptype::UNRELIABLE && body.first() == Some(&2) {
                    debug!(body = %crate::store::to_hex(&body[..body.len().min(32)]), "data lost");
                    if s.on_data_lost(media.as_mut(), &mut rate) {
                        status.lock().unwrap().bitrate_kbps = rate.applied;
                    }
                }
                for p in out { let _ = sock.send_to(&p, from).await; }
                if h.ptype == ptype::DISCONNECT {
                    info!(%from, "box disconnected");
                    media.stop();
                    session = None;
                }
            }
            Some(cmd) = commands.recv() => match cmd {
                Command::SetAudio(out) => {
                    info!(?out, "audio output changed");
                    media.set_audio(out);
                }
                Command::SetDisplay(index) => {
                    info!(index, "display changed");
                    media.set_display(index);
                }
                Command::SetCapture(c) => {
                    info!(window = ?c.window, height = c.height, fill = c.fill, "capture changed");
                    media.set_capture(&c);
                }
                Command::SetEncoder(name, reply) => match media.set_encoder(&name) {
                    Ok(wait) => {
                        info!(encoder = %name, "encoder chosen");
                        // Overtaking a switch still under way: that one's previous
                        // encoder is the one to go back to.
                        let running = std::mem::replace(&mut encoder, name);
                        let previous = match switching.take() {
                            Some((p, r)) => {
                                r.send(Err("another encoder was chosen meanwhile".into()));
                                p
                            }
                            None => running,
                        };
                        if wait {
                            switching = Some((previous, reply));
                        } else {
                            reply.send(Ok(()));
                        }
                    }
                    Err(e) => reply.send(Err(e)),
                },
                Command::SetLink(link, kbps) => {
                    info!(link = link.name(), kbps, "the box's connection changed");
                    cfg.link = link;
                    set_limit(kbps, &mut rate, media.as_mut(), &status);
                }
                Command::SetBitrate(kbps) => {
                    info!(kbps, "bitrate limit changed");
                    set_limit(kbps, &mut rate, media.as_mut(), &status);
                }
                Command::Disconnect => {
                    if let Some(s) = session.take() {
                        info!("disconnecting the box");
                        media.stop();
                        let _ = sock.send_to(&s.link.disconnect(), s.addr).await;
                    }
                }
            },
            Some(frame) = media_rx.recv() => {
                if let MediaFrame::Opened(result) = frame {
                    rate.capture_changed = Instant::now();
                    match result {
                        Ok(size) => {
                            if let Some((_, reply)) = switching.take() {
                                reply.send(Ok(()));
                            }
                            // The first capture was announced when the stream began.
                            if let Some(s) = session.as_mut().filter(|s| s.phase == Phase::Streaming)
                                && !(s.frames_sent == 0 && s.announced == Some(size))
                            {
                                for p in s.start_video(size.0, size.1) { let _ = sock.send_to(&p, s.addr).await; }
                            }
                            if let Some(ss) = status.lock().unwrap().session.as_mut() {
                                (ss.width, ss.height) = size;
                            }
                        }
                        Err(e) => {
                            media.change_failed();
                            if let Some((previous, reply)) = switching.take() {
                                warn!(%encoder, "cannot switch the encoder, keeping {previous}: {e}");
                                encoder = previous;
                                status.lock().unwrap().encoder = encoder.clone();
                                reply.send(Err(e));
                            }
                        }
                    }
                } else if let Some(s) = session.as_mut().filter(|s| s.phase == Phase::Streaming) {
                    // Sound and picture leave in the order they were made, like Steam's.
                    report.on_frame(&frame);
                    let video = matches!(frame, MediaFrame::Video { .. });
                    if let MediaFrame::Video { data, .. } = &frame {
                        rate.on_frame(data.len());
                    }
                    let addr = s.addr;
                    let packets = s.on_media(frame);
                    queue.push(packets);
                    queue.send(&sock, addr, cfg.link).await;
                    report.most_waiting = report.most_waiting.max(queue.bytes);
                    if video && queue.bytes as f64 > cfg.link.pace_bytes_per_sec() * MAX_BACKLOG.as_secs_f64() {
                        warn!(bytes = queue.bytes, "too much video waiting, starting again with a keyframe");
                        queue.clear();
                        s.waiting_for_keyframe = true;
                        media.request_keyframe();
                    }
                }
            }
            _ = pace.tick(), if !queue.is_empty() => {
                match session.as_ref() {
                    Some(s) => queue.send(&sock, s.addr, cfg.link).await,
                    None => queue.clear(),
                }
            }
            _ = tick.tick() => {
                if last_sync.elapsed() > Duration::from_millis(500) {
                    last_sync = Instant::now();
                    let mut st = status.lock().unwrap();
                    match (&session, st.session.as_mut()) {
                        (Some(s), Some(ss)) => {
                            ss.phase = if s.test.is_some() { "network test".into() } else { format!("{:?}", s.phase).to_lowercase() };
                            ss.video_frames = s.frames_sent;
                            ss.video_bytes = s.video_bytes;
                            ss.packets_lost = s.video_lost;
                            ss.frames_lost = s.frames_lost;
                        }
                        (None, Some(_)) => st.session = None,
                        _ => {}
                    }
                }
                if session.as_ref().is_some_and(|s| s.phase == Phase::Streaming)
                    && let Some(kbps) = rate.decide(false)
                {
                    info!(kbps, link = rate.link, "dynamic bitrate");
                    media.set_bitrate(kbps);
                    status.lock().unwrap().bitrate_kbps = kbps;
                }
                if let Some(s) = session.as_mut() {
                    if s.phase == Phase::Streaming {
                        report.minute(s.frames_lost, rate.applied);
                    }
                    if s.last_heard.elapsed() > IDLE_TIMEOUT {
                        warn!("box went silent, ending session");
                        media.stop();
                        session = None;
                        continue;
                    }
                    for p in s.link.retransmit_due(false) { let _ = sock.send_to(&p, s.addr).await; }
                    for p in s.network_test_due() { let _ = sock.send_to(&p, s.addr).await; }
                }
            }
        }
    }
}

/// Media packets on their way out. Usually they leave at once (see `BURST_BYTES`).
struct SendQueue {
    packets: std::collections::VecDeque<Vec<u8>>,
    bytes: usize,
    /// How much may leave now, in bytes; grows with time up to `BURST_BYTES`.
    budget: f64,
    last: Instant,
}

impl SendQueue {
    fn new() -> Self {
        Self { packets: Default::default(), bytes: 0, budget: BURST_BYTES, last: Instant::now() }
    }

    fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    fn clear(&mut self) {
        self.packets.clear();
        self.bytes = 0;
    }

    fn push(&mut self, packets: Vec<Vec<u8>>) {
        self.bytes += packets.iter().map(Vec::len).sum::<usize>();
        self.packets.extend(packets);
    }

    /// The next packet that may leave at `now`.
    fn next(&mut self, now: Instant, link: BoxLink) -> Option<Vec<u8>> {
        let grown = link.pace_bytes_per_sec() * now.duration_since(self.last).as_secs_f64();
        self.budget = (self.budget + grown).min(BURST_BYTES);
        self.last = now;
        if self.budget < self.packets.front()?.len() as f64 {
            return None;
        }
        let p = self.packets.pop_front()?;
        self.budget -= p.len() as f64;
        self.bytes -= p.len();
        Some(p)
    }

    async fn send(&mut self, sock: &UdpSocket, to: SocketAddr, link: BoxLink) {
        while let Some(p) = self.next(Instant::now(), link) {
            let _ = sock.send_to(&p, to).await;
        }
    }
}

/// What to look at when the stream hitches: one line in the log per minute.
struct Report {
    since: Instant,
    pictures: u32,
    sounds: u32,
    last_picture: Option<Instant>,
    last_sound: Option<Instant>,
    /// Longest time between two pictures / two sound packets.
    picture_gap: Duration,
    sound_gap: Duration,
    /// Longest time from capturing a picture until it was encoded.
    making: Duration,
    /// Most bytes that had to wait after a picture was sent.
    most_waiting: usize,
    lost_before: u64,
}

impl Default for Report {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            pictures: 0,
            sounds: 0,
            last_picture: None,
            last_sound: None,
            picture_gap: Duration::ZERO,
            sound_gap: Duration::ZERO,
            making: Duration::ZERO,
            most_waiting: 0,
            lost_before: 0,
        }
    }
}

impl Report {
    fn on_frame(&mut self, f: &MediaFrame) {
        if let MediaFrame::Video { taken, .. } = f {
            self.making = self.making.max(taken.elapsed());
        }
        let (count, last, gap) = match f {
            MediaFrame::Video { .. } => (&mut self.pictures, &mut self.last_picture, &mut self.picture_gap),
            MediaFrame::Audio { .. } => (&mut self.sounds, &mut self.last_sound, &mut self.sound_gap),
            MediaFrame::Opened(_) => return,
        };
        let now = Instant::now();
        *count += 1;
        if let Some(t) = last.replace(now) {
            *gap = (*gap).max(now - t);
        }
    }

    fn minute(&mut self, lost: u64, kbps: u32) {
        if self.since.elapsed() < Duration::from_secs(60) {
            return;
        }
        info!(
            pictures = self.pictures,
            lost = lost - self.lost_before,
            sounds = self.sounds,
            longest_picture_gap = ?self.picture_gap,
            longest_sound_gap = ?self.sound_gap,
            longest_encoding = ?self.making,
            most_waiting = self.most_waiting,
            kbps,
            "last minute"
        );
        *self = Self { lost_before: lost, last_picture: self.last_picture, last_sound: self.last_sound, ..Self::default() };
    }
}

/// Change the bitrate limit, also of a running stream.
fn set_limit(kbps: u32, rate: &mut DynamicBitrate, media: &mut dyn MediaSource, status: &crate::status::SharedStatus) {
    rate.set_limit(kbps);
    let now = if rate.enabled { rate.target_kbps() } else { kbps };
    rate.applied = now;
    rate.last_apply = Instant::now();
    media.set_bitrate(now);
    status.lock().unwrap().bitrate_kbps = now;
}

impl Drop for Session {
    /// Unplug the session's virtual controllers.
    fn drop(&mut self) {
        if let Some(tx) = &self.pad_tx {
            for device in self.hid.open_devices() {
                let _ = tx.send(InputEvent::Pad(crate::hid::PadEvent::Removed { device }));
            }
        }
    }
}

impl Session {
    fn on_packet(
        &mut self,
        h: Header,
        body: &[u8],
        cfg: &StreamConfig,
        input: &mpsc::UnboundedSender<InputEvent>,
        media: &mut dyn MediaSource,
        media_tx: &mpsc::UnboundedSender<MediaFrame>,
    ) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        match h.ptype {
            ptype::RELIABLE | ptype::RELIABLE_FRAG => {
                let ch = h.channel as usize;
                if ch >= 32 {
                    return out;
                }
                let msgs = self.link.rx[ch].push(h, body);
                if let Some(id) = self.link.rx[ch].last_in_order {
                    out.push(self.link.ack(h.channel, id));
                }
                for m in msgs {
                    if h.channel == CHANNEL_CONTROL {
                        out.extend(self.on_control(&m, cfg, input, media, media_tx));
                    } else {
                        debug!(channel = h.channel, len = m.len(), "reliable message");
                    }
                }
            }
            ptype::ACK => self.link.on_ack(h.channel, h.packet_id),
            ptype::NACK => out.extend(self.link.retransmit_due(true)),
            ptype::UNRELIABLE_NACK => {
                // [u32 ts][u16 next expected id][bitmap: 1 = received], header id = first missing.
                if self.test.is_none() && h.channel == CHANNEL_VIDEO {
                    // Count each lost video packet once (the box repeats its reports).
                    let bits = body.get(6..).unwrap_or(&[]);
                    let bit = |i: usize| bits[i / 8] >> (i % 8) & 1 == 1;
                    let last = (0..bits.len() * 8).rev().find(|&i| bit(i)).unwrap_or(1);
                    for i in 0..last {
                        if !bit(i) && self.lost_seen.insert(h.packet_id.wrapping_add(i as u16)) {
                            self.video_lost += 1;
                        }
                    }
                    if self.lost_seen.len() > 4096 {
                        self.lost_seen.clear();
                    }
                }
                if let Some(t) = self.test.as_mut() {
                    let bits = body.get(6..).unwrap_or(&[]);
                    let bit = |i: usize| bits[i / 8] >> (i % 8) & 1 == 1;
                    // Everything before the last received packet that is not marked received is lost.
                    if let Some(last) = (0..bits.len() * 8).rev().find(|&i| bit(i)) {
                        for i in 0..last {
                            if !bit(i) {
                                t.lost.insert(h.packet_id.wrapping_add(i as u16));
                            }
                        }
                    } else {
                        t.lost.insert(h.packet_id);
                    }
                }
            }
            ptype::UNCONNECTED => {}
            other => debug!(ptype = other, channel = h.channel, "ignored packet type"),
        }
        out
    }

    /// Wrap a control message (encrypting it if its type requires).
    fn control(&mut self, msg_type: u8, msg: &impl Message) -> Vec<Vec<u8>> {
        let pb = msg.encode_to_vec();
        let mut payload = vec![msg_type];
        if is_plaintext(msg_type) {
            payload.extend(pb);
        } else {
            let mut plain = self.tx_seq.to_le_bytes().to_vec();
            plain.extend(pb);
            self.tx_seq += 1;
            let mac = crypto::hmac_md5(&self.key, &plain);
            payload.extend_from_slice(&mac);
            payload.extend(crypto::encrypt_with_iv(&self.key, &mac, &plain).expect("valid key"));
        }
        self.link.send_reliable(CHANNEL_CONTROL, &payload)
    }

    fn decrypt(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        if body.len() < 32 {
            return None;
        }
        let iv: [u8; 16] = body[..16].try_into().ok()?;
        let plain = crypto::decrypt_with_iv(&self.key, &iv, &body[16..])?;
        if crypto::hmac_md5(&self.key, &plain) != iv || plain.len() < 8 {
            return None;
        }
        let seq = u64::from_le_bytes(plain[..8].try_into().unwrap());
        if seq < self.rx_seq {
            // Delivery is in order, so an old number is a recorded message sent again.
            warn!(seq, expected = self.rx_seq, "repeated control message refused");
            return None;
        }
        if seq != self.rx_seq {
            warn!(seq, expected = self.rx_seq, "control message out of sequence");
        }
        self.rx_seq = seq.saturating_add(1);
        Some(plain[8..].to_vec())
    }

    fn on_control(
        &mut self,
        msg: &[u8],
        cfg: &StreamConfig,
        input: &mpsc::UnboundedSender<InputEvent>,
        media: &mut dyn MediaSource,
        media_tx: &mpsc::UnboundedSender<MediaFrame>,
    ) -> Vec<Vec<u8>> {
        let Some((&t, rest)) = msg.split_first() else { return Vec::new() };
        let body = if is_plaintext(t) {
            rest.to_vec()
        } else {
            match self.decrypt(rest) {
                Some(b) => b,
                None => {
                    warn!(msg_type = t, "could not decrypt control message");
                    return Vec::new();
                }
            }
        };
        let body = body.as_slice();
        match t {
            ctrl::CLIENT_HANDSHAKE => {
                info!("client handshake");
                let m = ServerHello { info: HelloInfo { mtu: Some(MTU as i32) } };
                self.control(ctrl::SERVER_HANDSHAKE, &m)
            }
            // Sent in the clear, so only its first success counts.
            ctrl::AUTH_REQUEST if self.phase != Phase::Handshake => Vec::new(),
            ctrl::AUTH_REQUEST => {
                let req = AuthRequest::decode(body).unwrap_or_default();
                let ok = req.proof.as_deref() == Some(&crypto::hmac_sha256(&self.key, AUTH_MESSAGE)[..]);
                info!(ok, version = ?req.version, "authentication request");
                let resp = AuthResponse { result: Some(if ok { wire::AUTH_OK } else { wire::AUTH_FAILED }), version: Some(1) };
                let mut out = self.control(ctrl::AUTH_RESPONSE, &resp);
                if ok {
                    self.phase = Phase::Authenticated;
                    let init = Offer {
                        reliable: Some(false),
                        audio_codecs: if cfg.opus_audio {
                            vec![wire::AUDIO_OPUS, wire::AUDIO_RAW]
                        } else {
                            vec![wire::AUDIO_RAW]
                        },
                        video_codecs: vec![wire::VIDEO_H264],
                        remote_hid: Some(true),
                        touch: Some(false),
                        ..Default::default()
                    };
                    out.extend(self.control(ctrl::NEGOTIATION_INIT, &init));
                }
                out
            }
            ctrl::NEGOTIATION_SET_CONFIG => {
                let m = ConfigMsg::decode(body).unwrap_or_default();
                info!(
                    audio = ?m.config.audio_codec,
                    video = ?m.config.video_codec,
                    "box picked its config"
                );
                self.phase = Phase::Negotiated;
                // The host cursor is drawn into the video, so the box must not draw its own.
                let mut config = m.config;
                config.hide_client_cursor = Some(true);
                self.config = Some(config.clone());
                let reply = ConfigMsg { config, ..Default::default() };
                self.control(ctrl::NEGOTIATION_SET_CONFIG, &reply)
            }
            ctrl::NEGOTIATION_COMPLETE => {
                info!(width = cfg.width, height = cfg.height, "negotiation complete, starting stream");
                self.phase = Phase::Streaming;
                self.waiting_for_keyframe = true;
                let mut out = Vec::new();
                let audio_codec = self.config.as_ref().and_then(|c| c.audio_codec).unwrap_or(0);
                if audio_codec == wire::AUDIO_RAW {
                    let fmt = PcmFormat {
                        format: wire::PCM_S16LE,
                        rate: Some(48000),
                        channels: Some(cfg.audio_channels),
                    };
                    let m = StartAudio {
                        channel: CHANNEL_AUDIO as u32,
                        codec: Some(audio_codec),
                        codec_data: Some(fmt.encode_to_vec()),
                        rate: Some(48000),
                        channels: Some(cfg.audio_channels),
                    };
                    out.extend(self.control(ctrl::START_AUDIO_DATA, &m));
                } else if audio_codec == wire::AUDIO_OPUS {
                    self.opus = media.opus_encoder(cfg.audio_channels);
                    if self.opus.is_some() {
                        let m = StartAudio {
                            channel: CHANNEL_AUDIO as u32,
                            codec: Some(audio_codec),
                            codec_data: None,
                            rate: Some(48000),
                            channels: Some(cfg.audio_channels),
                        };
                        out.extend(self.control(ctrl::START_AUDIO_DATA, &m));
                    } else {
                        warn!("the box chose Opus but no encoder could be made: no sound");
                    }
                }
                self.raw_audio = audio_codec == wire::AUDIO_RAW;
                let (w, h) = match media.start(media_tx.clone(), cfg.width, cfg.height) {
                    Ok(size) => size,
                    Err(e) => {
                        warn!("could not start capture: {e}");
                        (cfg.width, cfg.height)
                    }
                };
                out.extend(self.start_video(w, h));
                out.extend(self.control(ctrl::HIDE_CURSOR, &HideCursor {}));
                out
            }
            ctrl::KEEP_ALIVE => Vec::new(),
            ctrl::START_NETWORK_TEST => {
                let m = NetworkTestMsg::decode(body).unwrap_or_default();
                let frames = m.frames.unwrap_or(0).min(20_000);
                let fps = m.fps.unwrap_or(60).clamp(1, 240);
                let kbps = if m.bandwidth == Some(true) { m.burst_kbps.or(m.kbps) } else { m.kbps }.map(|k| k.min(200_000));
                let bytes = (kbps.unwrap_or(10_000) as usize * 1000 / 8 / fps as usize).max(64);
                info!(frames, fps, ?m.kbps, ?m.burst_kbps, ?m.bandwidth, bytes, "network test requested");
                self.test = Some(NetworkTest {
                    frames_left: frames,
                    bytes,
                    interval: Duration::from_secs_f64(1.0 / fps as f64),
                    next_at: Instant::now(),
                    frame_id: 0,
                    kbps: kbps.unwrap_or(10_000),
                    packets_sent: 0,
                    lost: Default::default(),
                    queue: Default::default(),
                    budget: 0.0,
                    last_pace: Instant::now(),
                    finished_at: None,
                });
                Vec::new()
            }
            ctrl::REMOTE_HID => {
                let Some(data) = RemoteHid::decode(body).ok().and_then(|m| m.data) else { return Vec::new() };
                let (replies, events) = self.hid.on_message(&data);
                if !events.is_empty() {
                    self.pad_tx.get_or_insert_with(|| input.clone());
                }
                for e in events {
                    let _ = input.send(InputEvent::Pad(e));
                }
                let mut out = Vec::new();
                for r in replies {
                    out.extend(self.control(ctrl::REMOTE_HID, &RemoteHid { data: Some(r), active: None }));
                }
                out
            }
            ctrl::QUIT_REQUEST | ctrl::STOP_REQUEST => {
                info!(msg_type = t, "the box asked to stop");
                media.stop();
                self.phase = Phase::Negotiated;
                vec![self.link.disconnect()]
            }
            _ => {
                if (ctrl::MOUSE_MOTION..=ctrl::KEY_UP).contains(&t) || t >= 60 {
                    let _ = input.send(InputEvent::Control { msg_type: t, body: body.to_vec() });
                }
                debug!(msg_type = t, len = body.len(), body = %crate::store::to_hex(&body[..body.len().min(64)]), "control message");
                Vec::new()
            }
        }
    }

    /// The box lost video data it could not repair and waits for a keyframe:
    /// like Steam, make the next picture an IDR (no encoder restart) and tell
    /// the bitrate estimator. Returns true if the bitrate changed.
    fn on_data_lost(&mut self, media: &mut dyn MediaSource, rate: &mut DynamicBitrate) -> bool {
        self.frames_lost += 1;
        let now = Instant::now();
        self.last_loss = Some(now);
        // The box repeats its report until the IDR arrives; one IDR per ~2 frame times.
        if self.last_keyframe_request.is_some_and(|t| now.duration_since(t) < Duration::from_millis(150)) {
            return false;
        }
        self.last_keyframe_request = Some(now);
        let mut changed = false;
        if rate.on_loss()
            && let Some(kbps) = rate.decide(true)
        {
            info!(kbps, link = rate.link, "box lost data: lower bitrate + IDR");
            media.set_bitrate(kbps);
            changed = true;
        } else {
            debug!("box lost data: IDR");
        }
        media.request_keyframe();
        changed
    }

    /// Parity for the next picture: twice as much for a while after a loss.
    fn fec_now(&self) -> u32 {
        let boost = self.last_loss.is_some_and(|t| t.elapsed() < FEC_BOOST_TIME);
        if boost { self.fec_percent.max((self.fec_percent * 2).min(20)) } else { self.fec_percent }
    }

    /// (Re)announce the video stream; the box restarts its decoder and waits for a keyframe.
    fn start_video(&mut self, width: u32, height: u32) -> Vec<Vec<u8>> {
        self.waiting_for_keyframe = true;
        self.announced = Some((width, height));
        let m = StartVideo {
            channel: CHANNEL_VIDEO as u32,
            codec: Some(wire::VIDEO_H264),
            codec_data: None,
            width: Some(width),
            height: Some(height),
            ..Default::default()
        };
        self.control(ctrl::START_VIDEO_DATA, &m)
    }

    fn network_test_due(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let Some(t) = self.test.as_mut() else { return out };
        let now = Instant::now();
        let mut frames = Vec::new();
        while t.frames_left > 0 && t.next_at <= now {
            frames.push((t.frame_id, t.bytes));
            t.frame_id = t.frame_id.wrapping_add(1);
            t.frames_left -= 1;
            t.next_at += t.interval;
        }
        let ts = self.link.clock.now();
        for (id, bytes) in frames {
            let m = Self::data_frame(id, ts, &[], &vec![0u8; bytes]);
            let pkts = self.link.send_unreliable(CHANNEL_VIDEO, &m);
            self.test.as_mut().unwrap().queue.extend(pkts);
        }
        let t = self.test.as_mut().unwrap();
        // Pace: the bitrate's worth of bytes per elapsed time, at most 20 ms of backlog credit.
        let rate = t.kbps as f64 * 1000.0 / 8.0;
        t.budget = (t.budget + rate * now.duration_since(t.last_pace).as_secs_f64()).min(rate * 0.02);
        t.last_pace = now;
        while let Some(p) = t.queue.front() {
            if t.budget < p.len() as f64 {
                break;
            }
            t.budget -= p.len() as f64;
            t.packets_sent += 1;
            out.push(t.queue.pop_front().unwrap());
        }
        if t.frames_left == 0 && t.queue.is_empty() && t.finished_at.is_none() {
            t.finished_at = Some(now);
        }
        // Give late loss reports half a second, then tell the box what got through.
        // The box's network test shows the bitrate from these SetTargetBitrate messages.
        if t.finished_at.is_some_and(|f| now.duration_since(f) > Duration::from_millis(500)) {
            let loss = t.lost.len() as f64 / t.packets_sent.max(1) as f64;
            let kbps = (t.kbps as f64 * (1.0 - loss.min(1.0))) as i32;
            info!(sent = t.packets_sent, lost = t.lost.len(), kbps, "network test done");
            self.test = None;
            let m = TargetBitrate { kbps };
            for _ in 0..2 {
                out.extend(self.control(ctrl::SET_TARGET_BITRATE, &m));
            }
        }
        out
    }

    fn data_frame(frame_id: u16, ts: u32, payload_head: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut m = Vec::with_capacity(1 + 12 + payload_head.len() + payload.len());
        m.push(1); // a data packet
        m.extend_from_slice(&frame_id.to_le_bytes());
        m.extend_from_slice(&ts.to_le_bytes());
        m.extend_from_slice(&0u16.to_le_bytes());
        m.extend_from_slice(&0u32.to_le_bytes());
        m.extend_from_slice(payload_head);
        m.extend_from_slice(payload);
        m
    }

    fn on_media(&mut self, frame: MediaFrame) -> Vec<Vec<u8>> {
        let ts = self.link.clock.now();
        match frame {
            MediaFrame::Opened(_) => Vec::new(), // handled by `run`
            MediaFrame::Video { data, keyframe, taken } => {
                if self.waiting_for_keyframe && !keyframe {
                    return Vec::new();
                }
                self.waiting_for_keyframe = false;
                let flags: u8 = 0x08 | if keyframe { 0x10 } else { 0 };
                let mut head = self.video_seq.to_le_bytes().to_vec();
                head.push(flags);
                head.extend_from_slice(&[0, 0, 0, 0]);
                // Like Steam: the time of capture, so that uneven encoding does not show.
                let m = Self::data_frame(self.video_frame, self.link.clock.at(taken), &head, &data);
                self.video_seq = self.video_seq.wrapping_add(1);
                self.video_frame = self.video_frame.wrapping_add(1);
                self.frames_sent += 1;
                self.video_bytes += data.len() as u64;
                if self.frames_sent == 1 {
                    info!(frames = self.frames_sent, bytes = data.len(), keyframe, "video");
                }
                self.link.send_fec(CHANNEL_VIDEO, &m, self.fec_now())
            }
            MediaFrame::Audio { pcm } => {
                let bytes: Vec<u8> = match self.opus.as_mut() {
                    Some(enc) => match enc.encode(&pcm) {
                        Some(packet) => packet,
                        None => return Vec::new(),
                    },
                    None if self.raw_audio => pcm.iter().flat_map(|s| s.to_le_bytes()).collect(),
                    None => return Vec::new(),
                };
                let m = Self::data_frame(self.audio_frame, ts, &[], &bytes);
                self.audio_frame = self.audio_frame.wrapping_add(1);
                self.link.send_unreliable(CHANNEL_AUDIO, &m)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 16] = [7; 16];

    struct NoMedia;
    impl MediaSource for NoMedia {
        fn start(&mut self, _: mpsc::UnboundedSender<MediaFrame>, w: u32, h: u32) -> anyhow_like::Result<(u32, u32)> {
            Ok((w, h))
        }
        fn stop(&mut self) {}
    }

    fn session() -> Session {
        Session {
            hid: Default::default(),
            pad_tx: None,
            opus: None,
            raw_audio: false,
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
            key: KEY.to_vec(),
            link: Link::new(1, 2, MTU),
            phase: Phase::Handshake,
            tx_seq: 0,
            rx_seq: 0,
            last_heard: Instant::now(),
            config: None,
            video_seq: 0,
            video_frame: 0,
            audio_frame: 0,
            waiting_for_keyframe: true,
            frames_sent: 0,
            video_bytes: 0,
            test: None,
            last_keyframe_request: None,
            video_lost: 0,
            lost_seen: Default::default(),
            fec_percent: 0,
            announced: None,
            last_loss: None,
            frames_lost: 0,
        }
    }

    fn cfg() -> StreamConfig {
        StreamConfig {
            width: 1920,
            height: 1080,
            audio_channels: 2,
            fec_percent: 0,
            bitrate_kbps: 10_000,
            link: BoxLink::Wifi,
            adaptive_bitrate: false,
            min_bitrate_kbps: 7500,
            opus_audio: false,
        }
    }

    fn sealed(seq: u64, body: &[u8]) -> Vec<u8> {
        let mut plain = seq.to_le_bytes().to_vec();
        plain.extend_from_slice(body);
        let mac = crypto::hmac_md5(&KEY, &plain);
        let mut out = mac.to_vec();
        out.extend(crypto::encrypt_with_iv(&KEY, &mac, &plain).unwrap());
        out
    }

    #[test]
    fn recorded_control_messages_are_refused() {
        let mut s = session();
        let (first, second) = (sealed(0, b"a"), sealed(1, b"b"));
        assert_eq!(s.decrypt(&first).as_deref(), Some(&b"a"[..]));
        assert_eq!(s.decrypt(&second).as_deref(), Some(&b"b"[..]));
        assert_eq!(s.decrypt(&first), None);
        assert_eq!(s.decrypt(&second), None);
        // A gap is fine.
        assert_eq!(s.decrypt(&sealed(5, b"c")).as_deref(), Some(&b"c"[..]));
    }

    #[test]
    fn every_bitrate_fits_its_connection() {
        for l in [BoxLink::Wifi, BoxLink::Cable] {
            let mut s = session();
            s.fec_percent = 10;
            s.waiting_for_keyframe = false;
            s.last_loss = Some(Instant::now()); // the most parity
            // One second of 60 pictures at the highest bitrate, with headers and parity.
            let data = vec![1u8; l.max_kbps() as usize * 1000 / 8 / 60];
            let sent: usize = (0..60)
                .flat_map(|_| s.on_media(MediaFrame::Video { data: data.clone(), keyframe: false, taken: Instant::now() }))
                .map(|p| p.len())
                .sum();
            assert!((sent as f64) < l.pace_bytes_per_sec() * 0.9, "{l:?}: {sent} bytes");
            assert!(l.default_kbps() <= l.max_kbps());
        }
    }

    #[test]
    fn a_usual_picture_leaves_at_once_and_a_huge_one_is_spread() {
        let mut q = SendQueue::new();
        let t = q.last;
        let now = |q: &mut SendQueue, ms: u64| std::iter::from_fn(|| q.next(t + Duration::from_millis(ms), BoxLink::Wifi)).count();
        // Every picture at 10 Mbit/s with 20 % parity: gone before the next one.
        for i in 0..100 {
            q.push(vec![vec![0; 1337]; 20]);
            assert_eq!(now(&mut q, i * 16), 20, "picture {i}");
        }
        q.push(vec![vec![0; 1337]; 150]);
        let first = now(&mut q, 1700);
        assert!((45..=49).contains(&first), "{first}");
        assert!((7..=9).contains(&now(&mut q, 1701)));
        for ms in 1702..1730 {
            now(&mut q, ms);
        }
        assert!(q.is_empty() && q.bytes == 0);
    }

    #[test]
    fn the_floor_survives_a_lower_limit() {
        let mut r = DynamicBitrate::new(10_000, 7500, true);
        r.set_limit(5000);
        assert_eq!((r.min, r.max), (5.0, 5.0));
        r.set_limit(10_000);
        assert_eq!((r.min, r.max), (7.5, 10.0));
    }

    #[test]
    fn authentication_counts_once() {
        let (input, _i) = mpsc::unbounded_channel();
        let (tx, _m) = mpsc::unbounded_channel();
        let mut s = session();
        let msg = |proof: Vec<u8>| {
            let mut m = vec![ctrl::AUTH_REQUEST];
            m.extend(AuthRequest { proof: Some(proof), ..Default::default() }.encode_to_vec());
            m
        };
        s.on_control(&msg(vec![0; 32]), &cfg(), &input, &mut NoMedia, &tx);
        assert_eq!(s.phase, Phase::Handshake);
        let good = msg(crypto::hmac_sha256(&KEY, AUTH_MESSAGE).to_vec());
        assert!(!s.on_control(&good, &cfg(), &input, &mut NoMedia, &tx).is_empty());
        assert_eq!(s.phase, Phase::Authenticated);
        s.phase = Phase::Streaming;
        assert!(s.on_control(&good, &cfg(), &input, &mut NoMedia, &tx).is_empty());
        assert_eq!(s.phase, Phase::Streaming);
    }

    /// Hands the test the way frames get into the stream.
    struct FakeMedia(mpsc::UnboundedSender<mpsc::UnboundedSender<MediaFrame>>);
    impl MediaSource for FakeMedia {
        fn start(&mut self, tx: mpsc::UnboundedSender<MediaFrame>, w: u32, h: u32) -> anyhow_like::Result<(u32, u32)> {
            let _ = self.0.send(tx);
            Ok((w, h))
        }
        fn stop(&mut self) {}
        fn set_encoder(&mut self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
    }

    /// The box's side of a session.
    struct FakeBox {
        sock: UdpSocket,
        link: Link,
        rx: crate::transport::RxChannel,
        seq: u64,
    }

    impl FakeBox {
        async fn new() -> Self {
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            sock.connect(("127.0.0.1", STREAM_PORT)).await.unwrap();
            Self { sock, link: Link::new(9, 0, MTU), rx: Default::default(), seq: 0 }
        }
        async fn recv(&self) -> Option<(Header, Vec<u8>)> {
            let mut buf = vec![0; 2048];
            let n = tokio::time::timeout(Duration::from_millis(500), self.sock.recv(&mut buf)).await.ok()?.ok()?;
            Header::parse(&buf[..n]).map(|(h, b)| (h, b.to_vec()))
        }
        async fn connect(&mut self) -> bool {
            let h = Header { ptype: ptype::CONNECT, crc: true, retransmit: 0, src: 9, dst: 0, channel: 0, frag: 0, packet_id: 0, timestamp: 1 };
            let magic = crate::transport::crc32c(b"Connect").to_le_bytes();
            self.sock.send(&crate::transport::build(&h, &magic)).await.unwrap();
            match self.recv().await {
                Some((h, _)) if h.ptype == ptype::CONNECT_ACK => {
                    self.link.remote_id = h.src;
                    true
                }
                _ => false,
            }
        }
        async fn send(&mut self, t: u8, body: &[u8]) {
            let mut m = vec![t];
            if is_plaintext(t) {
                m.extend_from_slice(body);
            } else {
                m.extend(sealed(self.seq, body));
                self.seq += 1;
            }
            for p in self.link.send_reliable(CHANNEL_CONTROL, &m) {
                self.sock.send(&p).await.unwrap();
            }
        }
        /// Packets until a control message of this type arrives.
        async fn wait_for(&mut self, t: u8) -> Vec<(Header, Vec<u8>)> {
            let mut other = Vec::new();
            for _ in 0..500 {
                let (h, body) = self.recv().await.unwrap_or_else(|| panic!("no message {t}"));
                if h.channel == CHANNEL_CONTROL && matches!(h.ptype, ptype::RELIABLE | ptype::RELIABLE_FRAG) {
                    self.sock.send(&self.link.ack(h.channel, h.packet_id)).await.unwrap();
                    if self.rx.push(h, &body).iter().any(|m| m[0] == t) {
                        return other;
                    }
                } else {
                    other.push((h, body));
                }
            }
            panic!("no message {t}");
        }
    }

    /// A whole session over real sockets: handshake, pictures, sound, an
    /// encoder change, and strangers that must not get in.
    #[tokio::test]
    async fn a_box_streams_and_strangers_do_not() {
        // `run` stays on one thread (the sound encoder is not `Sync`).
        tokio::task::LocalSet::new().run_until(whole_session()).await;
    }

    async fn whole_session() {
        if std::net::UdpSocket::bind(("0.0.0.0", STREAM_PORT)).is_err() {
            eprintln!("SKIPPED: UDP {STREAM_PORT} is in use (is the host running?)");
            return;
        }
        let (offers, offers_rx) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (input, _input_rx) = mpsc::unbounded_channel();
        let (started, mut starts) = mpsc::unbounded_channel();
        let status = crate::status::SharedStatus::default();
        let config = StreamConfig { fec_percent: 20, ..cfg() };
        let host = tokio::task::spawn_local(run(offers_rx, Box::new(FakeMedia(started)), config, input, commands_rx, status.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut b = FakeBox::new().await;
        assert!(!b.connect().await, "connected without an offer");
        offers
            .send(SessionOffer {
                device_id: 1,
                device_name: "Test".into(),
                box_ip: Ipv4Addr::LOCALHOST.into(),
                session_key: KEY.to_vec(),
                request: Default::default(),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(b.connect().await);
        b.send(ctrl::CLIENT_HANDSHAKE, &[]).await;
        b.wait_for(ctrl::SERVER_HANDSHAKE).await;
        let proof = crypto::hmac_sha256(&KEY, AUTH_MESSAGE).to_vec();
        b.send(ctrl::AUTH_REQUEST, &AuthRequest { proof: Some(proof), ..Default::default() }.encode_to_vec()).await;
        b.wait_for(ctrl::NEGOTIATION_INIT).await;

        // The key is used up: nobody else can start a session with it, but the
        // box itself may repeat its Connect.
        assert!(!FakeBox::new().await.connect().await, "a second connection with a used offer");
        assert!(b.connect().await);

        let config = Config { audio_codec: Some(wire::AUDIO_RAW), ..Default::default() };
        b.send(ctrl::NEGOTIATION_SET_CONFIG, &ConfigMsg { config, ..Default::default() }.encode_to_vec()).await;
        b.wait_for(ctrl::NEGOTIATION_SET_CONFIG).await;
        b.send(ctrl::NEGOTIATION_COMPLETE, &[]).await;
        b.wait_for(ctrl::HIDE_CURSOR).await;
        let media = starts.recv().await.unwrap();

        // An acknowledgement for a channel that does not exist.
        b.sock.send(&b.link.ack(200, 5)).await.unwrap();

        // A big picture, then sound.
        media.send(MediaFrame::Opened(Ok((1920, 1080)))).unwrap();
        media.send(MediaFrame::Video { data: vec![1; 100_000], keyframe: true, taken: Instant::now() }).unwrap();
        media.send(MediaFrame::Audio { pcm: vec![0; 960] }).unwrap();
        let (mut video, mut sound) = (0, false);
        while let Some((h, _)) = b.recv().await {
            match h.channel {
                CHANNEL_VIDEO => video += 1,
                CHANNEL_AUDIO => sound = true,
                _ => {}
            }
            if video >= 80 && sound {
                break;
            }
        }
        assert!(sound && video >= 80, "{video} packets, sound: {sound}");

        // Another encoder: announced again; a failed one is reported and undone.
        status.lock().unwrap().encoder = "one".into();
        let (reply, answer) = Reply::new();
        commands.send(Command::SetEncoder("two".into(), reply)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        media.send(MediaFrame::Opened(Ok((1280, 720)))).unwrap();
        b.wait_for(ctrl::START_VIDEO_DATA).await;
        assert_eq!(answer.await.unwrap(), Ok(()));
        let (reply, answer) = Reply::new();
        commands.send(Command::SetEncoder("three".into(), reply)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        media.send(MediaFrame::Opened(Err("no such card".into()))).unwrap();
        assert!(answer.await.unwrap().is_err());
        assert_eq!(status.lock().unwrap().encoder, "two");
        assert!(!host.is_finished());
        host.abort();
    }
}
