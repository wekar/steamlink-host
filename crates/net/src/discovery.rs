//! UDP discovery on port 27036.
//!
//! Every datagram is framed as (verified against a live capture, finding 06):
//!
//! ```text
//! [FF FF FF FF][u32 LE magic 0xA05F4C21]
//! [u32 LE header_len][Header]
//! [u32 LE body_len][body protobuf, type chosen by header.kind]
//! ```
//!
//! The box broadcasts `Ping`s (kind 0) every few seconds. A host
//! answers with `Status` (kind 1); that reply is what puts it in the box's
//! computer list.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message;
use socket2::{Domain, Protocol, Socket, Type};
use steamlink_proto::discovery::{Account, Header, Status, kind};

use tokio::net::UdpSocket;

pub const DISCOVERY_PORT: u16 = 27036;
pub const PACKET_PREFIX: u32 = 0xFFFF_FFFF;
pub const MAGIC: u32 = 0xA05F_4C21;

/// The streaming service bit.
const SERVICE_GAME_STREAMING: u32 = 2;
/// Protocol versions the real Steam host advertises (captured: 8 / 6).
const STATUS_VERSION: i32 = 8;
const STATUS_MIN_VERSION: i32 = 6;
/// Steam client build id the real host advertised in the capture.
const STEAM_VERSION: u64 = 1_797_911_173;
/// `EOSType`: Windows 10 = 16, Linux (unknown flavour) = -203.
const OS_TYPE: i32 = if cfg!(windows) { 16 } else { -203 };
/// How often the host broadcasts its status unprompted.
pub(crate) const BROADCAST_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum PacketError {
    #[error("packet too short")]
    Truncated,
    #[error("bad prefix/magic")]
    BadMagic,
    #[error("protobuf: {0}")]
    Decode(#[from] prost::DecodeError),
}

/// One decoded discovery datagram. The body is kept raw: its type depends on
/// `header.kind`.
#[derive(Debug, Clone)]
pub struct Packet {
    pub header: Header,
    pub body: Vec<u8>,
}

impl Packet {
    pub fn encode(header: &Header, body: &impl Message) -> Vec<u8> {
        let (h, b) = (header.encode_to_vec(), body.encode_to_vec());
        let mut out = Vec::with_capacity(16 + h.len() + b.len());
        out.extend_from_slice(&PACKET_PREFIX.to_le_bytes());
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&(h.len() as u32).to_le_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(&(b.len() as u32).to_le_bytes());
        out.extend_from_slice(&b);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, PacketError> {
        let mut r = buf;
        if take_u32(&mut r)? != PACKET_PREFIX || take_u32(&mut r)? != MAGIC {
            return Err(PacketError::BadMagic);
        }
        let header = Header::decode(take_block(&mut r)?)?;
        let body = take_block(&mut r)?.to_vec();
        Ok(Self { header, body })
    }

    pub fn kind(&self) -> Option<i32> {
        self.header.kind
    }
}

fn take_u32(r: &mut &[u8]) -> Result<u32, PacketError> {
    let (head, rest) = r.split_first_chunk::<4>().ok_or(PacketError::Truncated)?;
    *r = rest;
    Ok(u32::from_le_bytes(*head))
}

fn take_block<'a>(r: &mut &'a [u8]) -> Result<&'a [u8], PacketError> {
    let len = take_u32(r)? as usize;
    if r.len() < len {
        return Err(PacketError::Truncated);
    }
    let (block, rest) = r.split_at(len);
    *r = rest;
    Ok(block)
}

/// What the host advertises about itself.
#[derive(Debug, Clone)]
pub struct HostInfo {
    pub hostname: String,
    /// Stable host id (the box remembers paired hosts by it).
    pub client_id: u64,
    /// Random per process run.
    pub instance_id: u64,
    /// Steam account the box was paired under, if any. Without it the box
    /// lists the host as unpaired.
    pub user: Option<Account>,
}

impl HostInfo {
    pub fn new(hostname: String, client_id: u64) -> Self {
        Self { hostname, client_id, instance_id: rand::random(), user: None }
    }

    fn status(&self) -> Status {
        let ips = local_ipv4s();
        Status {
            version: Some(STATUS_VERSION),
            min_version: Some(STATUS_MIN_VERSION),
            port: Some(DISCOVERY_PORT as u32),
            hostname: Some(self.hostname.clone()),
            services: Some(SERVICE_GAME_STREAMING),
            supported_services: Some(SERVICE_GAME_STREAMING),
            os: Some(OS_TYPE),
            is_64bit: Some(cfg!(target_pointer_width = "64")),
            accounts: self.user.iter().cloned().collect(),
            universe: Some(1),
            time: Some(unix_now()),
            busy: Some(false),
            macs: mac_address::get_mac_address()
                .ok()
                .flatten()
                .map(|m| m.to_string().replace(':', "-"))
                .into_iter()
                .collect(),
            ips: ips.iter().map(|ip| ip.to_string()).collect(),
            client_version: Some(STEAM_VERSION),
            device_class: Some(1),
            ..Default::default()
        }
    }

    pub fn header(&self, msg: i32) -> Header {
        Header {
            sender: Some(self.client_id),
            kind: Some(msg),
            instance: Some(self.instance_id),
            ..Default::default()
        }
    }

    pub fn status_packet(&self) -> Vec<u8> {
        Packet::encode(&self.header(kind::STATUS), &self.status())
    }
}

fn unix_now() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as u32)
}

/// Non-loopback IPv4 addresses of this machine.
fn local_ipv4s() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(v4),
            _ => None,
        })
        .collect()
}

pub(crate) fn bind_socket() -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_broadcast(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)).into())?;
    UdpSocket::from_std(s.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A discovery ping as the box sends it, with a made-up sender id.
    const BOX_PING: &str = "ffffffff214c5fa00c000000089582a6efc79e8491111000020000000809";

    #[test]
    fn decodes_real_box_ping() {
        let raw: Vec<u8> = (0..BOX_PING.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&BOX_PING[i..i + 2], 16).unwrap())
            .collect();
        let pkt = Packet::decode(&raw).unwrap();
        assert_eq!(pkt.header.sender, Some(1234567890123456789));
        assert_eq!(pkt.kind(), Some(kind::PING));
        let d = steamlink_proto::discovery::Ping::decode(pkt.body.as_slice()).unwrap();
        assert_eq!(d.seq, Some(9));
    }

    #[test]
    fn status_roundtrip() {
        let host = HostInfo::new("test-host".into(), 42);
        let pkt = Packet::decode(&host.status_packet()).unwrap();
        assert_eq!(pkt.header.sender, Some(42));
        let s = Status::decode(pkt.body.as_slice()).unwrap();
        assert_eq!(s.hostname.as_deref(), Some("test-host"));
        assert_eq!(s.port, Some(27036));
    }
}
