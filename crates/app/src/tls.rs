//! HTTPS for the control panel with our own certificate authority.
//!
//! * The CA is made once (ECDSA P-256, 10 years) and kept in `panel-ca.json`
//!   next to `state.json` (its key never leaves the PC). The phone installs
//!   the CA certificate once (`/ca.crt`) and from then on trusts the panel.
//! * The CA is only good for home network addresses and this PC's own names
//!   (name constraints), so its key could not be used to imitate web sites. A
//!   CA made before 0.2 has no such limit and is kept, because phones trust it;
//!   delete `panel-ca.json` to get a new one (phones install it again).
//! * The server certificate is made fresh at every start for this PC's
//!   current addresses (all IPv4 addresses, 127.0.0.1, localhost, the
//!   computer name), 800 days, serverAuth: what iOS asks of certificates
//!   from a user-installed CA (at most 825 days, SAN, EKU).
//! * HTTP and HTTPS share the panel port: a TLS ClientHello starts with 0x16.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, NameConstraints, SanType,
};
use serde::{Deserialize, Serialize};
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

#[derive(Serialize, Deserialize)]
struct CaFile {
    /// Common name of the CA (the issuer name of every server certificate).
    cn: String,
    cert_pem: String,
    /// The DNS names the CA is limited to (None = made without limits).
    #[serde(default)]
    names: Option<Vec<String>>,
    key_pem: String,
}

pub struct Tls {
    pub acceptor: TlsAcceptor,
    /// The CA certificate, DER (what phones download and install).
    pub ca_der: Vec<u8>,
    /// SHA-256 of `ca_der`, "AB12 CD34 ..." (to compare on the phone).
    pub fingerprint: String,
}

/// Civil date (y, m, d) of a day count since 1970-01-01 (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m, d)
}

/// Valid from yesterday (clock skew) for `days` days.
fn set_validity(p: &mut CertificateParams, days: i64) {
    let today = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400) as i64;
    let (y, m, d) = civil(today - 1);
    p.not_before = rcgen::date_time_ymd(y, m, d);
    let (y, m, d) = civil(today + days);
    p.not_after = rcgen::date_time_ymd(y, m, d);
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()
}

/// Addresses a home network, a VPN overlay (100.64/10) or the PC itself uses.
const LOCAL_NETS: [([u8; 4], u8); 6] =
    [([10, 0, 0, 0], 8), ([172, 16, 0, 0], 12), ([192, 168, 0, 0], 16), ([100, 64, 0, 0], 10), ([169, 254, 0, 0], 16), ([127, 0, 0, 0], 8)];

fn is_local_net(ip: &IpAddr) -> bool {
    let IpAddr::V4(ip) = ip else { return false };
    LOCAL_NETS.iter().any(|&(net, bits)| (u32::from(*ip) ^ u32::from_be_bytes(net)) >> (32 - bits as u32) == 0)
}

/// The names this PC goes by.
fn dns_names(hostname: &str) -> Vec<String> {
    let mut dns = vec!["localhost".to_owned()];
    let host = hostname.trim().to_ascii_lowercase();
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        dns.push(host.clone());
        dns.push(format!("{host}.local"));
    }
    dns
}

fn ca_params(cn: &str) -> CertificateParams {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    dn.push(DnType::OrganizationName, "steamlink-host");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p
}

fn load_or_create_ca(path: &PathBuf, hostname: &str) -> Result<CaFile, String> {
    if let Some(ca) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<CaFile>(&b).ok()) {
        steamlink_net::store::restrict(path);
        return Ok(ca);
    }
    let key = KeyPair::generate().map_err(|e| e.to_string())?;
    let cn = format!("steamlink-host CA ({hostname})");
    let mut p = ca_params(&cn);
    set_validity(&mut p, 3650);
    let names = dns_names(hostname);
    p.name_constraints = Some(NameConstraints {
        permitted_subtrees: LOCAL_NETS
            .iter()
            .map(|&(net, bits)| GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix(net, bits)))
            .chain(names.iter().cloned().map(GeneralSubtree::DnsName))
            .collect(),
        excluded_subtrees: Vec::new(),
    });
    let cert = p.self_signed(&key).map_err(|e| e.to_string())?;
    let ca = CaFile { cn, names: Some(names), cert_pem: cert.pem(), key_pem: key.serialize_pem() };
    let json = serde_json::to_vec_pretty(&ca).map_err(|e| e.to_string())?;
    steamlink_net::store::write_private(path, &json).map_err(|e| e.to_string())?;
    info!(path = %path.display(), "made the control panel's certificate authority");
    Ok(ca)
}

impl Tls {
    /// `path`: where the CA is kept; `names`: the computer name(s); `ips`: this PC's addresses.
    pub fn load_or_create(path: PathBuf, hostname: &str, ips: &[IpAddr]) -> Result<Arc<Self>, String> {
        let ca = load_or_create_ca(&path, hostname)?;
        let ca_key = KeyPair::from_pem(&ca.key_pem).map_err(|e| format!("CA key: {e}"))?;
        let ca_der = pem_to_der(&ca.cert_pem).ok_or("CA certificate unreadable")?;
        let issuer = Issuer::new(ca_params(&ca.cn), ca_key);

        let mut p = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, format!("steamlink-host ({hostname})"));
        p.distinguished_name = dn;
        let mut sans: Vec<SanType> = vec![SanType::IpAddress([127, 0, 0, 1].into())];
        sans.extend(ips.iter().copied().filter(|ip| !ip.is_loopback() && (ca.names.is_none() || is_local_net(ip))).map(SanType::IpAddress));
        // A name outside the CA's limits would make the whole certificate invalid
        // (the PC may have been renamed since).
        for d in dns_names(hostname).into_iter().filter(|d| ca.names.as_ref().is_none_or(|n| n.contains(d))) {
            if let Ok(name) = d.try_into() {
                sans.push(SanType::DnsName(name));
            }
        }
        p.subject_alt_names = sans;
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.use_authority_key_identifier_extension = true;
        set_validity(&mut p, 800);
        let key = KeyPair::generate().map_err(|e| e.to_string())?;
        let cert = p.signed_by(&key, &issuer).map_err(|e| e.to_string())?;

        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let chain = vec![cert.der().clone(), CertificateDer::from(ca_der.clone())];
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        // ring: pure Rust + C, builds everywhere without CMake/NASM (aws-lc-rs would add
        // post-quantum key exchange, not needed for a panel on the home network).
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(chain, key_der)
            .map_err(|e| e.to_string())?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];

        let hex = steamlink_net::store::to_hex(&steamlink_net::crypto::sha256(&ca_der)).to_uppercase();
        let fingerprint = hex.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ");
        Ok(Arc::new(Self { acceptor: TlsAcceptor::from(Arc::new(config)), ca_der, fingerprint }))
    }
}

/// Make the TLS setup, or log why the panel stays on plain HTTP.
pub fn setup(path: PathBuf, hostname: &str, ips: &[IpAddr]) -> Option<Arc<Tls>> {
    match Tls::load_or_create(path, hostname, ips) {
        Ok(t) => {
            info!(fingerprint = %t.fingerprint, "control panel HTTPS ready");
            Some(t)
        }
        Err(e) => {
            warn!("no HTTPS for the control panel: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_819), (2027, 1, 1));
        assert_eq!(civil(19_782), (2024, 2, 29));
    }

    #[test]
    fn local_networks() {
        for (ip, local) in [("192.168.1.5", true), ("172.31.0.1", true), ("172.32.0.1", false), ("100.100.1.1", true), ("8.8.8.8", false)] {
            assert_eq!(is_local_net(&ip.parse().unwrap()), local, "{ip}");
        }
    }

    #[test]
    fn makes_a_working_server_config() {
        let dir = std::env::temp_dir().join(format!("slh-tls-test-{}", steamlink_net::store::to_hex(&steamlink_net::crypto::random_32()[..4])));
        let path = dir.join("panel-ca.json");
        let a = Tls::load_or_create(path.clone(), "Test-PC", &[[192, 168, 1, 10].into()]).unwrap();
        // The CA is kept: a second start serves the same CA certificate.
        let b = Tls::load_or_create(path, "Test-PC", &[[192, 168, 1, 11].into()]).unwrap();
        assert_eq!(a.ca_der, b.ca_der);
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.fingerprint.split(' ').count(), 16);
    }
}
