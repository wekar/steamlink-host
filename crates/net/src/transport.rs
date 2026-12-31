//! The stream transport on UDP 27031.
//!
//! Every datagram starts with a 13-byte little-endian header:
//!
//! ```text
//! 0     type (bits 0-6) | CRC flag (bit 7)
//! 1     retransmit count
//! 2     source connection id
//! 3     destination connection id
//! 4     channel (0..31; 1 = control, 2 = stats, >= 3 data)
//! 5-6   first packet of a message: number of fragments that follow;
//!       a fragment: its index
//! 7-8   packet id (per channel and per reliable/unreliable state)
//! 9-12  send timestamp (16.16 fixed-point seconds)
//! ```
//!
//! followed by the payload and, if the CRC flag is set, a CRC32-C of everything
//! before it. A box that connected with the "Connect" CRC requires the CRC on
//! every packet.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub const HEADER_LEN: usize = 13;
pub const CRC_FLAG: u8 = 0x80;

/// Packet types (`GetStreamPacketTypeName`).
pub mod ptype {
    pub const UNCONNECTED: u8 = 0;
    pub const CONNECT: u8 = 1;
    pub const CONNECT_ACK: u8 = 2;
    pub const UNRELIABLE: u8 = 3;
    pub const UNRELIABLE_FRAG: u8 = 4;
    pub const RELIABLE: u8 = 5;
    pub const RELIABLE_FRAG: u8 = 6;
    pub const ACK: u8 = 7;
    pub const NACK: u8 = 8;
    pub const DISCONNECT: u8 = 9;
    pub const UNRELIABLE_NACK: u8 = 10;
    pub const FEC: u8 = 11;
}

pub fn crc32c(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        std::array::from_fn(|i| {
            (0..8).fold(i as u32, |c, _| if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 })
        })
    });
    !data.iter().fold(!0u32, |c, &b| t[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub ptype: u8,
    pub crc: bool,
    pub retransmit: u8,
    pub src: u8,
    pub dst: u8,
    pub channel: u8,
    pub frag: u16,
    pub packet_id: u16,
    pub timestamp: u32,
}

impl Header {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(self.ptype | if self.crc { CRC_FLAG } else { 0 });
        out.extend_from_slice(&[self.retransmit, self.src, self.dst, self.channel]);
        out.extend_from_slice(&self.frag.to_le_bytes());
        out.extend_from_slice(&self.packet_id.to_le_bytes());
        out.extend_from_slice(&self.timestamp.to_le_bytes());
    }

    /// Parse a datagram: header and payload, with the CRC checked and removed.
    pub fn parse(buf: &[u8]) -> Option<(Header, &[u8])> {
        if buf.len() < HEADER_LEN {
            return None;
        }
        let crc = buf[0] & CRC_FLAG != 0;
        let body = if crc {
            if buf.len() < HEADER_LEN + 4 {
                return None;
            }
            let (data, tail) = buf.split_at(buf.len() - 4);
            if crc32c(data) != u32::from_le_bytes(tail.try_into().unwrap()) {
                return None;
            }
            data
        } else {
            buf
        };
        let h = Header {
            ptype: buf[0] & 0x7f,
            crc,
            retransmit: buf[1],
            src: buf[2],
            dst: buf[3],
            channel: buf[4],
            frag: u16::from_le_bytes([buf[5], buf[6]]),
            packet_id: u16::from_le_bytes([buf[7], buf[8]]),
            timestamp: u32::from_le_bytes(buf[9..13].try_into().unwrap()),
        };
        Some((h, &body[HEADER_LEN..]))
    }
}

/// Build one datagram (CRC appended when `h.crc`).
pub fn build(h: &Header, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + 4);
    h.write(&mut out);
    out.extend_from_slice(payload);
    if h.crc {
        let c = crc32c(&out);
        out.extend_from_slice(&c.to_le_bytes());
    }
    out
}

/// The box's stream clock: seconds in 16.16 fixed point.
#[derive(Clone, Copy)]
pub struct Clock {
    start: Instant,
    base: u32,
}

impl Clock {
    pub fn new() -> Self {
        Self { start: Instant::now(), base: rand::random::<u32>() & 0x00ff_ffff }
    }
    pub fn now(&self) -> u32 {
        self.at(Instant::now())
    }
    pub fn at(&self, t: Instant) -> u32 {
        let ns = t.saturating_duration_since(self.start).as_nanos();
        self.base.wrapping_add((ns * 65536 / 1_000_000_000) as u32)
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

/// Packet ids are 16-bit and wrap; `a` is newer than `b` if `a - b` is positive as i16.
pub fn id_newer(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) > 0
}

/// Split a message payload into packets the way `AddToOutgoingPacketWindow`
/// does: the first packet carries `mtu - 17` bytes and, in header bytes 5-6,
/// the number of fragments that follow; each fragment carries up to
/// `mtu - 17` more bytes and its index.
pub fn fragment(payload: &[u8], mtu: usize) -> Vec<(u16, &[u8])> {
    let chunk = mtu - (HEADER_LEN + 4);
    if payload.len() <= chunk {
        return vec![(0, payload)];
    }
    let rest: Vec<&[u8]> = payload[chunk..].chunks(chunk).collect();
    let mut out = vec![(rest.len() as u16, &payload[..chunk])];
    out.extend(rest.into_iter().enumerate().map(|(i, c)| (i as u16, c)));
    out
}

/// One reliable packet waiting for its ACK.
struct Unacked {
    id: u16,
    ptype: u8,
    frag: u16,
    payload: Vec<u8>,
    sent: Instant,
    retransmits: u8,
}

/// Sender state of one channel.
#[derive(Default)]
pub struct TxChannel {
    next_reliable: u16,
    next_unreliable: u16,
    next_fec_block: u16,
    unacked: VecDeque<Unacked>,
}

/// Reliable packets further ahead of the next expected one than this are
/// dropped (the sender repeats them), so a stranger cannot fill the memory.
const MAX_AHEAD: u16 = 4096;

/// Receiver state of one channel's reliable stream: in-order delivery with
/// fragment reassembly.
#[derive(Default)]
pub struct RxChannel {
    started: bool,
    expected: u16,
    pending: BTreeMap<u16, (Header, Vec<u8>)>,
    /// Highest id delivered in order, for the cumulative ACK.
    pub last_in_order: Option<u16>,
}

impl RxChannel {
    /// Add a reliable packet. Returns complete messages, in order.
    pub fn push(&mut self, h: Header, payload: &[u8]) -> Vec<Vec<u8>> {
        if !self.started {
            self.started = true;
            self.expected = h.packet_id;
        }
        if id_newer(self.expected, h.packet_id) {
            return Vec::new(); // duplicate of something already delivered
        }
        if h.packet_id.wrapping_sub(self.expected) > MAX_AHEAD {
            return Vec::new();
        }
        self.pending.entry(h.packet_id).or_insert_with(|| (h, payload.to_vec()));

        let mut out = Vec::new();
        loop {
            let Some((first, data)) = self.pending.get(&self.expected) else { break };
            let n = if first.ptype == ptype::RELIABLE { first.frag } else { 0 };
            // All fragments present?
            if self.pending.len() <= n as usize {
                break;
            }
            let ids: Vec<u16> = (0..=n).map(|i| self.expected.wrapping_add(i)).collect();
            if !ids.iter().all(|id| self.pending.contains_key(id)) {
                break;
            }
            let mut msg = data.clone();
            for id in &ids[1..] {
                msg.extend_from_slice(&self.pending[id].1);
            }
            for id in &ids {
                self.pending.remove(id);
            }
            self.last_in_order = Some(*ids.last().unwrap());
            self.expected = ids.last().unwrap().wrapping_add(1);
            out.push(msg);
        }
        out
    }
}

/// Everything about one connection that is about bytes on the wire, not about meaning.
pub struct Link {
    pub local_id: u8,
    pub remote_id: u8,
    pub crc: bool,
    pub mtu: usize,
    pub clock: Clock,
    tx: Vec<TxChannel>,
    pub rx: Vec<RxChannel>,
    /// Last timestamp the box sent us and when it arrived (for ACK echoes).
    remote_ts: u32,
    remote_ts_at: Instant,
    pub rto: Duration,
}

impl Link {
    pub fn new(local_id: u8, remote_id: u8, mtu: usize) -> Self {
        Self {
            local_id,
            remote_id,
            crc: true,
            mtu,
            clock: Clock::new(),
            tx: (0..32).map(|_| TxChannel::default()).collect(),
            rx: (0..32).map(|_| RxChannel::default()).collect(),
            remote_ts: 0,
            remote_ts_at: Instant::now(),
            rto: Duration::from_millis(40),
        }
    }

    fn header(&self, ptype: u8, channel: u8, frag: u16, packet_id: u16) -> Header {
        Header {
            ptype,
            crc: self.crc,
            retransmit: 0,
            src: self.local_id,
            dst: self.remote_id,
            channel,
            frag,
            packet_id,
            timestamp: self.clock.now(),
        }
    }

    pub fn note_remote_timestamp(&mut self, ts: u32) {
        self.remote_ts = ts;
        self.remote_ts_at = Instant::now();
    }

    /// The box's clock now, as best we know it (what ACKs echo back).
    fn echo_ts(&self) -> u32 {
        let elapsed = self.remote_ts_at.elapsed().as_nanos();
        self.remote_ts.wrapping_add((elapsed * 65536 / 1_000_000_000) as u32)
    }

    pub fn connect_ack(&self, box_ts: u32) -> Vec<u8> {
        build(&self.header(ptype::CONNECT_ACK, 0, 0, 0), &box_ts.to_le_bytes())
    }

    pub fn ack(&self, channel: u8, packet_id: u16) -> Vec<u8> {
        build(&self.header(ptype::ACK, channel, 0, packet_id), &self.echo_ts().to_le_bytes())
    }

    pub fn disconnect(&self) -> Vec<u8> {
        build(&self.header(ptype::DISCONNECT, 0, 0, 0), &[])
    }

    /// Queue a reliable message; returns the datagrams to send now.
    pub fn send_reliable(&mut self, channel: u8, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (i, (frag, chunk)) in fragment(payload, self.mtu).into_iter().enumerate() {
            let pt = if i == 0 { ptype::RELIABLE } else { ptype::RELIABLE_FRAG };
            let tx = &mut self.tx[channel as usize];
            let id = tx.next_reliable;
            tx.next_reliable = id.wrapping_add(1);
            let h = self.header(pt, channel, frag, id);
            out.push(build(&h, chunk));
            self.tx[channel as usize].unacked.push_back(Unacked {
                id,
                ptype: pt,
                frag,
                payload: chunk.to_vec(),
                sent: Instant::now(),
                retransmits: 0,
            });
        }
        out
    }

    /// An unreliable message (video/audio); never retransmitted.
    pub fn send_unreliable(&mut self, channel: u8, payload: &[u8]) -> Vec<Vec<u8>> {
        let mtu = self.mtu;
        let mut out = Vec::new();
        for (i, (frag, chunk)) in fragment(payload, mtu).into_iter().enumerate() {
            let pt = if i == 0 { ptype::UNRELIABLE } else { ptype::UNRELIABLE_FRAG };
            let tx = &mut self.tx[channel as usize];
            let id = tx.next_unreliable;
            tx.next_unreliable = id.wrapping_add(1);
            out.push(build(&self.header(pt, channel, frag, id), chunk));
        }
        out
    }

    /// An unreliable message protected by forward error correction (`percent`%
    /// parity). Falls back to plain unreliable packets for huge messages.
    pub fn send_fec(&mut self, channel: u8, payload: &[u8], percent: u32) -> Vec<Vec<u8>> {
        let Some((size, _k, shards)) = crate::fec::make_block(payload, self.mtu, percent) else {
            return self.send_unreliable(channel, payload);
        };
        let tx = &mut self.tx[channel as usize];
        tx.next_fec_block = tx.next_fec_block.wrapping_add(1);
        let block = tx.next_fec_block;
        let parity = (shards.len() - payload.len().div_ceil(size).max(1)) as u16;
        shards
            .iter()
            .enumerate()
            .map(|(i, shard)| {
                let mut body = Vec::with_capacity(8 + shard.len());
                body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                body.extend_from_slice(&(size as u16).to_le_bytes());
                body.extend_from_slice(&parity.to_le_bytes());
                body.extend_from_slice(shard);
                build(&self.header(ptype::FEC, channel, i as u16, block), &body)
            })
            .collect()
    }

    /// The box acknowledged everything up to and including `packet_id`.
    pub fn on_ack(&mut self, channel: u8, packet_id: u16) {
        let Some(tx) = self.tx.get_mut(channel as usize) else { return };
        let q = &mut tx.unacked;
        while q.front().is_some_and(|u| !id_newer(u.id, packet_id)) {
            q.pop_front();
        }
    }

    /// Resend whatever has waited longer than the RTO (or everything, if `force`).
    pub fn retransmit_due(&mut self, force: bool) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let rto = self.rto;
        let mut out = Vec::new();
        for ch in 0..self.tx.len() {
            for i in 0..self.tx[ch].unacked.len() {
                let u = &self.tx[ch].unacked[i];
                if !force && now.duration_since(u.sent) < rto {
                    continue;
                }
                let mut h = self.header(u.ptype, ch as u8, u.frag, u.id);
                h.retransmit = u.retransmits.saturating_add(1);
                let pkt = build(&h, &u.payload);
                let u = &mut self.tx[ch].unacked[i];
                u.retransmits = h.retransmit;
                u.sent = now;
                out.push(pkt);
            }
        }
        out
    }

    pub fn unacked_count(&self) -> usize {
        self.tx.iter().map(|t| t.unacked.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn connect_magic_is_crc_of_connect() {
        assert_eq!(crc32c(b"Connect"), 0x3c8f_3dc7);
    }

    #[test]
    fn parses_real_connect_ack() {
        // Host ConnectACK from the live capture (frame 1259).
        let pkt = hex("8200c9a30000000000bf6e6d3db76dd800a54d6f86");
        let (h, body) = Header::parse(&pkt).unwrap();
        assert_eq!((h.ptype, h.crc, h.src, h.dst), (ptype::CONNECT_ACK, true, 0xc9, 0xa3));
        assert_eq!(body, &hex("b76dd800")[..]);
        assert_eq!(build(&h, body), pkt);
    }

    #[test]
    fn fragments_like_the_box() {
        let mtu = 100;
        let chunk = mtu - 17;
        let data: Vec<u8> = (0..(chunk * 3 + 5) as u32).map(|i| i as u8).collect();
        let f = fragment(&data, mtu);
        assert_eq!(f.len(), 4);
        assert_eq!(f[0].0, 3);
        assert_eq!((f[1].0, f[3].0), (0, 2));
        // The box computes the count as (len13 - 14) / (mtu - 17).
        assert_eq!(f[0].0 as usize, (data.len() + 13 - 14) / chunk);
        let exact: Vec<u8> = vec![0; chunk * 2];
        assert_eq!(fragment(&exact, mtu)[0].0 as usize, (exact.len() + 13 - 14) / chunk);
    }

    #[test]
    fn reassembles_in_order() {
        let mut rx = RxChannel::default();
        let mk = |pt, frag, id| Header {
            ptype: pt,
            crc: true,
            retransmit: 0,
            src: 1,
            dst: 2,
            channel: 1,
            frag,
            packet_id: id,
            timestamp: 0,
        };
        assert!(rx.push(mk(ptype::RELIABLE, 1, 5), b"ab").is_empty());
        assert!(rx.push(mk(ptype::RELIABLE, 0, 7), b"z").is_empty());
        let got = rx.push(mk(ptype::RELIABLE_FRAG, 0, 6), b"cd");
        assert_eq!(got, vec![b"abcd".to_vec(), b"z".to_vec()]);
        assert_eq!(rx.last_in_order, Some(7));
        assert!(rx.push(mk(ptype::RELIABLE, 0, 7), b"z").is_empty()); // duplicate
        // Far ahead of the next expected id (8): not kept.
        assert!(rx.push(mk(ptype::RELIABLE, 0, 8 + MAX_AHEAD + 1), b"far").is_empty());
        assert!(rx.pending.is_empty());
        // A first packet claiming 65535 fragments just waits.
        assert!(rx.push(mk(ptype::RELIABLE, u16::MAX, 8), b"x").is_empty());
        assert_eq!(rx.pending.len(), 1);
    }

    #[test]
    fn ack_for_a_channel_that_does_not_exist_is_ignored() {
        let mut l = Link::new(1, 2, 1300);
        l.send_reliable(1, b"hello");
        l.on_ack(200, 0);
        assert_eq!(l.unacked_count(), 1);
        l.on_ack(1, 0);
        assert_eq!(l.unacked_count(), 0);
    }
}
