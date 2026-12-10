//! OpAMP with the `opamp` feature, against a server in the test: a remote
//! configuration changes sampling, filters and signals while the program
//! runs, a bad one changes nothing, and health follows the exports.

#![cfg(feature = "opamp")]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxtel::sdk::export::ExportError;
use oxtel::sdk::logs::InMemoryLogExporter;
use oxtel::sdk::trace::{InMemorySpanExporter, Sampler, SpanData, SpanExporter};
use oxtel::{Resource, Telemetry, Value};
use oxtel_opamp::proto;
use prost::Message;

const INSTANCE_ID: &str = "0b6f1a52-3d1c-4e0a-9f7e-5c2d8a4b1e90";

/// An OpAMP server over plain HTTP that asks for a heartbeat every second,
/// and sends each queued configuration in its next reply.
#[derive(Clone, Default)]
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<proto::AgentToServer>>>,
    configs: Arc<Mutex<VecDeque<proto::AgentRemoteConfig>>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Server {
            port: listener.local_addr().unwrap().port(),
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

    fn seen(&self) -> Vec<proto::AgentToServer> {
        self.seen.lock().unwrap().clone()
    }

    /// Send `document` with the next reply, and wait for the client to say
    /// how it went: `Ok` if applied, `Err` with the reason if not.
    fn configure(&self, document: &str, hash: &[u8]) -> Result<(), String> {
        let config = proto::AgentRemoteConfig {
            config: Some(proto::AgentConfigMap {
                config_map: [(
                    String::new(),
                    proto::AgentConfigObject {
                        body: document.as_bytes().to_vec(),
                        content_type: "text/yaml".into(),
                        role: String::new(),
                    },
                )]
                .into(),
            }),
            config_hash: hash.to_vec(),
        };
        self.configs.lock().unwrap().push_back(config);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = self.seen().into_iter().find_map(|m| {
                m.remote_config_status
                    .filter(|s| s.last_remote_config_hash == hash)
            });
            if let Some(status) = status {
                return if status.status == proto::RemoteConfigStatuses::Applied as i32 {
                    Ok(())
                } else {
                    Err(status.error_message)
                };
            }
            assert!(Instant::now() < deadline, "no status for {document:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The effective configuration last reported.
    fn effective(&self) -> String {
        self.seen()
            .iter()
            .rev()
            .find_map(|m| {
                let map = m.effective_config.as_ref()?.config_map.as_ref()?;
                Some(String::from_utf8_lossy(&map.config_map.get("")?.body).into_owned())
            })
            .unwrap_or_default()
    }

    /// The health last reported.
    fn health(&self) -> Option<proto::ComponentHealth> {
        self.seen().into_iter().rev().find_map(|m| m.health)
    }

    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut length = 0;
            let mut gzip = false;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let (name, value) = header.split_once(':').unwrap();
                match name.trim().to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse().unwrap(),
                    "content-encoding" => gzip = value.trim() == "gzip",
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            if gzip {
                let mut plain = Vec::new();
                flate2::read::GzDecoder::new(&body[..])
                    .read_to_end(&mut plain)
                    .unwrap();
                body = plain;
            }
            let message = proto::AgentToServer::decode(&body[..]).unwrap();
            self.seen.lock().unwrap().push(message);
            let reply = proto::ServerToAgent {
                instance_uid: Vec::new(),
                connection_settings: Some(proto::ConnectionSettingsOffers {
                    opamp: Some(proto::OpAmpConnectionSettings {
                        heartbeat_interval_seconds: 1,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                remote_config: self.configs.lock().unwrap().pop_front(),
                ..Default::default()
            };
            let body = reply.encode_to_vec();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
                return;
            }
        }
    }
}

fn builder(server: &Server) -> oxtel::Builder {
    oxtel::builder()
        .without_env_exporters()
        .without_local_logs()
        .with_resource(
            Resource::builder()
                .without_env()
                .with_service_name("checkout")
                .with_attribute(oxtel::KeyValue::new("service.instance.id", INSTANCE_ID))
                .build(),
        )
        .with_sampler(Sampler::AlwaysOn)
        .with_traces_filter("info")
        .with_logs_filter("info")
        .with_opamp(server.endpoint())
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Run `f` with the telemetry's subscriber as the default.
fn run(telemetry: &Telemetry, f: impl FnOnce()) {
    tracing::dispatcher::with_default(telemetry.dispatch(), f);
}

fn names(spans: &InMemorySpanExporter) -> Vec<String> {
    let names = spans
        .finished_spans()
        .iter()
        .map(|s| s.name.to_string())
        .collect();
    spans.reset();
    names
}

fn bodies(logs: &InMemoryLogExporter) -> Vec<String> {
    let bodies = logs
        .records()
        .iter()
        .filter_map(|r| match &r.body {
            Some(Value::String(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    logs.reset();
    bodies
}

#[test]
fn a_server_changes_sampling_filters_and_signals_while_the_program_runs() {
    let server = Server::start();
    let spans = InMemorySpanExporter::default();
    let logs = InMemoryLogExporter::default();
    let (s, l) = (spans.clone(), logs.clone());
    let telemetry = builder(&server)
        .with_traces(move |b| b.with_simple_exporter(s))
        .with_logs(move |b| b.with_simple_exporter(l))
        .build()
        .unwrap();
    assert!(
        telemetry.summary().ends_with(&format!(
            "remote configuration: the OpAMP server at {}",
            server.endpoint()
        )),
        "{}",
        telemetry.summary()
    );
    wait_for("the first report", || !server.seen().is_empty());
    let first = &server.seen()[0];
    let description = first.agent_description.as_ref().unwrap();
    assert!(
        description
            .identifying_attributes
            .iter()
            .any(|kv| kv.key == "service.name")
    );
    assert_eq!(
        server.effective(),
        "sampler: always_on\ntraces_filter: \"info\"\nlogs_filter: \"info\"\n\
         signals:\n  traces: true\n  metrics: true\n  logs: true\n"
    );

    let emit = || {
        run(&telemetry, || {
            tracing::info_span!("request").in_scope(|| {
                tracing::info!("handled");
                tracing::warn!("slow");
            });
            tracing::warn_span!("retry").in_scope(|| {});
        })
    };
    emit();
    assert_eq!(names(&spans), ["request", "retry"]);
    assert_eq!(bodies(&logs), ["handled", "slow"]);

    // No spans sampled, and only warnings exported as log records.
    server
        .configure("sampler: always_off\nlogs_filter: warn\n", b"one")
        .unwrap();
    emit();
    assert!(names(&spans).is_empty());
    assert_eq!(bodies(&logs), ["slow"]);

    // Left out, the sampler and the logs filter go back to the program's;
    // only warning spans are recorded, and no log records are exported.
    server
        .configure("traces_filter: warn\nsignals: { logs: false }\n", b"two")
        .unwrap();
    emit();
    assert_eq!(names(&spans), ["retry"]);
    assert!(bodies(&logs).is_empty());
    assert!(server.effective().contains("traces_filter: \"warn\""));
    assert!(server.effective().contains("logs: false"));

    // A filter that doesn't parse fails the whole document, and changes
    // nothing.
    let reason = server
        .configure("sampler: always_off\ntraces_filter: \"=[\"\n", b"three")
        .unwrap_err();
    assert!(reason.contains("traces_filter"), "{reason}");
    emit();
    assert_eq!(names(&spans), ["retry"]);
    assert!(bodies(&logs).is_empty());

    // An empty document undoes every remote change.
    server.configure("", b"four").unwrap();
    emit();
    assert_eq!(names(&spans), ["request", "retry"]);
    assert_eq!(bodies(&logs), ["handled", "slow"]);

    drop(telemetry);
    let last = server.seen().pop().unwrap();
    assert!(last.agent_disconnect.is_some(), "the guard says goodbye");
}

/// Fails every export.
struct Unreachable;

impl SpanExporter for Unreachable {
    fn export(&self, _: &[SpanData], _: &Resource) -> Result<(), ExportError> {
        Err(ExportError::Transport("connection refused".into()))
    }
}

#[test]
fn health_follows_the_exports() {
    let server = Server::start();
    let telemetry = builder(&server)
        .with_traces(|b| b.with_simple_exporter(Unreachable))
        .build()
        .unwrap();
    wait_for("the first report", || server.health().is_some());
    let health = server.health().unwrap();
    assert!(health.healthy);
    let traces = &health.component_health_map["traces"];
    assert!(traces.healthy && traces.status == "exporting");
    assert!(
        !health.component_health_map.contains_key("logs"),
        "no log pipeline"
    );

    run(&telemetry, || tracing::info_span!("lost").in_scope(|| {}));
    wait_for("the failure to be reported", || {
        server.health().is_some_and(|h| !h.healthy)
    });
    let health = server.health().unwrap();
    assert_eq!(
        health.last_error,
        "traces: 1 spans failed to export since the last report"
    );
    let traces = &health.component_health_map["traces"];
    assert_eq!(traces.status, "failing");
    let failed = traces
        .attributes
        .iter()
        .find(|kv| kv.key == "export_failed")
        .and_then(|kv| kv.value.as_ref()?.value.clone());
    assert_eq!(failed, Some(proto::any_value::Value::IntValue(1)));

    // Nothing failed since: healthy again.
    wait_for("recovery", || server.health().is_some_and(|h| h.healthy));
}
