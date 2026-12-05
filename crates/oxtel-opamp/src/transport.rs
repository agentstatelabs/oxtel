//! What the HTTP and WebSocket transports share.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The largest server message read, before or after gzip: remote
/// configurations are a few hundred bytes.
pub(crate) const MAX_MESSAGE: usize = 1 << 20;

/// Why a message didn't get through.
#[derive(Debug, PartialEq)]
pub(crate) enum Failure {
    /// The server is overloaded (429 or 503): come back after this long,
    /// if it said.
    Throttled(Option<Duration>),
    /// The server answered with this HTTP status, and maybe a reason.
    Status(u16, String),
    /// No connection, or it broke.
    Transport(String),
    /// The server's answer wasn't an OpAMP message.
    Malformed(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Throttled(_) => f.write_str("the server is overloaded"),
            Failure::Status(status, reason) if reason.is_empty() => {
                write!(f, "the server answered {status}")
            }
            Failure::Status(status, reason) => write!(f, "the server answered {status}: {reason}"),
            Failure::Transport(e) | Failure::Malformed(e) => f.write_str(e),
        }
    }
}

/// The TLS files for `https` and `wss` endpoints, each a PEM file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tls {
    /// The certificates that may sign the server's: when set, the only
    /// ones trusted, in place of the bundled roots.
    pub(crate) certificate: Option<PathBuf>,
    /// The client certificate (or chain) for mutual TLS.
    pub(crate) client_certificate: Option<PathBuf>,
    /// Its private key.
    pub(crate) client_key: Option<PathBuf>,
}

impl Tls {
    pub(crate) fn is_empty(&self) -> bool {
        self == &Tls::default()
    }

    /// The client certificate and key: both or neither.
    pub(crate) fn client_identity(&self) -> Result<Option<(&Path, &Path)>, String> {
        match (&self.client_certificate, &self.client_key) {
            (Some(cert), Some(key)) => Ok(Some((cert, key))),
            (None, None) => Ok(None),
            (Some(cert), None) => Err(format!(
                "the client certificate {} has no key",
                cert.display()
            )),
            (None, Some(key)) => Err(format!(
                "the client key {} has no certificate",
                key.display()
            )),
        }
    }
}

/// The file at `path`, or why it can't be read.
pub(crate) fn read_file(path: &Path, what: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("can't read the {what} {}: {e}", path.display()))
}

/// `key1=value1,key2=value2`, values percent-decoded, as
/// `OTEL_EXPORTER_OTLP_HEADERS` has them. Malformed pairs are skipped.
///
/// ```
/// assert_eq!(
///     oxtel_opamp::parse_headers("authorization=Bearer%20abc, x-team=a"),
///     [
///         ("authorization".to_string(), "Bearer abc".to_string()),
///         ("x-team".to_string(), "a".to_string()),
///     ]
/// );
/// ```
pub fn parse_headers(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let k = k.trim();
            if k.is_empty() {
                return None;
            }
            Some((k.to_string(), percent_decode(v.trim())?))
        })
        .collect()
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The transport an endpoint's scheme picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheme {
    Http,
    Https,
    Ws,
    Wss,
}

impl Scheme {
    pub(crate) fn of(endpoint: &str) -> Option<Scheme> {
        let (scheme, _) = endpoint.trim().split_once("://")?;
        Some(match scheme.to_ascii_lowercase().as_str() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            "ws" => Scheme::Ws,
            "wss" => Scheme::Wss,
            _ => return None,
        })
    }

    pub(crate) fn is_websocket(self) -> bool {
        matches!(self, Scheme::Ws | Scheme::Wss)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes_pick_the_transport() {
        assert_eq!(
            Scheme::of("http://localhost:4320/v1/opamp"),
            Some(Scheme::Http)
        );
        assert_eq!(Scheme::of("HTTPS://h/v1/opamp"), Some(Scheme::Https));
        assert_eq!(Scheme::of("ws://h:4320/v1/opamp"), Some(Scheme::Ws));
        assert_eq!(Scheme::of("wss://h/v1/opamp"), Some(Scheme::Wss));
        assert_eq!(Scheme::of("grpc://h"), None);
        assert_eq!(Scheme::of("localhost:4320"), None);
    }

    #[test]
    fn headers_skip_what_doesnt_parse() {
        assert_eq!(
            parse_headers("a=1,=2,b,c=%zz,d = x%2Cy "),
            [
                ("a".to_string(), "1".to_string()),
                ("d".to_string(), "x,y".to_string())
            ]
        );
    }
}
