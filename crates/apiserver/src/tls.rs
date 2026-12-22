//! Serving-side TLS for the API surface (TODO **T1.3a**, decision **Q47**).
//!
//! Opt-in only: without `--tls-san` the server binds the exact same h2c
//! listener as before (Q11 revised by Q47 — cleartext stays the DEFAULT;
//! TLS is additive). With `--tls-san`, [`load_or_generate_self_signed`] loads
//! or mints a persistent self-signed CA + a serving certificate whose SAN list
//! is the flag values (IPs and DNS names auto-detected) plus the conventional
//! `localhost` entries, and [`acceptor`] turns the PEM pair into a tokio-rustls
//! acceptor for the axum serve branch.
//!
//! Single rustls stack for the control plane (Q47 LOCKED): direct rustls
//! dependency with the ring CryptoProvider — the same provider openrusty
//! pins — so no dual-provider process panic is possible.

use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};

/// Upper bound on in-flight TLS handshakes (prevents one stalled TCP client
/// from starving or exhausting the API listener).
const MAX_CONCURRENT_HANDSHAKES: usize = 64;
/// Per-connection TLS handshake deadline.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// PEM material for one serving setup: leaf cert + key + the CA cert that
/// signed it (clients trust `ca_pem`; k3s writes the same bytes to
/// `<data-dir>/server/tls/client-ca.crt`).
pub struct TlsMaterial {
    pub cert_pem: String,
    pub key_pem: String,
    pub ca_pem: String,
}

/// The configured acceptor handed to [`crate::serve`].
pub struct TlsAcceptor {
    inner: tokio_rustls::TlsAcceptor,
}

impl TlsAcceptor {
    pub(crate) fn inner(&self) -> tokio_rustls::TlsAcceptor {
        self.inner.clone()
    }
}

/// Convert days since 1970-01-01 to civil `(year, month, day)` (Howard Hinnant algorithm).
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

/// Ten-year validity window anchored to wall-clock UTC (`now - 1 day` to
/// `now + 10 years`) instead of rcgen's `1975..4096` default.
fn apply_ten_year_validity(params: &mut CertificateParams) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1_704_067_200); // 2024-01-01 fallback if clock is pre-epoch
    let today_days = secs.div_euclid(86_400);
    let (by, bm, bd) = civil_from_days(today_days - 1);
    let (ay, am, mut ad) = civil_from_days(today_days);
    let expiry_year = ay + 10;
    if am == 2 && ad == 29 {
        ad = 28;
    }
    params.not_before = rcgen::date_time_ymd(by, bm, bd);
    params.not_after = rcgen::date_time_ymd(expiry_year, am, ad);
}

fn build_ca_params() -> std::io::Result<CertificateParams> {
    let mut ca_params = CertificateParams::new(Vec::new()).map_err(io_err)?;
    apply_ten_year_validity(&mut ca_params);
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "init-pro-ca");
    ca_params.distinguished_name = ca_dn;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];
    ca_params.use_authority_key_identifier_extension = true;
    Ok(ca_params)
}

fn sign_leaf(
    ca_cert: &Certificate,
    ca_key: &KeyPair,
    extra_sans: &[String],
) -> std::io::Result<(String, String)> {
    let leaf_key = KeyPair::generate().map_err(io_err)?;
    let mut sans: Vec<SanType> = vec![
        SanType::DnsName(rcgen::Ia5String::try_from("localhost").expect("ascii dns name")),
        SanType::IpAddress("127.0.0.1".parse::<IpAddr>().expect("literal ip")),
    ];
    for entry in extra_sans {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed.parse::<IpAddr>() {
            Ok(ip) => sans.push(SanType::IpAddress(ip)),
            Err(_) => sans.push(SanType::DnsName(
                rcgen::Ia5String::try_from(trimmed).map_err(io_err)?,
            )),
        }
    }
    let mut leaf_params = CertificateParams::new(Vec::new()).map_err(io_err)?;
    apply_ten_year_validity(&mut leaf_params);
    let mut leaf_dn = DistinguishedName::new();
    leaf_dn.push(DnType::CommonName, "init-pro-serving");
    leaf_params.distinguished_name = leaf_dn;
    leaf_params.subject_alt_names = sans;
    leaf_params.is_ca = IsCa::ExplicitNoCa;
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // RFC 5280 / OpenSSL 3.2+ (Python 3.13 VERIFY_X509_STRICT) requires
    // Authority Key Identifier on leaf certs signed by a CA.
    leaf_params.use_authority_key_identifier_extension = true;
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, ca_cert, ca_key)
        .map_err(io_err)?;
    Ok((leaf_cert.pem(), leaf_key.serialize_pem()))
}

fn normalize_sans_fingerprint(extra_sans: &[String]) -> String {
    let mut entries: Vec<String> = extra_sans
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    entries.sort();
    entries.dedup();
    entries.join("\n")
}

fn write_file_mode(path: &Path, content: &str, mode: u32) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Mint a self-signed CA + a serving cert covering `extra_sans`
/// (each entry an IP or a DNS name) plus `localhost`/`127.0.0.1`.
///
/// Ten-year validity, single CN (`init-pro-ca` / `init-pro-serving`):
/// the supported-subset posture (Q59) — no rotation, no renewal
/// (that is T3.3 bootstrap/rotation territory).
pub fn generate_self_signed(extra_sans: &[String]) -> std::io::Result<TlsMaterial> {
    let ca_key = KeyPair::generate().map_err(io_err)?;
    let ca_cert = build_ca_params()?.self_signed(&ca_key).map_err(io_err)?;
    let (cert_pem, key_pem) = sign_leaf(&ca_cert, &ca_key, extra_sans)?;
    Ok(TlsMaterial {
        cert_pem,
        key_pem,
        ca_pem: ca_cert.pem(),
    })
}

/// Load persisted TLS material from `tls_dir`, or generate and persist a fresh
/// CA + leaf certificate on first start.
///
/// Restart stability: the CA cert (`server-ca.crt`) and private key
/// (`server-ca.key`, mode `0600`) survive restarts so existing kubeconfigs and
/// agents keep validating the server without trust breakage. If `--tls-san`
/// changes across restarts, the existing CA signs a fresh serving leaf
/// (`serving.crt` + `serving.key`, mode `0600`) and updates `serving.sans`.
pub fn load_or_generate_self_signed(
    tls_dir: &Path,
    extra_sans: &[String],
) -> std::io::Result<TlsMaterial> {
    std::fs::create_dir_all(tls_dir)?;
    let _ = std::fs::set_permissions(tls_dir, std::fs::Permissions::from_mode(0o700));

    let ca_cert_path = tls_dir.join("server-ca.crt");
    let ca_key_path = tls_dir.join("server-ca.key");
    let cert_path = tls_dir.join("serving.crt");
    let key_path = tls_dir.join("serving.key");
    let sans_path = tls_dir.join("serving.sans");
    let wanted_sans = normalize_sans_fingerprint(extra_sans);

    // Fast path: reuse both persisted CA and leaf when SANs match and PEMs parse.
    if let (Ok(ca_pem), Ok(cert_pem), Ok(key_pem), Ok(saved_sans)) = (
        std::fs::read_to_string(&ca_cert_path),
        std::fs::read_to_string(&cert_path),
        std::fs::read_to_string(&key_path),
        std::fs::read_to_string(&sans_path),
    ) {
        if saved_sans == wanted_sans {
            let mat = TlsMaterial {
                cert_pem,
                key_pem,
                ca_pem,
            };
            if acceptor(&mat).is_ok() {
                return Ok(mat);
            }
        }
    }

    // Re-sign leaf under the persisted CA when SANs changed (or leaf was missing).
    if let (Ok(ca_pem), Ok(ca_key_pem)) = (
        std::fs::read_to_string(&ca_cert_path),
        std::fs::read_to_string(&ca_key_path),
    ) {
        if let Ok(ca_key) = KeyPair::from_pem(&ca_key_pem) {
            if let Ok(ca_issuer) = build_ca_params()?.self_signed(&ca_key) {
                let (cert_pem, key_pem) = sign_leaf(&ca_issuer, &ca_key, extra_sans)?;
                write_file_mode(&cert_path, &cert_pem, 0o644)?;
                write_file_mode(&key_path, &key_pem, 0o600)?;
                write_file_mode(&sans_path, &wanted_sans, 0o644)?;
                return Ok(TlsMaterial {
                    cert_pem,
                    key_pem,
                    ca_pem,
                });
            }
        }
    }

    // First run (or corrupt CA files): mint a fresh CA + leaf and persist both.
    let ca_key = KeyPair::generate().map_err(io_err)?;
    let ca_cert = build_ca_params()?.self_signed(&ca_key).map_err(io_err)?;
    let ca_pem = ca_cert.pem();
    let ca_key_pem = ca_key.serialize_pem();
    let (cert_pem, key_pem) = sign_leaf(&ca_cert, &ca_key, extra_sans)?;

    write_file_mode(&ca_cert_path, &ca_pem, 0o644)?;
    write_file_mode(&ca_key_path, &ca_key_pem, 0o600)?;
    write_file_mode(&cert_path, &cert_pem, 0o644)?;
    write_file_mode(&key_path, &key_pem, 0o600)?;
    write_file_mode(&sans_path, &wanted_sans, 0o644)?;

    Ok(TlsMaterial {
        cert_pem,
        key_pem,
        ca_pem,
    })
}

/// Build the serving acceptor from a PEM cert/key pair (ring provider,
/// TLS 1.2+1.3, no client-auth — bearer tokens are the T1.3a authn face).
pub fn acceptor(material: &TlsMaterial) -> std::io::Result<TlsAcceptor> {
    let certs: Vec<_> = rustls_pemfile::certs(&mut material.cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| std::io::Error::other(format!("parse serving cert PEM: {e}")))?;
    let key = rustls_pemfile::private_key(&mut material.key_pem.as_bytes())
        .map_err(|e| std::io::Error::other(format!("parse serving key PEM: {e}")))?
        .ok_or_else(|| std::io::Error::other("serving key PEM contains no key"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| std::io::Error::other(format!("tls protocol versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| std::io::Error::other(format!("tls serving cert: {e}")))?;
    Ok(TlsAcceptor {
        inner: tokio_rustls::TlsAcceptor::from(Arc::new(config)),
    })
}

fn io_err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(format!("tls material generation: {e}"))
}

/// axum [`Listener`](axum::serve::Listener) adapter for the TLS branch of
/// [`crate::serve`]: accepts TCP connections in a background task and runs
/// bounded, timeout-capped TLS handshakes concurrently so one stalled client
/// can never head-of-line block other TLS clients.
pub struct TlsListener {
    rx: tokio::sync::mpsc::Receiver<(
        tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        std::net::SocketAddr,
    )>,
    local_addr: Result<std::net::SocketAddr, (std::io::ErrorKind, String)>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl TlsListener {
    pub(crate) fn new(tcp: tokio::net::TcpListener, acceptor: TlsAcceptor) -> Self {
        let local_addr = tcp.local_addr().map_err(|e| (e.kind(), e.to_string()));
        let tls = acceptor.inner();
        let (tx, rx) = tokio::sync::mpsc::channel(MAX_CONCURRENT_HANDSHAKES);
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
        let accept_task = tokio::spawn(async move {
            loop {
                let permit = match sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                match tcp.accept().await {
                    Ok((stream, addr)) => {
                        let _ = stream.set_nodelay(true);
                        let tls = tls.clone();
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, tls.accept(stream))
                                .await
                            {
                                Ok(Ok(tls_stream)) => {
                                    let _ = tx.send((tls_stream, addr)).await;
                                }
                                Ok(Err(e)) => {
                                    tracing::debug!(
                                        target: "init-pro",
                                        error = %e,
                                        "tls handshake failed"
                                    );
                                }
                                Err(_) => {
                                    tracing::debug!(
                                        target: "init-pro",
                                        peer = %addr,
                                        timeout_secs = TLS_HANDSHAKE_TIMEOUT.as_secs(),
                                        "tls handshake timed out"
                                    );
                                }
                            }
                        });
                    }
                    Err(e) => {
                        drop(permit);
                        tracing::warn!(target: "init-pro", error = %e, "tcp accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });
        Self {
            rx,
            local_addr,
            accept_task,
        }
    }
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(accepted) => accepted,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.local_addr
            .clone()
            .map_err(|(kind, msg)| std::io::Error::new(kind, msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::Listener as _;

    #[test]
    fn generated_pair_builds_an_acceptor() {
        let material = generate_self_signed(&["k3as-server".to_string()]).expect("material");
        assert!(material.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(material.key_pem.contains("BEGIN PRIVATE KEY"));
        assert!(material.ca_pem.contains("BEGIN CERTIFICATE"));
        acceptor(&material).expect("acceptor builds");
    }

    #[test]
    fn sans_deduplicate_literal_entries() {
        // Duplicate entries (flag value == built-in localhost) must not
        // panic rcgen — SAN lists may repeat; the acceptor still builds.
        let material =
            generate_self_signed(&["localhost".to_string()]).expect("material with dup SAN");
        acceptor(&material).expect("acceptor builds");
    }

    fn build_client_connector(ca_pem: &str) -> tokio_rustls::TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        let ca_certs: Vec<_> = rustls_pemfile::certs(&mut ca_pem.as_bytes())
            .collect::<Result<_, _>>()
            .expect("parse ca");
        for cert in ca_certs {
            roots.add(cert).expect("add root");
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
    }

    #[tokio::test]
    async fn stalled_tcp_client_does_not_block_tls_handshake() {
        let material = generate_self_signed(&["localhost".to_string()]).expect("material");
        let acc = acceptor(&material).expect("acceptor");
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = tcp.local_addr().expect("addr");
        let mut listener = TlsListener::new(tcp, acc);

        // Open a slowloris TCP client that sends zero TLS bytes and stays open.
        let _stalled = tokio::net::TcpStream::connect(addr)
            .await
            .expect("stalled connect");

        // A real TLS client connecting afterwards must complete immediately.
        let connector = build_client_connector(&material.ca_pem);
        let client_fut = async {
            let tcp = tokio::net::TcpStream::connect(addr)
                .await
                .expect("good connect");
            let server_name = rustls::pki_types::ServerName::try_from("localhost").expect("name");
            connector
                .connect(server_name, tcp)
                .await
                .expect("tls handshake succeeds despite stalled peer")
        };

        let (server_res, _client_stream) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(listener.accept(), client_fut)
        })
        .await
        .expect("good TLS client was head-of-line blocked by stalled TCP peer");
        assert_eq!(server_res.1.ip().to_string(), "127.0.0.1");
    }

    #[tokio::test]
    async fn load_or_generate_persists_ca_across_restarts_and_san_changes() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "initpro-tls-persist-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let first = load_or_generate_self_signed(&dir, &["127.0.0.1".to_string()]).expect("first");
        // Key files must be mode 0600.
        let ca_key_mode = std::fs::metadata(dir.join("server-ca.key"))
            .expect("ca key")
            .permissions()
            .mode()
            & 0o777;
        let leaf_key_mode = std::fs::metadata(dir.join("serving.key"))
            .expect("leaf key")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(ca_key_mode, 0o600);
        assert_eq!(leaf_key_mode, 0o600);

        // Same SANs -> exact byte reuse of both CA and serving leaf.
        let second =
            load_or_generate_self_signed(&dir, &["127.0.0.1".to_string()]).expect("second");
        assert_eq!(first.ca_pem, second.ca_pem);
        assert_eq!(first.cert_pem, second.cert_pem);

        // Changed SANs -> CA stays byte-identical, leaf is re-signed and verifies
        // against the ORIGINAL persisted CA under rustls.
        let third = load_or_generate_self_signed(
            &dir,
            &["127.0.0.1".to_string(), "k3as.example.local".to_string()],
        )
        .expect("third");
        assert_eq!(first.ca_pem, third.ca_pem);
        assert_ne!(first.cert_pem, third.cert_pem);

        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = tcp.local_addr().expect("addr");
        let mut listener = TlsListener::new(tcp, acceptor(&third).expect("acc"));
        let connector = build_client_connector(&first.ca_pem);
        let client_fut = async {
            let tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let server_name =
                rustls::pki_types::ServerName::try_from("k3as.example.local").expect("dns");
            connector
                .connect(server_name, tcp)
                .await
                .expect("re-signed leaf verifies against persisted CA")
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(listener.accept(), client_fut)
        })
        .await
        .expect("verify timeout");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cert_params_use_ten_year_validity_window_not_rcgen_4096_default() {
        let ca = build_ca_params().expect("ca params");
        assert!(
            ca.not_before.year() >= 2024 && ca.not_before.year() <= 2100,
            "unexpected not_before year: {}",
            ca.not_before.year()
        );
        let span_years = ca.not_after.year() - ca.not_before.year();
        assert!(
            span_years == 10 || span_years == 11,
            "expected ~10-year validity, got {}..{}",
            ca.not_before.year(),
            ca.not_after.year()
        );
    }

    #[test]
    fn generated_certs_carry_ski_and_aki_extensions() {
        let mat = generate_self_signed(&["127.0.0.1".to_string()]).expect("generate");
        let ca_der = rustls_pemfile::certs(&mut mat.ca_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("ca der");
        let leaf_der = rustls_pemfile::certs(&mut mat.cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("leaf der");
        assert_eq!(ca_der.len(), 1);
        assert_eq!(leaf_der.len(), 1);
        // OID 2.5.29.14 (Subject Key Identifier): 06 03 55 1d 0e
        const OID_SKI: [u8; 5] = [0x06, 0x03, 0x55, 0x1d, 0x0e];
        // OID 2.5.29.35 (Authority Key Identifier): 06 03 55 1d 23
        const OID_AKI: [u8; 5] = [0x06, 0x03, 0x55, 0x1d, 0x23];
        assert!(
            ca_der[0]
                .as_ref()
                .windows(OID_SKI.len())
                .any(|w| w == OID_SKI),
            "CA cert must carry Subject Key Identifier (RFC 5280)"
        );
        assert!(
            leaf_der[0].as_ref().windows(OID_AKI.len()).any(|w| w == OID_AKI),
            "serving leaf cert must carry Authority Key Identifier (OpenSSL 3.2+ VERIFY_X509_STRICT)"
        );
    }
}
