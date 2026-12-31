//! The control panel: a small HTTP server with a phone-friendly page, a JSON
//! API and a WebSocket for the phone remote (touchpad + keyboard).
//!
//! * `GET  /`, `/remote`, `/manifest.json`   pages
//! * `GET  /api/status`, `/api/displays`
//! * `POST /api/audio?out=box|pc|both`, `/api/pin?pin=1234`, `/api/display?index=N`,
//!   `/api/link?kind=wifi|cable`, `/api/bitrate?kbps=N`, `/api/disconnect`, `/api/power?action=lock|sleep|shutdown`
//! * `GET  /api/encoders`, `/api/apps`, `/api/settings`
//! * `POST /api/encoder?name=nvenc`, `/api/name?name=..`, `/api/app?id=..` (empty = none),
//!   `/api/app/launch?id=..`
//! * `POST /api/pair/request?name=..`, `GET /api/pair/status?id=..&secret=..` (phones),
//!   `POST /api/pair/answer?id=..&approve=1|0`, `/api/phones/remove?id=..`, `/api/weblan?on=1|0` (PC only)
//! * `GET  /ws`   remote control
//!
//! Access (see `access.rs`): the PC itself always; phones after pairing (cookie). (only while the remote page is open)

use std::net::{IpAddr, SocketAddr};

use base64::Engine;
use sha1::{Digest, Sha1};
use steamlink_net::status::SharedStatus;
use steamlink_net::stream::{AudioOut, BoxLink, Command};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{info, warn};

use std::sync::{Arc, Mutex};

use steamlink_net::remote::HostContext;

use crate::access::{self, Access, Poll};
use crate::prefs::PrefsFile;
use crate::{Inject, apps, sources};
use steamlink_net::stream::CaptureSettings;

#[derive(Clone)]
pub struct Panel {
    pub status: SharedStatus,
    pub pins: mpsc::UnboundedSender<String>,
    pub commands: mpsc::UnboundedSender<Command>,
    pub inject: mpsc::UnboundedSender<Inject>,
    pub prefs: Arc<Mutex<PrefsFile>>,
    pub host: Arc<HostContext>,
    /// Paired phones and pairing requests.
    pub access: Arc<Mutex<Access>>,
    pub port: u16,
    /// The panel is reachable from the network (bound to 0.0.0.0). This and
    /// `tls` are kept by `serve`; a connection sees them as it was accepted.
    pub lan: bool,
    pub lan_switch: mpsc::UnboundedSender<LanSwitch>,
    /// Ends the program.
    pub quit: Arc<tokio::sync::Notify>,
    /// HTTPS with our own CA (see tls.rs); None = plain HTTP only.
    pub tls: Option<Arc<crate::tls::Tls>>,
}

/// Open the panel to the network (or close it), and where the outcome goes.
pub type LanSwitch = (bool, tokio::sync::oneshot::Sender<Result<(), String>>);

/// A panel connection: plain TCP or TLS over it.
trait Conn: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Conn for T {}

/// A connection must finish the TLS handshake, and then send its request, within this time.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn in_time<T>(f: impl Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
    tokio::time::timeout(REQUEST_TIMEOUT, f).await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// The Host header names this PC by a loopback name (not a DNS-rebinding
/// name that happens to resolve to 127.0.0.1).
fn is_local_host(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map_or(host, |(h, _)| h)
    };
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback() || is_own_ip(ip))
}

/// The address belongs to one of this PC's own network interfaces. A TCP
/// connection from such an address comes from the PC itself (opened via its
/// LAN address instead of localhost).
fn is_own_ip(ip: IpAddr) -> bool {
    if_addrs::get_if_addrs().unwrap_or_default().iter().any(|i| i.ip() == ip)
}

fn cookie<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?.split(';').find_map(|kv| kv.trim().split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v.trim()))
}

fn forbidden() -> (&'static str, &'static str, String) {
    ("403 Forbidden", "application/json", r#"{"error":"only on the PC itself"}"#.into())
}

fn unauthorized() -> (&'static str, &'static str, String) {
    ("401 Unauthorized", "application/json", r#"{"error":"pair this device first","pair":true}"#.into())
}

impl Panel {
    /// Tell the tray (through the status) whether a phone waits for approval.
    fn sync_phone_request(&self) {
        let waiting = self.access.lock().unwrap().pending().first().map(|p| p.name.clone());
        self.status.lock().unwrap().phone_request = waiting;
    }
}

impl Panel {
    fn save(&self, f: impl FnOnce(&mut crate::prefs::Prefs)) {
        self.prefs.lock().unwrap().update(f);
    }
}

/// Decode a `application/x-www-form-urlencoded` value (`+` and `%XX`).
fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'+', _) => out.push(b' '),
            (b'%', Some(v)) => {
                out.push(v);
                i += 2;
            }
            (c, _) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Listen on every address or on localhost only. The port may need a moment
/// to become free after the previous listener.
async fn listen(lan: bool, port: u16) -> std::io::Result<TcpListener> {
    let ip: IpAddr = if lan { [0, 0, 0, 0].into() } else { [127, 0, 0, 1].into() };
    let mut tries = 0;
    loop {
        match TcpListener::bind((ip, port)).await {
            Err(_) if tries < 20 => tries += 1,
            r => return r,
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Run the panel. `switch` opens it to the network or closes it while running;
/// `make_tls` makes the certificate for the addresses of that moment.
pub async fn serve(
    lan: bool,
    mut switch: mpsc::UnboundedReceiver<LanSwitch>,
    make_tls: impl Fn() -> Option<Arc<crate::tls::Tls>>,
    mut panel: Panel,
) {
    let port = panel.port;
    let mut listener = match listen(lan, port).await {
        Ok(l) => l,
        Err(e) => return warn!("control panel port {port} unavailable: {e}"),
    };
    let set = |panel: &mut Panel, lan: bool| {
        panel.lan = lan;
        panel.tls = if lan { make_tls() } else { None };
        info!("control panel: http://localhost:{port}");
        if lan {
            let scheme = if panel.tls.is_some() { "https" } else { "http" };
            for ip in lan_ips() {
                info!("control panel: {scheme}://{ip}:{port}");
            }
        }
    };
    set(&mut panel, lan);
    // Tells open connections of other devices when the network is closed.
    let (open, _) = tokio::sync::watch::channel(lan);
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a,
            Some((lan, reply)) = switch.recv() => {
                let mut result = Ok(());
                if lan != panel.lan {
                    // Both cannot listen on the port at the same time.
                    drop(listener);
                    let (now, l) = match listen(lan, port).await {
                        Ok(l) => (lan, Ok(l)),
                        Err(e) => {
                            result = Err(format!("port {port} is not available: {e}"));
                            (panel.lan, listen(panel.lan, port).await)
                        }
                    };
                    listener = match l {
                        Ok(l) => l,
                        Err(e) => return warn!("control panel port {port} unavailable: {e}"),
                    };
                    if result.is_ok() {
                        set(&mut panel, now);
                        open.send_replace(now);
                    }
                }
                let _ = reply.send(result);
                continue;
            }
        };
        let (sock, peer) = match accepted {
            Ok(c) => c,
            Err(e) => {
                // E.g. out of file descriptors: do not spin.
                tracing::debug!("panel accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = sock.set_nodelay(true);
        let panel = panel.clone();
        let mut open = open.subscribe();
        tokio::spawn(async move {
            let closed = async {
                if peer.ip().is_loopback() || is_own_ip(peer.ip()) {
                    std::future::pending::<()>().await;
                }
                let _ = open.wait_for(|open| !open).await;
            };
            let work = async {
            // HTTP and HTTPS on one port: a TLS ClientHello starts with 0x16.
            let mut first = [0u8; 1];
            let is_tls = matches!(in_time(sock.peek(&mut first)).await, Ok(1)) && first[0] == 0x16;
            let r = match (&panel.tls, is_tls) {
                (Some(tls), true) => match in_time(tls.acceptor.accept(sock)).await {
                    Ok(s) => handle(s, peer, true, &panel).await,
                    Err(e) => Err(e),
                },
                _ => handle(sock, peer, false, &panel).await,
            };
            if let Err(e) = r {
                tracing::debug!(%peer, "panel request failed: {e}");
            }
            };
            tokio::select! {
                _ = work => {}
                _ = closed => info!(%peer, "panel connection closed: the network is switched off"),
            }
        });
    }
}

fn lan_ips() -> Vec<IpAddr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.ip())
        .filter(|ip| ip.is_ipv4() && !ip.is_loopback())
        .collect()
}

fn ok() -> (&'static str, &'static str, String) {
    ("200 OK", "application/json", r#"{"ok":true}"#.into())
}

fn bad(msg: &str) -> (&'static str, &'static str, String) {
    ("400 Bad Request", "application/json", serde_json::json!({ "error": msg }).to_string())
}

async fn handle(mut sock: impl Conn, peer: SocketAddr, https: bool, panel: &Panel) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = match tokio::time::timeout_at(deadline, sock.read(&mut chunk)).await {
            Ok(r) => r?,
            Err(_) => return Ok(()),
        };
        if n == 0 || buf.len() > 16 * 1024 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or("").split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let param = |name: &str| {
        query.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| url_decode(v)))
    };

    // Who is asking: the PC itself, a paired phone, or someone else.
    let host = header("host").unwrap_or("");
    let local = (peer.ip().is_loopback() || is_own_ip(peer.ip())) && is_local_host(host);
    // Pages of other sites must not drive the panel (CSRF, also for /ws).
    if let Some(origin) = header("origin") {
        let o = origin.trim_start_matches("http://").trim_start_matches("https://");
        if !o.eq_ignore_ascii_case(host) {
            warn!(%peer, origin, "panel request from another site refused");
            let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            sock.write_all(resp.as_bytes()).await?;
            return sock.shutdown().await;
        }
    }
    let cookie_name = panel.access.lock().unwrap().cookie_name().to_owned();
    // This installation's cookie, else the old shared name (a phone paired
    // before every installation had its own cookie name).
    let (phone, phone_token) = if local {
        (None, None)
    } else {
        let mut a = panel.access.lock().unwrap();
        [cookie_name.as_str(), access::LEGACY_COOKIE]
            .into_iter()
            .filter_map(|n| cookie(header("cookie"), n))
            .find_map(|t| a.check(t).map(|p| (Some(p.name.clone()), Some(t))))
            .unwrap_or((None, None))
    };
    let authed = local || phone.is_some();
    // (Only on HTTPS: over HTTP the phone sends just the old non-Secure cookie.)
    if https && !local && phone.is_none() && path != "/api/status" {
        // A phone sent a panel cookie that matches no paired phone (removed on
        // the PC, or a token of another installation). Never logs the token.
        let own = cookie(header("cookie"), &cookie_name).is_some();
        let old = cookie(header("cookie"), access::LEGACY_COOKIE).is_some();
        if own || old {
            info!(%peer, path, own_cookie = own, old_cookie = old, "panel cookie of an unknown phone: it has to pair again");
        }
    }

    // The CA certificate (to install on a phone), on HTTP and HTTPS.
    if method == "GET" && path == "/ca.crt" {
        let head = match &panel.tls {
            Some(t) => format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-x509-ca-cert\r\nContent-Disposition: attachment; filename=\"steamlink-host-ca.crt\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                t.ca_der.len()
            ),
            None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        };
        sock.write_all(head.as_bytes()).await?;
        if let Some(t) = &panel.tls {
            sock.write_all(&t.ca_der).await?;
        }
        return sock.shutdown().await;
    }
    // With HTTPS on, other devices get nothing but the setup page over plain
    // HTTP: no API, no cookie on an unencrypted connection.
    if let Some(t) = panel.tls.as_ref().filter(|_| !https && !local) {
        let (code, body) = match path {
            "/" | "/pair" | "/remote" => ("200 OK", SETUP_PAGE.replace("{FINGERPRINT}", &t.fingerprint)),
            _ => ("403 Forbidden", "use https".to_owned()),
        };
        let ctype = if code == "200 OK" { "text/html; charset=utf-8" } else { "text/plain" };
        let resp = format!("HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}", body.len());
        sock.write_all(resp.as_bytes()).await?;
        return sock.shutdown().await;
    }

    if path == "/ws" {
        let Some(key) = header("sec-websocket-key") else { return Ok(()) };
        if !authed {
            let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            sock.write_all(resp.as_bytes()).await?;
            return sock.shutdown().await;
        }
        return remote_socket(sock, peer, key.to_owned(), panel).await;
    }

    let mut extra_headers = String::new();
    // Pairing endpoints, open to everyone on the network.
    let early: Option<(&str, &str, String)> = match (method, path) {
        ("GET", "/pair") => Some(("200 OK", "text/html; charset=utf-8", PAIR_PAGE.to_owned())),
        ("POST", "/api/pair/request") if !local => {
            let name = param("name").unwrap_or_default();
            let r = panel.access.lock().unwrap().request(&name, peer.ip());
            panel.sync_phone_request();
            Some(match r {
                Ok((id, secret, code)) => {
                    ("200 OK", "application/json", serde_json::json!({ "id": id, "secret": secret, "code": code }).to_string())
                }
                Err(e) => ("429 Too Many Requests", "application/json", serde_json::json!({ "error": e }).to_string()),
            })
        }
        ("GET", "/api/pair/status") => {
            let r = panel.access.lock().unwrap().poll(&param("id").unwrap_or_default(), &param("secret").unwrap_or_default());
            panel.sync_phone_request();
            let state = match r {
                Poll::Waiting => "waiting",
                Poll::Denied => "denied",
                Poll::Unknown => "unknown",
                Poll::Approved { token } => {
                    extra_headers = token_cookie(&cookie_name, &token, https);
                    "approved"
                }
            };
            Some(("200 OK", "application/json", serde_json::json!({ "state": state }).to_string()))
        }
        _ if !authed => Some(match (method, path) {
            ("GET", "/" | "/remote") => ("200 OK", "text/html; charset=utf-8", PAIR_PAGE.to_owned()),
            ("GET", "/manifest.json") => ("200 OK", "application/manifest+json", MANIFEST.to_owned()),
            _ => unauthorized(),
        }),
        // Only the PC approves phones and changes how the panel is reached.
        ("POST", "/api/pair/answer" | "/api/phones/remove" | "/api/weblan" | "/api/autostart" | "/api/admin") if !local => Some(forbidden()),
        _ => None,
    };

    // Preview pictures (binary).
    if early.is_none() && method == "GET" && path == "/api/thumb" {
        let kind = param("kind").unwrap_or_default();
        let id = param("id").and_then(|i| i.parse::<u64>().ok()).unwrap_or(u64::MAX);
        let img = tokio::task::spawn_blocking(move || match kind.as_str() {
            "window" => sources::window_thumb(id),
            _ => steamlink_encode::displays::list()
                .into_iter()
                .find(|d| d.index as u64 == id)
                .and_then(|d| sources::monitor_thumb(d.x, d.y, d.width, d.height)),
        })
        .await
        .ok()
        .flatten();
        let head = match &img {
            Some(b) => format!("HTTP/1.1 200 OK\r\nContent-Type: image/bmp\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", b.len()),
            None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        };
        sock.write_all(head.as_bytes()).await?;
        if let Some(b) = img {
            sock.write_all(&b).await?;
        }
        return sock.shutdown().await;
    }

    // A paired phone opening a page gets its cookie again: another year, and
    // phones paired with the old SameSite=Strict cookie move to Lax, and the
    // old shared cookie name moves to this installation's name.
    if early.is_none() && method == "GET" && matches!(path, "/" | "/remote") {
        if let Some(t) = phone_token {
            extra_headers = token_cookie(&cookie_name, t, https);
        }
    }

    // The phone's Screen view: what is streamed, as a JPEG (binary).
    if early.is_none() && method == "GET" && path == "/api/screen" {
        let max = param("max").and_then(|m| m.parse::<u32>().ok()).unwrap_or(1280).clamp(320, 1920);
        let (window, display) = {
            let s = panel.status.lock().unwrap();
            (s.window, s.display)
        };
        let img = tokio::task::spawn_blocking(move || {
            sources::screen_rect(window, display).and_then(|(x, y, w, h)| sources::screen_jpeg(x, y, w, h, max))
        })
        .await
        .ok()
        .flatten();
        let head = match &img {
            Some(b) => format!("HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", b.len()),
            None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        };
        sock.write_all(head.as_bytes()).await?;
        if let Some(b) = img {
            sock.write_all(&b).await?;
        }
        return sock.shutdown().await;
    }

    let (code, ctype, body): (&str, &str, String) = if let Some(r) = early { r } else { match (method, path) {
        ("GET", "/") => ("200 OK", "text/html; charset=utf-8", PAGE.to_owned()),
        ("GET", "/remote") => ("200 OK", "text/html; charset=utf-8", REMOTE.to_owned()),
        ("GET", "/manifest.json") => ("200 OK", "application/manifest+json", MANIFEST.to_owned()),
        ("GET", "/api/status") => {
            panel.sync_phone_request();
            let s = panel.status.lock().unwrap().clone();
            let mut v = serde_json::to_value(&s).unwrap_or_default();
            let (pending, phones) = {
                let mut a = panel.access.lock().unwrap();
                (if local { a.pending() } else { Vec::new() }, a.phones())
            };
            let scheme = if panel.tls.is_some() { "https" } else { "http" };
            let urls: Vec<String> =
                if panel.lan { lan_ips().iter().map(|ip| format!("{scheme}://{ip}:{}", panel.port)).collect() } else { Vec::new() };
            if let Some(o) = v.as_object_mut() {
                o.insert("local".into(), local.into());
                o.insert("me".into(), phone.clone().into());
                o.insert("phone_requests".into(), serde_json::to_value(pending).unwrap_or_default());
                o.insert("phones".into(), serde_json::to_value(phones).unwrap_or_default());
                o.insert("lan".into(), panel.lan.into());
                o.insert("admin".into(), crate::admin::is_admin().into());
                o.insert("admin_supported".into(), crate::admin::SUPPORTED.into());
                o.insert("input_blocked".into(), crate::admin::input_blocked().into());
                o.insert("lan_urls".into(), urls.into());
                o.insert("tls_fingerprint".into(), panel.tls.as_ref().map(|t| t.fingerprint.clone()).into());
            }
            ("200 OK", "application/json", v.to_string())
        }
        ("POST", "/api/pair/answer") => {
            let r = panel.access.lock().unwrap().answer(&param("id").unwrap_or_default(), param("approve").as_deref() == Some("1"));
            panel.sync_phone_request();
            match r {
                Ok(()) => ok(),
                Err(e) => bad(&e),
            }
        }
        ("POST", "/api/phones/remove") => {
            if panel.access.lock().unwrap().remove(&param("id").unwrap_or_default()) { ok() } else { bad("no such phone") }
        }
        ("POST", "/api/weblan") => {
            let on = param("on").as_deref() == Some("1");
            let (reply, answer) = tokio::sync::oneshot::channel();
            let _ = panel.lan_switch.send((on, reply));
            match answer.await {
                Ok(Ok(())) => {
                    panel.save(|p| p.web_lan = Some(on));
                    ok()
                }
                Ok(Err(e)) => bad(&e),
                Err(_) => bad("the panel is stopping"),
            }
        }
        ("GET", "/api/displays") => {
            ("200 OK", "application/json", serde_json::to_string(&steamlink_encode::displays::list()).unwrap_or_default())
        }
        ("POST", "/api/audio") => match param("out").unwrap_or_default().parse::<AudioOut>() {
            Ok(out) => {
                let _ = panel.commands.send(Command::SetAudio(out));
                panel.status.lock().unwrap().audio = audio_name(out).into();
                panel.save(|p| p.audio = Some(audio_name(out).into()));
                ok()
            }
            Err(e) => bad(&e),
        },
        ("POST", "/api/pin") => {
            let pin = param("pin").unwrap_or_default();
            if pin.len() == 4 && pin.bytes().all(|b| b.is_ascii_digit()) {
                let _ = panel.pins.send(pin);
                ok()
            } else {
                bad("a PIN is 4 digits")
            }
        }
        ("POST", "/api/display") => match param("index").and_then(|i| i.parse::<u32>().ok()) {
            Some(i) if steamlink_encode::displays::list().iter().any(|d| d.index == i) => {
                let _ = panel.commands.send(Command::SetDisplay(i));
                {
                    let mut st = panel.status.lock().unwrap();
                    st.display = i;
                    (st.window, st.window_title) = (None, None);
                }
                panel.save(|p| p.display = Some(i));
                ok()
            }
            _ => bad("no such display"),
        },
        ("POST", "/api/link") => match param("kind").unwrap_or_default().parse::<BoxLink>() {
            Ok(l) => {
                let k = l.default_kbps();
                let _ = panel.commands.send(Command::SetLink(l, k));
                {
                    let mut st = panel.status.lock().unwrap();
                    (st.link, st.bitrate_max_kbps) = (l.name().into(), k);
                }
                panel.save(|p| (p.link, p.bitrate) = (Some(l.name().into()), None));
                ok()
            }
            Err(e) => bad(&e),
        },
        ("POST", "/api/bitrate") => match param("kbps").and_then(|k| k.parse::<u32>().ok()) {
            Some(k) if (1000..=link_max(panel)).contains(&k) => {
                let _ = panel.commands.send(Command::SetBitrate(k));
                panel.status.lock().unwrap().bitrate_max_kbps = k;
                panel.save(|p| p.bitrate = Some(k));
                ok()
            }
            _ => bad(&format!("bitrate must be 1000..{} kbit/s on this connection", link_max(panel))),
        },
        ("GET", "/api/sources") => {
            let wayland = sources::wayland();
            let windows = if wayland { Vec::new() } else { tokio::task::spawn_blocking(sources::windows).await.unwrap_or_default() };
            let body = serde_json::json!({
                "monitors": steamlink_encode::displays::list(),
                "windows": windows,
                "wayland": wayland,
                "thumbs": cfg!(windows),
                "confine_supported": crate::confine::SUPPORTED,
            });
            ("200 OK", "application/json", body.to_string())
        }
        ("POST", "/api/source") => {
            let id = param("id").and_then(|i| i.parse::<u64>().ok());
            match (param("kind").as_deref(), id) {
                (Some("window"), Some(id)) => {
                    // Wayland: id 0 = pick the window in the portal's dialog on the PC.
                    let title = if sources::wayland() && id == 0 {
                        Some("Window picked on the PC".to_owned())
                    } else {
                        sources::windows().into_iter().find(|w| w.id == id).map(|w| if w.app.is_empty() { w.title } else { format!("{} – {}", w.title, w.app) })
                    };
                    match title {
                        Some(title) => {
                            let c = {
                                let mut st = panel.status.lock().unwrap();
                                st.window = Some(id);
                                st.window_title = Some(title);
                                CaptureSettings { window: Some(id), height: st.out_height, fill: st.fill }
                            };
                            if id != 0 {
                                sources::focus(id);
                            }
                            let _ = panel.commands.send(Command::SetCapture(c));
                            ok()
                        }
                        None => bad("that window is gone"),
                    }
                }
                _ => bad("kind must be window (monitors: /api/display)"),
            }
        }
        ("POST", "/api/picture") => {
            let height = param("height").and_then(|h| h.parse::<u32>().ok()).unwrap_or(0);
            let fill = param("fill").as_deref() == Some("1");
            if height != 0 && !(360..=2160).contains(&height) {
                bad("height must be 0 (own size) or 360..2160")
            } else {
                let c = {
                    let mut st = panel.status.lock().unwrap();
                    (st.out_height, st.fill) = (height, fill);
                    CaptureSettings { window: st.window, height, fill }
                };
                let _ = panel.commands.send(Command::SetCapture(c));
                panel.save(|p| (p.out_height, p.fill) = (Some(height), Some(fill)));
                ok()
            }
        }
        ("POST", "/api/confine") => {
            let on = param("on").as_deref() == Some("1");
            if on && !crate::confine::SUPPORTED {
                bad("keeping the pointer inside works on Windows only")
            } else {
                panel.status.lock().unwrap().confine = on;
                panel.save(|p| p.confine = Some(on));
                ok()
            }
        }
        ("GET", "/api/encoders") => {
            let list: Vec<_> = steamlink_encode::Encoder::support()
                .iter()
                .map(|(e, why)| serde_json::json!({ "name": e.name(), "ok": why.is_none(), "reason": why }))
                .collect();
            ("200 OK", "application/json", serde_json::to_string(&list).unwrap_or_default())
        }
        ("POST", "/api/encoder") => match param("name").unwrap_or_default().parse::<steamlink_encode::Encoder>() {
            Ok(e) if let Some(why) = e.unsupported_reason() => bad(&format!("{} cannot work on this PC: {why}", e.name())),
            Ok(e) if steamlink_encode::Encoder::AVAILABLE.contains(&e) => {
                let (reply, answer) = steamlink_net::stream::Reply::new();
                let _ = panel.commands.send(Command::SetEncoder(e.name().into(), reply));
                match tokio::time::timeout(std::time::Duration::from_secs(10), answer).await {
                    Ok(Ok(Err(msg))) => bad(&format!("could not switch the encoder, kept the previous one ({msg})")),
                    _ => {
                        panel.status.lock().unwrap().encoder = e.name().into();
                        panel.save(|p| p.encoder = Some(e.name().into()));
                        ok()
                    }
                }
            }
            Ok(_) => bad("that encoder does not exist on this system"),
            Err(e) => bad(&e),
        },
        ("POST", "/api/name") => {
            let name = param("name").unwrap_or_default().trim().to_owned();
            if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
                bad("the name must be 1 to 40 characters")
            } else {
                // The first name (set-up screen) keeps the identity; a later
                // change makes the host a new computer that must be paired again.
                let first = panel.status.lock().unwrap().setup_needed;
                let r = if first {
                    panel.host.info().hostname = name.clone();
                    panel.status.lock().unwrap().hostname = name.clone();
                    Ok(())
                } else {
                    panel.host.rename(name.clone())
                };
                match r {
                    Ok(()) => {
                        info!(%name, first, "host name set");
                        panel.status.lock().unwrap().setup_needed = false;
                        panel.save(|p| p.name = Some(name));
                        ok()
                    }
                    Err(e) => bad(&format!("renaming failed: {e}")),
                }
            }
        }
        ("GET", "/api/settings") => {
            let p = panel.prefs.lock().unwrap().prefs.clone();
            ("200 OK", "application/json", serde_json::to_string(&p).unwrap_or_default())
        }
        ("GET", "/api/apps") => ("200 OK", "application/json", serde_json::to_string(&apps::list()).unwrap_or_default()),
        ("POST", "/api/app") => {
            let id = param("id").unwrap_or_default();
            if id.is_empty() {
                panel.save(|p| (p.launch_app, p.launch_app_name) = (None, None));
                ok()
            } else {
                match apps::list().into_iter().find(|a| a.id == id) {
                    Some(a) => {
                        panel.save(|p| (p.launch_app, p.launch_app_name) = (Some(a.id), Some(a.name)));
                        ok()
                    }
                    None => bad("unknown application"),
                }
            }
        }
        ("POST", "/api/app/launch") => match apps::launch(&param("id").unwrap_or_default()) {
            Ok(()) => ok(),
            Err(e) => bad(&e),
        },
        ("GET", "/api/autostart") => {
            ("200 OK", "application/json", serde_json::json!({ "enabled": crate::autostart::enabled() }).to_string())
        }
        ("POST", "/api/autostart") => match crate::autostart::set(param("on").as_deref() == Some("1")) {
            Ok(()) => ok(),
            Err(e) => bad(&format!("could not change start-up: {e}")),
        },
        ("POST", "/api/admin") => {
            let on = param("on").as_deref() == Some("1");
            if on == crate::admin::is_admin() {
                panel.save(|p| p.admin = Some(on));
                ok()
            } else {
                // Windows may ask first, and the answer can take a while.
                match tokio::task::spawn_blocking(move || crate::admin::restart(on)).await {
                    Ok(Ok(())) => {
                        panel.save(|p| p.admin = Some(on));
                        let quit = panel.quit.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            quit.notify_one();
                        });
                        ok()
                    }
                    Ok(Err(e)) => bad(&e),
                    Err(e) => bad(&e.to_string()),
                }
            }
        }
        ("POST", "/api/disconnect") => {
            let _ = panel.commands.send(Command::Disconnect);
            ok()
        }
        ("POST", "/api/power") => match param("action").as_deref() {
            Some(a @ ("lock" | "sleep" | "shutdown")) => match power(a) {
                Ok(()) => ok(),
                Err(e) => bad(&e),
            },
            _ => bad("action must be lock, sleep or shutdown"),
        },
        _ => ("404 Not Found", "text/plain", "not found".into()),
    } };
    let resp = format!(
        "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n{extra_headers}Connection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(resp.as_bytes()).await?;
    sock.shutdown().await
}

/// The highest bitrate the box's connection can carry.
fn link_max(panel: &Panel) -> u32 {
    panel.status.lock().unwrap().link.parse::<BoxLink>().unwrap_or_default().max_kbps()
}

fn power(action: &str) -> Result<(), String> {
    info!(action, "power action from the control panel");
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::SetSuspendState;
        use windows_sys::Win32::System::Shutdown::LockWorkStation;
        let ok = match action {
            "lock" => unsafe { LockWorkStation() != 0 },
            "sleep" => unsafe { SetSuspendState(0, 0, 0) != 0 },
            _ => std::process::Command::new("shutdown").args(["/s", "/t", "0"]).status().is_ok_and(|s| s.success()),
        };
        if ok { Ok(()) } else { Err(format!("{action} failed")) }
    }
    #[cfg(not(windows))]
    {
        let (cmd, args): (&str, &[&str]) = match action {
            "lock" => ("loginctl", &["lock-session"]),
            "sleep" => ("systemctl", &["suspend"]),
            _ => ("systemctl", &["poweroff"]),
        };
        match std::process::Command::new(cmd).args(args).status() {
            Ok(s) if s.success() => Ok(()),
            _ => Err(format!("{action} failed")),
        }
    }
}

pub fn audio_name(out: AudioOut) -> &'static str {
    match out {
        AudioOut::Box => "box",
        AudioOut::Pc => "pc",
        AudioOut::Both => "both",
    }
}

/// The phone remote. Text frames, one command each:
/// `m dx dy` move, `b l|r|m down|up` button, `c l|r` click, `w v h` wheel,
/// `t <text>` type, `k <KeyName>` key press.
async fn remote_socket(mut sock: impl Conn, peer: SocketAddr, key: String, panel: &Panel) -> std::io::Result<()> {
    let accept = base64::engine::general_purpose::STANDARD
        .encode(Sha1::digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()));
    sock.write_all(
        format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n")
            .as_bytes(),
    )
    .await?;
    info!(%peer, "phone remote connected");
    panel.status.lock().unwrap().remote_active = true;
    let mut held = std::collections::BTreeSet::new();
    let r = ws_loop(&mut sock, panel, &mut held).await;
    panel.status.lock().unwrap().remote_active = false;
    // Never leave a button held down, but release only what is pressed:
    // a lone right-button "up" would open a context menu on Windows.
    for b in held {
        let _ = panel.inject.send(Inject::Command(format!("b {b} up")));
    }
    info!(%peer, "phone remote disconnected");
    r
}

async fn ws_loop(
    sock: &mut impl Conn,
    panel: &Panel,
    held: &mut std::collections::BTreeSet<String>,
) -> std::io::Result<()> {
    loop {
        let mut h = [0u8; 2];
        sock.read_exact(&mut h).await?;
        let opcode = h[0] & 0x0f;
        let masked = h[1] & 0x80 != 0;
        let mut len = (h[1] & 0x7f) as u64;
        if len == 126 {
            let mut b = [0u8; 2];
            sock.read_exact(&mut b).await?;
            len = u16::from_be_bytes(b) as u64;
        } else if len == 127 {
            let mut b = [0u8; 8];
            sock.read_exact(&mut b).await?;
            len = u64::from_be_bytes(b);
        }
        if len > 64 * 1024 {
            return Ok(());
        }
        let mut mask = [0u8; 4];
        if masked {
            sock.read_exact(&mut mask).await?;
        }
        let mut data = vec![0u8; len as usize];
        sock.read_exact(&mut data).await?;
        if masked {
            data.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
        }
        match opcode {
            0x1 => {
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some(rest) = text.strip_prefix("b ")
                    && let Some((b, state)) = rest.split_once(' ')
                {
                    if state == "down" {
                        held.insert(b.to_owned());
                    } else {
                        held.remove(b);
                    }
                }
                let _ = panel.inject.send(Inject::Command(text));
            }
            0x8 => {
                let _ = sock.write_all(&[0x88, 0]).await;
                return Ok(());
            }
            0x9 => {
                let mut pong = vec![0x8a, data.len() as u8];
                pong.extend_from_slice(&data);
                sock.write_all(&pong).await?;
            }
            _ => {}
        }
    }
}

/// Send a command to a running host, as `steamlink-host ctl ...` does.
pub async fn ctl(port: u16, args: &[String]) -> anyhow::Result<()> {
    let path = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["audio", out] => format!("POST /api/audio?out={out}"),
        ["pin", pin] => format!("POST /api/pin?pin={pin}"),
        ["display", i] => format!("POST /api/display?index={i}"),
        ["link", k] => format!("POST /api/link?kind={k}"),
        ["bitrate", k] => format!("POST /api/bitrate?kbps={k}"),
        ["disconnect"] => "POST /api/disconnect".to_owned(),
        ["status"] => "GET /api/status".to_owned(),
        ["displays"] => "GET /api/displays".to_owned(),
        _ => {
            println!(
                "usage: steamlink-host ctl status | displays | audio <box|pc|both> | pin <1234> | display <n> | link <wifi|cable> | bitrate <kbps> | disconnect"
            );
            return Ok(());
        }
    };
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await?;
    sock.write_all(format!("{path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n").as_bytes()).await?;
    let mut resp = String::new();
    sock.read_to_string(&mut resp).await?;
    println!("{}", resp.split_once("\r\n\r\n").map_or(resp.as_str(), |(_, b)| b));
    Ok(())
}

const MANIFEST: &str = r##"{
  "name": "steamlink-host",
  "short_name": "steamlink-host",
  "start_url": "/",
  "display": "fullscreen",
  "background_color": "#111111",
  "theme_color": "#111111"
}"##;

/// Shared <head> bits: phone viewport + "add to home screen" full screen on iOS and Android.
macro_rules! head {
    () => {
        r##"<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover, user-scalable=no">
<meta name="apple-mobile-web-app-capable" content="yes">
<meta name="mobile-web-app-capable" content="yes">
<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent">
<meta name="apple-mobile-web-app-title" content="steamlink-host">
<link rel="manifest" href="/manifest.json">"##
    };
}

const PAGE: &str = concat!(
    r##"<!doctype html>
<html lang="en">
<head>
"##,
    head!(),
    r##"
<title>steamlink-host</title>
<style>
  :root {
    color-scheme: dark;
    --bg: #0d1117; --card: #161b22; --card2: #1c232d; --line: #ffffff14; --text: #e6edf3; --dim: #8b949e;
    --accent: #3d8bfd; --accent2: #7c5cff; --ok: #3fb950; --warn: #d29922; --bad: #f85149;
  }
  * { box-sizing: border-box; }
  body { font: 15px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif; margin: 0; color: var(--text);
    background: radial-gradient(1200px 600px at 10% -10%, #3d8bfd22, transparent), radial-gradient(900px 500px at 110% 0%, #7c5cff1f, transparent), var(--bg);
    min-height: 100vh; padding: 20px 16px 40px; padding-top: max(20px, env(safe-area-inset-top)); }
  main { max-width: 760px; margin: 0 auto; display: grid; gap: 14px; }
  @media (min-width: 720px) { main { grid-template-columns: 1fr 1fr; } .wide { grid-column: 1 / -1; } }
  header { display: flex; align-items: center; gap: 14px; margin-bottom: 4px; }
  .logo { width: 44px; height: 44px; border-radius: 12px; background: linear-gradient(135deg, var(--accent), var(--accent2));
    display: grid; place-items: center; font-size: 22px; box-shadow: 0 6px 24px #3d8bfd44; }
  header h1 { font-size: 20px; margin: 0; }
  .pill { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; color: var(--dim); }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--dim); }
  .dot.ok { background: var(--ok); box-shadow: 0 0 8px var(--ok); } .dot.warn { background: var(--warn); }
  .card { background: color-mix(in srgb, var(--card) 92%, transparent); border: 1px solid var(--line); border-radius: 16px; padding: 16px; backdrop-filter: blur(8px); }
  .card h2 { font-size: 12px; font-weight: 600; text-transform: uppercase; letter-spacing: .08em; color: var(--dim); margin: 0 0 12px; display: flex; gap: 8px; align-items: center; }
  .card h2 + .sub { margin-top: -8px; }
  .sub { color: var(--dim); font-size: 13px; margin: 0 0 12px; }
  .seg { display: flex; background: var(--card2); border-radius: 12px; padding: 4px; gap: 4px; flex-wrap: wrap; }
  .seg button { flex: 1; border: 0; background: transparent; color: var(--dim); padding: 10px 6px; border-radius: 9px; font: inherit; cursor: pointer; min-width: 4.5em; }
  .seg button.on { background: linear-gradient(135deg, var(--accent), var(--accent2)); color: #fff; font-weight: 600; }
  .seg button:hover:not(.on) { color: var(--text); }
  .seg button.na { opacity: .38; text-decoration: line-through; cursor: help; }
  .seg button.na:hover { color: var(--dim); }
  .tiles { display: grid; grid-template-columns: repeat(auto-fit, minmax(110px, 1fr)); gap: 8px; }
  .tile { background: var(--card2); border: 1px solid transparent; border-radius: 12px; padding: 12px; text-align: left; color: var(--text); font: inherit; cursor: pointer; }
  .tile.on { border-color: var(--accent); background: color-mix(in srgb, var(--accent) 14%, var(--card2)); }
  .tile b { display: block; font-size: 15px; } .tile small { color: var(--dim); }
  .stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(96px, 1fr)); gap: 8px; }
  .stat { background: var(--card2); border-radius: 12px; padding: 10px 12px; }
  .stat small { color: var(--dim); font-size: 12px; display: block; } .stat b { font-size: 18px; font-variant-numeric: tabular-nums; }
  .btn { display: inline-flex; justify-content: center; align-items: center; gap: 8px; font: inherit; padding: 11px 14px; border-radius: 11px;
    border: 1px solid var(--line); background: var(--card2); color: var(--text); cursor: pointer; text-decoration: none; }
  .btn.primary { background: linear-gradient(135deg, var(--accent), var(--accent2)); border: 0; color: #fff; font-weight: 600; }
  .btn.danger { color: var(--bad); }
  .btn.block { width: 100%; padding: 14px; font-size: 16px; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; } .row > * { flex: 1; }
  .row + .row, .seg + .row, .tiles + .row { margin-top: 10px; }
  input, select { font: inherit; color: var(--text); background: var(--card2); border: 1px solid var(--line); border-radius: 11px; padding: 11px 12px; width: 100%; }
  input:focus, select:focus { outline: 2px solid var(--accent); outline-offset: -1px; }
  label { font-size: 13px; color: var(--dim); display: block; margin: 12px 0 6px; }
  .applist { max-height: 240px; overflow: auto; margin-top: 8px; border-radius: 12px; background: var(--card2); }
  .applist button { display: block; width: 100%; text-align: left; border: 0; background: transparent; color: var(--text); font: inherit; padding: 10px 12px; cursor: pointer; border-bottom: 1px solid var(--line); }
  .applist button:hover { background: #ffffff0a; } .applist button.on { color: var(--accent); font-weight: 600; }
  .chosen { display: flex; align-items: center; gap: 10px; background: var(--card2); border-radius: 12px; padding: 12px; }
  .chosen .ic { font-size: 22px; } .chosen div { flex: 1; } .chosen small { color: var(--dim); display: block; }
  .srcgrid { display: grid; grid-template-columns: repeat(auto-fill, minmax(150px, 1fr)); gap: 10px; margin-top: 12px; max-height: 520px; overflow: auto; }
  .src { background: var(--card2); border: 2px solid transparent; border-radius: 12px; overflow: hidden; text-align: left; cursor: pointer; padding: 0; color: var(--text); font: inherit; }
  .src.on { border-color: var(--accent); box-shadow: 0 0 0 3px #3d8bfd33; }
  .src .thumb { position: relative; display: block; width: 100%; aspect-ratio: 16 / 10; background: #05080c; }
  .src .ph { position: absolute; inset: 0; display: grid; place-items: center; font-size: 30px; }
  .src img { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: contain; }
  .src .info { display: block; padding: 8px 10px; }
  .src b { font-size: 13px; display: block; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .src small { color: var(--dim); font-size: 12px; display: block; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  #pair { display: none; border-color: var(--accent); box-shadow: 0 0 0 1px var(--accent), 0 10px 40px #3d8bfd33; }
  #pin { font-size: 30px; letter-spacing: .4em; text-align: center; }
  .muted { color: var(--dim); }
  .boxes span { display: inline-block; background: var(--card2); border-radius: 999px; padding: 6px 12px; margin: 0 6px 6px 0; font-size: 13px; }
  .overlay { position: fixed; inset: 0; background: #0d1117ee; backdrop-filter: blur(6px); display: none; place-items: center; padding: 20px; z-index: 10; }
  .overlay.show { display: grid; }
  .dialog { max-width: 420px; width: 100%; }
  .dialog h3 { margin: 0 0 6px; font-size: 20px; }
  .warnbox { background: #d299221a; border: 1px solid #d2992255; color: #e3b341; border-radius: 12px; padding: 10px 12px; font-size: 14px; margin: 12px 0; }
  footer { text-align: center; color: var(--dim); font-size: 12px; margin-top: 18px; }
</style>
</head>
<body>
<main>
  <header class="wide">
    <div class="logo">📺</div>
    <div style="flex:1">
      <h1 id="title">steamlink-host</h1>
      <span class="pill"><span class="dot" id="dot"></span><span id="state">Starting…</span></span>
    </div>
  </header>

  <section class="card wide" id="phonereq" style="display:none; border-color: var(--warn)">
    <h2>📱 A phone asks for this panel</h2>
    <div id="phonereqs"></div>
  </section>

  <section class="card wide" id="pair">
    <h2>🔗 Pairing</h2>
    <p id="pairwho" class="sub"></p>
    <form id="pinform" class="row">
      <input id="pin" inputmode="numeric" pattern="[0-9]{4}" maxlength="4" placeholder="····" autocomplete="off">
      <button class="btn primary" type="submit" style="flex:0 0 30%">Pair</button>
    </form>
  </section>
  <p id="pairmsg" class="muted wide" style="margin:0"></p>

  <section class="card wide" id="live">
    <h2>🎮 Stream</h2>
    <div class="stats" id="stats"></div>
    <div class="warnbox" id="padnote" style="display:none"></div>
    <div class="row">
      <a class="btn primary" href="/remote" id="remotebtn">🖱️ Remote control</a>
      <button class="btn danger" id="disconnect">Disconnect the box</button>
    </div>
  </section>

  <section class="card wide">
    <h2>🖥️ What to stream</h2>
    <div class="row" style="align-items:center">
      <div class="seg" style="flex:1"><button data-tab="monitors">Screens</button><button data-tab="windows">Windows</button></div>
      <button class="btn" id="srcrefresh" style="flex:0 0 auto" title="Refresh">↻</button>
    </div>
    <div class="srcgrid" id="srcgrid"><span class="muted">Loading…</span></div>
    <p class="sub" id="srchint" style="margin:10px 0 0"></p>
    <div class="tiles" style="margin-top:12px; grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); display:grid">
      <div><label style="margin-top:0">Picture size</label>
        <div class="seg"><button data-h="0">Own size</button><button data-h="720">720p</button><button data-h="1080">1080p</button></div></div>
      <div><label style="margin-top:0">Shape</label>
        <div class="seg"><button data-fill="0">Whole picture</button><button data-fill="1">Fill the TV</button></div></div>
      <div id="confinebox"><label style="margin-top:0">Mouse pointer</label>
        <div class="seg"><button data-confine="1">Keep inside</button><button data-confine="0">Free</button></div></div>
    </div>
  </section>

  <section class="card">
    <h2>🎛️ Picture</h2>
    <label style="margin-top:0">Encoder</label>
    <div class="seg" id="encoders"></div>
    <label>The Steam Link is connected by</label>
    <div class="seg"><button data-link="wifi">📶 Wi-Fi</button><button data-link="cable">🔌 Cable</button></div>
    <label>Highest quality (adapts below it)</label>
    <select id="bitrate">
    </select>
  </section>

  <section class="card">
    <h2>🔊 Sound</h2>
    <p class="sub">Where the sound plays while streaming.</p>
    <div class="seg">
      <button data-out="box">📺 TV</button>
      <button data-out="pc">💻 PC</button>
      <button data-out="both">Both</button>
    </div>
  </section>

  <section class="card">
    <h2>💡 Computer</h2>
    <label style="margin-top:0">Name in the Steam Link's list</label>
    <div class="row"><input id="name" maxlength="40"><button class="btn" id="rename" style="flex:0 0 auto">Change</button></div>
    <label>Start with the computer</label>
    <div class="seg"><button data-auto="1">On</button><button data-auto="0">Off</button></div>
    <div id="adminbox" style="display:none">
      <label>Control windows that run as administrator</label>
      <div class="seg"><button data-admin="1">On</button><button data-admin="0">Off</button></div>
      <p class="sub" style="margin:8px 0 0">Windows blocks the mouse and keyboard there unless steamlink-host runs as administrator too. Changing it restarts steamlink-host.</p>
    </div>
    <label>Power</label>
    <div class="row">
      <button class="btn" data-power="lock">🔒 Lock</button>
      <button class="btn danger" data-power="sleep">Sleep</button>
      <button class="btn danger" data-power="shutdown">Shut down</button>
    </div>
  </section>

  <section class="card" id="phonescard">
    <h2>📱 Phones</h2>
    <div id="phones" class="muted">None</div>
    <div id="lanbox">
      <label>Phones on the network</label>
      <div class="seg"><button data-lan="1">On</button><button data-lan="0">Off</button></div>
      <p class="sub" id="lanhint" style="margin:8px 0 0"></p>
      <div id="tlsbox" style="display:none">
        <label>HTTPS certificate (compare with the phone)</label>
        <code id="tlsfp" style="display:block;font-size:12px;background:var(--card2);padding:8px 10px;border-radius:9px;word-break:break-all"></code>
        <div class="row" style="margin-top:8px"><a class="btn" href="/ca.crt">Download the certificate</a></div>
      </div>
    </div>
  </section>

  <section class="card">
    <h2>📦 Paired boxes</h2>
    <div id="paired" class="boxes muted">None</div>
  </section>

  <section class="card wide">
    <h2>🚀 Application</h2>
    <p class="sub">Started on the PC each time the box begins streaming.</p>
    <div class="chosen">
      <span class="ic">🧩</span>
      <div><b id="appname">Desktop only</b><small id="apphint">No app is started</small></div>
      <button class="btn" id="applaunch">Start now</button>
      <button class="btn" id="appclear">None</button>
    </div>
    <input id="appsearch" placeholder="Search installed apps…" style="margin-top:10px">
    <div class="applist" id="apps"><div class="muted" style="padding:12px">Loading…</div></div>
  </section>

  <footer class="wide">steamlink-host · not affiliated with Valve</footer>
</main>

<div class="overlay" id="setup">
  <div class="card dialog">
    <div class="logo" style="margin-bottom:14px">📺</div>
    <h3>Welcome</h3>
    <p class="sub" style="margin:0">Name this computer. The Steam Link lists it under this name.</p>
    <label>Computer name</label>
    <input id="setupname" maxlength="40">
    <div class="warnbox">Choose carefully: changing it later means pairing the Steam Link again.</div>
    <button class="btn primary block" id="setupok">Continue</button>
  </div>
</div>

<div class="overlay" id="encinfo">
  <div class="card dialog">
    <h3 id="encinfotitle"></h3>
    <p class="sub" style="margin:0" id="encinfotext"></p>
    <div class="warnbox" id="encinfodetail"></div>
    <div class="row"><button class="btn primary" id="encinfook">OK</button></div>
  </div>
</div>

<div class="overlay" id="confirm">
  <div class="card dialog">
    <h3>Rename this computer?</h3>
    <p class="sub" style="margin:0" id="confirmtext"></p>
    <div class="warnbox">⚠️ After renaming, the Steam Link sees a new computer: you have to <b>pair it again</b> (a PIN shows on the TV). The current pairings are removed and a running stream may stop.</div>
    <div class="row"><button class="btn" id="confirmno">Cancel</button><button class="btn primary" id="confirmyes">Rename and re-pair</button></div>
  </div>
</div>

<script>
const $ = (id) => document.getElementById(id);
const esc = (t) => String(t).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
let last = { frames: 0, bytes: 0, t: 0 }, status = {}, apps = [], settings = {};
async function post(url) {
  const r = await fetch(url, { method: "POST" });
  if (r.status === 401) { location.href = "/pair"; return false; }
  if (!r.ok) { let m = r.statusText; try { m = (await r.json()).error || m; } catch {} alert(m); }
  await refresh();
  return r.ok;
}
const q = encodeURIComponent;
document.querySelectorAll("[data-out]").forEach(b => b.onclick = () => post("/api/audio?out=" + b.dataset.out));
document.querySelectorAll("[data-power]").forEach(b => b.onclick = () => {
  const a = b.dataset.power;
  if (a === "lock" || confirm(a === "sleep" ? "Put the PC to sleep?" : "Shut down the PC?")) post("/api/power?action=" + a);
});
$("pinform").onsubmit = (e) => { e.preventDefault(); post("/api/pin?pin=" + q($("pin").value)); $("pin").value = ""; };
// What fits: 7.5-10 Mbit/s on Wi-Fi, up to 60 through the box's 100 Mbit/s port.
const RATES = { wifi: [7500, 10000], cable: [10000, 15000, 20000, 30000, 45000, 60000] };
let ratesFor = "";
function drawRates(s) {
  document.querySelectorAll("[data-link]").forEach(b => b.classList.toggle("on", b.dataset.link === s.link));
  const list = [...(RATES[s.link] || RATES.wifi)];
  if (!list.includes(s.bitrate_max_kbps)) list.push(s.bitrate_max_kbps);
  list.sort((a, b) => a - b);
  if (ratesFor !== String(list)) {
    ratesFor = String(list);
    $("bitrate").innerHTML = list.map(k => `<option value="${+k}">${k / 1000} Mbit/s</option>`).join("");
  }
}
document.querySelectorAll("[data-link]").forEach(b => b.onclick = () => post("/api/link?kind=" + b.dataset.link));
$("bitrate").onchange = () => post("/api/bitrate?kbps=" + $("bitrate").value);
$("disconnect").onclick = () => { if (confirm("Disconnect the box?")) post("/api/disconnect"); };

// Name: set once on the welcome screen; a later change asks first (re-pairing needed).
$("setupok").onclick = async () => {
  const n = $("setupname").value.trim();
  if (n && await post("/api/name?name=" + q(n))) $("setup").classList.remove("show");
};
$("rename").onclick = () => {
  const n = $("name").value.trim();
  if (!n || n === status.hostname) return;
  $("confirmtext").textContent = `"${status.hostname}" → "${n}"`;
  $("confirm").classList.add("show");
};
$("confirmno").onclick = () => { $("confirm").classList.remove("show"); $("name").value = status.hostname; };
$("confirmyes").onclick = async () => {
  $("confirm").classList.remove("show");
  await post("/api/name?name=" + q($("name").value.trim()));
};

let src = { tab: "monitors", data: null };
function card(attr, img, icon, title, sub) {
  // The icon is always there; the preview covers it and removes itself if it cannot load.
  const pic = img ? `<img loading="lazy" src="${img}" alt="" onerror="this.remove()">` : "";
  return `<button class="src" ${attr}><span class="thumb"><span class="ph">${icon}</span>${pic}</span><span class="info"><b>${esc(title)}</b><small>${esc(sub)}</small></span></button>`;
}
async function loadSources() {
  try { src.data = await (await fetch("/api/sources")).json(); } catch { return; }
  drawSources();
}
function drawSources() {
  const d = src.data;
  if (!d) return;
  const t = Date.now();
  document.querySelectorAll("[data-tab]").forEach(b => b.classList.toggle("on", b.dataset.tab === src.tab));
  let html;
  if (src.tab === "monitors") {
    html = d.monitors.map(m => card(`data-display="${m.index}"`, d.thumbs ? `/api/thumb?kind=monitor&id=${m.index}&t=${t}` : "", "🖥️",
      `${m.index + 1}${m.primary ? " · main" : ""}`, `${m.width}×${m.height} · ${m.name}`)).join("") || '<span class="muted">Only the default monitor</span>';
  } else if (d.wayland) {
    html = card('data-win="0"', "", "🪟", "Pick a window", "The PC shows a sharing dialog");
  } else {
    html = d.windows.map(w => card(`data-win="${w.id}"`, d.thumbs && !w.minimized ? `/api/thumb?kind=window&id=${w.id}&t=${t}` : "", "🪟",
      w.title, `${w.app ? w.app + " · " : ""}${w.width}×${w.height}${w.minimized ? " · minimized" : ""}`)).join("") || '<span class="muted">No windows</span>';
  }
  $("srcgrid").innerHTML = html;
  document.querySelectorAll("[data-display]").forEach(b => b.onclick = () => post("/api/display?index=" + b.dataset.display));
  document.querySelectorAll("[data-win]").forEach(b => b.onclick = () => post("/api/source?kind=window&id=" + b.dataset.win));
  $("confinebox").style.display = d.confine_supported ? "" : "none";
  markSources(status);
}
function markSources(s) {
  if (!s || s.display === undefined) return;
  document.querySelectorAll("[data-display]").forEach(b => b.classList.toggle("on", s.window == null && +b.dataset.display === s.display));
  document.querySelectorAll("[data-win]").forEach(b => b.classList.toggle("on", s.window != null && String(s.window) === b.dataset.win));
  document.querySelectorAll("[data-h]").forEach(b => b.classList.toggle("on", +b.dataset.h === s.out_height));
  document.querySelectorAll("[data-fill]").forEach(b => b.classList.toggle("on", (b.dataset.fill === "1") === s.fill));
  document.querySelectorAll("[data-confine]").forEach(b => b.classList.toggle("on", (b.dataset.confine === "1") === s.confine));
  $("srchint").textContent = (s.window != null ? `Streaming the window "${s.window_title || ""}". ` : "") +
    "The Steam Link shows up to 1080p; bigger pictures are scaled down.";
}
document.querySelectorAll("[data-tab]").forEach(b => b.onclick = () => { src.tab = b.dataset.tab; drawSources(); loadSources(); });
$("srcrefresh").onclick = loadSources;
document.querySelectorAll("[data-h]").forEach(b => b.onclick = () => post(`/api/picture?height=${b.dataset.h}&fill=${status.fill ? 1 : 0}`));
document.querySelectorAll("[data-fill]").forEach(b => b.onclick = () => post(`/api/picture?height=${status.out_height || 0}&fill=${b.dataset.fill}`));
document.querySelectorAll("[data-confine]").forEach(b => b.onclick = () => post("/api/confine?on=" + b.dataset.confine));
const ENC = { nvenc: "NVIDIA", amf: "AMD", qsv: "Intel", vaapi: "VA-API", x264: "CPU" };
async function loadEncoders() {
  const es = await (await fetch("/api/encoders")).json();
  $("encoders").innerHTML = es.map(e => `<button data-enc="${e.name}" class="${e.ok ? "" : "na"}" title="${e.ok ? e.name : "Not available on this PC"}">${ENC[e.name] || e.name}</button>`).join("");
  document.querySelectorAll("[data-enc]").forEach(b => b.onclick = () => {
    const e = es.find(x => x.name === b.dataset.enc);
    if (e && !e.ok) return encoderInfo(e);
    post("/api/encoder?name=" + b.dataset.enc);
  });
}
// Why an encoder cannot be used here: what it needs, and what FFmpeg said.
const ENC_NEEDS = {
  nvenc: "NVENC needs an NVIDIA graphics card (GeForce GTX 600 or newer) with the NVIDIA driver installed.",
  amf: "AMF needs an AMD Radeon graphics card with the AMD driver installed.",
  qsv: "Quick Sync needs an Intel processor with integrated graphics, or an Intel Arc card, with the Intel media driver installed.",
  vaapi: "VA-API needs an Intel or AMD graphics card with a VA-API driver (Mesa for AMD, intel-media-va-driver for Intel). NVIDIA cards have no VA-API encoder: use NVENC on them.",
  x264: "The CPU encoder (libx264) is missing from this FFmpeg build.",
};
function encoderInfo(e) {
  $("encinfotitle").textContent = `${ENC[e.name] || e.name} (${e.name}) is not available on this PC`;
  $("encinfotext").textContent = ENC_NEEDS[e.name] || "This encoder cannot be opened on this PC.";
  $("encinfodetail").textContent = "Details: " + (e.reason || "unknown");
  $("encinfo").classList.add("show");
}
$("encinfook").onclick = () => $("encinfo").classList.remove("show");
function drawApps() {
  const f = $("appsearch").value.toLowerCase();
  const list = apps.filter(a => a.name.toLowerCase().includes(f)).slice(0, 200);
  $("apps").innerHTML = list.map(a => `<button data-app="${esc(a.id)}" class="${a.id === settings.launch_app ? "on" : ""}">${esc(a.name)}</button>`).join("") ||
    '<div class="muted" style="padding:12px">No match</div>';
  document.querySelectorAll("[data-app]").forEach(b => b.onclick = async () => { await post("/api/app?id=" + q(b.dataset.app)); await loadSettings(); });
}
async function loadApps() { apps = await (await fetch("/api/apps")).json(); drawApps(); }
async function loadSettings() {
  settings = await (await fetch("/api/settings")).json();
  $("appname").textContent = settings.launch_app_name || "Desktop only";
  $("apphint").textContent = settings.launch_app ? "Starts when the box connects" : "No app is started";
  $("applaunch").style.display = $("appclear").style.display = settings.launch_app ? "" : "none";
  drawApps();
}
$("appsearch").oninput = drawApps;
async function loadAutostart() {
  const a = await (await fetch("/api/autostart")).json();
  document.querySelectorAll("[data-auto]").forEach(b => b.classList.toggle("on", (b.dataset.auto === "1") === a.enabled));
}
document.querySelectorAll("[data-auto]").forEach(b => b.onclick = async () => { await post("/api/autostart?on=" + b.dataset.auto); loadAutostart(); });
$("appclear").onclick = async () => { await post("/api/app?id="); await loadSettings(); };
$("applaunch").onclick = () => post("/api/app/launch?id=" + q(settings.launch_app));

document.querySelectorAll("[data-admin]").forEach(b => b.onclick = () => {
  if (b.classList.contains("on") || (status && status.session && !confirm("steamlink-host restarts and the stream ends. Go on?"))) return;
  post("/api/admin?on=" + b.dataset.admin);
});
document.querySelectorAll("[data-lan]").forEach(b => b.onclick = () => post("/api/weblan?on=" + b.dataset.lan));
function drawPhones(s) {
  const reqs = s.phone_requests || [];
  $("phonereq").style.display = reqs.length ? "block" : "none";
  $("phonereqs").innerHTML = reqs.map(r => `<div class="chosen" style="margin-bottom:8px"><span class="ic">📱</span>
    <div><b>${esc(r.name)}</b><small>${esc(r.ip)} · check that the phone shows <b style="font-size:18px;letter-spacing:.2em">${esc(r.code)}</b></small></div>
    <button class="btn primary" data-approve="${esc(r.id)}">Allow</button><button class="btn danger" data-deny="${esc(r.id)}">Deny</button></div>`).join("");
  document.querySelectorAll("[data-approve]").forEach(b => b.onclick = () => post("/api/pair/answer?approve=1&id=" + q(b.dataset.approve)));
  document.querySelectorAll("[data-deny]").forEach(b => b.onclick = () => post("/api/pair/answer?approve=0&id=" + q(b.dataset.deny)));
  const ago = (t) => { const m = Math.floor((Date.now() / 1000 - t) / 60); return m < 2 ? "now" : m < 120 ? m + " min ago" : Math.floor(m / 60) + " h ago"; };
  $("phones").innerHTML = (s.phones || []).map(p => `<div class="chosen" style="margin-bottom:6px"><span class="ic">📱</span>
    <div><b>${esc(p.name)}${s.me === p.name ? " (this one)" : ""}</b><small>seen ${ago(p.last_seen)}</small></div>
    ${s.local ? `<button class="btn danger" data-unpair="${esc(p.id)}">Remove</button>` : ""}</div>`).join("") || "No phone yet — open this panel on the phone and pair it";
  document.querySelectorAll("[data-unpair]").forEach(b => b.onclick = () => { if (confirm("Remove this phone? It will have to pair again.")) post("/api/phones/remove?id=" + q(b.dataset.unpair)); });
  $("lanbox").style.display = s.local ? "" : "none";
  document.querySelectorAll("[data-lan]").forEach(b => b.classList.toggle("on", (b.dataset.lan === "1") === s.lan));
  $("lanhint").innerHTML = s.lan
    ? "Open on the phone: " + (s.lan_urls || []).map(u => `<b>${esc(u)}</b>`).join(" or ")
    : "Only this PC can open the panel.";
  $("tlsbox").style.display = s.local && s.tls_fingerprint ? "" : "none";
  $("tlsfp").textContent = s.tls_fingerprint || "";
  // The touchpad remote is for phones; on the PC itself it makes no sense.
  $("remotebtn").style.display = s.local ? "none" : "";
  // Things only the PC may change.
  document.querySelectorAll("[data-auto]").forEach(b => b.disabled = !s.local);
  $("adminbox").style.display = s.local && s.admin_supported ? "" : "none";
  document.querySelectorAll("[data-admin]").forEach(b => b.classList.toggle("on", (b.dataset.admin === "1") === s.admin));
}
const stat = (k, v) => `<div class="stat"><small>${k}</small><b>${v}</b></div>`;
async function refresh() {
  let s;
  try { s = await (await fetch("/api/status")).json(); } catch { $("state").textContent = "Host not reachable"; $("dot").className = "dot"; return; }
  status = s;
  drawPhones(s);
  $("title").textContent = s.hostname;
  document.title = s.hostname + " · steamlink-host";
  if (document.activeElement !== $("name") && !$("confirm").classList.contains("show")) $("name").value = s.hostname;
  if (s.setup_needed && !$("setup").classList.contains("show")) { $("setupname").value = s.hostname; $("setup").classList.add("show"); }
  document.querySelectorAll("[data-out]").forEach(b => b.classList.toggle("on", b.dataset.out === s.audio));
  markSources(s);
  document.querySelectorAll("[data-enc]").forEach(b => b.classList.toggle("on", b.dataset.enc === s.encoder));
  drawRates(s);
  if (document.activeElement !== $("bitrate")) $("bitrate").value = String(s.bitrate_max_kbps);
  $("pair").style.display = s.pairing_request ? "block" : "none";
  $("pairwho").textContent = s.pairing_request ? `"${s.pairing_request}" wants to pair. Type the PIN shown on the TV.` : "";
  $("pairmsg").textContent = s.pairing_message || "";
  $("paired").innerHTML = s.paired.length ? s.paired.map(p => `<span>📦 ${esc(p)}</span>`).join("") : "None yet — pick this computer on the Steam Link";
  const x = s.session;
  if (!x) {
    $("state").textContent = s.pairing_request ? "Waiting for the PIN" : "Waiting for a Steam Link";
    $("dot").className = s.pairing_request ? "dot warn" : "dot";
    $("stats").innerHTML = stat("State", "Idle") + stat("Target", (s.bitrate_kbps / 1000).toFixed(1) + " Mbit");
    $("disconnect").style.display = "none";
    $("padnote").style.display = "none";
    last = { frames: 0, bytes: 0, t: 0 };
    return;
  }
  $("disconnect").style.display = "";
  $("padnote").style.display = s.controller_problem ? "" : "none";
  $("state").textContent = `${x.phase === "streaming" ? "Streaming to" : x.phase + ":"} ${x.device}`;
  $("dot").className = x.phase === "streaming" ? "dot ok" : "dot warn";
  const now = Date.now() / 1000;
  let fps = "–", mbps = "–";
  if (last.t && now > last.t && x.video_frames >= last.frames) {
    fps = ((x.video_frames - last.frames) / (now - last.t)).toFixed(0);
    mbps = ((x.video_bytes - last.bytes) * 8 / 1e6 / (now - last.t)).toFixed(1);
  }
  last = { frames: x.video_frames, bytes: x.video_bytes, t: now };
  const mins = Math.floor((now - x.started) / 60);
  $("stats").innerHTML = stat("Picture", `${x.width}×${x.height}`) + stat("FPS", fps) + stat("Mbit/s", mbps) +
    stat("Target", (s.bitrate_kbps / 1000).toFixed(1)) + stat("Hitches", x.frames_lost) + stat("Connected", `${mins} min`) +
    stat("Box", esc(x.box_ip)) + stat("Controllers", s.controllers.length ? esc(s.controllers.join(", ")) : "–");
  $("padnote").textContent = s.controller_problem || "";
}
loadSources(); loadEncoders(); loadSettings(); loadApps(); loadAutostart();
refresh();
setInterval(refresh, 1000);
</script>
</body>
</html>
"##
);

/// The phone's panel cookie. SameSite=Lax, not Strict: Strict is not sent when
/// the phone comes from the http:// setup page (another "site" for the browser)
/// or from a home-screen link, and the panel then asked to pair again. Requests
/// from other sites are refused by the Origin check anyway, and Lax still keeps
/// the cookie off their POSTs.
fn token_cookie(name: &str, token: &str, https: bool) -> String {
    format!(
        "Set-Cookie: {name}={token}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax{}\r\n",
        if https { "; Secure" } else { "" }
    )
}

/// What another device gets over plain HTTP when HTTPS is on: install our
/// CA once, then continue on https://. `{FINGERPRINT}` is filled in.
const SETUP_PAGE: &str = concat!(
    r##"<!doctype html>
<html lang="en">
<head>
"##,
    head!(),
    r##"
<title>Secure connection · steamlink-host</title>
<style>
  :root { color-scheme: dark; --accent: #3d8bfd; --accent2: #7c5cff; --dim: #8b949e; }
  * { box-sizing: border-box; }
  body { margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 20px; color: #e6edf3;
    font: 16px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif;
    background: radial-gradient(900px 500px at 10% -10%, #3d8bfd22, transparent), radial-gradient(700px 400px at 110% 0%, #7c5cff1f, transparent), #0d1117; }
  .card { width: 100%; max-width: 440px; background: #161b22; border: 1px solid #ffffff14; border-radius: 18px; padding: 22px; }
  .logo { width: 56px; height: 56px; border-radius: 14px; margin: 0 auto 14px; background: linear-gradient(135deg, var(--accent), var(--accent2)); display: grid; place-items: center; font-size: 28px; }
  h1 { font-size: 21px; margin: 0 0 6px; text-align: center; } p { color: var(--dim); margin: 0 0 14px; }
  ol { padding-left: 20px; margin: 0 0 14px; } li { margin-bottom: 10px; } li small { color: var(--dim); display: block; }
  a.btn { display: block; text-align: center; padding: 14px; border-radius: 11px; color: #fff; font-weight: 600; text-decoration: none; margin: 8px 0; background: linear-gradient(135deg, var(--accent), var(--accent2)); }
  a.btn.plain { background: #1c232d; border: 1px solid #ffffff22; }
  code { display: block; font-size: 13px; background: #0d1117; padding: 10px; border-radius: 9px; word-break: break-all; letter-spacing: .03em; }
</style>
</head>
<body>
<div class="card" id="card" style="visibility:hidden">
  <div class="logo">🔒</div>
  <h1>Secure connection</h1>
  <p>The panel runs on HTTPS with this PC's own certificate. Install it once on this phone, then the panel opens without warnings.</p>
  <ol>
    <li><a class="btn plain" href="/ca.crt">1. Download the certificate</a></li>
    <li><b>iPhone / iPad:</b> Settings → <i>Profile Downloaded</i> → Install. Then Settings → General → About →
      <i>Certificate Trust Settings</i> → turn on <i>steamlink-host CA</i>.
      <small>Android: Settings → Security → Encryption &amp; credentials → Install a certificate → CA certificate.</small></li>
    <li>Check that the PC's panel (Phones card) shows the same fingerprint:<code>{FINGERPRINT}</code></li>
  </ol>
  <a class="btn" id="go" href="#">2. Open the secure panel</a>
</div>
<script>
const secure = "https://" + location.host + "/";
document.getElementById("go").href = secure;
// Certificate already installed? Then the https:// panel loads without an
// error: go straight there (the panel, or pairing if this phone is new).
(async () => {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 2500);
  try {
    await fetch(secure + "manifest.json", { mode: "no-cors", cache: "no-store", signal: ctl.signal });
    return location.replace(secure);
  } catch {}
  clearTimeout(timer);
  document.getElementById("card").style.visibility = "visible";
})();
</script>
</body>
</html>
"##
);

/// What a phone that is not paired yet gets: ask the PC, show the code, wait.
const PAIR_PAGE: &str = concat!(
    r##"<!doctype html>
<html lang="en">
<head>
"##,
    head!(),
    r##"
<title>Pair · steamlink-host</title>
<style>
  :root { color-scheme: dark; --accent: #3d8bfd; --accent2: #7c5cff; --dim: #8b949e; }
  * { box-sizing: border-box; }
  body { margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 20px; color: #e6edf3;
    font: 16px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif;
    background: radial-gradient(900px 500px at 10% -10%, #3d8bfd22, transparent), radial-gradient(700px 400px at 110% 0%, #7c5cff1f, transparent), #0d1117; }
  .card { width: 100%; max-width: 380px; background: #161b22; border: 1px solid #ffffff14; border-radius: 18px; padding: 22px; text-align: center; }
  .logo { width: 56px; height: 56px; border-radius: 14px; margin: 0 auto 14px; background: linear-gradient(135deg, var(--accent), var(--accent2)); display: grid; place-items: center; font-size: 28px; }
  h1 { font-size: 21px; margin: 0 0 6px; } p { color: var(--dim); margin: 0 0 16px; }
  input { font: inherit; width: 100%; padding: 13px; border-radius: 11px; border: 1px solid #ffffff22; background: #1c232d; color: inherit; margin-bottom: 12px; }
  button { font: inherit; width: 100%; padding: 14px; border: 0; border-radius: 11px; color: #fff; font-weight: 600; background: linear-gradient(135deg, var(--accent), var(--accent2)); }
  .code { font-size: 44px; font-weight: 700; letter-spacing: .3em; margin: 8px 0 14px; font-variant-numeric: tabular-nums; }
  .spin { width: 22px; height: 22px; border: 3px solid #ffffff22; border-top-color: var(--accent); border-radius: 50%; margin: 0 auto; animation: s 1s linear infinite; }
  @keyframes s { to { transform: rotate(360deg); } }
  #wait, #done { display: none; }
</style>
</head>
<body>
<div class="card">
  <div class="logo">📺</div>
  <div id="ask" style="visibility:hidden">
    <h1>Pair this phone</h1>
    <p>The PC has to allow this phone once. Then it opens the control panel right away.
      <a href="/ca.crt" style="color:#8bb8ff">Install the certificate</a> if the browser warned about this page.</p>
    <input id="name" maxlength="40" placeholder="Name of this phone">
    <button id="go">Ask the PC</button>
  </div>
  <div id="wait">
    <h1>Allow it on the PC</h1>
    <p>The PC shows this phone's request. Check that it shows the same code, then click <b>Allow</b>.</p>
    <div class="code" id="code"></div>
    <div class="spin"></div>
  </div>
  <div id="done"><h1 id="donetext"></h1><p id="donehint"></p><button onclick="location.reload()">Try again</button></div>
</div>
<script>
const $ = (id) => document.getElementById(id);
const ua = navigator.userAgent;
$("name").value = /iPhone/.test(ua) ? "iPhone" : /iPad/.test(ua) ? "iPad" : /Android/.test(ua) ? "Android phone" : "Browser";
// Already paired? (An older Strict cookie is not sent on a navigation from
// another site, but it is on this same-origin request.) Then open the panel.
(async () => {
  try {
    const r = await fetch("/api/status", { cache: "no-store" });
    if (r.ok) return location.replace(location.pathname === "/remote" ? "/remote" : "/");
  } catch {}
  $("ask").style.visibility = "visible";
})();
function finish(title, hint) { $("ask").style.display = $("wait").style.display = "none"; $("done").style.display = "block"; $("donetext").textContent = title; $("donehint").textContent = hint; }
$("go").onclick = async () => {
  const r = await fetch("/api/pair/request?name=" + encodeURIComponent($("name").value), { method: "POST" });
  const j = await r.json();
  if (!r.ok) return finish("Could not ask", j.error || r.statusText);
  $("ask").style.display = "none"; $("wait").style.display = "block"; $("code").textContent = j.code;
  const t0 = Date.now();
  const tick = async () => {
    let st = "waiting";
    try { st = (await (await fetch(`/api/pair/status?id=${j.id}&secret=${j.secret}`)).json()).state; } catch {}
    if (st === "approved") return location.replace("/");
    if (st === "denied") return finish("Not allowed", "The PC denied this phone.");
    if (st === "unknown" || Date.now() - t0 > 175000) return finish("Timed out", "Nobody answered on the PC.");
    setTimeout(tick, 1000);
  };
  tick();
};
</script>
</body>
</html>
"##
);

/// Full-screen touchpad. Only connected while this page is open.
/// One finger drag = move; quick double tap = left click (single taps do nothing,
/// against accidental clicks); quick triple tap = left double click (maximise a
/// window, full-screen a video); double tap and hold = drag; two fingers: drag =
/// scroll, quick double tap = right click. The double tap's click waits DOUBLE_MS
/// for a possible third tap.
const REMOTE: &str = concat!(
    r##"<!doctype html>
<html lang="en">
<head>
"##,
    head!(),
    r##"
<title>Remote · steamlink-host</title>
<style>
  html, body { margin: 0; height: 100%; background: #111; color: #eee; font: 16px system-ui, sans-serif; overflow: hidden;
    -webkit-user-select: none; user-select: none; -webkit-touch-callout: none; touch-action: none; }
  #bar { position: fixed; top: 0; left: 0; right: 0; display: flex; gap: 6px; padding: 8px; padding-top: max(8px, env(safe-area-inset-top));
    background: #1c1c1c; border-bottom: 1px solid #333; z-index: 2; }
  #keys { position: fixed; left: 0; right: 0; bottom: 0; display: flex; gap: 6px; padding: 8px; padding-bottom: max(8px, env(safe-area-inset-bottom));
    background: #1c1c1c; border-top: 1px solid #333; z-index: 2; overflow-x: auto; }
  button { font: inherit; color: #eee; background: #2a2a2a; border: 1px solid #444; border-radius: 10px; padding: 12px 14px; flex: 0 0 auto; }
  #exit { background: #8b2b2b; border-color: #a33; }
  #kbd { flex: 1; }
  #pad { position: fixed; inset: 0; display: flex; align-items: center; justify-content: center; color: #555; text-align: center; padding: 20px; }
  #start { position: fixed; inset: 0; z-index: 3; background: #111e; display: flex; align-items: center; justify-content: center; flex-direction: column; gap: 16px; text-align: center; padding: 24px; }
  #start button { background: #2f7de1; border-color: #2f7de1; font-size: 20px; padding: 18px 28px; }
  #type { position: fixed; left: -1000px; top: 50%; width: 10px; height: 10px; opacity: 0; }
  #state { position: fixed; top: 64px; right: 10px; font-size: 13px; color: #777; z-index: 1; }
  #blocked { position: fixed; left: 12px; right: 12px; top: 30%; display: none; z-index: 2; background: #8b2b2b; border-radius: 12px;
    padding: 14px; text-align: center; font-size: 15px; pointer-events: none; }
  #scr.on { background: #2f7de1; border-color: #2f7de1; }
  #view { position: fixed; left: 0; right: 0; top: 0; bottom: 0; background: #000; display: none; z-index: 1; }
  #view img { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: contain; pointer-events: none; }
  #rot { position: absolute; left: 50%; top: 12px; transform: translateX(-50%); background: #000b; color: #ccc; font-size: 13px;
    padding: 6px 12px; border-radius: 8px; display: none; white-space: nowrap; }
  #nopic { position: absolute; inset: 0; display: none; align-items: center; justify-content: center; color: #777; text-align: center; padding: 20px; }
  /* Screen view: the picture fills the screen, the bars come on top only
     when the menu button asks for them. */
  body.screen #pad, body.screen #bar, body.screen #keys { display: none; }
  body.screen.bars #bar, body.screen.bars #keys { display: flex; background: #1c1c1ce6; }
  body.screen #view { display: block; }
  #menu { display: none; position: fixed; z-index: 3; top: max(8px, env(safe-area-inset-top)); right: max(8px, env(safe-area-inset-right));
    padding: 6px 12px; font-size: 14px; background: #0009; border-color: #fff3; }
  body.screen #menu { display: block; }
  @media (orientation: portrait) { body.screen #rot { display: block; } }
  @media (orientation: landscape) and (max-height: 520px) {
    body.screen #bar, body.screen #keys { padding-top: 4px; padding-bottom: max(4px, env(safe-area-inset-bottom)); padding-left: max(8px, env(safe-area-inset-left)); padding-right: max(8px, env(safe-area-inset-right)); }
    body.screen button { padding: 6px 12px; font-size: 14px; }
  }
</style>
</head>
<body>
<div id="pad">Drag to move · double tap = click · triple tap = double click<br>double tap &amp; hold = drag · two fingers: scroll, double tap = right click</div>
<div id="bar">
  <button id="exit">✕ Exit</button>
  <button id="kbd">⌨ Keyboard</button>
  <button id="scr">🖥 Screen</button>
</div>
<button id="menu">☰ Menu</button>
<div id="view"><img id="shot" alt=""><div id="nopic">No picture of the screen yet.<br>Ubuntu with Wayland: allow the screen sharing on the PC once.</div>
  <div id="rot">Turn the phone sideways for a bigger picture</div></div>
<div id="state"></div>
<div id="blocked">The window in front runs as administrator, so Windows blocks the remote.<br>On the PC's panel: Computer → "Control windows that run as administrator" → On.</div>
<div id="keys">
  <button data-k="Escape">Esc</button><button data-k="Tab">Tab</button><button data-k="Enter">Enter</button>
  <button data-k="Backspace">⌫</button><button data-k="ArrowLeft">←</button><button data-k="ArrowUp">↑</button>
  <button data-k="ArrowDown">↓</button><button data-k="ArrowRight">→</button><button data-k="Win">Win</button>
  <button data-k="Delete">Del</button><button data-k="Home">Home</button><button data-k="End">End</button>
  <button data-k="F5">F5</button><button data-k="F11">F11</button>
</div>
<input id="type" autocomplete="off" autocorrect="off" autocapitalize="off" spellcheck="false">
<div id="start">
  <div>Remote control for this PC</div>
  <button id="go">Start</button>
  <div style="color:#888;font-size:14px;max-width:24em">On iPhone: Share → "Add to Home Screen" and open it from there for full screen.</div>
</div>
<script>
const $ = (id) => document.getElementById(id);
let ws = null;
function send(s) { if (ws && ws.readyState === 1) ws.send(s); }
function connect() {
  ws = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws`);
  ws.onopen = () => $("state").textContent = "";
  ws.onclose = () => { $("state").textContent = "disconnected"; if (active) setTimeout(connect, 1000); };
}
let active = false;
// Say why nothing moves, instead of a dead pointer.
setInterval(async () => {
  if (!active || document.hidden) return;
  try {
    const s = await (await fetch("/api/status", { cache: "no-store" })).json();
    $("blocked").style.display = s.input_blocked ? "block" : "none";
  } catch {}
}, 2000);
$("go").onclick = async () => {
  active = true;
  $("start").style.display = "none";
  const el = document.documentElement;
  try { if (el.requestFullscreen) await el.requestFullscreen({ navigationUI: "hide" }); else if (el.webkitRequestFullscreen) el.webkitRequestFullscreen(); } catch {}
  history.pushState({ remote: 1 }, "");
  connect();
};
function leave() {
  active = false;
  if (ws) ws.close();
  if (document.fullscreenElement && document.exitFullscreen) document.exitFullscreen().catch(() => {});
  else if (document.webkitFullscreenElement && document.webkitExitFullscreen) document.webkitExitFullscreen();
  location.href = "/";
}
$("exit").onclick = leave;
window.addEventListener("popstate", leave);   // Android back button
window.addEventListener("pagehide", () => { if (ws) ws.close(); });

// Keyboard: the phone's own keyboard through a hidden input. The input always
// holds a few filler characters, because an empty field sends no Backspace on iOS.
const typ = $("type");
const FILL = "\u2063\u2063\u2063\u2063";
function resetTyp() { typ.value = FILL; try { typ.setSelectionRange(FILL.length, FILL.length); } catch {} }
resetTyp();
$("kbd").onclick = () => { resetTyp(); typ.focus(); };
typ.addEventListener("focus", resetTyp);
typ.addEventListener("beforeinput", (e) => {
  if (e.inputType === "deleteContentBackward") { send("k Backspace"); e.preventDefault(); resetTyp(); }
  else if (e.inputType === "insertLineBreak" || e.inputType === "insertParagraph") { send("k Enter"); e.preventDefault(); }
});
typ.addEventListener("input", () => {
  const v = typ.value;
  if (v.length < FILL.length) {
    for (let i = v.length; i < FILL.length; i++) send("k Backspace");   // the delete got through anyway
  } else {
    const text = v.split("\u2063").join("");
    if (text) send("t " + text);
  }
  resetTyp();
});
typ.addEventListener("keydown", (e) => { if (e.key === "Enter") { send("k Enter"); e.preventDefault(); } });
document.querySelectorAll("[data-k]").forEach(b => b.addEventListener("click", () => send("k " + b.dataset.k)));

// Touchpad.
const TAP_MS = 250, DOUBLE_MS = 350, SLOP = 10;
let touches = {}, moved = false, startT = 0, maxFingers = 0;
let lastTap = { t: 0, fingers: 0 }, dragging = false, pendingDouble = false;
// After a one-finger double tap: its click waits here for a possible third tap.
let clickTimer = 0, tripleArmed = false, tripleTouch = false;
function flushClick() { if (clickTimer) { clearTimeout(clickTimer); clickTimer = 0; send("c l"); } tripleArmed = false; }
let acc = { x: 0, y: 0, w: 0 };
const pad = document.body;
function inBar(e) { return e.target.closest("#bar, #keys, #start, #menu"); }
pad.addEventListener("touchstart", (e) => {
  if (inBar(e)) return;
  e.preventDefault();
  for (const t of e.changedTouches) touches[t.identifier] = { x: t.clientX, y: t.clientY, x0: t.clientX, y0: t.clientY };
  const n = Object.keys(touches).length;
  if (n === 1 || maxFingers === 0) { moved = false; startT = performance.now(); maxFingers = 0; }
  maxFingers = Math.max(maxFingers, n);
  if (n === 1 && tripleArmed && clickTimer) {         // third tap started: hold the click
    clearTimeout(clickTimer); clickTimer = 0; tripleArmed = false; tripleTouch = true;
  } else if (n > 1 && tripleTouch) {
    tripleTouch = false; send("c l");                  // not a triple tap after all
  } else {
    flushClick();
  }
  pendingDouble = !tripleTouch && n === 1 && performance.now() - lastTap.t < DOUBLE_MS && lastTap.fingers === 1;
}, { passive: false });
pad.addEventListener("touchmove", (e) => {
  if (inBar(e)) return;
  e.preventDefault();
  const n = Object.keys(touches).length;
  let dx = 0, dy = 0;
  for (const t of e.changedTouches) {
    const p = touches[t.identifier]; if (!p) continue;
    dx += t.clientX - p.x; dy += t.clientY - p.y; p.x = t.clientX; p.y = t.clientY;
    if (Math.hypot(t.clientX - p.x0, t.clientY - p.y0) > SLOP) moved = true;
  }
  if (n === 1) {
    if (pendingDouble && moved && !dragging) { dragging = true; send("b l down"); }
    const speed = Math.hypot(dx, dy);
    const gain = 1.6 + Math.min(speed / 12, 2.5);   // pointer acceleration
    acc.x += dx * gain; acc.y += dy * gain;
    const ix = Math.trunc(acc.x), iy = Math.trunc(acc.y);
    if (ix || iy) { send(`m ${ix} ${iy}`); acc.x -= ix; acc.y -= iy; }
  } else if (n === 2) {
    acc.w += dy / 2;
    const notches = Math.trunc(acc.w / 15);
    if (notches) { send(`w ${-notches * 120} 0`); acc.w -= notches * 15; }
  }
}, { passive: false });
pad.addEventListener("touchend", end, { passive: false });
pad.addEventListener("touchcancel", end, { passive: false });
function end(e) {
  if (inBar(e)) return;
  e.preventDefault();
  for (const t of e.changedTouches) delete touches[t.identifier];
  if (Object.keys(touches).length) return;
  const now = performance.now();
  if (dragging) { send("b l up"); dragging = false; lastTap = { t: 0, fingers: 0 }; return; }
  const isTap = !moved && now - startT < TAP_MS;
  if (tripleTouch) {                                    // the touch after a double tap
    tripleTouch = false;
    send("c l"); if (isTap) send("c l");                // triple tap = double click
    lastTap = { t: 0, fingers: 0 }; maxFingers = 0; return;
  }
  if (!isTap) { lastTap = { t: 0, fingers: 0 }; return; }
  if (now - lastTap.t < DOUBLE_MS && lastTap.fingers === maxFingers) {
    if (maxFingers >= 2) send("c r");                   // two-finger double tap = right click
    else {                                              // double tap = click, unless a third tap follows
      tripleArmed = true;
      clickTimer = setTimeout(() => { clickTimer = 0; tripleArmed = false; send("c l"); }, DOUBLE_MS);
    }
    lastTap = { t: 0, fingers: 0 };
  } else {
    lastTap = { t: now, fingers: maxFingers };  // single tap: wait for the second one
  }
  maxFingers = 0;
}

// Screen view: the picture of what is streamed, refreshed as fast as the PC
// answers (at most 10 per second), full screen; the touchpad gestures stay the
// same on it. The menu button shows / hides the bars on top of the picture.
var screenOn = false;
const view = $("view"), shot = $("shot");
let shotUrl = null, shotRunning = false;
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
function layout() {
  const bars = document.body.classList.contains("bars");
  $("menu").style.top = bars ? ($("bar").offsetHeight + 8) + "px" : "";
  $("menu").textContent = bars ? "✕ Hide" : "☰ Menu";
}
window.addEventListener("resize", layout);
$("menu").onclick = () => { document.body.classList.toggle("bars"); layout(); };
async function shotLoop() {
  if (shotRunning) return;
  shotRunning = true;
  while (screenOn && !document.hidden) {
    const t0 = performance.now();
    try {
      const max = Math.min(1920, Math.round(Math.max(view.clientWidth, view.clientHeight) * (window.devicePixelRatio || 1)));
      const r = await fetch("/api/screen?max=" + max, { cache: "no-store" });
      if (r.ok) {
        const u = URL.createObjectURL(await r.blob());
        await new Promise(res => { shot.onload = shot.onerror = res; shot.src = u; });
        if (shotUrl) URL.revokeObjectURL(shotUrl);
        shotUrl = u;
        $("nopic").style.display = "none";
      } else {
        if (r.status === 401) { shotRunning = false; return location.reload(); }
        $("nopic").style.display = "flex";
        await sleep(1000);
      }
    } catch { await sleep(1000); }
    const dt = performance.now() - t0;
    if (dt < 100) await sleep(100 - dt);
  }
  shotRunning = false;
}
$("scr").onclick = () => {
  screenOn = !screenOn;
  document.body.classList.toggle("screen", screenOn);
  document.body.classList.remove("bars");
  $("scr").classList.toggle("on", screenOn);
  layout();
  try { if (screenOn) screen.orientation.lock("landscape").catch(() => {}); else screen.orientation.unlock(); } catch {}
  if (screenOn) shotLoop();
};
document.addEventListener("visibilitychange", () => { if (!document.hidden && screenOn) shotLoop(); });
</script>
</body>
</html>
"##
);

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(ip: IpAddr, port: u16, line: &str) -> Option<String> {
        let mut s = tokio::time::timeout(std::time::Duration::from_secs(3), TcpStream::connect((ip, port))).await.ok()?.ok()?;
        s.write_all(format!("{line} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes()).await.ok()?;
        let mut r = String::new();
        s.read_to_string(&mut r).await.ok()?;
        Some(r)
    }

    /// The network switch works at once, both ways, with connections open.
    #[tokio::test]
    async fn network_switch_applies_at_once() {
        let dir = std::env::temp_dir().join(format!("slh-lan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let status = SharedStatus::default();
        let (pins, _p) = mpsc::unbounded_channel();
        let (commands, _c) = mpsc::unbounded_channel();
        let (inject, _i) = mpsc::unbounded_channel();
        let (sessions, _s) = mpsc::unbounded_channel();
        let (lan_switch, switch) = mpsc::unbounded_channel();
        let store = steamlink_net::store::Store::load_or_create(dir.join("state.json")).unwrap();
        let info = steamlink_net::discovery::HostInfo::new("test".into(), 1);
        let prefs = Arc::new(Mutex::new(PrefsFile::load(dir.join("settings.json"))));
        let panel = Panel {
            status: status.clone(),
            pins,
            commands,
            inject,
            prefs: prefs.clone(),
            host: Arc::new(HostContext { info: Mutex::new(info), store: Mutex::new(store), sessions, status }),
            access: Arc::new(Mutex::new(Access::load(dir.join("access.json")))),
            port,
            lan: false,
            lan_switch,
            quit: Default::default(),
            tls: None,
        };
        let ca = dir.join("ca.json");
        tokio::spawn(serve(false, switch, move || crate::tls::setup(ca.clone(), "test", &lan_ips()), panel));
        let here: IpAddr = [127, 0, 0, 1].into();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let mut held = Vec::new();
        for on in [true, false, true, true, false] {
            held.push(TcpStream::connect((here, port)).await.unwrap());
            let r = get(here, port, &format!("POST /api/weblan?on={}", on as u8)).await.unwrap();
            assert!(r.starts_with("HTTP/1.1 200"), "{r}");
            assert_eq!(prefs.lock().unwrap().prefs.web_lan, Some(on));
            let r = get(here, port, "GET /api/status").await.unwrap();
            assert!(r.contains(&format!("\"lan\":{on}")), "{r}");
            assert_eq!(r.contains("\"tls_fingerprint\":null"), !on);
            for ip in lan_ips() {
                assert_eq!(get(ip, port, "GET /api/status").await.is_some(), on, "{ip}");
            }
        }
    }
}
