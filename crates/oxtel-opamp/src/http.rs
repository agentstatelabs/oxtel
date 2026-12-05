//! OpAMP over plain HTTP: each status report is a POST, and the response
//! carries the server's message.

use std::io::Read;
use std::time::Duration;

use prost::Message;

use crate::describe::uuid_text;
use crate::proto;
use crate::transport::{Failure, MAX_MESSAGE, Tls, read_file};

/// Bodies larger than this go gzipped.
const GZIP_OVER: usize = 1024;

pub(crate) struct HttpTransport {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(String, String)>,
    timeout: Duration,
}

impl HttpTransport {
    pub(crate) fn new(
        url: &str,
        headers: Vec<(String, String)>,
        tls: &Tls,
        timeout: Duration,
    ) -> Result<Self, String> {
        Ok(HttpTransport {
            agent: agent(tls)?,
            url: url.to_string(),
            headers,
            timeout,
        })
    }

    /// Send `message` and return the server's reply.
    pub(crate) fn exchange(
        &self,
        message: &proto::AgentToServer,
        timeout: Option<Duration>,
    ) -> Result<proto::ServerToAgent, Failure> {
        let mut body = message.encode_to_vec();
        let gzip = body.len() > GZIP_OVER;
        if gzip {
            body = gzipped(&body).map_err(|e| Failure::Transport(e.to_string()))?;
        }
        let mut request = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(timeout.unwrap_or(self.timeout)))
            .build()
            .header("Content-Type", "application/x-protobuf")
            .header("OpAMP-Instance-UID", uuid_text(&message.instance_uid));
        if gzip {
            request = request.header("Content-Encoding", "gzip");
        }
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let mut response = request.send(&body[..]).map_err(|e| match e {
            ureq::Error::Timeout(_) => Failure::Transport("no answer in time".into()),
            e => Failure::Transport(e.to_string()),
        })?;
        let status = response.status().as_u16();
        if matches!(status, 429 | 503) {
            return Err(Failure::Throttled(retry_after(&response)));
        }
        if !(200..300).contains(&status) {
            let reason = response
                .body_mut()
                .with_config()
                .limit(1024)
                .read_to_string()
                .unwrap_or_default();
            return Err(Failure::Status(status, reason.trim().to_string()));
        }
        let gzipped_reply = response
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
        let reply = response
            .body_mut()
            .with_config()
            .limit(MAX_MESSAGE as u64)
            .read_to_vec()
            .map_err(|e| Failure::Transport(format!("couldn't read the reply: {e}")))?;
        let reply = if gzipped_reply {
            gunzipped(&reply)?
        } else {
            reply
        };
        proto::ServerToAgent::decode(&reply[..])
            .map_err(|e| Failure::Malformed(format!("the reply isn't an OpAMP message: {e}")))
    }
}

fn gzipped(body: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(body)?;
    encoder.finish()
}

fn gunzipped(body: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .take(MAX_MESSAGE as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| Failure::Malformed(format!("the reply isn't valid gzip: {e}")))?;
    if out.len() > MAX_MESSAGE {
        return Err(Failure::Malformed("the reply is too large".into()));
    }
    Ok(out)
}

/// `Retry-After` in seconds; the date form isn't used by OpAMP servers.
fn retry_after(response: &ureq::http::Response<ureq::Body>) -> Option<Duration> {
    let value = response.headers().get("retry-after")?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn agent(tls: &Tls) -> Result<ureq::Agent, String> {
    use ureq::tls::{ClientCert, PemItem, RootCerts, TlsConfig, parse_pem};

    let mut config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .user_agent(concat!("oxtel-opamp/", env!("CARGO_PKG_VERSION")));
    if !tls.is_empty() {
        let certificates = |path: &std::path::Path, what: &str| {
            let pem = read_file(path, what)?;
            let certs: Vec<_> = parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(PemItem::Certificate(cert)) => Some(Ok(cert)),
                    Ok(_) => None,
                    Err(e) => Some(Err(e)),
                })
                .collect::<Result<_, _>>()
                .map_err(|e| format!("the {what} {} isn't valid PEM: {e}", path.display()))?;
            if certs.is_empty() {
                return Err(format!(
                    "the {what} {} holds no PEM certificate",
                    path.display()
                ));
            }
            Ok(certs)
        };
        let mut builder = TlsConfig::builder();
        if let Some(ca) = &tls.certificate {
            builder = builder.root_certs(RootCerts::new_with_certs(&certificates(
                ca,
                "CA certificate file",
            )?));
        }
        if let Some((cert, key)) = tls.client_identity()? {
            let chain = certificates(cert, "client certificate file")?;
            let pem = read_file(key, "client key file")?;
            let key = parse_pem(&pem)
                .find_map(|item| match item {
                    Ok(PemItem::PrivateKey(key)) => Some(key),
                    _ => None,
                })
                .ok_or_else(|| {
                    format!(
                        "the client key file {} holds no PEM private key",
                        key.display()
                    )
                })?;
            builder = builder.client_cert(Some(ClientCert::new_with_certs(&chain, key)));
        }
        config = config.tls_config(builder.build());
    }
    Ok(ureq::Agent::new_with_config(config.build()))
}
