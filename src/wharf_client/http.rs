//! One HTTP/1.1 request per TLS 1.3 connection to the Wharf.

use super::{certificate, roots, WharfError};
use rustls::{
    client::{
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        WebPkiServerVerifier,
    },
    crypto::{verify_tls13_signature, CryptoProvider},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    sign::CertifiedKey,
    DigitallySignedStruct, SignatureScheme,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    fmt, io,
    net::Ipv6Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

/// Name lookup, TCP and TLS together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Sending the request and reading the whole answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;
/// A `Retry-After` longer than this is cut to it. The Wharf sends at most 24 hours (its
/// renewal limit, `oceanmail-server` `stations/renew.rs` at `23e0141`).
pub(super) const MAX_RETRY_AFTER: u64 = 24 * 3600;
/// The wait after a `429` without `Retry-After`, where the route has no
/// wait of its own.
const DEFAULT_RETRY_AFTER: u64 = 3600;

pub(super) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// `https://HOST[:PORT]`, with no path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WharfUrl {
    host: String,
    port: u16,
}

impl WharfUrl {
    pub fn parse(text: &str) -> Result<Self, WharfError> {
        let bad = || {
            WharfError::Local(format!(
                "{text:?} is not a Wharf address; it looks like https://HOST[:PORT]"
            ))
        };
        let rest = text.strip_prefix("https://").ok_or_else(bad)?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
            let (host, port) = v6.split_once(']').ok_or_else(bad)?;
            host.parse::<Ipv6Addr>().map_err(|_| bad())?;
            (host, port)
        } else {
            let at = rest.find(':').unwrap_or(rest.len());
            (&rest[..at], &rest[at..])
        };
        let port = match port.strip_prefix(':') {
            Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => {
                digits.parse().ok().filter(|p| *p != 0).ok_or_else(bad)?
            }
            None if port.is_empty() => 443,
            _ => return Err(bad()),
        };
        ServerName::try_from(host).map_err(|_| bad())?;
        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    fn server_name(&self) -> ServerName<'static> {
        ServerName::try_from(self.host.clone()).expect("checked by parse")
    }

    fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl fmt::Display for WharfUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "https://{}", self.authority())
    }
}

/// A client certificate and its private key.
pub struct Identity {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Identity {
    pub fn from_pem(certificate_pem: &str, key_pem: &str) -> Result<Self, WharfError> {
        let key = rcgen::KeyPair::from_pem(key_pem)
            .map_err(|_| WharfError::Local("the saved private key cannot be read".into()))?;
        Ok(Self {
            certificate: certificate(certificate_pem)?,
            key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        })
    }

    /// Whether the certificate is for the key.
    pub(super) fn check_pair(&self) -> Result<(), WharfError> {
        CertifiedKey::from_der(
            vec![self.certificate.clone()],
            self.key.clone_key(),
            &provider(),
        )
        .and_then(|pair| pair.keys_match())
        .map_err(|err| WharfError::Untrusted(format!("the certificate it issued: {err}")))
    }
}

/// How to reach one Wharf, and as whom.
pub struct Link {
    url: WharfUrl,
    ca: Option<CertificateDer<'static>>,
    identity: Option<Identity>,
}

/// The certificate a Wharf showed before its CA was known.
pub(super) struct Presented {
    leaf: CertificateDer<'static>,
    intermediates: Vec<CertificateDer<'static>>,
}

impl Presented {
    /// Check it as an ordinary connection would have: chain to `ca`, name,
    /// validity and use.
    pub(super) fn verify(
        &self,
        ca: &CertificateDer<'static>,
        url: &WharfUrl,
    ) -> Result<(), WharfError> {
        WebPkiServerVerifier::builder_with_provider(roots(ca)?, provider())
            .build()
            .map_err(|err| WharfError::Untrusted(err.to_string()))?
            .verify_server_cert(
                &self.leaf,
                &self.intermediates,
                &url.server_name(),
                &[],
                UnixTime::now(),
            )
            .map_err(|err| WharfError::Untrusted(format!("its certificate: {err}")))?;
        Ok(())
    }
}

/// Keeps the certificate for [`Presented::verify`] instead of judging it.
/// The handshake signature is checked as usual, so the peer does hold the
/// certificate's key. Only for registration, whose answer carries the CA.
#[derive(Debug)]
struct Capture {
    provider: Arc<CryptoProvider>,
    seen: Mutex<Option<(CertificateDer<'static>, Vec<CertificateDer<'static>>)>>,
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.seen.lock().unwrap() = Some((
            leaf.clone().into_owned(),
            intermediates
                .iter()
                .map(|c| c.clone().into_owned())
                .collect(),
        ));
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

impl Link {
    /// A Wharf whose CA is pinned.
    pub fn new(
        url: &WharfUrl,
        ca_pem: &str,
        identity: Option<Identity>,
    ) -> Result<Self, WharfError> {
        Ok(Self {
            url: url.clone(),
            ca: Some(certificate(ca_pem)?),
            identity,
        })
    }

    /// A Wharf whose CA comes with its answer. No identity is ever shown.
    pub(super) fn first_contact(url: &WharfUrl) -> Self {
        Self {
            url: url.clone(),
            ca: None,
            identity: None,
        }
    }

    /// Send one request and read its answer, whatever its status.
    pub async fn send(
        self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Answer, WharfError> {
        let ca = self
            .ca
            .as_ref()
            .ok_or_else(|| WharfError::Local("the Wharf's CA is not pinned".into()))?;
        let builder = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(tls)?
            .with_root_certificates(roots(ca)?);
        let config = match self.identity {
            Some(id) => builder
                .with_client_auth_cert(vec![id.certificate], id.key)
                .map_err(tls)?,
            None => builder.with_no_client_auth(),
        };
        exchange(&self.url, config, method, path, bearer, body).await
    }

    /// As [`Link::send`], before the CA is known.
    pub(super) async fn send_showing_certificate(
        self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> Result<(Answer, Presented), WharfError> {
        let capture = Arc::new(Capture {
            provider: provider(),
            seen: Mutex::new(None),
        });
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(tls)?
            .dangerous()
            .with_custom_certificate_verifier(capture.clone())
            .with_no_client_auth();
        let answer = exchange(&self.url, config, method, path, bearer, body).await?;
        let (leaf, intermediates) = capture
            .seen
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| WharfError::Untrusted("it showed no certificate".into()))?;
        Ok((
            answer,
            Presented {
                leaf,
                intermediates,
            },
        ))
    }
}

fn tls(err: rustls::Error) -> WharfError {
    WharfError::Tls(err.to_string())
}

/// TLS 1.3 reports a refused client certificate on the first read, so a
/// rustls error counts as TLS wherever it shows up.
fn io_error(err: io::Error) -> WharfError {
    match err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    {
        Some(why) => WharfError::Tls(why.to_string()),
        None => WharfError::Transport(err.to_string()),
    }
}

async fn exchange(
    url: &WharfUrl,
    config: rustls::ClientConfig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> Result<Answer, WharfError> {
    let body = body.map(Value::to_string).unwrap_or_default();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\nContent-Length: {}\r\n",
        url.authority(),
        body.len()
    );
    if !body.is_empty() {
        request.push_str("Content-Type: application/json\r\n");
    }
    if let Some(token) = bearer {
        // The token came from the Wharf: it must not add header lines.
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(WharfError::Protocol("unusable poll token".into()));
        }
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(&body);

    let mut stream = timeout(CONNECT_TIMEOUT, async {
        let tcp = TcpStream::connect((url.host.as_str(), url.port)).await?;
        tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(url.server_name(), tcp)
            .await
    })
    .await
    .map_err(|_| WharfError::Transport("connecting took too long".into()))?
    .map_err(io_error)?;
    timeout(ANSWER_TIMEOUT, async {
        let sent = async {
            stream.write_all(request.as_bytes()).await?;
            stream.flush().await
        }
        .await;
        match read_answer(&mut stream).await {
            // The answer, or the alert, says more than a failed write.
            Err(WharfError::Transport(why)) => Err(sent
                .map_err(io_error)
                .err()
                .unwrap_or(WharfError::Transport(why))),
            other => other,
        }
    })
    .await
    .map_err(|_| WharfError::Transport("the answer took too long".into()))?
}

/// The Wharf's answer to one request.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    /// Names in lowercase.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The JSON body when the status is `want`; the typed error otherwise.
    pub(super) fn expect<T: DeserializeOwned>(&self, want: u16) -> Result<T, WharfError> {
        match self.status {
            status if status == want => serde_json::from_slice(&self.body).map_err(|_| {
                WharfError::Protocol(format!("{status} with a body of another shape"))
            }),
            429 => Err(WharfError::RateLimited {
                wait: self
                    .retry_after()
                    .unwrap_or(Duration::from_secs(DEFAULT_RETRY_AFTER)),
            }),
            status @ 400..=499 => Err(WharfError::Refused {
                status,
                reason: self
                    .text_field("error")
                    .unwrap_or_else(|| "no reason given".into()),
            }),
            status @ 500..=599 => Err(WharfError::Unavailable { status }),
            status => Err(WharfError::Protocol(format!("unexpected status {status}"))),
        }
    }

    /// A string field of the JSON body, made safe to print on a terminal.
    pub(super) fn text_field(&self, name: &str) -> Option<String> {
        let body: Value = serde_json::from_slice(&self.body).ok()?;
        let text: String = body
            .get(name)?
            .as_str()?
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();
        (!text.is_empty()).then_some(text)
    }

    /// `Retry-After` in seconds, if the Wharf sends one. The contract does
    /// not promise it.
    pub(super) fn retry_after(&self) -> Option<Duration> {
        let seconds: u64 = self.header("retry-after")?.parse().ok()?;
        Some(Duration::from_secs(seconds.clamp(1, MAX_RETRY_AFTER)))
    }
}

async fn read_answer<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Answer, WharfError> {
    let protocol = |why: &str| WharfError::Protocol(why.to_string());
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if raw.len() > MAX_HEAD {
            return Err(protocol("headers too long"));
        }
        match stream.read(&mut chunk).await.map_err(io_error)? {
            0 => return Err(WharfError::Transport("the connection was cut".into())),
            n => raw.extend_from_slice(&chunk[..n]),
        }
    };
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| protocol("unreadable headers"))?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.strip_prefix("HTTP/1.1 "))
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| protocol("not an HTTP/1.1 answer"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    // The Wharf sends whole bodies with their length. Anything else would
    // need a second way to tell a complete answer from a cut one.
    let mut lengths = headers.iter().filter(|(n, _)| n == "content-length");
    let length: usize = lengths
        .next()
        .and_then(|(_, v)| v.parse().ok())
        .ok_or_else(|| protocol("no usable Content-Length"))?;
    if lengths.next().is_some() || headers.iter().any(|(n, _)| n == "transfer-encoding") {
        return Err(protocol("unclear body length"));
    }
    if length > MAX_BODY {
        return Err(protocol("body too long"));
    }
    let mut body = raw.split_off(end + 4);
    while body.len() < length {
        match stream.read(&mut chunk).await.map_err(io_error)? {
            0 => return Err(WharfError::Transport("the answer was cut short".into())),
            n => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(length);
    Ok(Answer {
        status,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let shown = |text: &str| WharfUrl::parse(text).map(|u| u.to_string()).ok();
        let ok = |text, want: &str| assert_eq!(shown(text).as_deref(), Some(want), "{text}");
        ok("https://Wharf.Example", "https://wharf.example:443");
        ok("https://wharf.example:8443/", "https://wharf.example:8443");
        ok("https://10.0.0.1:8443", "https://10.0.0.1:8443");
        ok("https://[fd00::1]:8443", "https://[fd00::1]:8443");
        ok("https://[fd00::1]", "https://[fd00::1]:443");
        // What is saved reads back the same.
        ok("https://wharf.example:443", "https://wharf.example:443");
        for bad in [
            "http://wharf.example",
            "wharf.example",
            "https://",
            "https://wharf.example/v0",
            "https://wharf.example:0",
            "https://wharf.example:+1",
            "https://wharf.example:99999",
            "https://wharf.example:",
            "https://user@wharf.example",
            "https://fd00::1",
            "https://[wharf.example]",
            "https://wharf.example\r\nX: y",
        ] {
            assert_eq!(shown(bad), None, "{bad}");
        }
    }

    async fn read(raw: &str) -> Result<Answer, WharfError> {
        read_answer(&mut raw.as_bytes()).await
    }

    #[tokio::test]
    async fn an_answer_is_whole_or_an_error() {
        let ok = read("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-A: b\r\n\r\n{}extra")
            .await
            .unwrap();
        assert_eq!((ok.status, ok.body.as_slice()), (200, &b"{}"[..]));
        assert_eq!(ok.header("x-a"), Some("b"));

        for cut in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Le",
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}",
        ] {
            let got = read(cut).await;
            assert!(
                matches!(got, Err(WharfError::Transport(_))),
                "{cut:?}: {got:?}"
            );
        }
        for odd in [
            "SSH-2.0-x\r\n\r\n",
            "HTTP/1.1 2\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\n\r\n{}",
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n{}",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            "HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n",
        ] {
            let got = read(odd).await;
            assert!(
                matches!(got, Err(WharfError::Protocol(_))),
                "{odd:?}: {got:?}"
            );
        }
    }

    #[test]
    fn statuses_become_typed_errors() {
        let answer = |status, body: &str, retry: Option<&str>| Answer {
            status,
            headers: retry
                .map(|v| ("retry-after".to_string(), v.to_string()))
                .into_iter()
                .collect(),
            body: body.as_bytes().to_vec(),
        };
        let err = |a: Answer| a.expect::<Value>(200).unwrap_err();
        match err(answer(403, "{\"error\": \"no\\u001b[2J way\"}", None)) {
            WharfError::Refused {
                status: 403,
                reason,
            } => assert_eq!(reason, "no[2J way"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            err(answer(503, "", None)),
            WharfError::Unavailable { status: 503 }
        ));
        assert!(matches!(
            err(answer(302, "", None)),
            WharfError::Protocol(_)
        ));
        assert!(matches!(
            err(answer(200, "ok", None)),
            WharfError::Protocol(_)
        ));
        for (header, seconds) in [
            (None, 3600),
            (Some("30"), 30),
            (Some("0"), 1),
            (Some("86400"), 86400),
            (Some("999999"), 86400),
            (Some("Mon, 28 Dec 2026 12:00:00 GMT"), 3600),
        ] {
            match err(answer(429, "{}", header)) {
                WharfError::RateLimited { wait } => assert_eq!(wait.as_secs(), seconds),
                other => panic!("{other:?}"),
            }
        }
    }
}
