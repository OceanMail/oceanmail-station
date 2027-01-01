//! The Station's client for the Wharf: transport, registration, identity
//! with certificate renewal, and the control calls in [`control`] (stations
//! #808 and #813; `docs/STATION_WHARF_CONTRACT.md` sections 1 to 5).
//!
//! **Trust.** The operator gives the SHA-256 fingerprint of the Server's
//! Station CA, received out of band. Nothing is trusted on first use: until
//! the Wharf's certificate chains to a CA with that fingerprint, nothing it
//! says is kept, except how long to wait after a `429`.
//!
//! **State.** One file ([`WharfStore`], mode 0600) holds the private keys,
//! the certificate, the pinned CA and a registration that is still waiting.
//! It is replaced as a whole, so a key and its certificate never part.
//!
//! **Retries.** Nothing here retries. Each call sends one request (two when
//! it also confirms a new certificate) and gives a typed [`WharfError`]. The
//! wait after a `429` is kept in the state file, and until it is over the
//! call is refused here, without asking the Wharf.
//!
//! There is no daemon wiring. `oceanmail-station-wharf` is the operator's
//! command. A Wharf answer says what the Wharf recorded, and nothing about
//! mail.

pub mod control;
mod http;
mod store;

pub use http::{Answer, Identity, Link, WharfUrl};
pub use store::{Current, Pending, State, WharfStore};

use crate::station_name::{station_name, RULE};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
use rustls::pki_types::{CertificateDer, UnixTime};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fmt, io, sync::Arc, time::Duration};

/// The Wharf takes 10 registration requests an hour from one source.
pub const REGISTRATION_WAIT: Duration = Duration::from_secs(3600);
/// The Wharf takes 5 renewals a day from one certificate.
pub const RENEWAL_WAIT: Duration = Duration::from_secs(24 * 3600);

/// Why a call to the Wharf gave no result.
#[derive(Debug)]
pub enum WharfError {
    /// The Wharf answered and said no. Asking again changes nothing until
    /// what it names is put right.
    Refused { status: u16, reason: String },
    /// Too many requests, now or a short while ago. Wait this long.
    RateLimited { wait: Duration },
    /// The certificate cannot be renewed before this time (RFC 3339).
    NotDue { renewable_from: String },
    /// The Wharf is up but cannot answer now (5xx). Try again later.
    Unavailable { status: u16 },
    /// No answer: name lookup, connection, timeout or a cut connection.
    Transport(String),
    /// The TLS handshake failed: one side did not accept the other's
    /// certificate.
    Tls(String),
    /// The Wharf is not the one the operator named, or it sent a
    /// certificate that does not fit this Station's key and the pinned CA.
    Untrusted(String),
    /// The answer does not follow the contract.
    Protocol(String),
    /// Nothing was sent: this Station's own state does not allow the call.
    Local(String),
    /// The state file could not be read or written.
    Store(io::Error),
    /// Another run holds the state file for a change. Nothing was sent.
    Busy,
}

impl WharfError {
    /// Whether the same call can succeed later with nothing changed here.
    pub fn is_temporary(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::NotDue { .. }
                | Self::Unavailable { .. }
                | Self::Transport(_)
                | Self::Busy
        )
    }
}

impl fmt::Display for WharfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { status, reason } => {
                write!(f, "the Wharf refused this ({status}): {reason}")
            }
            Self::RateLimited { wait } => write!(
                f,
                "too many requests to the Wharf; try again in {} min",
                wait.as_secs().div_ceil(60)
            ),
            Self::NotDue { renewable_from } => {
                write!(f, "the certificate can be renewed from {renewable_from}")
            }
            Self::Unavailable { status } => {
                write!(f, "the Wharf cannot answer now ({status}); try again later")
            }
            Self::Transport(why) => write!(f, "no answer from the Wharf: {why}"),
            Self::Tls(why) => write!(f, "TLS with the Wharf failed: {why}"),
            Self::Untrusted(why) => write!(f, "not trusted, nothing was kept: {why}"),
            Self::Protocol(why) => write!(f, "the Wharf's answer is not in the contract: {why}"),
            Self::Local(why) => f.write_str(why),
            Self::Store(err) => write!(f, "Wharf state file: {err}"),
            Self::Busy => f.write_str(
                "another oceanmail-station-wharf is changing the state file; try again when it is done",
            ),
        }
    }
}

impl std::error::Error for WharfError {}

impl From<io::Error> for WharfError {
    fn from(err: io::Error) -> Self {
        Self::Store(err)
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A SHA-256 fingerprint as people paste it: any case, with or without
/// colons or spaces. Gives lowercase hex.
pub fn parse_fingerprint(text: &str) -> Option<String> {
    let hex: String = text
        .chars()
        .filter(|c| !matches!(c, ':' | ' '))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

/// What the operator has to tell the Wharf's operator, out of band.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requested {
    pub registration_id: String,
    pub csr_sha256: String,
}

/// Where a registration stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registration {
    /// The Wharf's operator has not decided yet.
    Pending(Requested),
    /// Approved: this Station has a certificate, and the Wharf accepts it.
    Approved(Whoami),
    /// Turned down by the Wharf's operator. The request is dropped here.
    Rejected,
}

/// Who the Wharf says this Station is (`GET /v0/station/whoami`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Whoami {
    pub station_id: String,
    pub call_sign: String,
    pub certificate_serial: String,
    pub certificate_not_after: String,
}

#[derive(Deserialize)]
struct Accepted {
    registration_id: uuid::Uuid,
    poll_token: String,
    csr_sha256: String,
    server_ca_sha256: String,
    server_ca_pem: String,
}

#[derive(Deserialize)]
struct Polled {
    call_sign: String,
    status: String,
    certificate_pem: Option<String>,
}

#[derive(Deserialize)]
struct Renewed {
    certificate_pem: String,
}

/// A client on one state file. `now` is Unix seconds; it is only used for
/// the wait after a `429`.
pub struct WharfClient {
    store: WharfStore,
}

impl WharfClient {
    pub fn new(store: WharfStore) -> Self {
        Self { store }
    }

    /// Ask the Wharf at `url` to register this Station as `call_sign`. The
    /// Wharf must prove a CA with the fingerprint `ca_sha256`.
    ///
    /// A request that already waits, or a certificate already held, is
    /// refused unless `replace`. A certificate held stays in use until the
    /// new registration is approved.
    pub async fn register(
        &self,
        url: &WharfUrl,
        call_sign: &str,
        ca_sha256: &str,
        replace: bool,
        now: i64,
    ) -> Result<Requested, WharfError> {
        let ca_sha256 = parse_fingerprint(ca_sha256).ok_or_else(|| {
            WharfError::Local("the CA fingerprint must be a SHA-256, 64 hex digits".into())
        })?;
        // The Wharf refuses it too, but only after a round trip.
        let call_sign = &station_name(call_sign)
            .ok_or_else(|| WharfError::Local(format!("{call_sign:?} is refused: {RULE}")))?;
        let _held = self.store.lock()?;
        let mut state = self.store.load()?;
        if !replace && state.pending.is_some() {
            return Err(WharfError::Local(
                "a registration is already waiting; ask for its status, or replace it".into(),
            ));
        }
        if !replace && state.current.is_some() {
            return Err(WharfError::Local(
                "this Station is already registered; replace the registration to start again"
                    .into(),
            ));
        }
        waited(state.register_after, REGISTRATION_WAIT, now)?;

        let (key, csr_pem, csr_sha256) = new_csr(call_sign)?;
        let (answer, presented) = Link::first_contact(url)
            .send_showing_certificate(
                "POST",
                "/v0/stations/registrations",
                None,
                Some(&json!({"call_sign": call_sign, "csr_pem": csr_pem})),
            )
            .await?;
        if answer.status == 429 {
            let wait = answer.retry_after().unwrap_or(REGISTRATION_WAIT);
            state.register_after = Some(now + wait.as_secs() as i64);
            self.store.save(&state)?;
            return Err(WharfError::RateLimited { wait });
        }
        let accepted: Accepted = answer.expect(202)?;

        // The answer is worth nothing until the certificate it came over
        // chains to the CA the operator named.
        let ca = certificate(&accepted.server_ca_pem)?;
        if sha256_hex(&ca) != ca_sha256 {
            return Err(WharfError::Untrusted(format!(
                "its CA has the fingerprint {}, not the one you gave",
                sha256_hex(&ca)
            )));
        }
        presented.verify(&ca, url)?;
        if accepted.server_ca_sha256 != ca_sha256 || accepted.csr_sha256 != csr_sha256 {
            return Err(WharfError::Protocol(
                "the fingerprints it repeats are not those of the CA and the CSR".into(),
            ));
        }
        let requested = Requested {
            registration_id: accepted.registration_id.to_string(),
            csr_sha256,
        };
        state.register_after = None;
        state.pending = Some(Pending {
            url: url.to_string(),
            call_sign: call_sign.to_string(),
            ca_pem: accepted.server_ca_pem,
            registration_id: requested.registration_id.clone(),
            poll_token: accepted.poll_token,
            csr_sha256: requested.csr_sha256.clone(),
            key_pem: key.serialize_pem(),
        });
        self.store.save(&state)?;
        Ok(requested)
    }

    /// Ask once how the waiting registration stands. When it is approved,
    /// the certificate is checked, saved, and then used for the first time.
    pub async fn poll(&self) -> Result<Registration, WharfError> {
        let _held = self.store.lock()?;
        let mut state = self.store.load()?;
        let pending = state
            .pending
            .clone()
            .ok_or_else(|| WharfError::Local("no registration is waiting".into()))?;
        let url = WharfUrl::parse(&pending.url)?;
        let answer = Link::new(&url, &pending.ca_pem, None)?
            .send(
                "GET",
                &format!("/v0/stations/registrations/{}", pending.registration_id),
                Some(&pending.poll_token),
                None,
            )
            .await?;
        if answer.status == 404 {
            state.pending = None;
            self.store.save(&state)?;
            return Err(WharfError::Refused {
                status: 404,
                reason: "the Wharf no longer has this registration; register again".into(),
            });
        }
        let polled: Polled = answer.expect(200)?;
        match polled.status.as_str() {
            "pending" => Ok(Registration::Pending(Requested {
                registration_id: pending.registration_id,
                csr_sha256: pending.csr_sha256,
            })),
            "rejected" => {
                state.pending = None;
                self.store.save(&state)?;
                Ok(Registration::Rejected)
            }
            "approved" => {
                let certificate_pem = polled
                    .certificate_pem
                    .ok_or_else(|| WharfError::Protocol("approved, with no certificate".into()))?;
                if polled.call_sign != pending.call_sign {
                    return Err(WharfError::Protocol(format!(
                        "approved for {}, not {}",
                        polled.call_sign, pending.call_sign
                    )));
                }
                check_issued(&certificate_pem, &pending.key_pem, &pending.ca_pem)?;
                state.current = Some(Current {
                    url: pending.url,
                    call_sign: pending.call_sign,
                    ca_pem: pending.ca_pem,
                    key_pem: pending.key_pem,
                    certificate_pem,
                });
                state.pending = None;
                state.renew_after = None;
                self.store.save(&state)?;
                // The certificate is in place now; a failure from here on
                // says so, so the next `status` makes sense (Athena, N1 on
                // #831).
                self.whoami()
                    .await
                    .map(Registration::Approved)
                    .map_err(certificate_saved)
            }
            other => Err(WharfError::Protocol(format!(
                "unknown registration status {other:?}"
            ))),
        }
    }

    /// Who the Wharf says this Station is, by its certificate.
    pub async fn whoami(&self) -> Result<Whoami, WharfError> {
        let state = self.store.load()?;
        let current = registered(&state)?;
        let who: Whoami = link(current)?
            .send("GET", "/v0/station/whoami", None, None)
            .await?
            .expect(200)?;
        if who.call_sign != current.call_sign {
            return Err(WharfError::Protocol(format!(
                "the Wharf knows this certificate as {}, not {}",
                who.call_sign, current.call_sign
            )));
        }
        Ok(who)
    }

    /// Renew the certificate, with a new key. The Wharf allows it in the
    /// last 90 days; before that the answer is [`WharfError::NotDue`].
    ///
    /// The new key and certificate are saved before they are first used, and
    /// that use is what makes the Wharf retire the old certificate. If the
    /// answer is lost, the old certificate still works: renew again.
    pub async fn renew(&self, now: i64) -> Result<Whoami, WharfError> {
        let _held = self.store.lock()?;
        let mut state = self.store.load()?;
        let current = registered(&state)?.clone();
        waited(state.renew_after, RENEWAL_WAIT, now)?;
        let (key, csr_pem, _) = new_csr(&current.call_sign)?;
        let answer = link(&current)?
            .send(
                "POST",
                "/v0/station/certificate/renew",
                None,
                Some(&json!({ "csr_pem": csr_pem })),
            )
            .await?;
        match answer.status {
            409 => {
                let renewable_from = answer.text_field("renewable_from").ok_or_else(|| {
                    WharfError::Protocol("not renewable yet, without saying from when".into())
                })?;
                return Err(WharfError::NotDue { renewable_from });
            }
            429 => {
                let wait = answer.retry_after().unwrap_or(RENEWAL_WAIT);
                state.renew_after = Some(now + wait.as_secs() as i64);
                self.store.save(&state)?;
                return Err(WharfError::RateLimited { wait });
            }
            _ => {}
        }
        let renewed: Renewed = answer.expect(200)?;
        let key_pem = key.serialize_pem();
        check_issued(&renewed.certificate_pem, &key_pem, &current.ca_pem)?;
        state.current = Some(Current {
            key_pem,
            certificate_pem: renewed.certificate_pem,
            ..current
        });
        state.renew_after = None;
        self.store.save(&state)?;
        self.whoami().await
    }
}

fn registered(state: &State) -> Result<&Current, WharfError> {
    state
        .current
        .as_ref()
        .ok_or_else(|| WharfError::Local("this Station is not registered with a Wharf".into()))
}

fn link(current: &Current) -> Result<Link, WharfError> {
    let url = WharfUrl::parse(&current.url)?;
    let identity = Identity::from_pem(&current.certificate_pem, &current.key_pem)?;
    Link::new(&url, &current.ca_pem, Some(identity))
}

/// Refuse while the wait from an earlier `429` runs. A time further ahead
/// than any wait we set comes from a clock that was wrong, and is ignored.
fn waited(after: Option<i64>, longest: Duration, now: i64) -> Result<(), WharfError> {
    match after.map(|after| after - now) {
        Some(left) if left > 0 && left <= longest.as_secs() as i64 => {
            Err(WharfError::RateLimited {
                wait: Duration::from_secs(left as u64),
            })
        }
        _ => Ok(()),
    }
}

/// A new ECDSA P-256 key, its CSR (PEM), and the SHA-256 the Wharf shows for
/// it: of the PEM text without white space around it.
fn new_csr(call_sign: &str) -> Result<(KeyPair, String, String), WharfError> {
    let failed = |err: rcgen::Error| WharfError::Local(format!("cannot make a key: {err}"));
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(failed)?;
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, call_sign);
    let csr = params.serialize_request(&key).map_err(failed)?;
    let csr_pem = csr.pem().map_err(failed)?;
    let sha256 = sha256_hex(csr_pem.trim().as_bytes());
    Ok((key, csr_pem, sha256))
}

/// The one certificate in `text`.
fn certificate(text: &str) -> Result<CertificateDer<'static>, WharfError> {
    match pem::parse_many(text) {
        Ok(found) if found.len() == 1 && found[0].tag() == "CERTIFICATE" => {
            Ok(CertificateDer::from(found[0].contents().to_vec()))
        }
        _ => Err(WharfError::Protocol(
            "expected one certificate in PEM".into(),
        )),
    }
}

fn roots(ca: &CertificateDer<'static>) -> Result<Arc<rustls::RootCertStore>, WharfError> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(ca.clone())
        .map_err(|err| WharfError::Untrusted(format!("its CA certificate is not usable: {err}")))?;
    Ok(Arc::new(roots))
}

/// An error from the first use of a certificate already saved: the text
/// says it was saved, so no registration is waiting any more.
fn certificate_saved(err: WharfError) -> WharfError {
    let saved = |why: String| format!("the certificate is saved, but its first use failed: {why}");
    match err {
        WharfError::Transport(why) => WharfError::Transport(saved(why)),
        WharfError::Tls(why) => WharfError::Tls(saved(why)),
        WharfError::Untrusted(why) => WharfError::Untrusted(saved(why)),
        WharfError::Protocol(why) => WharfError::Protocol(saved(why)),
        WharfError::Local(why) => WharfError::Local(saved(why)),
        WharfError::Refused { status, reason } => WharfError::Refused {
            status,
            reason: saved(reason),
        },
        other => other,
    }
}

/// Check a certificate the Wharf issued before it replaces anything: it is
/// for this key, and the pinned CA signed it for client use, valid now.
/// Its subject is not read: which Station it is for is what the Wharf has on
/// record, and `poll` and `whoami` check that against this Station's call
/// sign.
fn check_issued(certificate_pem: &str, key_pem: &str, ca_pem: &str) -> Result<(), WharfError> {
    let issued = certificate(certificate_pem)?;
    // Building the identity checks that the key and the certificate match.
    Identity::from_pem(certificate_pem, key_pem)?.check_pair()?;
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        roots(&certificate(ca_pem)?)?,
        http::provider(),
    )
    .build()
    .map_err(|err| WharfError::Untrusted(err.to_string()))?;
    rustls::server::danger::ClientCertVerifier::verify_client_cert(
        &*verifier,
        &issued,
        &[],
        UnixTime::now(),
    )
    .map_err(|err| WharfError::Untrusted(format!("the certificate it issued: {err}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fingerprint_is_read_as_people_paste_it() {
        let hex = "ab".repeat(32);
        let colons = vec!["AB"; 32].join(":");
        assert_eq!(parse_fingerprint(&colons), Some(hex.clone()));
        assert_eq!(parse_fingerprint(&format!(" {hex} ")), Some(hex.clone()));
        assert_eq!(parse_fingerprint(&hex[1..]), None);
        assert_eq!(parse_fingerprint(&format!("g{}", &hex[1..])), None);
    }

    #[test]
    fn a_wait_holds_until_it_is_over_and_survives_a_wrong_clock() {
        let left = |after| match waited(after, REGISTRATION_WAIT, 10_000) {
            Err(WharfError::RateLimited { wait }) => Some(wait.as_secs()),
            Ok(()) => None,
            Err(other) => panic!("{other}"),
        };
        assert_eq!(left(None), None);
        assert_eq!(left(Some(10_001)), Some(1));
        assert_eq!(left(Some(13_600)), Some(3600));
        assert_eq!(left(Some(10_000)), None);
        // Set while the clock ran a year ahead.
        assert_eq!(left(Some(31_546_000)), None);
    }

    #[test]
    fn only_what_can_pass_by_itself_is_temporary() {
        assert!(WharfError::Transport(String::new()).is_temporary());
        assert!(WharfError::Unavailable { status: 503 }.is_temporary());
        assert!(!WharfError::Tls(String::new()).is_temporary());
        assert!(!WharfError::Untrusted(String::new()).is_temporary());
        assert!(!WharfError::Refused {
            status: 403,
            reason: String::new()
        }
        .is_temporary());
    }
}
