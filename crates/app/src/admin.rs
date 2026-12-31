//! Running as administrator (Windows, opt-in on the panel).
//!
//! Windows drops simulated mouse and keyboard input while a window of a program
//! that runs as administrator is in front, unless the sender does too. So the
//! host can start itself again as administrator, and back as a normal program.

/// Hidden flag of the new process: wait until this process has ended.
pub const WAIT_FLAG: &str = "--wait-for";

/// The flags this host was started with, without the hidden one.
pub fn own_args() -> Vec<String> {
    strip_wait(std::env::args().skip(1))
}

fn strip_wait(args: impl Iterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args;
    while let Some(a) = args.next() {
        if a == WAIT_FLAG {
            args.next();
        } else {
            out.push(a);
        }
    }
    out
}

/// Quote one argument the way Windows programs split their command line.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) {
        return a.to_owned();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        out.push(c);
    }
    out.push_str(&"\\".repeat(slashes));
    out.push('"');
    out
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TOKEN_ALL_ACCESS, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        TokenPrimary,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessWithTokenW, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW, WaitForSingleObject,
    };
    use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetShellWindow, GetWindowThreadProcessId, SW_SHOWNORMAL};

    pub const SUPPORTED: bool = true;

    /// Closes the handle when dropped.
    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain([0]).collect()
    }

    fn token(pid: u32, access: u32) -> Option<Owned> {
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return None;
            }
            let p = Owned(p);
            let mut t = null_mut();
            (OpenProcessToken(p.0, access, &mut t) != 0).then(|| Owned(t))
        }
    }

    /// None = Windows does not let us look.
    fn elevated(pid: u32) -> Option<bool> {
        let t = token(pid, TOKEN_QUERY)?;
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut n = 0;
        let ok = unsafe { GetTokenInformation(t.0, TokenElevation, (&raw mut e).cast(), size_of::<TOKEN_ELEVATION>() as u32, &mut n) };
        (ok != 0).then_some(e.TokenIsElevated != 0)
    }

    pub fn is_admin() -> bool {
        static ADMIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ADMIN.get_or_init(|| elevated(unsafe { GetCurrentProcessId() }).unwrap_or(false))
    }

    /// The window in front takes no input from us.
    pub fn input_blocked() -> bool {
        if is_admin() {
            return false;
        }
        let mut pid = 0;
        unsafe {
            let w = GetForegroundWindow();
            if w.is_null() {
                return false;
            }
            GetWindowThreadProcessId(w, &mut pid);
        }
        pid != 0 && elevated(pid).unwrap_or(true)
    }

    pub fn wait_for(pid: u32) {
        unsafe {
            let p = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if p.is_null() {
                // Already gone, or it ran as administrator and we may not look.
                return std::thread::sleep(std::time::Duration::from_secs(2));
            }
            WaitForSingleObject(Owned(p).0, 15_000);
        }
    }

    /// Start this program again; it waits for this process to end.
    pub fn restart(admin: bool) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut args = super::own_args();
        args.extend([super::WAIT_FLAG.to_owned(), std::process::id().to_string()]);
        let args = args.iter().map(|a| super::quote(a)).collect::<Vec<_>>().join(" ");
        if admin {
            let dir = std::env::current_dir().map(wide).unwrap_or_else(|_| vec![0]);
            // Shows Windows' question (unless that is turned off on this PC).
            let r = unsafe { ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide(&exe).as_ptr(), wide(&args).as_ptr(), dir.as_ptr(), SW_SHOWNORMAL) };
            return if r as usize > 32 { Ok(()) } else { Err("Windows did not allow it".into()) };
        }
        start_as_user(&format!("{} {args}", super::quote(&exe.to_string_lossy())))
    }

    /// Start a program without our administrator rights: with the rights of
    /// the desktop (Explorer).
    pub fn start_as_user(command_line: &str) -> Result<(), String> {
        let fail = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(GetShellWindow(), &mut pid);
            let t = token(pid, windows_sys::Win32::Security::TOKEN_DUPLICATE | TOKEN_QUERY).ok_or_else(|| fail("no desktop to start it from"))?;
            let mut primary = null_mut();
            if DuplicateTokenEx(t.0, TOKEN_ALL_ACCESS, null(), SecurityImpersonation, TokenPrimary, &mut primary) == 0 {
                return Err(fail("could not copy the desktop's rights"));
            }
            let primary = Owned(primary);
            let mut env = null_mut();
            let has_env = CreateEnvironmentBlock(&mut env, primary.0, 0) != 0;
            let mut cmd = wide(command_line);
            let si = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..std::mem::zeroed() };
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let env_ptr = if has_env { env } else { null_mut() };
            let ok = CreateProcessWithTokenW(primary.0, 0, null(), cmd.as_mut_ptr(), CREATE_UNICODE_ENVIRONMENT, env_ptr.cast(), null(), &si, &mut pi);
            let r = if ok == 0 { Err(fail("could not start it")) } else { Ok(()) };
            if has_env {
                DestroyEnvironmentBlock(env);
            }
            if ok != 0 {
                drop((Owned(pi.hProcess), Owned(pi.hThread)));
            }
            r
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub const SUPPORTED: bool = false;
    pub fn is_admin() -> bool {
        false
    }
    pub fn input_blocked() -> bool {
        false
    }
    pub fn wait_for(_pid: u32) {}
    pub fn restart(_admin: bool) -> Result<(), String> {
        Err("only on Windows".into())
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote("--web-lan"), "--web-lan");
        assert_eq!(quote(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote(r#"a "b"#), r#""a \"b""#);
        assert_eq!(quote(""), "\"\"");
    }

    #[test]
    fn hidden_flag_is_not_passed_on() {
        let args = ["--web-lan", WAIT_FLAG, "12", "--fps", "30"].map(String::from);
        assert_eq!(strip_wait(args.into_iter()), ["--web-lan", "--fps", "30"]);
    }
}
