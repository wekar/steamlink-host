//! The host side of the box's protocol on UDP 27036: discovery, PIN pairing
//! and session start. Worked out for interoperability with the stock firmware:
//!
//! * Session start: the box sends `StreamingRequest` with
//!   `device_token = SymmetricEncrypt(pairing_key, u64_le(device_id))`. A host
//!   that can decrypt it answers `StreamingResponse{Success, port,
//!   sealed_key = SymmetricEncrypt(pairing_key, session_key)}`.
//!   Any host that cannot answers `Unauthorized`, and the box starts pairing.
//! * Pairing: the box shows a 4-digit PIN and sends `AuthorizationRequest`
//!   with `auth_key = box_x25519_public XOR SHA256(PIN)`. The host answers
//!   `AuthorizationResponse{Success, auth_key = host_public XOR SHA256(PIN),
//!   device_token = SymmetricEncrypt(new_key, u64_le(device_id))}` where
//!   `new_key = SHA256(X25519(host_secret, box_public))`. The box checks the
//!   token, adopts `new_key` as its pairing key for this host and replies
//!   `AuthorizationConfirmed`. The box allows 3 PIN attempts.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use prost::Message;
use steamlink_proto::discovery::{
    PairConfirmed, PairRequest, PairResponse, Ping, Status, StreamCancel, StreamRequest, StreamResponse, TRANSPORT_UDP, kind,
    pair_result, stream_result,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::crypto;
use crate::discovery::{self, BROADCAST_INTERVAL, DISCOVERY_PORT, HostInfo, Packet};
use crate::store::{PairedDevice, Store, to_hex};

/// UDP port of the streaming session (the real Steam host uses this one too).
pub const STREAM_PORT: u16 = 27031;
/// Steam's host uses a 16-byte (AES-128) session key.
const SESSION_KEY_LEN: usize = 16;

/// A box that was told to connect to the streaming port with this key.
#[derive(Debug, Clone)]
pub struct SessionOffer {
    pub device_id: u64,
    pub device_name: String,
    pub box_ip: std::net::IpAddr,
    pub session_key: Vec<u8>,
    pub request: StreamRequest,
}

/// State shared between the discovery task and the rest of the host.
pub struct HostContext {
    /// What we advertise; the name can change while running (panel).
    pub info: Mutex<HostInfo>,
    pub store: Mutex<Store>,
    pub sessions: mpsc::UnboundedSender<SessionOffer>,
    pub status: crate::status::SharedStatus,
}

impl HostContext {
    pub fn info(&self) -> std::sync::MutexGuard<'_, HostInfo> {
        self.info.lock().unwrap()
    }

    /// Rename the host. The boxes then see a new computer (new host id, the
    /// old pairings are forgotten) and have to pair with it again.
    pub fn rename(&self, name: String) -> std::io::Result<()> {
        let id = {
            let mut store = self.store.lock().unwrap();
            store.reset_identity()?;
            store.host_client_id
        };
        {
            let mut info = self.info();
            info.hostname = name.clone();
            info.client_id = id;
            info.instance_id = rand::random();
        }
        self.status.lock().unwrap().hostname = name;
        self.refresh_paired();
        Ok(())
    }

    /// Copy the paired-device list into the status shown on the web panel.
    pub fn refresh_paired(&self) {
        let names = self.store.lock().unwrap().devices.iter().map(|d| d.name.clone()).collect();
        self.status.lock().unwrap().paired = names;
    }

    fn set_pairing(&self, request: Option<String>, message: Option<String>) {
        let mut s = self.status.lock().unwrap();
        s.pairing_request = request;
        if message.is_some() {
            s.pairing_message = message;
        }
    }
}

/// A pairing in progress: the box is showing a PIN and waits for our answer.
struct PendingAuth {
    from: SocketAddr,
    device_id: u64,
    device_name: String,
    request_id: Option<u32>,
    box_auth_key: [u8; 32],
    /// Our answer, cached so box retransmissions get the identical reply.
    response: Option<Vec<u8>>,
}

struct State {
    ctx: Arc<HostContext>,
    sock: UdpSocket,
    pending: Option<PendingAuth>,
    /// (device_id, request_id) -> response packet, for retransmitted requests.
    stream_responses: HashMap<(u64, u32), Vec<u8>>,
}

/// Run the 27036 protocol until cancelled. PINs typed by the user arrive on `pins`.
pub async fn run(ctx: Arc<HostContext>, mut pins: mpsc::UnboundedReceiver<String>) -> std::io::Result<()> {
    let sock = discovery::bind_socket()?;
    let (hostname, client_id) = { let i = ctx.info(); (i.hostname.clone(), i.client_id) };
    info!(%hostname, client_id, "listening on UDP {DISCOVERY_PORT}");
    let mut st = State { ctx, sock, pending: None, stream_responses: HashMap::new() };
    let broadcast = SocketAddr::from((Ipv4Addr::BROADCAST, DISCOVERY_PORT));
    let mut tick = tokio::time::interval(BROADCAST_INTERVAL);
    let mut buf = vec![0u8; 4096];

    loop {
        tokio::select! {
            _ = tick.tick() => {
                let pkt = st.ctx.info().status_packet();
                if let Err(e) = st.sock.send_to(&pkt, broadcast).await {
                    warn!("status broadcast failed: {e}");
                }
            }
            Some(pin) = pins.recv() => st.on_pin(pin).await,
            r = st.sock.recv_from(&mut buf) => {
                let (n, from) = match r {
                    Ok(v) => v,
                    // Windows reports ICMP port-unreachable as a recv error; ignore it.
                    Err(e) => { debug!("recv error: {e}"); continue; }
                };
                st.handle(&buf[..n], from).await;
            }
        }
    }
}

impl State {
    async fn send(&self, to: SocketAddr, msg: i32, body: &impl Message) {
        let pkt = Packet::encode(&self.ctx.info().header(msg), body);
        self.send_raw(to, &pkt).await;
    }

    async fn send_raw(&self, to: SocketAddr, pkt: &[u8]) {
        if let Err(e) = self.sock.send_to(pkt, to).await {
            warn!(%to, "send failed: {e}");
        }
    }

    async fn handle(&mut self, data: &[u8], from: SocketAddr) {
        let pkt = match Packet::decode(data) {
            Ok(p) => p,
            Err(e) => return debug!(%from, "ignoring datagram: {e}"),
        };
        let sender = pkt.header.sender.unwrap_or(0);
        if sender == self.ctx.info().client_id {
            return; // our own broadcast echoed back
        }
        let body = pkt.body.as_slice();
        match pkt.kind() {
            Some(kind::PING) => {
                let seq = Ping::decode(body).ok().and_then(|d| d.seq);
                debug!(%from, sender, ?seq, "discovery ping");
                let status = self.ctx.info().status_packet();
                self.send_raw(from, &status).await;
            }
            Some(kind::STATUS) => {
                if let Ok(s) = Status::decode(body) {
                    debug!(%from, hostname = ?s.hostname, "status from another host");
                }
            }
            Some(kind::STREAM_REQUEST) => match StreamRequest::decode(body) {
                Ok(req) => self.on_streaming_request(from, sender, req).await,
                Err(e) => warn!(%from, "bad streaming request: {e}"),
            },
            Some(kind::PAIR_REQUEST) => match PairRequest::decode(body) {
                Ok(req) => self.on_authorization_request(from, sender, req).await,
                Err(e) => warn!(%from, "bad authorization request: {e}"),
            },
            Some(kind::PAIR_CONFIRMED) => {
                let result = PairConfirmed::decode(body).map(|c| c.result).unwrap_or(-1);
                self.on_authorization_confirmed(from, sender, result);
            }
            Some(kind::PAIR_CANCEL) => {
                if !self.pending.as_ref().is_some_and(|p| p.from.ip() == from.ip()) {
                    return debug!(%from, "pairing cancelled by a device that is not pairing");
                }
                info!(%from, "the box cancelled pairing");
                self.pending = None;
                self.ctx.set_pairing(None, Some("The box cancelled pairing.".into()));
            }
            Some(kind::STREAM_CANCEL) => {
                let id = StreamCancel::decode(body).map(|c| c.request_id).ok();
                info!(%from, request_id = ?id, "the box cancelled the streaming request");
            }
            other => debug!(%from, msg_type = ?other, len = body.len(), "unhandled discovery message"),
        }
    }

    async fn on_streaming_request(&mut self, from: SocketAddr, device_id: u64, req: StreamRequest) {
        let request_id = req.request_id;
        if let Some(pkt) = self.stream_responses.get(&(device_id, request_id)) {
            let pkt = pkt.clone();
            return self.send_raw(from, &pkt).await; // retransmission
        }

        let paired = self.ctx.store.lock().unwrap().device(device_id).cloned();
        let key = paired.as_ref().and_then(|d| d.key_bytes());
        let token_ok = key.as_deref().is_some_and(|k| {
            req.token
                .as_deref()
                .and_then(|t| crypto::symmetric_decrypt(k, t))
                .is_some_and(|p| p == device_id.to_le_bytes())
        });

        if !token_ok {
            if paired.is_some() {
                warn!(device_id, "the box no longer has our pairing key; it must pair again");
            }
            info!(%from, device_id, "unpaired box wants to stream: asking it to pair");
            let resp = StreamResponse {
                request_id,
                result: stream_result::NOT_PAIRED,
                ..Default::default()
            };
            return self.send(from, kind::STREAM_RESPONSE, &resp).await;
        }

        let (dev, key) = (paired.unwrap(), key.unwrap());
        let session_key: [u8; SESSION_KEY_LEN] = rand::random();
        let resp = StreamResponse {
            request_id,
            result: stream_result::OK,
            port: Some(STREAM_PORT as u32),
            sealed_key: crypto::symmetric_encrypt(&key, &session_key),
            transport: Some(TRANSPORT_UDP),
            ..Default::default()
        };
        info!(%from, device = %dev.name, request_id, "starting a stream session");
        let pkt = Packet::encode(&self.ctx.info().header(kind::STREAM_RESPONSE), &resp);
        self.stream_responses.insert((device_id, request_id), pkt.clone());
        let _ = self.ctx.sessions.send(SessionOffer {
            device_id,
            device_name: dev.name,
            box_ip: from.ip(),
            session_key: session_key.to_vec(),
            request: req,
        });
        self.send_raw(from, &pkt).await;
    }

    async fn on_authorization_request(&mut self, from: SocketAddr, device_id: u64, req: PairRequest) {
        let Some(box_auth_key) = req.key.as_deref().and_then(|k| <[u8; 32]>::try_from(k).ok()) else {
            return warn!(%from, "authorization request without a key-exchange key; not supported");
        };
        if let Some(p) = &self.pending
            && p.device_id == device_id
            && p.box_auth_key == box_auth_key
        {
            if let Some(resp) = p.response.clone() {
                return self.send_raw(from, &resp).await; // retransmission of a request we answered
            }
        } else {
            let name: String = req.name.as_deref().unwrap_or("").chars().filter(|c| !c.is_control()).take(64).collect();
            let name = if name.trim().is_empty() { "Steam Link".to_owned() } else { name };
            info!("");
            info!("==> Pairing request from \"{name}\" ({from}).");
            info!("==> Type the 4-digit PIN shown on the TV and press Enter.");
            info!("");
            self.ctx.set_pairing(Some(name.clone()), Some(String::new()));
            self.pending = Some(PendingAuth {
                from,
                device_id,
                device_name: name,
                request_id: req.request_id,
                box_auth_key,
                response: None,
            });
        }
        // Still waiting for the PIN.
        let resp = PairResponse {
            result: pair_result::IN_PROGRESS,
            ..Default::default()
        };
        self.send(from, kind::PAIR_RESPONSE, &resp).await;
    }

    async fn on_pin(&mut self, pin: String) {
        let pin = pin.trim().to_owned();
        if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return warn!("a PIN is 4 digits, got {pin:?}");
        }
        let Some(p) = self.pending.as_mut() else {
            return warn!("no box is waiting for a PIN right now");
        };
        let box_public = crypto::pin_mask(&pin, &p.box_auth_key);
        let host_secret: [u8; 32] = rand::random();
        let key = crypto::key_exchange(&host_secret, &box_public);
        let resp = PairResponse {
            result: pair_result::OK,
            account: None,
            key: Some(crypto::pin_mask(&pin, &crypto::x25519_public(&host_secret)).to_vec()),
            token: crypto::symmetric_encrypt(&key, &p.device_id.to_le_bytes()),
        };
        let pkt = Packet::encode(&self.ctx.info().header(kind::PAIR_RESPONSE), &resp);
        p.response = Some(pkt.clone());
        let (from, device_id, name, request_id) = (p.from, p.device_id, p.device_name.clone(), p.request_id);
        info!(device = %name, ?request_id, "PIN entered, sending key exchange");
        // Saved now; removed again if the box reports the PIN was wrong.
        self.ctx.store.lock().unwrap().set_device(PairedDevice {
            device_id,
            name,
            key: to_hex(&key),
            paired_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        });
        self.send_raw(from, &pkt).await;
    }

    fn on_authorization_confirmed(&mut self, from: SocketAddr, device_id: u64, result: i32) {
        // Anyone on the network can send this message, and a "failed" one forgets
        // the box: only the box we just answered may do that.
        let expected = self
            .pending
            .as_ref()
            .is_some_and(|p| p.device_id == device_id && p.from.ip() == from.ip() && p.response.is_some());
        if !expected {
            return debug!(%from, device_id, result, "pairing result from a device that is not pairing");
        }
        if result == pair_result::OK {
            info!(device_id, "pairing complete");
            self.pending = None;
            self.ctx.set_pairing(None, Some("Paired.".into()));
            self.ctx.refresh_paired();
        } else {
            warn!(device_id, result, "the box rejected the pairing (wrong PIN?). Type the PIN again.");
            self.ctx.store.lock().unwrap().remove_device(device_id);
            let name = self.pending.as_ref().map(|p| p.device_name.clone());
            self.ctx.set_pairing(name, Some("Wrong PIN, try again.".into()));
            self.ctx.refresh_paired();
            if let Some(p) = self.pending.as_mut() {
                p.response = None; // next PIN gets a fresh key pair
            }
        }
    }
}
