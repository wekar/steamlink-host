//! Wire messages for talking to a Steam Link box, written for this project.
//!
//! Only what steamlink-host sends or reads is described here. The messages
//! are protobuf (proto2 rules: `required` fields are always written, optional
//! ones only when set); field numbers and wire types are what the box expects,
//! worked out for interoperability. Codes the box sends as protobuf enums are
//! plain integers here (`kind`, `codec`, `result` constants).

#![allow(clippy::all)]

/// UDP 27036: finding hosts, pairing, starting a stream.
pub mod discovery {
    /// Message kinds (in [`Header::kind`]).
    pub mod kind {
        pub const PING: i32 = 0;
        pub const STATUS: i32 = 1;
        pub const OFFLINE: i32 = 2;
        pub const PAIR_REQUEST: i32 = 3;
        pub const PAIR_RESPONSE: i32 = 4;
        pub const STREAM_REQUEST: i32 = 5;
        pub const STREAM_RESPONSE: i32 = 6;
        pub const PAIR_CANCEL: i32 = 9;
        pub const STREAM_CANCEL: i32 = 10;
        pub const PAIR_CONFIRMED: i32 = 14;
    }

    /// Pairing results.
    pub mod pair_result {
        pub const OK: i32 = 0;
        pub const DENIED: i32 = 1;
        pub const IN_PROGRESS: i32 = 5;
        pub const TIMED_OUT: i32 = 6;
        pub const FAILED: i32 = 7;
        pub const CANCELED: i32 = 8;
    }

    /// Stream request results.
    pub mod stream_result {
        pub const OK: i32 = 0;
        pub const NOT_PAIRED: i32 = 1;
        pub const FAILED: i32 = 3;
        pub const BUSY: i32 = 4;
        pub const PIN_NEEDED: i32 = 11;
    }

    /// Plain UDP streaming (the LAN transport).
    pub const TRANSPORT_UDP: i32 = 1;
    /// The "game streaming" service bit of [`Status::services`].
    pub const SERVICE_STREAMING: u32 = 2;

    /// Who sends what: every 27036 packet starts with one.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Header {
        /// The sender's stable id.
        #[prost(uint64, optional, tag = "1")]
        pub sender: Option<u64>,
        /// One of [`kind`].
        #[prost(int32, optional, tag = "2")]
        pub kind: Option<i32>,
        /// Random per program run.
        #[prost(uint64, optional, tag = "3")]
        pub instance: Option<u64>,
        #[prost(uint64, optional, tag = "4")]
        pub legacy_device: Option<u64>,
        #[prost(bytes = "vec", optional, tag = "5")]
        pub token: Option<Vec<u8>>,
    }

    /// "Who is there?", broadcast by a box.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Ping {
        #[prost(uint32, optional, tag = "1")]
        pub seq: Option<u32>,
        /// Hosts the box already knows about.
        #[prost(uint64, repeated, packed = "false", tag = "2")]
        pub known_hosts: Vec<u64>,
    }

    /// A paired account shown with the host.
    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct Account {
        #[prost(fixed64, optional, tag = "1")]
        pub id: Option<u64>,
        #[prost(uint32, optional, tag = "2")]
        pub key_id: Option<u32>,
    }

    /// What a host says about itself (the box lists it by this).
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Status {
        #[prost(int32, optional, tag = "1")]
        pub version: Option<i32>,
        #[prost(int32, optional, tag = "2")]
        pub min_version: Option<i32>,
        /// Where to send pairing and stream requests.
        #[prost(uint32, optional, tag = "3")]
        pub port: Option<u32>,
        #[prost(string, optional, tag = "4")]
        pub hostname: Option<String>,
        /// Services offered right now (bit set).
        #[prost(uint32, optional, tag = "6")]
        pub services: Option<u32>,
        #[prost(int32, optional, tag = "7")]
        pub os: Option<i32>,
        #[prost(bool, optional, tag = "8")]
        pub is_64bit: Option<bool>,
        #[prost(message, repeated, tag = "9")]
        pub accounts: Vec<Account>,
        #[prost(int32, optional, tag = "11")]
        pub universe: Option<i32>,
        /// Unix time.
        #[prost(uint32, optional, tag = "12")]
        pub time: Option<u32>,
        #[prost(bool, optional, tag = "13")]
        pub locked: Option<bool>,
        /// A game is running.
        #[prost(bool, optional, tag = "14")]
        pub busy: Option<bool>,
        #[prost(string, repeated, tag = "15")]
        pub macs: Vec<String>,
        #[prost(string, repeated, tag = "20")]
        pub ips: Vec<String>,
        #[prost(string, optional, tag = "21")]
        pub public_ip: Option<String>,
        /// Services the host can offer (bit set).
        #[prost(uint32, optional, tag = "23")]
        pub supported_services: Option<u32>,
        #[prost(uint64, optional, tag = "25")]
        pub client_version: Option<u64>,
        #[prost(uint32, optional, tag = "31")]
        pub device_class: Option<u32>,
    }

    /// A box asks to pair (it shows a PIN).
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct PairRequest {
        #[prost(bytes = "vec", required, tag = "1")]
        pub token: Vec<u8>,
        #[prost(string, optional, tag = "2")]
        pub name: Option<String>,
        /// The box's sealed key-exchange request.
        #[prost(bytes = "vec", required, tag = "3")]
        pub sealed: Vec<u8>,
        #[prost(bytes = "vec", optional, tag = "4")]
        pub key: Option<Vec<u8>>,
        #[prost(uint32, optional, tag = "5")]
        pub request_id: Option<u32>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct PairResponse {
        /// One of [`pair_result`].
        #[prost(int32, required, tag = "1")]
        pub result: i32,
        #[prost(fixed64, optional, tag = "2")]
        pub account: Option<u64>,
        #[prost(bytes = "vec", optional, tag = "3")]
        pub key: Option<Vec<u8>>,
        #[prost(bytes = "vec", optional, tag = "4")]
        pub token: Option<Vec<u8>>,
    }

    /// The box tells how pairing ended on its side.
    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct PairConfirmed {
        #[prost(int32, required, tag = "1")]
        pub result: i32,
    }

    /// A box asks to stream from this host.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct StreamRequest {
        #[prost(uint32, required, tag = "1")]
        pub request_id: u32,
        #[prost(int32, optional, tag = "2")]
        pub max_width: Option<i32>,
        #[prost(int32, optional, tag = "3")]
        pub max_height: Option<i32>,
        #[prost(int32, optional, tag = "4")]
        pub audio_channels: Option<i32>,
        #[prost(string, optional, tag = "5")]
        pub client_version: Option<String>,
        #[prost(bool, optional, tag = "6")]
        pub desktop: Option<bool>,
        #[prost(bytes = "vec", optional, tag = "7")]
        pub token: Option<Vec<u8>>,
        #[prost(bytes = "vec", optional, tag = "8")]
        pub pin: Option<Vec<u8>>,
        #[prost(bool, optional, tag = "9")]
        pub video: Option<bool>,
        #[prost(bool, optional, tag = "10")]
        pub audio: Option<bool>,
        #[prost(bool, optional, tag = "11")]
        pub input: Option<bool>,
        #[prost(bool, optional, tag = "12")]
        pub network_test: Option<bool>,
        #[prost(uint64, optional, tag = "13")]
        pub host_id: Option<u64>,
        #[prost(int32, repeated, packed = "false", tag = "14")]
        pub transports: Vec<i32>,
        #[prost(bool, optional, tag = "15")]
        pub restricted: Option<bool>,
        #[prost(int32, optional, tag = "16")]
        pub form_factor: Option<i32>,
        #[prost(int32, optional, tag = "17")]
        pub gamepad_count: Option<i32>,
        /// One entry per pad (kept as raw messages; not used).
        #[prost(bytes = "vec", repeated, tag = "18")]
        pub gamepads: Vec<Vec<u8>>,
        #[prost(uint64, optional, tag = "19")]
        pub game: Option<u64>,
        #[prost(int32, optional, tag = "20")]
        pub interface: Option<i32>,
        #[prost(int32, optional, tag = "21")]
        pub max_fps_num: Option<i32>,
        #[prost(int32, optional, tag = "22")]
        pub max_fps_den: Option<i32>,
        #[prost(bool, optional, tag = "23")]
        pub hdr: Option<bool>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct StreamResponse {
        #[prost(uint32, required, tag = "1")]
        pub request_id: u32,
        /// One of [`stream_result`].
        #[prost(int32, required, tag = "2")]
        pub result: i32,
        #[prost(uint32, optional, tag = "3")]
        pub port: Option<u32>,
        /// The session key, sealed with the pairing key.
        #[prost(bytes = "vec", optional, tag = "4")]
        pub sealed_key: Option<Vec<u8>>,
        #[prost(int32, optional, tag = "6")]
        pub transport: Option<i32>,
        #[prost(string, optional, tag = "7")]
        pub relay: Option<String>,
        #[prost(string, optional, tag = "8")]
        pub cert: Option<String>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct StreamCancel {
        #[prost(uint32, required, tag = "1")]
        pub request_id: u32,
    }
}

/// The control channel of a streaming session (UDP 27031).
pub mod session {
    pub const AUDIO_RAW: i32 = 1;
    pub const AUDIO_OPUS: i32 = 3;
    pub const VIDEO_H264: i32 = 4;
    /// 16-bit little-endian PCM (in [`PcmFormat::format`]).
    pub const PCM_S16LE: i32 = 1;
    /// [`AuthResponse::result`].
    pub const AUTH_OK: i32 = 0;
    pub const AUTH_FAILED: i32 = 1;

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct AuthRequest {
        /// HMAC proof of the pairing key.
        #[prost(bytes = "vec", optional, tag = "1")]
        pub proof: Option<Vec<u8>>,
        #[prost(int32, optional, tag = "2")]
        pub version: Option<i32>,
        #[prost(uint64, optional, tag = "3")]
        pub account: Option<u64>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct AuthResponse {
        #[prost(int32, optional, tag = "1")]
        pub result: Option<i32>,
        #[prost(int32, optional, tag = "2")]
        pub version: Option<i32>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct HelloInfo {
        #[prost(int32, optional, tag = "1")]
        pub mtu: Option<i32>,
    }

    /// The host's answer to the box's hello.
    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct ServerHello {
        #[prost(message, required, tag = "1")]
        pub info: HelloInfo,
    }

    /// What the host can do; the box picks from it.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Offer {
        #[prost(bool, optional, tag = "1")]
        pub reliable: Option<bool>,
        #[prost(int32, repeated, packed = "false", tag = "2")]
        pub audio_codecs: Vec<i32>,
        #[prost(int32, repeated, packed = "false", tag = "3")]
        pub video_codecs: Vec<i32>,
        #[prost(bool, optional, tag = "4")]
        pub remote_hid: Option<bool>,
        #[prost(bool, optional, tag = "5")]
        pub touch: Option<bool>,
        #[prost(int32, optional, tag = "6")]
        pub os: Option<i32>,
        #[prost(int32, optional, tag = "7")]
        pub device_class: Option<i32>,
    }

    /// The chosen settings. The box sends them and the host echoes them back,
    /// so every field is kept (`legacy_modes` as raw bytes).
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Config {
        #[prost(bool, optional, tag = "1")]
        pub reliable: Option<bool>,
        #[prost(int32, optional, tag = "2")]
        pub audio_codec: Option<i32>,
        #[prost(int32, optional, tag = "3")]
        pub video_codec: Option<i32>,
        #[prost(bytes = "vec", repeated, tag = "4")]
        pub legacy_modes: Vec<Vec<u8>>,
        #[prost(bool, optional, tag = "5")]
        pub remote_hid: Option<bool>,
        #[prost(bool, optional, tag = "6")]
        pub touch: Option<bool>,
        /// The host draws the cursor into the picture.
        #[prost(bool, optional, tag = "7")]
        pub hide_client_cursor: Option<bool>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ConfigMsg {
        #[prost(message, required, tag = "1")]
        pub config: Config,
        #[prost(bytes = "vec", optional, tag = "2")]
        pub client_config: Option<Vec<u8>>,
        #[prost(bytes = "vec", optional, tag = "3")]
        pub client_caps: Option<Vec<u8>>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct PcmFormat {
        #[prost(int32, required, tag = "1")]
        pub format: i32,
        #[prost(uint32, optional, tag = "2")]
        pub rate: Option<u32>,
        #[prost(uint32, optional, tag = "3")]
        pub channels: Option<u32>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct StartAudio {
        #[prost(uint32, required, tag = "2")]
        pub channel: u32,
        #[prost(int32, optional, tag = "3")]
        pub codec: Option<i32>,
        /// Raw PCM: a [`PcmFormat`].
        #[prost(bytes = "vec", optional, tag = "4")]
        pub codec_data: Option<Vec<u8>>,
        #[prost(uint32, optional, tag = "5")]
        pub rate: Option<u32>,
        #[prost(uint32, optional, tag = "6")]
        pub channels: Option<u32>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct StartVideo {
        #[prost(uint32, required, tag = "1")]
        pub channel: u32,
        #[prost(int32, optional, tag = "2")]
        pub codec: Option<i32>,
        /// H.264: SPS + PPS, Annex-B.
        #[prost(bytes = "vec", optional, tag = "3")]
        pub codec_data: Option<Vec<u8>>,
        #[prost(uint32, optional, tag = "4")]
        pub width: Option<u32>,
        #[prost(uint32, optional, tag = "5")]
        pub height: Option<u32>,
        #[prost(int32, optional, tag = "6")]
        pub colorspace: Option<i32>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct NetworkTest {
        #[prost(uint32, optional, tag = "1")]
        pub frames: Option<u32>,
        #[prost(uint32, optional, tag = "2")]
        pub fps: Option<u32>,
        #[prost(uint32, optional, tag = "3")]
        pub kbps: Option<u32>,
        #[prost(uint32, optional, tag = "4")]
        pub burst_kbps: Option<u32>,
        #[prost(bool, optional, tag = "5")]
        pub bandwidth: Option<bool>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct TargetBitrate {
        #[prost(int32, required, tag = "1")]
        pub kbps: i32,
    }

    /// The box must not draw its own cursor.
    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct HideCursor {}

    /// Carries a [`crate::hid`] message.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RemoteHid {
        #[prost(bytes = "vec", optional, tag = "1")]
        pub data: Option<Vec<u8>>,
        #[prost(bool, optional, tag = "2")]
        pub active: Option<bool>,
    }

    /// Key down or up.
    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct Key {
        #[prost(uint32, optional, tag = "1")]
        pub mark: Option<u32>,
        /// USB HID usage.
        #[prost(uint32, required, tag = "2")]
        pub scancode: u32,
        #[prost(uint32, optional, tag = "3")]
        pub modifiers: Option<u32>,
        #[prost(uint32, optional, tag = "4")]
        pub keycode: Option<u32>,
    }

    /// Mouse button down or up.
    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct MouseButton {
        #[prost(uint32, optional, tag = "1")]
        pub mark: Option<u32>,
        #[prost(int32, required, tag = "2")]
        pub button: i32,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct MouseMotion {
        #[prost(uint32, optional, tag = "1")]
        pub mark: Option<u32>,
        #[prost(float, optional, tag = "2")]
        pub x: Option<f32>,
        #[prost(float, optional, tag = "3")]
        pub y: Option<f32>,
        #[prost(int32, optional, tag = "4")]
        pub dx: Option<i32>,
        #[prost(int32, optional, tag = "5")]
        pub dy: Option<i32>,
    }

    #[derive(Clone, Copy, PartialEq, ::prost::Message)]
    pub struct MouseWheel {
        #[prost(uint32, optional, tag = "1")]
        pub mark: Option<u32>,
        #[prost(int32, required, tag = "2")]
        pub direction: i32,
        #[prost(float, optional, tag = "3")]
        pub amount: Option<f32>,
    }
}

/// Game controllers on the box (inside [`session::RemoteHid`]).
pub mod hid {
    /// A device the box offers. The host opens it by sending it back, so every
    /// field is kept.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct DeviceInfo {
        #[prost(int32, optional, tag = "1")]
        pub location: Option<i32>,
        #[prost(string, optional, tag = "2")]
        pub path: Option<String>,
        #[prost(uint32, optional, tag = "3")]
        pub vendor_id: Option<u32>,
        #[prost(uint32, optional, tag = "4")]
        pub product_id: Option<u32>,
        #[prost(string, optional, tag = "5")]
        pub serial: Option<String>,
        #[prost(uint32, optional, tag = "6")]
        pub release: Option<u32>,
        #[prost(string, optional, tag = "7")]
        pub manufacturer: Option<String>,
        #[prost(string, optional, tag = "8")]
        pub product: Option<String>,
        #[prost(uint32, optional, tag = "9")]
        pub usage_page: Option<u32>,
        #[prost(uint32, optional, tag = "10")]
        pub usage: Option<u32>,
        #[prost(int32, optional, tag = "11")]
        pub interface: Option<i32>,
        #[prost(int32, optional, tag = "12")]
        pub os: Option<i32>,
        /// A pad the box reads through SDL (Xbox, PlayStation, ...).
        #[prost(bool, optional, tag = "13")]
        pub generic_gamepad: Option<bool>,
        #[prost(bool, optional, tag = "14")]
        pub generic_joystick: Option<bool>,
        #[prost(uint32, optional, tag = "15")]
        pub caps: Option<u32>,
        #[prost(uint32, optional, tag = "16")]
        pub session: Option<u32>,
        #[prost(uint32, optional, tag = "17")]
        pub legacy_type: Option<u32>,
        #[prost(bool, optional, tag = "18")]
        pub legacy_xinput: Option<bool>,
        #[prost(uint32, optional, tag = "19")]
        pub shared_app: Option<u32>,
        #[prost(bool, optional, tag = "20")]
        pub vr: Option<bool>,
        #[prost(uint32, optional, tag = "21")]
        pub caps2: Option<u32>,
    }

    /// One input report: a full one, or the bytes that changed.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct InputReport {
        #[prost(bytes = "vec", optional, tag = "1")]
        pub full: Option<Vec<u8>>,
        #[prost(bytes = "vec", optional, tag = "2")]
        pub delta: Option<Vec<u8>>,
        #[prost(uint32, optional, tag = "3")]
        pub delta_size: Option<u32>,
        #[prost(uint32, optional, tag = "4")]
        pub delta_crc: Option<u32>,
    }

    /// Host -> box.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ToBox {
        #[prost(uint32, optional, tag = "1")]
        pub request_id: Option<u32>,
        #[prost(oneof = "to_box::Command", tags = "2, 3, 11, 12")]
        pub command: Option<to_box::Command>,
    }

    pub mod to_box {
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Open {
            #[prost(message, optional, tag = "1")]
            pub info: Option<super::DeviceInfo>,
        }

        #[derive(Clone, Copy, PartialEq, ::prost::Message)]
        pub struct Close {
            #[prost(uint32, optional, tag = "1")]
            pub device: Option<u32>,
        }

        #[derive(Clone, Copy, PartialEq, ::prost::Message)]
        pub struct StartReports {
            #[prost(uint32, optional, tag = "1")]
            pub device: Option<u32>,
            #[prost(uint32, optional, tag = "2")]
            pub length: Option<u32>,
        }

        #[derive(Clone, Copy, PartialEq, ::prost::Message)]
        pub struct FullReport {
            #[prost(uint32, optional, tag = "1")]
            pub device: Option<u32>,
        }

        #[derive(Clone, PartialEq, ::prost::Oneof)]
        pub enum Command {
            #[prost(message, tag = "2")]
            Open(Open),
            #[prost(message, tag = "3")]
            Close(Close),
            #[prost(message, tag = "11")]
            StartReports(StartReports),
            #[prost(message, tag = "12")]
            FullReport(FullReport),
        }
    }

    /// Box -> host.
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct FromBox {
        #[prost(oneof = "from_box::Event", tags = "1, 2, 3, 4, 5")]
        pub event: Option<from_box::Event>,
    }

    pub mod from_box {
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Devices {
            #[prost(message, repeated, tag = "1")]
            pub devices: Vec<super::DeviceInfo>,
        }

        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Answer {
            #[prost(uint32, optional, tag = "1")]
            pub request_id: Option<u32>,
            /// For an open: the device handle, -1 = failed.
            #[prost(int32, optional, tag = "2")]
            pub result: Option<i32>,
            #[prost(bytes = "vec", optional, tag = "3")]
            pub data: Option<Vec<u8>>,
        }

        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct DeviceReports {
            #[prost(uint32, optional, tag = "1")]
            pub device: Option<u32>,
            #[prost(message, repeated, tag = "2")]
            pub reports: Vec<super::InputReport>,
        }

        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Reports {
            #[prost(message, repeated, tag = "1")]
            pub devices: Vec<DeviceReports>,
        }

        #[derive(Clone, Copy, PartialEq, ::prost::Message)]
        pub struct Closed {
            #[prost(uint32, optional, tag = "1")]
            pub device: Option<u32>,
        }

        #[derive(Clone, Copy, PartialEq, ::prost::Message)]
        pub struct AllClosed {}

        #[derive(Clone, PartialEq, ::prost::Oneof)]
        pub enum Event {
            #[prost(message, tag = "1")]
            Devices(Devices),
            #[prost(message, tag = "2")]
            Answer(Answer),
            #[prost(message, tag = "3")]
            Reports(Reports),
            #[prost(message, tag = "4")]
            Closed(Closed),
            #[prost(message, tag = "5")]
            AllClosed(AllClosed),
        }
    }
}
