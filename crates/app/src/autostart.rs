//! "Start with the computer": the user's Run key on Windows, an XDG autostart
//! entry on Linux. The host starts with the same flags it runs with now.

const NAME: &str = "steamlink-host";

/// The command line that starts this host again (this exe + its flags).
fn command_line() -> Result<(String, Vec<String>), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    Ok((exe.to_string_lossy().into_owned(), args))
}

#[cfg(windows)]
mod imp {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn reg(args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new("reg").args(args).creation_flags(CREATE_NO_WINDOW).output()
    }

    pub fn enabled() -> bool {
        reg(&["query", KEY, "/v", super::NAME]).is_ok_and(|o| o.status.success())
    }

    pub fn set(on: bool) -> Result<(), String> {
        let out = if on {
            let (exe, args) = super::command_line()?;
            let mut cmd = format!("\"{exe}\"");
            for a in args {
                if a.contains(' ') {
                    cmd.push_str(&format!(" \"{a}\""));
                } else {
                    cmd.push(' ');
                    cmd.push_str(&a);
                }
            }
            reg(&["add", KEY, "/v", super::NAME, "/t", "REG_SZ", "/d", &cmd, "/f"])
        } else {
            reg(&["delete", KEY, "/v", super::NAME, "/f"])
        }
        .map_err(|e| e.to_string())?;
        if out.status.success() || !on {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    fn path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("autostart").join(format!("{}.desktop", super::NAME))
    }

    pub fn enabled() -> bool {
        path().exists()
    }

    pub fn set(on: bool) -> Result<(), String> {
        let p = path();
        if !on {
            return match std::fs::remove_file(&p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            };
        }
        let (exe, args) = super::command_line()?;
        // Desktop entry Exec quoting: wrap every argument in double quotes.
        let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"));
        let exec = std::iter::once(exe.as_str()).chain(args.iter().map(String::as_str)).map(quote).collect::<Vec<_>>().join(" ");
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=steamlink-host\nComment=PC host for Steam Link devices\nExec={exec}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        );
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&p, entry).map_err(|e| e.to_string())
    }
}

pub use imp::{enabled, set};
