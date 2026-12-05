//! The client over plain HTTP, against a server in the test: what it
//! sends, how it takes a remote configuration, and how it says goodbye.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{INSTANCE_ID, TestAgent, attribute, config, reports_applied, resource, wait_for};
use oxtel_opamp::{OpampClient, proto};
use oxtel_sdk::KeyValue;
use oxtel_sdk::trace::Sampler;
use prost::Message;

mod common;

/// One request as the server saw it.
#[derive(Clone, Debug)]
struct Request {
    headers: Vec<(String, String)>,
    message: proto::AgentToServer,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// What the server answers: an HTTP status, or 200 with a message.
enum Reply {
    Status(u16),
    Message(Box<proto::ServerToAgent>),
}

#[derive(Clone, Default)]
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Request>>>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
}

impl Server {
    fn start(replies: Vec<Reply>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Server {
            port: listener.local_addr().unwrap().port(),
            replies: Arc::new(Mutex::new(replies.into())),
            ..Server::default()
        };
        let s = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let s = s.clone();
                std::thread::spawn(move || s.serve(stream));
            }
        });
        server
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}/v1/opamp", self.port)
    }

    fn seen(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }

    /// Answer requests on one connection until the client closes it.
    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut headers = Vec::new();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let (name, value) = header.split_once(':').unwrap();
                headers.push((name.trim().to_string(), value.trim().to_string()));
            }
            let length: usize = headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, v)| v.parse().unwrap());
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let gzip = headers
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case("content-encoding") && v == "gzip");
            if gzip {
                let mut plain = Vec::new();
                flate2::read::GzDecoder::new(&body[..])
                    .read_to_end(&mut plain)
                    .unwrap();
                body = plain;
            }
            let message = proto::AgentToServer::decode(&body[..]).unwrap();
            self.seen.lock().unwrap().push(Request { headers, message });
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Reply::Message(Box::default()));
            let (status, body) = match reply {
                Reply::Status(status) => (status, Vec::new()),
                Reply::Message(m) => (200, m.encode_to_vec()),
            };
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
                return;
            }
        }
    }
}

#[test]
fn reports_takes_a_config_and_says_goodbye() {
    let server = Server::start(vec![Reply::Message(Box::new(config(
        "sampler: parentbased_traceidratio\nsampler_arg: 0.25\n",
        b"h1",
    )))]);
    let agent = TestAgent::default();
    let client = OpampClient::builder(server.endpoint())
        .with_resource(resource(Vec::new()))
        .with_header("authorization", "Bearer test")
        .with_heartbeat_interval(Duration::from_millis(50))
        .start(agent.clone())
        .unwrap();
    assert_eq!(client.instance_uid(), INSTANCE_ID);

    wait_for("the config to be applied", || {
        !agent.applied.lock().unwrap().is_empty()
    });
    assert_eq!(
        agent.applied.lock().unwrap()[0].sampler,
        Some(Sampler::ParentBased(Box::new(Sampler::TraceIdRatio(0.25))))
    );
    wait_for("the APPLIED status", || {
        server
            .seen()
            .iter()
            .any(|r| reports_applied(&r.message, b"h1", "sampler_arg: 0.25"))
    });
    // Heartbeats keep coming while nothing changes.
    wait_for("heartbeats", || server.seen().len() >= 4);
    drop(client);

    let seen = server.seen();
    let first = &seen[0];
    assert_eq!(first.header("content-type"), Some("application/x-protobuf"));
    assert_eq!(first.header("opamp-instance-uid"), Some(INSTANCE_ID));
    assert_eq!(first.header("authorization"), Some("Bearer test"));
    assert_eq!(first.message.sequence_num, 0);
    let description = first.message.agent_description.as_ref().unwrap();
    assert_eq!(
        attribute(&description.identifying_attributes, "service.name"),
        Some("checkout")
    );
    assert_eq!(
        attribute(&description.non_identifying_attributes, "host.name"),
        Some("box")
    );
    let health = first.message.health.as_ref().unwrap();
    assert!(health.healthy && health.component_health_map.contains_key("traces"));

    for (i, request) in seen.iter().enumerate() {
        assert_eq!(request.message.sequence_num, i as u64, "one apart");
    }
    // Heartbeats after the report carry no more than the uid.
    let quiet = &seen[seen.len() - 2].message;
    assert!(quiet.agent_description.is_none() && quiet.health.is_none());
    let last = &seen.last().unwrap().message;
    assert!(last.agent_disconnect.is_some(), "the goodbye comes last");
}

#[test]
fn large_bodies_go_gzipped() {
    let server = Server::start(Vec::new());
    let big = "x".repeat(4096);
    let client = OpampClient::builder(server.endpoint())
        .with_resource(resource(vec![KeyValue::new(
            "deployment.notes",
            big.clone(),
        )]))
        .start(TestAgent::default())
        .unwrap();
    wait_for("the first report", || !server.seen().is_empty());
    drop(client);
    let first = &server.seen()[0];
    assert_eq!(first.header("content-encoding"), Some("gzip"));
    let description = first.message.agent_description.as_ref().unwrap();
    assert_eq!(
        attribute(&description.non_identifying_attributes, "deployment.notes"),
        Some(big.as_str())
    );
}

#[test]
fn after_a_failure_it_retries_with_everything() {
    let server = Server::start(vec![Reply::Status(500)]);
    let client = OpampClient::builder(server.endpoint())
        .with_resource(resource(Vec::new()))
        .with_heartbeat_interval(Duration::from_secs(60))
        .start(TestAgent::default())
        .unwrap();
    // The first attempt fails; the retry, after a backoff of about a
    // second, carries the full state again.
    wait_for("the retry", || server.seen().len() >= 2);
    drop(client);
    let seen = server.seen();
    assert!(seen[1].message.agent_description.is_some());
    assert!(seen[1].message.health.is_some());
}

#[test]
fn an_unreachable_server_doesnt_hold_up_shutdown() {
    // A port nothing listens on.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let client = OpampClient::builder(format!("http://127.0.0.1:{port}/v1/opamp"))
        .with_resource(resource(Vec::new()))
        .start(TestAgent::default())
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    drop(client);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "no goodbye to a server that isn't there: {:?}",
        started.elapsed()
    );
}
