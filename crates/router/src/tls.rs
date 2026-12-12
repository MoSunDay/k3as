//! Optional Ingress TLS/WSS termination material & rustls acceptor (TODO **05-4**).
//!
//! Shares the exact `ring` + `rustls 0.23` + `tokio-rustls 0.26` + `rcgen 0.13` stack
//! already pinned by `crates/apiserver` (Q47). Forces ALPN `["http/1.1"]` so both
//! HTTPS and WebSocket (`wss://` HTTP 101 upgrade) work seamlessly over TLS.
#![forbid(unsafe_code)]

use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};

/// Handshake deadline on each accepted TLS connection.
pub(crate) const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Immutable configuration for the optional Ingress TLS listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngressTlsConfig {
    pub listen: SocketAddr,
    pub cert_dir: PathBuf,
    pub sans: Vec<String>,
}

/// PEM bundle for Ingress TLS termination (`ca.crt`, `tls.crt`, `tls.key`).
#[derive(Clone, Debug)]
pub struct IngressTlsMaterial {
    pub ca_pem: String,
    pub cert_pem: String,
    pub key_pem: String,
}

fn io_err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year as i32, m as u8, d as u8)
}

fn apply_ten_year_validity(params: &mut CertificateParams) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1_704_067_200);
    let today = secs.div_euclid(86_400);
    let (by, bm, bd) = civil_from_days(today - 1);
    let (ay, am, mut ad) = civil_from_days(today);
    if am == 2 && ad == 29 {
        ad = 28;
    }
    params.not_before = rcgen::date_time_ymd(by, bm, bd);
    params.not_after = rcgen::date_time_ymd(ay + 10, am, ad);
}

fn build_ca_params() -> std::io::Result<CertificateParams> {
    let mut p = CertificateParams::new(Vec::new()).map_err(io_err)?;
    apply_ten_year_validity(&mut p);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "k3as-router-ca");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];
    p.use_authority_key_identifier_extension = true;
    Ok(p)
}

fn sign_leaf(
    ca_cert: &Certificate,
    ca_key: &KeyPair,
    extra_sans: &[String],
) -> std::io::Result<(String, String)> {
    let leaf_key = KeyPair::generate().map_err(io_err)?;
    let mut sans = vec![
        SanType::DnsName(rcgen::Ia5String::try_from("localhost").expect("ascii")),
        SanType::IpAddress("127.0.0.1".parse::<IpAddr>().expect("ip")),
    ];
    for raw in extra_sans {
        for item in raw.split(',') {
            let t = item.trim();
            if t.is_empty() {
                continue;
            }
            match t.parse::<IpAddr>() {
                Ok(ip) => sans.push(SanType::IpAddress(ip)),
                Err(_) => sans.push(SanType::DnsName(
                    rcgen::Ia5String::try_from(t).map_err(io_err)?,
                )),
            }
        }
    }
    let mut p = CertificateParams::new(Vec::new()).map_err(io_err)?;
    apply_ten_year_validity(&mut p);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "k3as-router-ingress");
    p.distinguished_name = dn;
    p.subject_alt_names = sans;
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.use_authority_key_identifier_extension = true;
    let leaf = p.signed_by(&leaf_key, ca_cert, ca_key).map_err(io_err)?;
    Ok((leaf.pem(), leaf_key.serialize_pem()))
}

fn sans_fingerprint(extra_sans: &[String]) -> String {
    let mut list: Vec<String> = extra_sans
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    list.sort();
    list.dedup();
    list.join("\n")
}

fn write_mode(path: &Path, content: &str, mode: u32) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Load persisted TLS certs from `cert_dir` (honoring custom `tls.crt`/`tls.key` when
/// `tls.sans` is absent), or mint a persistent self-signed CA + leaf covering `extra_sans`.
pub fn load_or_generate_ingress_tls(
    cert_dir: &Path,
    extra_sans: &[String],
) -> std::io::Result<IngressTlsMaterial> {
    std::fs::create_dir_all(cert_dir)?;
    let _ = std::fs::set_permissions(cert_dir, std::fs::Permissions::from_mode(0o700));
    let (ca_crt, ca_key, tls_crt, tls_key, sans_file) = (
        cert_dir.join("ca.crt"),
        cert_dir.join("ca.key"),
        cert_dir.join("tls.crt"),
        cert_dir.join("tls.key"),
        cert_dir.join("tls.sans"),
    );
    let wanted = sans_fingerprint(extra_sans);

    // Custom user cert mode (tls.crt + tls.key present without auto-managed tls.sans).
    if !sans_file.exists() {
        if let (Ok(cert_pem), Ok(key_pem)) = (
            std::fs::read_to_string(&tls_crt),
            std::fs::read_to_string(&tls_key),
        ) {
            let ca_pem = std::fs::read_to_string(&ca_crt).unwrap_or_default();
            let mat = IngressTlsMaterial {
                ca_pem,
                cert_pem,
                key_pem,
            };
            if build_tls_acceptor(&mat).is_ok() {
                return Ok(mat);
            }
        }
    }

    // Fast path: persisted CA + leaf matching requested SANs.
    if let (Ok(ca_pem), Ok(cert_pem), Ok(key_pem), Ok(saved)) = (
        std::fs::read_to_string(&ca_crt),
        std::fs::read_to_string(&tls_crt),
        std::fs::read_to_string(&tls_key),
        std::fs::read_to_string(&sans_file),
    ) {
        if saved == wanted {
            let mat = IngressTlsMaterial {
                ca_pem,
                cert_pem,
                key_pem,
            };
            if build_tls_acceptor(&mat).is_ok() {
                return Ok(mat);
            }
        }
    }

    // Re-sign leaf under persisted CA when SANs changed.
    if let (Ok(ca_pem), Ok(ca_key_pem)) = (
        std::fs::read_to_string(&ca_crt),
        std::fs::read_to_string(&ca_key),
    ) {
        if let Ok(key) = KeyPair::from_pem(&ca_key_pem) {
            if let Ok(ca) = build_ca_params()?.self_signed(&key) {
                let (cert_pem, key_pem) = sign_leaf(&ca, &key, extra_sans)?;
                write_mode(&tls_crt, &cert_pem, 0o644)?;
                write_mode(&tls_key, &key_pem, 0o600)?;
                write_mode(&sans_file, &wanted, 0o644)?;
                return Ok(IngressTlsMaterial {
                    ca_pem,
                    cert_pem,
                    key_pem,
                });
            }
        }
    }

    // First boot: mint persistent CA + leaf.
    let key = KeyPair::generate().map_err(io_err)?;
    let ca = build_ca_params()?.self_signed(&key).map_err(io_err)?;
    let (ca_pem, ca_key_pem) = (ca.pem(), key.serialize_pem());
    let (cert_pem, key_pem) = sign_leaf(&ca, &key, extra_sans)?;
    write_mode(&ca_crt, &ca_pem, 0o644)?;
    write_mode(&ca_key, &ca_key_pem, 0o600)?;
    write_mode(&tls_crt, &cert_pem, 0o644)?;
    write_mode(&tls_key, &key_pem, 0o600)?;
    write_mode(&sans_file, &wanted, 0o644)?;
    Ok(IngressTlsMaterial {
        ca_pem,
        cert_pem,
        key_pem,
    })
}

/// Build a `tokio-rustls` acceptor with HTTP/1.1 ALPN so HTTPS + WSS both work natively.
pub fn build_tls_acceptor(mat: &IngressTlsMaterial) -> std::io::Result<tokio_rustls::TlsAcceptor> {
    let certs: Vec<_> = rustls_pemfile::certs(&mut mat.cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| io_err(format!("parse router cert PEM: {e}")))?;
    let key = rustls_pemfile::private_key(&mut mat.key_pem.as_bytes())
        .map_err(|e| io_err(format!("parse router key PEM: {e}")))?
        .ok_or_else(|| io_err("router key PEM contains no private key"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io_err(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io_err(format!("rustls single cert: {e}")))?;
    // HTTP/1.1 ALPN preserves HTTP 101 WebSocket upgrades (openrusty ws rejects HTTP/2).
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
}
