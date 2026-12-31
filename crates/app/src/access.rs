//! Who may use the control panel.
//!
//! * The PC itself (a loopback connection whose Host is localhost) always may:
//!   it is where phones are approved.
//! * A phone pairs once: it asks (`request`), the PC's panel shows its name and
//!   a 4-digit code that the phone shows too, and the user approves it on the
//!   PC. The phone then gets a random 256-bit token in an HttpOnly,
//!   SameSite=Lax cookie; only the token's SHA-256 is stored
//!   (`panel-access.json` next to `state.json`). Phones can be removed again.
//!
//! Each installation has its own cookie name (`slh_token_<id>`, the id is kept
//! in `panel-access.json`): two systems on one PC (dual boot: Windows and
//! Ubuntu) share an address and port, so with one name they overwrote each
//! other's cookie on the phone. The old shared name `slh_token` is still
//! accepted and moved to the new name.
//!
//! The token is handed out only to the poller that knows the request's secret
//! (returned to the phone with the request, never shown on the PC).

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use steamlink_net::crypto;
use steamlink_net::status::unix_now;
use steamlink_net::store::to_hex;
use tracing::{info, warn};

/// The cookie name before every installation had its own (still accepted).
pub const LEGACY_COOKIE: &str = "slh_token";
/// A request not answered within this time is dropped.
const REQUEST_TTL: Duration = Duration::from_secs(180);
const MAX_PENDING: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Phone {
    pub id: String,
    pub name: String,
    token_sha256: String,
    pub paired_at: u64,
    #[serde(default)]
    pub last_seen: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingView {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhoneView {
    pub id: String,
    pub name: String,
    pub paired_at: u64,
    pub last_seen: u64,
}

enum State {
    Waiting,
    /// Approved: the token, until the phone collects it.
    Approved(String),
    Denied,
}

struct Pending {
    id: String,
    secret: String,
    code: String,
    name: String,
    ip: IpAddr,
    created: Instant,
    state: State,
}

/// What a phone's poll gets back.
pub enum Poll {
    Waiting,
    Approved { token: String },
    Denied,
    Unknown,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// This installation's id in the cookie name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cookie_id: Option<String>,
    phones: Vec<Phone>,
}

pub struct Access {
    path: PathBuf,
    cookie_name: String,
    cookie_id: String,
    phones: Vec<Phone>,
    pending: Vec<Pending>,
}

fn hex_random(bytes: usize) -> String {
    to_hex(&crypto::random_32()[..bytes])
}

fn token_hash(token: &str) -> String {
    to_hex(&crypto::sha256(token.as_bytes()))
}

/// Constant-time string comparison (for token hashes).
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Access {
    pub fn load(path: PathBuf) -> Self {
        let file: File = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| warn!("ignoring {}: {e}", path.display())).ok())
            .unwrap_or_default();
        let fresh = file.cookie_id.as_deref().is_none_or(|id| id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()));
        let cookie_id = if fresh { hex_random(4) } else { file.cookie_id.unwrap_or_default() };
        let a = Self { path, cookie_name: format!("slh_token_{cookie_id}"), cookie_id, phones: file.phones, pending: Vec::new() };
        if fresh {
            a.save();
        }
        a
    }

    /// The name of this installation's panel cookie.
    pub fn cookie_name(&self) -> &str {
        &self.cookie_name
    }

    fn save(&self) {
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&File { cookie_id: Some(self.cookie_id.clone()), phones: self.phones.clone() })?)?;
            std::fs::rename(&tmp, &self.path)
        };
        if let Err(e) = write() {
            warn!("saving {} failed: {e}", self.path.display());
        }
    }

    /// The paired phone with this token, if any.
    pub fn check(&mut self, token: &str) -> Option<&Phone> {
        if token.len() != 64 {
            return None;
        }
        let h = token_hash(token);
        let phone = self.phones.iter_mut().find(|p| same(&p.token_sha256, &h))?;
        phone.last_seen = unix_now();
        Some(phone)
    }

    fn expire(&mut self) {
        self.pending.retain(|p| p.created.elapsed() < REQUEST_TTL);
    }

    /// A phone asks to be let in. Returns (request id, secret, code).
    pub fn request(&mut self, name: &str, ip: IpAddr) -> Result<(String, String, String), String> {
        self.expire();
        // One waiting request per address: a new one replaces it.
        self.pending.retain(|p| !(p.ip == ip && matches!(p.state, State::Waiting)));
        if self.pending.len() >= MAX_PENDING {
            return Err("too many pairing requests at once, try again in a few minutes".into());
        }
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
        let name = if name.is_empty() { "Phone".to_owned() } else { name };
        let code = format!("{:04}", u16::from_le_bytes([crypto::random_32()[0], crypto::random_32()[1]]) % 10_000);
        let (id, secret) = (hex_random(8), hex_random(32));
        info!(%name, %ip, "a phone asks to use the control panel");
        self.pending.push(Pending {
            id: id.clone(),
            secret: secret.clone(),
            code: code.clone(),
            name,
            ip,
            created: Instant::now(),
            state: State::Waiting,
        });
        Ok((id, secret, code))
    }

    pub fn poll(&mut self, id: &str, secret: &str) -> Poll {
        self.expire();
        let Some(i) = self.pending.iter().position(|p| p.id == id && same(&p.secret, secret)) else { return Poll::Unknown };
        match &self.pending[i].state {
            State::Waiting => Poll::Waiting,
            State::Denied => {
                self.pending.remove(i);
                Poll::Denied
            }
            State::Approved(token) => {
                let token = token.clone();
                self.pending.remove(i);
                Poll::Approved { token }
            }
        }
    }

    /// Approve or deny on the PC.
    pub fn answer(&mut self, id: &str, approve: bool) -> Result<(), String> {
        self.expire();
        let p = self.pending.iter_mut().find(|p| p.id == id && matches!(p.state, State::Waiting)).ok_or("no such request")?;
        if !approve {
            info!(name = %p.name, "phone denied");
            p.state = State::Denied;
            return Ok(());
        }
        let token = hex_random(32);
        info!(name = %p.name, ip = %p.ip, "phone approved for the control panel");
        self.phones.push(Phone {
            id: hex_random(8),
            name: p.name.clone(),
            token_sha256: token_hash(&token),
            paired_at: unix_now(),
            last_seen: unix_now(),
        });
        p.state = State::Approved(token);
        self.save();
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.phones.len();
        self.phones.retain(|p| p.id != id);
        let removed = self.phones.len() != before;
        if removed {
            info!(id, "phone removed from the control panel");
            self.save();
        }
        removed
    }

    pub fn pending(&mut self) -> Vec<PendingView> {
        self.expire();
        self.pending
            .iter()
            .filter(|p| matches!(p.state, State::Waiting))
            .map(|p| PendingView { id: p.id.clone(), name: p.name.clone(), ip: p.ip.to_string(), code: p.code.clone() })
            .collect()
    }

    pub fn phones(&self) -> Vec<PhoneView> {
        self.phones
            .iter()
            .map(|p| PhoneView { id: p.id.clone(), name: p.name.clone(), paired_at: p.paired_at, last_seen: p.last_seen })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_approve_and_check() {
        let dir = std::env::temp_dir().join(format!("slh-access-test-{}", hex_random(4)));
        let mut a = Access::load(dir.join("panel-access.json"));
        let ip: IpAddr = [192, 168, 1, 50].into();
        let (id, secret, code) = a.request("Pixel", ip).unwrap();
        assert_eq!(code.len(), 4);
        assert!(matches!(a.poll(&id, "wrong"), Poll::Unknown));
        assert!(matches!(a.poll(&id, &secret), Poll::Waiting));
        assert_eq!(a.pending().len(), 1);
        a.answer(&id, true).unwrap();
        let Poll::Approved { token } = a.poll(&id, &secret) else { panic!("not approved") };
        // Collected once only.
        assert!(matches!(a.poll(&id, &secret), Poll::Unknown));
        assert_eq!(a.check(&token).map(|p| p.name.clone()).as_deref(), Some("Pixel"));
        assert!(a.check(&"0".repeat(64)).is_none());
        // Survives a reload (only the hash is stored).
        let stored = std::fs::read_to_string(dir.join("panel-access.json")).unwrap();
        assert!(!stored.contains(&token));
        let mut b = Access::load(dir.join("panel-access.json"));
        assert!(b.check(&token).is_some());
        // The cookie name stays the same across starts.
        assert_eq!(a.cookie_name(), b.cookie_name());
        assert!(a.cookie_name().starts_with("slh_token_") && a.cookie_name().len() == 18);
        let other = Access::load(dir.join("other").join("panel-access.json"));
        assert_ne!(a.cookie_name(), other.cookie_name());
        let pid = b.phones()[0].id.clone();
        assert!(b.remove(&pid));
        assert!(b.check(&token).is_none());
    }

    #[test]
    fn denied_and_replaced_requests() {
        let mut a = Access::load(std::env::temp_dir().join(format!("slh-access-test-{}", hex_random(4))).join("x.json"));
        let ip: IpAddr = [10, 0, 0, 2].into();
        let (id1, _, _) = a.request("A", ip).unwrap();
        let (id2, s2, _) = a.request("A again", ip).unwrap();
        assert!(a.answer(&id1, true).is_err(), "the first request was replaced");
        a.answer(&id2, false).unwrap();
        assert!(matches!(a.poll(&id2, &s2), Poll::Denied));
    }
}
