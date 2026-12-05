//! The client over a WebSocket, against a server in the test: a config
//! the server pushes is applied at once, over `ws` and over `wss`.

#![cfg(feature = "websocket")]
// tungstenite's handshake callback returns its error response by value.
#![allow(clippy::result_large_err)]

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{INSTANCE_ID, TestAgent, config, reports_applied, resource, wait_for};
use oxtel_opamp::{OpampClient, proto};
use oxtel_sdk::trace::Sampler;
use prost::Message as _;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tungstenite::Message;

mod common;

/// What the server saw: each message, the handshake's instance uid
/// header, and whether the client closed the connection.
#[derive(Clone, Default)]
struct Seen {
    messages: Arc<Mutex<Vec<proto::AgentToServer>>>,
    uid_header: Arc<Mutex<Option<String>>>,
    closed: Arc<Mutex<bool>>,
}

impl Seen {
    fn messages(&self) -> Vec<proto::AgentToServer> {
        self.messages.lock().unwrap().clone()
    }
}

/// Serve one WebSocket connection on `stream`: answer each message with
/// an empty one, and send whatever arrives on `push` at once.
fn converse<S: Read + Write>(stream: S, seen: Seen, push: mpsc::Receiver<proto::ServerToAgent>) {
    let uid = Arc::clone(&seen.uid_header);
    let callback = move |request: &tungstenite::handshake::server::Request,
                         response: tungstenite::handshake::server::Response| {
        *uid.lock().unwrap() = request
            .headers()
            .get("opamp-instance-uid")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok(response)
    };
    // Reads time out, to check for pushes; a handshake cut short by one
    // carries on.
    let mut handshake = tungstenite::accept_hdr(stream, callback);
    let mut socket = loop {
        match handshake {
            Ok(socket) => break socket,
            Err(tungstenite::HandshakeError::Interrupted(mid)) => handshake = mid.handshake(),
            Err(tungstenite::HandshakeError::Failure(e)) => panic!("handshake: {e}"),
        }
    };
    let frame = |message: &proto::ServerToAgent| {
        let mut frame = vec![0];
        message.encode(&mut frame).unwrap();
        Message::binary(frame)
    };
    loop {
        while let Ok(message) = push.try_recv() {
            socket.send(frame(&message)).unwrap();
        }
        match socket.read() {
            Ok(Message::Binary(data)) => {
                assert_eq!(data[0], 0, "the header is 0");
                let message = proto::AgentToServer::decode(&data[1..]).unwrap();
                seen.messages.lock().unwrap().push(message);
                socket
                    .send(frame(&proto::ServerToAgent::default()))
                    .unwrap();
            }
            Ok(Message::Close(_)) => {
                *seen.closed.lock().unwrap() = true;
                let _ = socket.flush();
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    }
}

fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn accept(listener: &TcpListener) -> TcpStream {
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    stream
}

/// Push a config once the client has reported, and check it's applied
/// and reported, then that the client says goodbye.
fn push_and_check(
    client: OpampClient,
    agent: &TestAgent,
    seen: &Seen,
    push: &mpsc::Sender<proto::ServerToAgent>,
) {
    assert_eq!(client.instance_uid(), INSTANCE_ID);
    wait_for("the first report", || !seen.messages().is_empty());
    assert_eq!(
        seen.uid_header.lock().unwrap().as_deref(),
        Some(INSTANCE_ID)
    );
    assert!(seen.messages()[0].agent_description.is_some());

    // No heartbeat is due for a minute: the config goes down at once, and
    // the report comes straight back.
    push.send(config(
        "sampler: always_off\nlogs_filter: warn\n",
        b"pushed",
    ))
    .unwrap();
    wait_for("the pushed config", || {
        !agent.applied.lock().unwrap().is_empty()
    });
    assert_eq!(
        agent.applied.lock().unwrap()[0].sampler,
        Some(Sampler::AlwaysOff)
    );
    wait_for("the APPLIED status", || {
        seen.messages()
            .iter()
            .any(|m| reports_applied(m, b"pushed", "logs_filter: \"warn\""))
    });

    drop(client);
    let messages = seen.messages();
    assert!(messages.last().unwrap().agent_disconnect.is_some());
    wait_for("the close", || *seen.closed.lock().unwrap());
    for (i, message) in messages.iter().enumerate() {
        assert_eq!(message.sequence_num, i as u64);
    }
}

#[test]
fn a_pushed_config_is_applied_at_once() {
    let (listener, port) = listener();
    let seen = Seen::default();
    let (push, pushed) = mpsc::channel();
    let s = seen.clone();
    std::thread::spawn(move || converse(accept(&listener), s, pushed));

    let agent = TestAgent::default();
    let client = OpampClient::builder(format!("ws://127.0.0.1:{port}/v1/opamp"))
        .with_resource(resource(Vec::new()))
        .with_heartbeat_interval(Duration::from_secs(60))
        .start(agent.clone())
        .unwrap();
    push_and_check(client, &agent, &seen, &push);
}

#[test]
fn wss_verifies_the_server_with_the_given_certificate() {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("oxtel-opamp-wss-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca = dir.join("server.pem");
    std::fs::write(&ca, cert.pem()).unwrap();

    // Deprecated from rustls 0.23.48 for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(signing_key.serialize_der()).unwrap(),
            )
            .unwrap(),
    );
    let (listener, port) = listener();
    let seen = Seen::default();
    let (push, pushed) = mpsc::channel();
    let s = seen.clone();
    std::thread::spawn(move || {
        let connection = rustls::ServerConnection::new(config).unwrap();
        converse(
            rustls::StreamOwned::new(connection, accept(&listener)),
            s,
            pushed,
        );
    });

    let agent = TestAgent::default();
    let client = OpampClient::builder(format!("wss://localhost:{port}/v1/opamp"))
        .with_resource(resource(Vec::new()))
        .with_heartbeat_interval(Duration::from_secs(60))
        .with_certificate(&ca)
        .start(agent.clone())
        .unwrap();
    push_and_check(client, &agent, &seen, &push);
    let _ = std::fs::remove_dir_all(&dir);
}
