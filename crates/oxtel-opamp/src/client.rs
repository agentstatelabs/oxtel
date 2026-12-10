//! The client: its builder, and the thread that talks to the server.

use std::fmt;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxtel_sdk::Resource;

use crate::Agent;
use crate::describe::{self, uuid_text};
use crate::http::HttpTransport;
use crate::protocol::{Outcome, Protocol};
use crate::transport::{Failure, Scheme, Tls};

/// How long the client waits for the server to take its goodbye on
/// shutdown.
const GOODBYE: Duration = Duration::from_secs(2);
/// The first wait after a failure, doubling with each one after it.
const FIRST_RETRY: Duration = Duration::from_secs(1);
/// The longest wait between attempts.
const LONGEST_RETRY: Duration = Duration::from_secs(120);
/// The shortest wait after a server says it's overloaded, as the
/// specification recommends.
const THROTTLED_RETRY: Duration = Duration::from_secs(30);
/// How long the program's log stays quiet after saying the server can't
/// be reached.
const QUIET: Duration = Duration::from_secs(300);

/// A running OpAMP client. It reports to the server from a thread of its
/// own, `oxtel-opamp`, until it's dropped; then it tells the server it's
/// going away.
///
/// ```no_run
/// use oxtel_opamp::{Agent, Health, OpampClient, RemoteConfig};
///
/// struct Program;
///
/// impl Agent for Program {
///     fn apply(&self, config: &RemoteConfig) -> Result<(), String> {
///         // Change the sampler, filters and signals, or say why not.
///         Ok(())
///     }
///     fn effective(&self) -> RemoteConfig {
///         RemoteConfig::default()
///     }
///     fn health(&self) -> Health {
///         Health::up()
///     }
/// }
///
/// let client = OpampClient::builder("http://localhost:4320/v1/opamp")
///     .with_header("authorization", "Bearer abc")
///     .start(Program)?;
/// # Ok::<(), oxtel_opamp::Error>(())
/// ```
pub struct OpampClient {
    endpoint: String,
    instance_uid: String,
    control: Option<mpsc::Sender<()>>,
    // In a mutex only so that the client is Sync, and can be kept in a
    // static.
    done: Mutex<mpsc::Receiver<()>>,
}

impl OpampClient {
    /// A builder for a client of the server at `endpoint`: an `http://` or
    /// `https://` URL, such as `http://localhost:4320/v1/opamp`, or with
    /// the `websocket` feature, `ws://` or `wss://`.
    pub fn builder(endpoint: impl Into<String>) -> OpampClientBuilder {
        OpampClientBuilder {
            endpoint: endpoint.into(),
            headers: Vec::new(),
            resource: None,
            heartbeat: Duration::from_secs(30),
            timeout: Duration::from_secs(10),
            tls: Tls::default(),
        }
    }

    /// The server's endpoint, without any user information or query in
    /// it, as the program's log names it.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The instance uid the client started with, as a UUID. The server
    /// may assign another.
    pub fn instance_uid(&self) -> &str {
        &self.instance_uid
    }

    /// Tell the server the client is going away, and stop. Dropping the
    /// client does the same.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.send(());
            let done = self.done.get_mut().unwrap_or_else(|e| e.into_inner());
            let _ = done.recv_timeout(GOODBYE + Duration::from_secs(1));
        }
    }
}

impl Drop for OpampClient {
    fn drop(&mut self) {
        self.stop();
    }
}

impl fmt::Debug for OpampClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpampClient")
            .field("endpoint", &self.endpoint)
            .field("instance_uid", &self.instance_uid)
            .finish_non_exhaustive()
    }
}

/// Configures an [`OpampClient`]. Start with [`OpampClient::builder`].
#[must_use = "a builder does nothing until `start`"]
pub struct OpampClientBuilder {
    endpoint: String,
    headers: Vec<(String, String)>,
    resource: Option<Resource>,
    heartbeat: Duration,
    timeout: Duration,
    tls: Tls,
}

impl OpampClientBuilder {
    /// Send this header with every request, such as `authorization`.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Send these headers with every request: for example
    /// [`parse_headers`](crate::parse_headers) of `OXTEL_OPAMP_HEADERS`.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.headers.extend(headers);
        self
    }

    /// Describe the program with `resource`: its `service.*` attributes
    /// identify it, and the rest describe where it runs. Its
    /// `service.instance.id`, when it's a UUID, is the instance uid.
    /// Default: [`Resource::from_env`].
    pub fn with_resource(mut self, resource: Resource) -> Self {
        self.resource = Some(resource);
        self
    }

    /// How often to report when nothing has changed, which over HTTP is
    /// how often the client asks the server for news. The server may ask
    /// for another interval. Default: 30 s.
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat = interval.max(Duration::from_millis(10));
        self
    }

    /// How long a request, or a connection attempt, may take. Default:
    /// 10 s.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(10));
        self
    }

    /// Trust only the certificates in this PEM file for `https` and `wss`
    /// endpoints, in place of the bundled roots.
    pub fn with_certificate(mut self, path: impl Into<PathBuf>) -> Self {
        self.tls.certificate = Some(path.into());
        self
    }

    /// Present this client certificate (a PEM file, possibly a chain) and
    /// key for mutual TLS.
    pub fn with_client_certificate(
        mut self,
        certificate: impl Into<PathBuf>,
        key: impl Into<PathBuf>,
    ) -> Self {
        self.tls.client_certificate = Some(certificate.into());
        self.tls.client_key = Some(key.into());
        self
    }

    /// Start reporting to the server, on the `oxtel-opamp` thread. Fails
    /// only if the endpoint or the TLS files are unusable; a server that
    /// can't be reached yet is tried again, with a backoff, and the
    /// program's log says so.
    pub fn start(self, agent: impl Agent) -> Result<OpampClient, Error> {
        let endpoint = self.endpoint.trim().to_string();
        let scheme = Scheme::of(&endpoint).ok_or_else(|| {
            Error(format!(
                "the OpAMP endpoint {endpoint:?} must start with http://, https://, ws:// or wss://"
            ))
        })?;
        let shown = redacted(&endpoint);
        let transport = if scheme.is_websocket() {
            websocket(&endpoint, self.headers, &self.tls, self.timeout)?
        } else {
            Transport::Http(
                HttpTransport::new(&endpoint, self.headers, &self.tls, self.timeout)
                    .map_err(Error)?,
            )
        };
        let resource = self.resource.unwrap_or_else(Resource::from_env);
        let uid = describe::instance_uid(&resource);
        let protocol = Protocol::new(uid, describe::description(&resource), Arc::new(agent));
        let (control, stop) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let worker = Worker {
            protocol,
            stop,
            heartbeat: self.heartbeat,
            endpoint: shown.clone(),
            link: Link::default(),
        };
        std::thread::Builder::new()
            .name("oxtel-opamp".into())
            .spawn(move || {
                // Its HTTP client's own events aren't the program's
                // telemetry.
                oxtel_sdk::suppress(|| worker.run(transport));
                let _ = finished.send(());
            })
            .map_err(|e| Error(format!("couldn't start the OpAMP client's thread: {e}")))?;
        Ok(OpampClient {
            endpoint: shown,
            instance_uid: uuid_text(&uid),
            control: Some(control),
            done: Mutex::new(done),
        })
    }
}

#[cfg(feature = "websocket")]
fn websocket(
    endpoint: &str,
    headers: Vec<(String, String)>,
    tls: &Tls,
    timeout: Duration,
) -> Result<Transport, Error> {
    crate::ws::WsTransport::new(endpoint, headers, tls, timeout)
        .map(Transport::Ws)
        .map_err(Error)
}

#[cfg(not(feature = "websocket"))]
fn websocket(
    endpoint: &str,
    _: Vec<(String, String)>,
    _: &Tls,
    _: Duration,
) -> Result<Transport, Error> {
    Err(Error(format!(
        "the OpAMP endpoint {} is a WebSocket, which needs oxtel-opamp's `websocket` feature; \
         use http:// or https:// without it",
        redacted(endpoint)
    )))
}

/// Why a client couldn't start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

enum Transport {
    Http(HttpTransport),
    #[cfg(feature = "websocket")]
    Ws(crate::ws::WsTransport),
}

struct Worker {
    protocol: Protocol,
    stop: mpsc::Receiver<()>,
    heartbeat: Duration,
    endpoint: String,
    link: Link,
}

/// How a WebSocket conversation ended.
#[cfg(feature = "websocket")]
enum Ended {
    Stop,
    Retry(Duration),
}

impl Worker {
    fn run(self, transport: Transport) {
        match transport {
            Transport::Http(http) => self.run_http(&http),
            #[cfg(feature = "websocket")]
            Transport::Ws(ws) => self.run_ws(&ws),
        }
    }

    /// Over HTTP, every heartbeat is a request, and the server answers in
    /// its response.
    fn run_http(mut self, http: &HttpTransport) {
        let mut backoff = Backoff::default();
        loop {
            let message = self.protocol.report(true);
            let wait = match message.map(|m| http.exchange(&m, None)) {
                None => self.heartbeat,
                Some(Ok(reply)) => {
                    self.link.up(&self.endpoint);
                    backoff.reset();
                    let outcome = self.protocol.receive(reply);
                    self.note(&outcome);
                    match outcome.retry_after {
                        Some(after) => {
                            self.protocol.resend_full_state();
                            throttled(after, &mut backoff)
                        }
                        None if outcome.report_now => Duration::ZERO,
                        // The client polls even if the server turned
                        // heartbeats off: over HTTP, it's the only way to
                        // hear from the server.
                        None => self
                            .protocol
                            .heartbeat(self.heartbeat)
                            .unwrap_or(self.heartbeat),
                    }
                }
                Some(Err(failure)) => {
                    self.protocol.resend_full_state();
                    let wait = match &failure {
                        Failure::Throttled(after) => throttled(*after, &mut backoff),
                        _ => backoff.next(),
                    };
                    self.link.down(&self.endpoint, &failure, wait);
                    wait
                }
            };
            if self.wait(wait) {
                if self.link.is_up() {
                    let _ = http.exchange(&self.protocol.disconnect(), Some(GOODBYE));
                }
                return;
            }
        }
    }

    /// Over a WebSocket, the client keeps one connection open, reporting
    /// on it at each heartbeat and whenever something changes, and the
    /// server sends down it whenever it likes.
    #[cfg(feature = "websocket")]
    fn run_ws(mut self, ws: &crate::ws::WsTransport) {
        let mut backoff = Backoff::default();
        loop {
            let wait = match ws.connect(self.protocol.instance_uid()) {
                Ok(mut connection) => {
                    self.link.up(&self.endpoint);
                    self.protocol.resend_full_state();
                    match self.converse(&mut connection, &mut backoff) {
                        Ended::Stop => {
                            let _ = connection.send(&self.protocol.disconnect());
                            connection.close();
                            return;
                        }
                        Ended::Retry(wait) => {
                            connection.close();
                            wait
                        }
                    }
                }
                Err(failure) => {
                    let wait = match &failure {
                        Failure::Throttled(after) => throttled(*after, &mut backoff),
                        _ => backoff.next(),
                    };
                    self.link.down(&self.endpoint, &failure, wait);
                    wait
                }
            };
            if self.wait(wait) {
                return;
            }
        }
    }

    #[cfg(feature = "websocket")]
    fn converse(
        &mut self,
        connection: &mut crate::ws::WsConnection,
        backoff: &mut Backoff,
    ) -> Ended {
        let mut last_sent: Option<Instant> = None;
        let mut report_now = true;
        loop {
            if self.stop_requested() {
                return Ended::Stop;
            }
            let heartbeat_due = match (last_sent, self.protocol.heartbeat(self.heartbeat)) {
                (None, _) => true,
                (Some(sent), Some(interval)) => sent.elapsed() >= interval,
                (Some(_), None) => false,
            };
            if report_now || heartbeat_due {
                report_now = false;
                if let Some(message) = self.protocol.report(heartbeat_due) {
                    if let Err(failure) = connection.send(&message) {
                        return self.broken(&failure, backoff);
                    }
                    last_sent = Some(Instant::now());
                }
            }
            match connection.receive() {
                Ok(None) => {}
                Ok(Some(message)) => {
                    backoff.reset();
                    let outcome = self.protocol.receive(message);
                    self.note(&outcome);
                    if let Some(after) = outcome.retry_after {
                        return Ended::Retry(throttled(after, backoff));
                    }
                    report_now |= outcome.report_now;
                }
                Err(failure) => return self.broken(&failure, backoff),
            }
        }
    }

    #[cfg(feature = "websocket")]
    fn broken(&mut self, failure: &Failure, backoff: &mut Backoff) -> Ended {
        self.protocol.resend_full_state();
        let wait = backoff.next();
        self.link.down(&self.endpoint, failure, wait);
        Ended::Retry(wait)
    }

    /// Wait `wait`, or until the client is stopped: true if it is.
    fn wait(&self, wait: Duration) -> bool {
        match self.stop.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        }
    }

    #[cfg(feature = "websocket")]
    fn stop_requested(&self) -> bool {
        !matches!(self.stop.try_recv(), Err(mpsc::TryRecvError::Empty))
    }

    /// Tell the program's log what a server message did.
    fn note(&self, outcome: &Outcome) {
        let endpoint = &self.endpoint;
        match &outcome.applied {
            Some(Ok(())) => tracing::info!(
                target: "oxtel",
                "applied a remote configuration from the OpAMP server at {endpoint}"
            ),
            Some(Err(reason)) => tracing::warn!(
                target: "oxtel",
                "refused a remote configuration from the OpAMP server at {endpoint}: {reason}"
            ),
            None => {}
        }
        if let Some(reason) = &outcome.refused {
            tracing::warn!(
                target: "oxtel",
                "the OpAMP server at {endpoint} refused a status report: {reason}"
            );
        }
    }
}

/// What the program's log has heard about the connection: once when it
/// breaks, every few minutes while it stays broken, and once when it's
/// back.
#[derive(Default)]
struct Link {
    up: bool,
    warned: Option<Instant>,
}

impl Link {
    fn is_up(&self) -> bool {
        self.up
    }

    fn up(&mut self, endpoint: &str) {
        if !self.up && self.warned.take().is_some() {
            tracing::info!(target: "oxtel", "reached the OpAMP server at {endpoint} again");
        }
        self.up = true;
    }

    fn down(&mut self, endpoint: &str, failure: &Failure, retry_in: Duration) {
        self.up = false;
        if self.warned.is_some_and(|t| t.elapsed() < QUIET) {
            return;
        }
        let still = if self.warned.is_some() { "still " } else { "" };
        tracing::warn!(
            target: "oxtel",
            "{still}couldn't report to the OpAMP server at {endpoint}: {failure}; trying again in {} s",
            retry_in.as_secs().max(1)
        );
        self.warned = Some(Instant::now());
    }
}

/// Waits that double after each failure, up to a limit, with jitter so
/// that many programs restarted together don't retry together.
struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff { next: FIRST_RETRY }
    }
}

impl Backoff {
    fn reset(&mut self) {
        self.next = FIRST_RETRY;
    }

    fn next(&mut self) -> Duration {
        let wait = self.next;
        self.next = (wait * 2).min(LONGEST_RETRY);
        wait.mul_f64(0.5 + fastrand::f64())
    }
}

/// How long to wait after the server says it's overloaded: as long as it
/// asks, or the backoff, and at least 30 s.
fn throttled(retry_after: Option<Duration>, backoff: &mut Backoff) -> Duration {
    retry_after
        .unwrap_or_else(|| backoff.next())
        .max(THROTTLED_RETRY)
}

/// `endpoint` without user information or a query, which may hold
/// credentials, for the program's log.
fn redacted(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{authority}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Health, RemoteConfig};

    #[test]
    fn backoff_doubles_up_to_its_limit_with_jitter() {
        let mut backoff = Backoff::default();
        let waits: Vec<Duration> = (0..10).map(|_| backoff.next()).collect();
        assert!(waits[0] >= FIRST_RETRY / 2 && waits[0] <= FIRST_RETRY * 3 / 2);
        assert!(waits[9] >= LONGEST_RETRY / 2 && waits[9] <= LONGEST_RETRY * 3 / 2);
        backoff.reset();
        assert!(backoff.next() <= FIRST_RETRY * 3 / 2);
    }

    #[test]
    fn an_overloaded_server_gets_at_least_30_seconds() {
        let mut backoff = Backoff::default();
        assert_eq!(
            throttled(Some(Duration::from_secs(5)), &mut backoff),
            THROTTLED_RETRY
        );
        assert_eq!(
            throttled(Some(Duration::from_secs(90)), &mut backoff),
            Duration::from_secs(90)
        );
        assert!(throttled(None, &mut backoff) >= THROTTLED_RETRY);
    }

    #[test]
    fn the_log_never_shows_credentials_in_the_endpoint() {
        assert_eq!(
            redacted("https://user:secret@opamp.example:443/v1/opamp?token=abc"),
            "https://opamp.example:443/v1/opamp"
        );
        assert_eq!(redacted("ws://localhost:4320"), "ws://localhost:4320");
    }

    #[test]
    fn endpoints_need_a_scheme_the_client_speaks() {
        struct Nothing;
        impl Agent for Nothing {
            fn apply(&self, _: &RemoteConfig) -> Result<(), String> {
                Ok(())
            }
            fn effective(&self) -> RemoteConfig {
                RemoteConfig::default()
            }
            fn health(&self) -> Health {
                Health::up()
            }
        }
        let error = OpampClient::builder("localhost:4320")
            .start(Nothing)
            .unwrap_err();
        assert!(
            error.to_string().contains("must start with http://"),
            "{error}"
        );
        #[cfg(not(feature = "websocket"))]
        {
            let error = OpampClient::builder("ws://localhost:4320/v1/opamp")
                .start(Nothing)
                .unwrap_err();
            assert!(error.to_string().contains("`websocket` feature"), "{error}");
        }
    }
}
