//! ADR-013 §1: TLS listener for crew devices on the vessel network.
//!
//! - Each Station has its own certificate authority, created on first use.
//!   Only the CA key and CA certificate are kept on disk (owner-only files in
//!   the TLS directory). The server key and certificate are regenerated in
//!   memory at every start for the configured names/addresses.
//! - Devices pin the CA, whose SHA-256 fingerprint is shown with each pairing
//!   code. No public CA and no Internet are needed.
//! - TLS 1.3 only. Plain HTTP is never served on this listener.
//! - The router mounted here must contain authenticated routes only (plus
//!   health); the legacy unauthenticated lab routes stay loopback-only.

use axum::serve::Listener;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, Semaphore},
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_HANDSHAKES: usize = 64;

pub struct TlsMaterial {
    pub ca_pem: String,
    pub ca_sha256: String,
    pub server_config: Arc<rustls::ServerConfig>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

fn tls_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("tls setup failed: {err}"))
}

/// Parse `OCEANMAIL_TLS_SANS`: comma-separated DNS names and IP addresses.
pub fn parse_sans(value: &str) -> io::Result<Vec<SanType>> {
    let mut sans = Vec::new();
    for raw in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(ip) = raw.parse::<IpAddr>() {
            if ip.is_unspecified() {
                return Err(invalid(
                    "OCEANMAIL_TLS_SANS may not contain an unspecified address",
                ));
            }
            sans.push(SanType::IpAddress(ip));
        } else if raw.len() <= 253
            && raw.split('.').all(|l| {
                !l.is_empty()
                    && l.len() <= 63
                    && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        {
            sans.push(SanType::DnsName(
                raw.to_ascii_lowercase()
                    .try_into()
                    .map_err(|_| invalid("invalid DNS name in OCEANMAIL_TLS_SANS"))?,
            ));
        } else {
            return Err(invalid("invalid entry in OCEANMAIL_TLS_SANS"));
        }
    }
    if sans.is_empty() {
        return Err(invalid(
            "OCEANMAIL_TLS_SANS must name at least one DNS name or IP address",
        ));
    }
    Ok(sans)
}

fn ca_params(station_id: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "OceanMail Station");
    dn.push(
        DnType::CommonName,
        format!("OceanMail Station CA {station_id}"),
    );
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

fn write_private(path: &Path, contents: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()
}

#[cfg(unix)]
fn check_private(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = fs::metadata(path)?;
    // SAFETY: geteuid has no arguments or preconditions.
    let euid = unsafe { libc::geteuid() };
    if metadata.uid() != euid || metadata.permissions().mode() & 0o077 != 0 {
        return Err(invalid(
            "TLS CA key must be an owner-only file owned by the Station user",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Create or load the Station CA in `dir`, then issue a fresh server
/// certificate for `sans` in memory.
pub fn ensure_tls_material(
    dir: &Path,
    station_id: &str,
    sans: Vec<SanType>,
) -> io::Result<TlsMaterial> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let key_path = dir.join("ca.key");
    let cert_path = dir.join("ca.pem");
    let (ca_key, ca_pem) = if key_path.exists() {
        check_private(&key_path)?;
        let key = KeyPair::from_pem(&fs::read_to_string(&key_path)?).map_err(tls_err)?;
        let pem = fs::read_to_string(&cert_path)?;
        (key, pem)
    } else {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(tls_err)?;
        let cert = ca_params(station_id).self_signed(&key).map_err(tls_err)?;
        write_private(&key_path, &key.serialize_pem())?;
        fs::write(&cert_path, cert.pem())?;
        (key, cert.pem())
    };
    let ca_der = pem::parse(&ca_pem).map_err(tls_err)?.into_contents();
    let ca_sha256 = Sha256::digest(&ca_der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    // Same subject and key as the stored CA: certificates it issues chain to
    // the pinned ca.pem.
    let issuer = ca_params(station_id)
        .self_signed(&ca_key)
        .map_err(tls_err)?;

    let server_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(tls_err)?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        format!("OceanMail Station {station_id}"),
    );
    params.distinguished_name = dn;
    params.subject_alt_names = sans;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(1);
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(730);
    let server_cert = params
        .signed_by(&server_key, &issuer, &ca_key)
        .map_err(tls_err)?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .with_no_client_auth()
        .with_single_cert(
            vec![
                CertificateDer::from(server_cert.der().to_vec()),
                CertificateDer::from(ca_der),
            ],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
        )
        .map_err(tls_err)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsMaterial {
        ca_pem,
        ca_sha256,
        server_config: Arc::new(config),
    })
}

/// `OCEANMAIL_TLS_DIR`, else `tls/` beside the Station state database.
pub fn default_tls_dir(db_path: &Path) -> std::path::PathBuf {
    std::env::var_os("OCEANMAIL_TLS_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            db_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("tls")
        })
}

/// Read only the CA fingerprint (console tool); `None` if no CA exists yet.
pub fn ca_fingerprint(dir: &Path) -> io::Result<Option<String>> {
    let path = dir.join("ca.pem");
    if !path.exists() {
        return Ok(None);
    }
    let der = pem::parse(fs::read_to_string(path)?)
        .map_err(tls_err)?
        .into_contents();
    Ok(Some(
        Sha256::digest(&der)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    ))
}

/// axum listener that yields only completed TLS connections. Handshakes run
/// concurrently with a timeout so a slow client cannot stall others.
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    pub async fn bind(address: SocketAddr, config: Arc<rustls::ServerConfig>) -> io::Result<Self> {
        let tcp = TcpListener::bind(address).await?;
        let local = tcp.local_addr()?;
        let acceptor = TlsAcceptor::from(config);
        let (tx, rx) = mpsc::channel(MAX_PENDING_HANDSHAKES);
        let permits = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
        tokio::spawn(async move {
            loop {
                let Ok(permit) = permits.clone().acquire_owned().await else {
                    return;
                };
                let (stream, peer) = match tcp.accept().await {
                    Ok(pair) => pair,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Ok(Ok(tls)) =
                        tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
                    {
                        let _ = tx.send((tls, peer)).await;
                    }
                });
            }
        });
        Ok(Self { rx, local })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(pair) => pair,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sans_are_validated() {
        assert_eq!(parse_sans("station.boat, 192.168.4.1").unwrap().len(), 2);
        assert!(parse_sans("").is_err());
        assert!(parse_sans("0.0.0.0").is_err());
        assert!(parse_sans("bad name").is_err());
        assert!(parse_sans("a..b").is_err());
    }

    #[test]
    fn ca_persists_and_server_cert_chains_to_it() {
        let dir = std::env::temp_dir().join(format!("oceanmail-tls-{}", uuid::Uuid::new_v4()));
        let first =
            ensure_tls_material(&dir, "station-a", parse_sans("192.168.4.1").unwrap()).unwrap();
        let second =
            ensure_tls_material(&dir, "station-a", parse_sans("station.boat").unwrap()).unwrap();
        assert_eq!(first.ca_sha256, second.ca_sha256, "CA survives restart");
        assert_eq!(
            ca_fingerprint(&dir).unwrap().as_deref(),
            Some(first.ca_sha256.as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("ca.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
            // A loosened key file is refused.
            fs::set_permissions(dir.join("ca.key"), fs::Permissions::from_mode(0o644)).unwrap();
            assert!(ensure_tls_material(&dir, "station-a", parse_sans("x.boat").unwrap()).is_err());
        }
        assert!(
            !dir.join("server.key").exists(),
            "server key is memory-only"
        );
        let _ = fs::remove_dir_all(dir);
    }
}
