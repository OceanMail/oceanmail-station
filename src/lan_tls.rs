//! ADR-013 §1: TLS listener for crew devices on the vessel network.
//!
//! - Each Station has its own certificate authority, created on first use.
//!   Only the CA key and CA certificate are kept on disk (owner-only files in
//!   the TLS directory). The server key and certificate are regenerated in
//!   memory at every start for the configured names/addresses.
//! - Devices pin the CA, whose SHA-256 fingerprint is shown with each pairing
//!   code. No public CA and no Internet are needed.
//! - A new CA is name-constrained (station #53, owner decision option C):
//!   it can vouch only for the private and loopback IPv4/IPv6 ranges,
//!   `.local`, `home.arpa`, and the Station's own `<station>.<domain>` and
//!   its subdomains ([`permitted_subtrees`]). The names are fixed when the
//!   CA is made and recorded in `ca.names`; a CA made before this has no
//!   `ca.names` and is not changed.
//! - TLS 1.3 only. Plain HTTP is never served on this listener.
//! - The router mounted here must contain authenticated routes only (plus
//!   health); the legacy unauthenticated lab routes stay loopback-only.

use axum::serve::Listener;
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    NameConstraints, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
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
    /// False for a CA made before station #53, which has no name
    /// constraints and can vouch for any name.
    pub ca_name_constrained: bool,
    /// Set when the CA was made for another DNS name than the Station has
    /// now: what that means and what to do ([`other_name_advice`]).
    pub ca_name_note: Option<String>,
}

/// The DNS zone Station names live under when `OCEANMAIL_STATION_DOMAIN`
/// is not set (ADR-017: `<station>.oceangrid.fyi`; the domain is
/// configuration).
pub const DEFAULT_STATION_DOMAIN: &str = "oceangrid.fyi";

/// IPv4 ranges a name-constrained Station CA may vouch for: RFC 1918 and
/// loopback.
const PERMITTED_V4: [([u8; 4], u8); 4] = [
    ([10, 0, 0, 0], 8),
    ([172, 16, 0, 0], 12),
    ([192, 168, 0, 0], 16),
    ([127, 0, 0, 0], 8),
];

/// IPv6 ranges: unique local, link-local and loopback.
const PERMITTED_V6: [(Ipv6Addr, u8); 3] = [
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::LOCALHOST, 128),
];

/// DNS zones every name-constrained Station CA permits, besides its own
/// Station name. A zone permits itself and every name below it.
const PERMITTED_DNS: [&str; 2] = ["local", "home.arpa"];

/// The Station's own DNS name, `<station>.<domain>`, lower-cased, or `None`
/// when the Station name is not a single DNS label (letters, digits and
/// inner hyphens, at most 63) or the domain is not a DNS name. Without one
/// the CA permits only the LAN ranges, `.local` and `home.arpa`.
pub fn station_dns_name(station_name: &str, domain: &str) -> Option<String> {
    let label = station_name.trim().to_ascii_lowercase();
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let name = format!("{label}.{domain}");
    let labels_ok = name.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    });
    (labels_ok && name.len() <= 253 && !label.contains('.')).then_some(name)
}

/// The `permittedSubtrees` of a new Station CA (station #53, option C).
pub fn permitted_subtrees(station_dns: Option<&str>) -> Vec<GeneralSubtree> {
    let mut subtrees: Vec<GeneralSubtree> = PERMITTED_V4
        .iter()
        .map(|(addr, prefix)| GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix(*addr, *prefix)))
        .chain(PERMITTED_V6.iter().map(|(addr, prefix)| {
            GeneralSubtree::IpAddress(CidrSubnet::from_v6_prefix(addr.octets(), *prefix))
        }))
        .collect();
    subtrees.extend(
        PERMITTED_DNS
            .iter()
            .map(|zone| GeneralSubtree::DnsName(zone.to_string())),
    );
    if let Some(name) = station_dns {
        subtrees.push(GeneralSubtree::DnsName(name.to_string()));
    }
    subtrees
}

fn in_v4(ip: Ipv4Addr) -> bool {
    PERMITTED_V4.iter().any(|(net, prefix)| {
        let mask = u32::MAX.checked_shl(32 - u32::from(*prefix)).unwrap_or(0);
        u32::from(ip) & mask == u32::from_be_bytes(*net) & mask
    })
}

fn in_v6(ip: Ipv6Addr) -> bool {
    PERMITTED_V6.iter().any(|(net, prefix)| {
        let mask = u128::MAX.checked_shl(128 - u32::from(*prefix)).unwrap_or(0);
        u128::from(ip) & mask == u128::from(*net) & mask
    })
}

fn in_zone(name: &str, zone: &str) -> bool {
    name == zone
        || name
            .strip_suffix(zone)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Whether a name-constrained CA with this Station name may vouch for
/// `san`. A leaf with any SAN outside the subtrees fails verification for
/// all its names, so such a SAN is refused at start.
pub fn san_permitted(san: &SanType, station_dns: Option<&str>) -> bool {
    match san {
        SanType::IpAddress(IpAddr::V4(ip)) => in_v4(*ip),
        SanType::IpAddress(IpAddr::V6(ip)) => in_v6(*ip),
        SanType::DnsName(name) => {
            let name = name.as_str();
            PERMITTED_DNS.iter().any(|zone| in_zone(name, zone))
                || station_dns.is_some_and(|zone| in_zone(name, zone))
        }
        _ => false,
    }
}

/// What to do about a CA made for `ca_dns` on a Station that is now called
/// `station_dns`.
fn other_name_advice(dir: &Path, ca_dns: Option<&str>, station_dns: &str) -> String {
    let keep = ca_dns.map_or(String::new(), |old| {
        let domain = match (old.split_once('.'), station_dns.split_once('.')) {
            (Some((was, zone)), Some((is, _))) if was == is => {
                format!(" and set OCEANMAIL_STATION_DOMAIN={zone}")
            }
            _ => String::new(),
        };
        format!("To keep the old name, use {old} in OCEANMAIL_TLS_SANS{domain}. ")
    });
    format!(
        "the Station CA was made for {}, and this Station is now {station_dns}. {keep}To use \
         {station_dns}, make a new CA: stop oceanmail-station, move {} aside, start it again, \
         and pair every device again",
        ca_dns.unwrap_or("a Station without a DNS name"),
        dir.display()
    )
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

/// `constraints` is `Some(station_dns)` only when a new CA is made: the
/// rebuilt issuer of an existing CA needs only its subject and key.
fn ca_params(station_id: &str, constraints: Option<Option<&str>>) -> CertificateParams {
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
    if let Some(station_dns) = constraints {
        params.name_constraints = Some(NameConstraints {
            permitted_subtrees: permitted_subtrees(station_dns),
            excluded_subtrees: Vec::new(),
        });
    }
    params
}

/// The CA subject's common name appears verbatim (UTF8String) in the DER.
fn issuer_matches(ca_der: &[u8], ca_station: &str) -> bool {
    let cn = format!("OceanMail Station CA {ca_station}");
    ca_der.windows(cn.len()).any(|w| w == cn.as_bytes())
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
/// certificate for `sans` in memory. A new CA is name-constrained to
/// [`permitted_subtrees`] with `station_dns` ([`station_dns_name`]). With a
/// name-constrained CA, a SAN outside its subtrees is refused.
pub fn ensure_tls_material(
    dir: &Path,
    station_id: &str,
    station_dns: Option<&str>,
    sans: Vec<SanType>,
) -> io::Result<TlsMaterial> {
    if dir.exists() {
        // Never chmod a directory the operator chose; refuse a shared one.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "TLS directory is accessible to group or others; use an owner-only (0700) directory",
                ));
            }
        }
    } else {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    let key_path = dir.join("ca.key");
    let cert_path = dir.join("ca.pem");
    let station_path = dir.join("ca.station");
    let names_path = dir.join("ca.names");
    let (ca_key, ca_pem) = if key_path.exists() {
        check_private(&key_path)?;
        let key = KeyPair::from_pem(&fs::read_to_string(&key_path)?).map_err(tls_err)?;
        let pem = fs::read_to_string(&cert_path)?;
        (key, pem)
    } else {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(tls_err)?;
        let cert = ca_params(station_id, Some(station_dns))
            .self_signed(&key)
            .map_err(tls_err)?;
        // ca.names first: a CA on disk without it reads as made before #53.
        fs::write(&names_path, station_dns.unwrap_or(""))?;
        write_private(&key_path, &key.serialize_pem())?;
        fs::write(&cert_path, cert.pem())?;
        fs::write(&station_path, station_id)?;
        (key, cert.pem())
    };
    // The names the CA was made for, not the current Station name: a
    // rename needs a new CA (ADR-024).
    let ca_names = match fs::read_to_string(&names_path) {
        Ok(value) => Some(value.trim().to_string()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let mut ca_name_note = None;
    if let Some(names) = &ca_names {
        let ca_dns = (!names.is_empty()).then_some(names.as_str());
        ca_name_note = station_dns
            .filter(|now| Some(*now) != ca_dns)
            .map(|now| other_name_advice(dir, ca_dns, now));
        if let Some(san) = sans.iter().find(|san| !san_permitted(san, ca_dns)) {
            if let Some(note) = ca_name_note
                .as_ref()
                .filter(|_| san_permitted(san, station_dns))
            {
                return Err(invalid(&format!(
                    "OCEANMAIL_TLS_SANS entry {} is not a name this CA may vouch for: {note}",
                    san_text(san)
                )));
            }
            return Err(invalid(&format!(
                "OCEANMAIL_TLS_SANS entry {} is outside the Station CA's name constraints \
                 (private and loopback addresses, .local, home.arpa{}{})",
                san_text(san),
                if ca_dns.is_some() { ", " } else { "" },
                ca_dns.unwrap_or("")
            )));
        }
    }
    let ca_der = pem::parse(&ca_pem).map_err(tls_err)?.into_contents();
    let ca_sha256 = Sha256::digest(&ca_der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    // Rebuild the issuer with the station id the CA was created under (kept
    // in ca.station), so issued certificates chain to the pinned ca.pem even
    // if the configured station id changes later. Then confirm it.
    let ca_station = match fs::read_to_string(&station_path) {
        Ok(value) => value,
        // Material made before ca.station existed: adopt the current id; the
        // subject check below refuses it if that is not the CA's id.
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::write(&station_path, station_id)?;
            station_id.to_string()
        }
        Err(err) => return Err(err),
    };
    let issuer = Issuer::new(ca_params(ca_station.trim(), None), &ca_key);
    if !issuer_matches(&ca_der, ca_station.trim()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ca.pem subject does not match ca.station; refusing to issue an unchainable certificate",
        ));
    }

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
    let server_cert = params.signed_by(&server_key, &issuer).map_err(tls_err)?;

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
        ca_name_constrained: ca_names.is_some(),
        ca_name_note,
    })
}

fn san_text(san: &SanType) -> String {
    match san {
        SanType::IpAddress(ip) => ip.to_string(),
        SanType::DnsName(name) => name.as_str().to_string(),
        other => format!("{other:?}"),
    }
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

/// Remote peer address for `ConnectInfo` on both the loopback and the TLS
/// listener; used for per-peer pairing lockout.
#[derive(Clone, Copy, Debug)]
pub struct PeerAddr(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TlsListener>>
    for PeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, TlsListener>) -> Self {
        PeerAddr(*stream.remote_addr())
    }
}

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>>
    for PeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        PeerAddr(*stream.remote_addr())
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
            ensure_tls_material(&dir, "station-a", None, parse_sans("192.168.4.1").unwrap())
                .unwrap();
        assert!(first.ca_name_constrained);
        let second = ensure_tls_material(
            &dir,
            "station-a",
            None,
            parse_sans("station.local").unwrap(),
        )
        .unwrap();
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
            assert!(
                ensure_tls_material(&dir, "station-a", None, parse_sans("x.local").unwrap())
                    .is_err()
            );
        }
        assert!(
            !dir.join("server.key").exists(),
            "server key is memory-only"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn issuer_follows_the_ca_not_a_changed_station_id() {
        let dir = std::env::temp_dir().join(format!("oceanmail-tls-{}", uuid::Uuid::new_v4()));
        let first =
            ensure_tls_material(&dir, "station-a", None, parse_sans("192.168.4.1").unwrap())
                .unwrap();
        // A later start under another id keeps issuing under the stored CA.
        let renamed =
            ensure_tls_material(&dir, "station-b", None, parse_sans("192.168.4.1").unwrap())
                .unwrap();
        assert_eq!(first.ca_sha256, renamed.ca_sha256);
        // A ca.station that does not match ca.pem is refused, not papered over.
        fs::write(dir.join("ca.station"), "someone-else").unwrap();
        assert!(
            ensure_tls_material(&dir, "station-a", None, parse_sans("x.local").unwrap()).is_err()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_existing_tls_dir_is_refused_not_chmodded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("oceanmail-tls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            ensure_tls_material(&dir, "station-a", None, parse_sans("x.local").unwrap()).is_err()
        );
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn tmp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("oceanmail-tls-{}", uuid::Uuid::new_v4()))
    }

    /// A leaf for `names`, signed by the CA in `dir` (bypassing the SAN
    /// check, as a stolen CA key would).
    fn leaf_signed_by_ca(dir: &Path, names: &str) -> CertificateDer<'static> {
        let ca_key = KeyPair::from_pem(&fs::read_to_string(dir.join("ca.key")).unwrap()).unwrap();
        let station = fs::read_to_string(dir.join("ca.station")).unwrap();
        let issuer = Issuer::new(ca_params(station.trim(), None), &ca_key);
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = parse_sans(names).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let cert = params.signed_by(&key, &issuer).unwrap();
        CertificateDer::from(cert.der().to_vec())
    }

    /// What a device that pins this CA concludes about `leaf` for `name`.
    fn verify_as_device(dir: &Path, leaf: &CertificateDer<'static>, name: &str) -> bool {
        use rustls::client::danger::ServerCertVerifier;
        let ca_der = pem::parse(fs::read_to_string(dir.join("ca.pem")).unwrap())
            .unwrap()
            .into_contents();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(ca_der)).unwrap();
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .build()
        .unwrap();
        let server_name = rustls::pki_types::ServerName::try_from(name.to_string()).unwrap();
        verifier
            .verify_server_cert(
                leaf,
                &[],
                &server_name,
                &[],
                rustls::pki_types::UnixTime::now(),
            )
            .is_ok()
    }

    /// Station #53: a new CA vouches for the LAN ranges, .local, home.arpa
    /// and its own Station name only. A leaf signed with its key for any
    /// other name fails verification on a device that pins it.
    #[test]
    fn a_new_ca_vouches_only_for_the_stations_own_names() {
        let dir = tmp_dir();
        let material = ensure_tls_material(
            &dir,
            "station-a",
            Some("wkrp.oceangrid.fyi"),
            parse_sans("192.168.4.1").unwrap(),
        )
        .unwrap();
        assert!(material.ca_name_constrained);
        assert_eq!(
            fs::read_to_string(dir.join("ca.names")).unwrap(),
            "wkrp.oceangrid.fyi"
        );
        for name in [
            "192.168.4.1",
            "10.1.2.3",
            "172.31.255.1",
            "127.0.0.1",
            "fd12:3456::1",
            "fe80::1",
            "::1",
            "station.local",
            "station.home.arpa",
            "wkrp.oceangrid.fyi",
            "mail.wkrp.oceangrid.fyi",
        ] {
            let leaf = leaf_signed_by_ca(&dir, name);
            assert!(verify_as_device(&dir, &leaf, name), "{name} must verify");
        }
        for name in [
            "8.8.8.8",
            "172.32.0.1",
            "2001:db8::1",
            "imap.example.com",
            "oceangrid.fyi",
            "other.oceangrid.fyi",
            "notlocal",
            "evil-wkrp.oceangrid.fyi",
        ] {
            let leaf = leaf_signed_by_ca(&dir, name);
            assert!(
                !verify_as_device(&dir, &leaf, name),
                "{name} must not verify"
            );
        }
        // One outside SAN spoils the whole leaf, the Station's own names too.
        let mixed = leaf_signed_by_ca(&dir, "192.168.4.1,imap.example.com");
        assert!(!verify_as_device(&dir, &mixed, "192.168.4.1"));
        let _ = fs::remove_dir_all(dir);
    }

    /// A SAN outside the CA's subtrees stops start-up with its name, rather
    /// than serving a certificate every device would refuse. The names come
    /// from `ca.names`, not from a Station name given later.
    #[test]
    fn a_san_outside_the_constraints_is_refused_at_start() {
        let dir = tmp_dir();
        ensure_tls_material(
            &dir,
            "station-a",
            Some("wkrp.oceangrid.fyi"),
            parse_sans("10.0.0.1").unwrap(),
        )
        .unwrap();
        let err = ensure_tls_material(
            &dir,
            "station-a",
            Some("wkrp.oceangrid.fyi"),
            parse_sans("10.0.0.1,station.boat").unwrap(),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("station.boat"), "{err}");
        assert!(err.to_string().contains("wkrp.oceangrid.fyi"), "{err}");
        // A later Station name does not widen what the CA was made for.
        assert!(ensure_tls_material(
            &dir,
            "station-a",
            Some("other.oceangrid.fyi"),
            parse_sans("other.oceangrid.fyi").unwrap(),
        )
        .is_err());
        assert!(ensure_tls_material(
            &dir,
            "station-a",
            Some("other.oceangrid.fyi"),
            parse_sans("wkrp.oceangrid.fyi").unwrap(),
        )
        .is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    /// Station #875: a CA from before the move to oceangrid.fyi vouches only
    /// for the old name. The new name stops start-up with what to do; a
    /// Station reached by other names starts and says the same.
    #[test]
    fn a_ca_made_for_the_old_domain_says_what_to_do() {
        let dir = tmp_dir();
        let old = station_dns_name("WKRP", "oceanmail.fyi");
        let now = station_dns_name("WKRP", DEFAULT_STATION_DOMAIN);
        assert_eq!(now.as_deref(), Some("wkrp.oceangrid.fyi"));
        let start = |dns: &Option<String>, sans: &str| {
            ensure_tls_material(&dir, "station-a", dns.as_deref(), parse_sans(sans).unwrap())
        };
        assert_eq!(start(&old, "10.0.0.1").unwrap().ca_name_note, None);

        let err = start(&now, "10.0.0.1,wkrp.oceangrid.fyi").err().unwrap();
        let note = start(&now, "10.0.0.1").unwrap().ca_name_note.unwrap();
        for text in [err.to_string(), note] {
            for part in [
                "made for wkrp.oceanmail.fyi",
                "use wkrp.oceanmail.fyi in OCEANMAIL_TLS_SANS",
                "set OCEANMAIL_STATION_DOMAIN=oceanmail.fyi",
                "make a new CA",
                dir.to_str().unwrap(),
                "pair every device again",
            ] {
                assert!(text.contains(part), "{part:?} is not in {text:?}");
            }
        }

        // Both ways out work.
        assert!(start(&old, "wkrp.oceanmail.fyi").is_ok());
        fs::remove_dir_all(&dir).unwrap();
        let fresh = start(&now, "wkrp.oceangrid.fyi").unwrap();
        assert_eq!(fresh.ca_name_note, None);
        // Another Station name: the old domain is no way out, so not named.
        let other = start(&Some("kslw.oceangrid.fyi".into()), "10.0.0.1").unwrap();
        let note = other.ca_name_note.unwrap();
        assert!(note.contains("made for wkrp.oceangrid.fyi"), "{note}");
        assert!(!note.contains("OCEANMAIL_STATION_DOMAIN"), "{note}");
        let _ = fs::remove_dir_all(dir);
    }

    /// Without a Station DNS name the CA permits the LAN ranges, .local and
    /// home.arpa only.
    #[test]
    fn a_station_without_a_dns_name_gets_lan_names_only() {
        let dir = tmp_dir();
        ensure_tls_material(
            &dir,
            "station-a",
            None,
            parse_sans("station.local").unwrap(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(dir.join("ca.names")).unwrap(), "");
        assert!(ensure_tls_material(
            &dir,
            "station-a",
            None,
            parse_sans("x.oceangrid.fyi").unwrap()
        )
        .is_err());
        let leaf = leaf_signed_by_ca(&dir, "x.oceangrid.fyi");
        assert!(!verify_as_device(&dir, &leaf, "x.oceangrid.fyi"));
        let _ = fs::remove_dir_all(dir);
    }

    /// A CA made before #53 (no `ca.names`) is used as it is: no SAN check,
    /// reported as not name-constrained.
    #[test]
    fn a_ca_made_before_name_constraints_is_not_changed() {
        let dir = tmp_dir();
        fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = ca_params("station-a", None).self_signed(&key).unwrap();
        write_private(&dir.join("ca.key"), &key.serialize_pem()).unwrap();
        fs::write(dir.join("ca.pem"), cert.pem()).unwrap();
        fs::write(dir.join("ca.station"), "station-a").unwrap();
        let material = ensure_tls_material(
            &dir,
            "station-a",
            Some("wkrp.oceangrid.fyi"),
            parse_sans("station.boat").unwrap(),
        )
        .unwrap();
        assert!(!material.ca_name_constrained);
        assert!(!dir.join("ca.names").exists());
        assert_eq!(fs::read_to_string(dir.join("ca.pem")).unwrap(), cert.pem());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn station_dns_names_are_single_labels_under_the_domain() {
        assert_eq!(
            station_dns_name("WKRP", "oceangrid.fyi").as_deref(),
            Some("wkrp.oceangrid.fyi")
        );
        assert_eq!(
            station_dns_name("sea-witch", "OceanGrid.FYI.").as_deref(),
            Some("sea-witch.oceangrid.fyi")
        );
        for bad in ["", "a.b", "sea witch", "-x", "x-", &"a".repeat(64)] {
            assert_eq!(station_dns_name(bad, "oceangrid.fyi"), None, "{bad:?}");
        }
        assert_eq!(station_dns_name("wkrp", "bad domain"), None);
    }
}
