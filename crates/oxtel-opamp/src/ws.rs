//! OpAMP over a WebSocket: one connection that both sides send messages
//! down whenever they like, so the server can push a new configuration at
//! once. Each message is a header, the varint 0, then the protobuf.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use prost::Message as _;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

use crate::describe::uuid_text;
use crate::proto;
use crate::transport::{Failure, MAX_MESSAGE, Tls, read_file};

/// How long a read waits before the client checks whether it should send
/// a heartbeat or stop.
const POLL: Duration = Duration::from_millis(250);

pub(crate) struct WsTransport {
    url: String,
    host: String,
    port: u16,
    tls: Option<Arc<rustls::ClientConfig>>,
    headers: Vec<(String, String)>,
    timeout: Duration,
}

impl WsTransport {
    pub(crate) fn new(
        url: &str,
        headers: Vec<(String, String)>,
        tls: &Tls,
        timeout: Duration,
    ) -> Result<Self, String> {
        let secure = url.trim().to_ascii_lowercase().starts_with("wss://");
        let (host, port) = host_port(url, if secure { 443 } else { 80 })
            .ok_or_else(|| format!("{url} isn't a ws:// or wss:// URL with a host"))?;
        Ok(WsTransport {
            url: url.trim().to_string(),
            host,
            port,
            tls: secure.then(|| client_config(tls)).transpose()?,
            headers,
            timeout,
        })
    }

    /// Connect and complete the WebSocket handshake.
    pub(crate) fn connect(&self, instance_uid: &[u8]) -> Result<WsConnection, Failure> {
        let tcp = self.tcp().map_err(|e| {
            Failure::Transport(format!(
                "couldn't connect to {}:{}: {e}",
                self.host, self.port
            ))
        })?;
        tcp.set_read_timeout(Some(self.timeout))
            .and_then(|()| tcp.set_write_timeout(Some(self.timeout)))
            .and_then(|()| tcp.set_nodelay(true))
            .map_err(|e| Failure::Transport(e.to_string()))?;
        let stream = match &self.tls {
            None => Stream::Plain(tcp),
            Some(config) => {
                let name = ServerName::try_from(self.host.clone())
                    .map_err(|e| Failure::Transport(format!("{}: {e}", self.host)))?;
                let connection = rustls::ClientConnection::new(Arc::clone(config), name)
                    .map_err(|e| Failure::Transport(e.to_string()))?;
                Stream::Tls(Box::new(rustls::StreamOwned::new(connection, tcp)))
            }
        };
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| Failure::Transport(e.to_string()))?;
        let headers = request.headers_mut();
        let uid = uuid_text(instance_uid);
        for (name, value) in self
            .headers
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .chain([("OpAMP-Instance-UID", uid.as_str())])
        {
            let name = tungstenite::http::HeaderName::try_from(name)
                .map_err(|e| Failure::Transport(format!("the header {name:?}: {e}")))?;
            let value = tungstenite::http::HeaderValue::try_from(value)
                .map_err(|e| Failure::Transport(format!("the header {name}'s value: {e}")))?;
            headers.insert(name, value);
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) = tungstenite::client::client_with_config(request, stream, Some(config))
            .map_err(|e| match e {
                HandshakeError::Failure(tungstenite::Error::Http(response)) => {
                    let status = response.status().as_u16();
                    if matches!(status, 429 | 503) {
                        let after = response
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.trim().parse::<u64>().ok())
                            .map(Duration::from_secs);
                        Failure::Throttled(after)
                    } else {
                        Failure::Status(status, "refused the WebSocket".into())
                    }
                }
                HandshakeError::Failure(e) => Failure::Transport(e.to_string()),
                HandshakeError::Interrupted(_) => Failure::Transport("no answer in time".into()),
            })?;
        socket
            .get_ref()
            .tcp()
            .set_read_timeout(Some(POLL))
            .map_err(|e| Failure::Transport(e.to_string()))?;
        Ok(WsConnection { socket })
    }

    fn tcp(&self) -> io::Result<TcpStream> {
        let mut last = None;
        for addr in (self.host.as_str(), self.port).to_socket_addrs()? {
            match TcpStream::connect_timeout(&addr, self.timeout) {
                Ok(tcp) => return Ok(tcp),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("the host has no address")))
    }
}

pub(crate) struct WsConnection {
    socket: WebSocket<Stream>,
}

impl WsConnection {
    pub(crate) fn send(&mut self, message: &proto::AgentToServer) -> Result<(), Failure> {
        let mut frame = Vec::with_capacity(message.encoded_len() + 1);
        frame.push(0);
        message
            .encode(&mut frame)
            .map_err(|e| Failure::Transport(e.to_string()))?;
        self.socket
            .send(Message::binary(frame))
            .map_err(|e| Failure::Transport(e.to_string()))
    }

    /// The server's next message, waiting a moment for it: `None` if none
    /// came in that time.
    pub(crate) fn receive(&mut self) -> Result<Option<proto::ServerToAgent>, Failure> {
        match self.socket.read() {
            Ok(Message::Binary(data)) => decode(&data).map(Some),
            Ok(Message::Close(_)) => Err(Failure::Transport(
                "the server closed the connection".into(),
            )),
            Ok(_) => {
                // A ping's pong goes out with the next write; send it now.
                let _ = self.socket.flush();
                Ok(None)
            }
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Err(
                Failure::Transport("the server closed the connection".into()),
            ),
            Err(e) => Err(Failure::Transport(e.to_string())),
        }
    }

    pub(crate) fn close(mut self) {
        let _ = self.socket.close(None);
        // Wait briefly for the server's close frame.
        for _ in 0..4 {
            match self.socket.read() {
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }
}

/// A WebSocket message: the header, which must be 0, then the protobuf.
pub(crate) fn decode(mut data: &[u8]) -> Result<proto::ServerToAgent, Failure> {
    let header = prost::encoding::decode_varint(&mut data)
        .map_err(|e| Failure::Malformed(format!("the message's header: {e}")))?;
    if header != 0 {
        return Err(Failure::Malformed(format!(
            "the message's header is {header}, not 0"
        )));
    }
    proto::ServerToAgent::decode(data)
        .map_err(|e| Failure::Malformed(format!("the message isn't an OpAMP message: {e}")))
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(tcp) => tcp,
            Stream::Tls(tls) => &tls.sock,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// rustls set up as for `https`: the bundled roots unless a CA file is
/// given, and a client certificate for mutual TLS if one is.
fn client_config(tls: &Tls) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    match &tls.certificate {
        Some(ca) => {
            let pem = read_file(ca, "CA certificate file")?;
            for cert in certificates(&pem, ca, "CA certificate file")? {
                roots
                    .add(cert)
                    .map_err(|e| format!("the CA certificate file {}: {e}", ca.display()))?;
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    // ring, as ureq uses for HTTP. rustls 0.23.48 deprecates ring's
    // provider for lacking post-quantum key exchange; its replacement
    // would add aws-lc-rs.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots);
    let config = match tls.client_identity()? {
        None => builder.with_no_client_auth(),
        Some((cert, key)) => {
            let chain = certificates(
                &read_file(cert, "client certificate file")?,
                cert,
                "client certificate file",
            )?;
            let key_pem = read_file(key, "client key file")?;
            let key = PrivateKeyDer::from_pem_slice(&key_pem).map_err(|_| {
                format!(
                    "the client key file {} holds no PEM private key",
                    key.display()
                )
            })?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| format!("the client certificate {}: {e}", cert.display()))?
        }
    };
    Ok(Arc::new(config))
}

fn certificates(
    pem: &[u8],
    path: &std::path::Path,
    what: &str,
) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("the {what} {} isn't valid PEM: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "the {what} {} holds no PEM certificate",
            path.display()
        ));
    }
    Ok(certs)
}

/// The host and port of a `scheme://host[:port]/...` URL. User
/// information is left out, and an IPv6 address loses its brackets.
fn host_port(url: &str, default_port: u16) -> Option<(String, u16)> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (host, after) = v6.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    let port = port.map_or(Some(default_port), |p| p.parse().ok())?;
    (!host.is_empty()).then(|| (host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_ports_from_urls() {
        assert_eq!(
            host_port("ws://localhost:4320/v1/opamp", 80),
            Some(("localhost".into(), 4320))
        );
        assert_eq!(
            host_port("wss://user:pw@opamp.example/v1/opamp", 443),
            Some(("opamp.example".into(), 443))
        );
        assert_eq!(
            host_port("ws://[::1]:9/v1/opamp", 80),
            Some(("::1".into(), 9))
        );
        assert_eq!(host_port("ws:///v1/opamp", 80), None);
        assert_eq!(host_port("ws://h:port/", 80), None);
    }

    #[test]
    fn messages_need_the_zero_header() {
        let message = proto::ServerToAgent {
            flags: 1,
            ..Default::default()
        };
        let mut frame = vec![0];
        message.encode(&mut frame).unwrap();
        assert_eq!(decode(&frame).unwrap(), message);
        frame[0] = 1;
        assert!(decode(&frame).is_err());
        assert!(decode(&[]).is_err());
    }
}
