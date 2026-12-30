//! Persistent host state: our host id and the key of every paired box.
//!
//! Stored as JSON in the user's config dir (`%APPDATA%\steamlink-host\state.json`
//! on Windows, `~/.config/steamlink-host/state.json` on Linux).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDevice {
    /// The box's device id (its discovery `client_id`).
    pub device_id: u64,
    pub name: String,
    /// 32-byte pairing key, hex.
    pub key: String,
    /// Unix time of pairing.
    pub paired_at: u64,
}

impl PairedDevice {
    pub fn key_bytes(&self) -> Option<Vec<u8>> {
        from_hex(&self.key)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Store {
    pub host_client_id: u64,
    #[serde(default)]
    pub devices: Vec<PairedDevice>,
    #[serde(skip)]
    path: PathBuf,
}

impl Store {
    pub fn default_path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("steamlink-host").join("state.json")
    }

    /// Load the store, or create a new one with a fresh random host id.
    pub fn load_or_create(path: PathBuf) -> std::io::Result<Self> {
        match std::fs::read(&path) {
            Ok(bytes) => {
                let mut s: Store = serde_json::from_slice(&bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                s.path = path;
                Ok(s)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let s = Store { host_client_id: rand::random::<u64>() | 1, devices: Vec::new(), path };
                s.save()?;
                Ok(s)
            }
            Err(e) => Err(e),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).expect("serializable"))?;
        std::fs::rename(&tmp, &self.path)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Become a new computer for the boxes: a fresh host id, no paired boxes.
    pub fn reset_identity(&mut self) -> std::io::Result<()> {
        self.host_client_id = rand::random::<u64>() | 1;
        self.devices.clear();
        self.save()
    }

    pub fn device(&self, device_id: u64) -> Option<&PairedDevice> {
        self.devices.iter().find(|d| d.device_id == device_id)
    }

    pub fn set_device(&mut self, dev: PairedDevice) {
        self.devices.retain(|d| d.device_id != dev.device_id);
        self.devices.push(dev);
        if let Err(e) = self.save() {
            warn!("saving pairing store failed: {e}");
        }
    }

    pub fn remove_device(&mut self, device_id: u64) {
        self.devices.retain(|d| d.device_id != device_id);
        if let Err(e) = self.save() {
            warn!("saving pairing store failed: {e}");
        }
    }
}

pub fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}
