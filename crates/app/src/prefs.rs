//! Settings chosen on the control panel, kept across restarts
//! (`settings.json` next to the pairing state). Command line flags win over them.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Name in the box's computer list.
    pub name: Option<String>,
    pub encoder: Option<String>,
    pub display: Option<u32>,
    /// "box", "pc" or "both".
    pub audio: Option<String>,
    /// How the box is connected: "wifi" or "cable".
    pub link: Option<String>,
    /// Highest bitrate, kbit/s.
    pub bitrate: Option<u32>,
    /// Application started when a box begins to stream (an `apps::list` id).
    pub launch_app: Option<String>,
    /// Its name, for the panel.
    pub launch_app_name: Option<String>,
    /// Let paired phones reach the panel over the network (bind 0.0.0.0).
    pub web_lan: Option<bool>,
    /// Output height (0 = the source's own size).
    pub out_height: Option<u32>,
    /// Crop to 16:9 to fill the TV.
    pub fill: Option<bool>,
    /// Keep the pointer inside the streamed monitor/window (default off).
    pub confine: Option<bool>,
    /// Windows: run as administrator (to control such windows).
    pub admin: Option<bool>,
}

pub struct PrefsFile {
    pub prefs: Prefs,
    path: PathBuf,
}

impl PrefsFile {
    pub fn load(path: PathBuf) -> Self {
        let prefs = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| tracing::warn!("ignoring {}: {e}", path.display())).ok())
            .unwrap_or_default();
        Self { prefs, path }
    }

    /// Change the settings and write them out.
    pub fn update(&mut self, f: impl FnOnce(&mut Prefs)) {
        f(&mut self.prefs);
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&self.prefs)?)?;
            std::fs::rename(&tmp, &self.path)
        };
        if let Err(e) = write() {
            tracing::warn!("saving {} failed: {e}", self.path.display());
        }
    }
}
