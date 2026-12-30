//! Installed applications, for "start this app when the box connects".
//! Windows: the Start menu shortcuts (.lnk). Linux: the .desktop entries.
//! An app's id is the path of its shortcut / desktop file.

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct App {
    pub id: String,
    pub name: String,
}

fn roots() -> Vec<PathBuf> {
    let mut r = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramData", "APPDATA"] {
            if let Ok(base) = std::env::var(var) {
                r.push(Path::new(&base).join(r"Microsoft\Windows\Start Menu\Programs"));
            }
        }
    } else {
        let data = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        r.extend(data.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join("applications")));
        if let Some(home) = dirs_home() {
            r.push(home.join(".local/share/applications"));
            r.push(home.join(".local/share/flatpak/exports/share/applications"));
        }
        r.push("/var/lib/flatpak/exports/share/applications".into());
        r.push("/var/lib/snapd/desktop/applications".into());
    }
    r
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// All launchable apps, sorted by name, without duplicates and uninstallers.
pub fn list() -> Vec<App> {
    let mut out = Vec::new();
    for root in roots() {
        walk(&root, 0, &mut out);
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
    out
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<App>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            if depth < 4 {
                walk(&path, depth + 1, out);
            }
            continue;
        }
        if let Some(app) = entry(&path) {
            out.push(app);
        }
    }
}

fn entry(path: &Path) -> Option<App> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let name = if cfg!(windows) {
        if ext != "lnk" && ext != "url" {
            return None;
        }
        path.file_stem()?.to_string_lossy().into_owned()
    } else {
        if ext != "desktop" {
            return None;
        }
        desktop_name(&std::fs::read_to_string(path).ok()?)?
    };
    let lower = name.to_lowercase();
    if ["uninstall", "eltávolítás", "readme", "help", "documentation"].iter().any(|w| lower.contains(w)) {
        return None;
    }
    Some(App { id: path.to_string_lossy().into_owned(), name })
}

/// `Name=` of a visible application entry of a .desktop file.
fn desktop_name(text: &str) -> Option<String> {
    let mut in_entry = false;
    let mut name = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        match line.split_once('=') {
            Some(("Name", v)) if name.is_none() => name = Some(v.trim().to_owned()),
            Some(("Type", v)) if v.trim() != "Application" => return None,
            Some(("NoDisplay" | "Hidden", v)) if v.trim() == "true" => return None,
            _ => {}
        }
    }
    name
}

/// Start an app from `list()`. Only ids that `list()` returns are accepted,
/// so the panel cannot be used to run an arbitrary program.
pub fn launch(id: &str) -> Result<(), String> {
    if !list().iter().any(|a| a.id == id) {
        return Err("unknown application".into());
    }
    tracing::info!(app = id, "starting application");
    #[cfg(windows)]
    let r = std::process::Command::new("explorer.exe").arg(id).spawn();
    #[cfg(not(windows))]
    let r = std::process::Command::new("gio").args(["launch", id]).spawn().or_else(|_| {
        let stem = Path::new(id).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        std::process::Command::new("gtk-launch").arg(stem).spawn()
    });
    r.map(drop).map_err(|e| format!("could not start it: {e}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_entries() {
        assert_eq!(super::desktop_name("[Desktop Entry]\nType=Application\nName=Steam\nName[hu]=Steam HU\n").as_deref(), Some("Steam"));
        assert_eq!(super::desktop_name("[Desktop Entry]\nName=X\nNoDisplay=true\n"), None);
        assert_eq!(super::desktop_name("[Desktop Entry]\nName=Link\nType=Link\n"), None);
        assert_eq!(super::desktop_name("[Desktop Action new]\nName=New window\n"), None);
    }
}
