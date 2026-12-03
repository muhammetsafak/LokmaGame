//! Fetching bytes over HTTPS, behind a trait so the update logic is tested
//! without a network.
//!
//! Every download has a size limit and a time limit. Plain HTTP is only ever
//! used against the loopback interface (for local testing); see [`BaseUrl`].

use std::fmt;
use std::time::Duration;

/// Whole-request time limit (connect, redirects, body).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: u32 = 5;

#[derive(Debug)]
pub enum TransportError {
    /// The body is larger than the limit given to [`Transport::get`].
    TooLarge { limit: u64 },
    /// The server answered with an error status.
    Status(u16),
    /// Anything else: DNS, connect, TLS, timeout, a redirect to plain HTTP.
    Other(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { limit } => write!(f, "the download is larger than {limit} bytes"),
            Self::Status(code) => write!(f, "the server answered HTTP {code}"),
            Self::Other(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Fetches one URL. Implementations must stop reading after `max_bytes` and
/// report [`TransportError::TooLarge`] instead of returning a truncated body.
pub trait Transport {
    fn get(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, TransportError>;
}

/// The real client: `ureq` with rustls (no system OpenSSL).
pub struct HttpsTransport {
    agent: ureq::Agent,
}

impl HttpsTransport {
    /// A client that follows redirects only between HTTPS URLs. When `base`
    /// is a loopback HTTP URL, plain HTTP is allowed and redirects are not
    /// followed at all, so a local test server cannot bounce the client
    /// anywhere else.
    pub fn for_base(base: &BaseUrl) -> Self {
        let loopback_http = !base.is_https();
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .https_only(!loopback_http)
            .max_redirects(if loopback_http { 0 } else { MAX_REDIRECTS })
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl Transport for HttpsTransport {
    fn get(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, TransportError> {
        let mut response = self.agent.get(url).call().map_err(map_error)?;
        // Error statuses already failed above, but a 3xx that was not followed
        // (redirects are off for loopback HTTP) or a 204 is not a manifest.
        if response.status().as_u16() != 200 {
            return Err(TransportError::Status(response.status().as_u16()));
        }
        // An honest server tells the size up front; do not even start reading.
        let declared = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if declared.is_some_and(|len| len > max_bytes) {
            return Err(TransportError::TooLarge { limit: max_bytes });
        }
        response
            .body_mut()
            .with_config()
            .limit(max_bytes)
            .read_to_vec()
            .map_err(map_error)
    }
}

fn map_error(err: ureq::Error) -> TransportError {
    match err {
        ureq::Error::StatusCode(code) => TransportError::Status(code),
        ureq::Error::BodyExceedsLimit(limit) => TransportError::TooLarge { limit },
        other => TransportError::Other(other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Base URL
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadBaseUrl(pub String);

impl fmt::Display for BadBaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for BadBaseUrl {}

/// The directory the manifest and archives are served from: `https://`, or
/// `http://` only for `127.0.0.1` / `localhost`. Always ends with `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl {
    url: String,
    https: bool,
}

impl BaseUrl {
    pub fn parse(text: &str) -> Result<Self, BadBaseUrl> {
        let bad = |why: &str| BadBaseUrl(format!("update URL {text:?}: {why}"));
        let (https, rest) = if let Some(rest) = text.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = text.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(bad("only https:// is accepted"));
        };
        if rest.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(bad("contains whitespace or control characters"));
        }
        if rest.contains(['?', '#', '\\']) {
            return Err(bad("must not carry a query, a fragment or backslashes"));
        }
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        if authority.contains('@') {
            return Err(bad("must not carry credentials"));
        }
        let host = host_of(authority);
        if host.is_empty() {
            return Err(bad("has no host"));
        }
        if !https && !is_loopback_host(host) {
            return Err(bad(
                "plain http:// is only accepted for 127.0.0.1 and localhost",
            ));
        }
        let mut url = format!(
            "{}://{authority}{path}",
            if https { "https" } else { "http" }
        );
        if !url.ends_with('/') {
            url.push('/');
        }
        Ok(Self { url, https })
    }

    pub fn is_https(&self) -> bool {
        self.https
    }

    pub fn as_str(&self) -> &str {
        &self.url
    }

    /// The URL of a file next to the manifest. `name` must be a plain file
    /// name (see `manifest::is_plain_file_name`).
    pub fn join(&self, name: &str) -> String {
        format!("{}{name}", self.url)
    }
}

/// Host part of `host[:port]`, without brackets handling (IPv6 literals are
/// never loopback-accepted, so they only need to not look like `127.0.0.1`).
fn host_of(authority: &str) -> &str {
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")
}
