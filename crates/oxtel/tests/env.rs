//! `oxtel::init()` driven by real environment variables, each case in a
//! child process: the environment is process-wide, setting it is `unsafe`,
//! and `init` installs global state.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};

const CHILD: &str = "OXTEL_TEST_CHILD";

/// Run test `name` in a child process with `vars` set.
fn child(name: &str, vars: &[(&str, &str)]) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--nocapture", "--test-threads=1"]);
    // Nothing from the developer's environment leaks in.
    for (key, _) in std::env::vars_os() {
        if let Some(key) = key.to_str()
            && (key.starts_with("OTEL_") || key.starts_with("OXTEL_") || key == "RUST_LOG")
        {
            command.env_remove(key);
        }
    }
    command.env(CHILD, "1");
    for (k, v) in vars {
        command.env(k, v);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "child {name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn in_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

fn scrape(port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn the_environment_chooses_the_exporters() {
    if in_child() {
        let guard = oxtel::init().expect("install");
        let port = guard.prometheus_addr().expect("the endpoint runs").port();
        tracing::info_span!("request", otel.kind = "server").in_scope(|| {
            tracing::warn!(key = "items", "slow lookup");
            metrics::counter!("requests.handled").increment(2);
        });
        let response = scrape(port);
        assert!(response.contains("requests_handled_total"), "{response}");
        assert!(response.contains("service_name=\"env-test\""), "{response}");
        guard.shutdown().unwrap();
        return;
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let output = child(
        "the_environment_chooses_the_exporters",
        &[
            ("OTEL_TRACES_EXPORTER", "console,zipkin"),
            ("OTEL_LOGS_EXPORTER", "console"),
            ("OTEL_METRICS_EXPORTER", "prometheus"),
            ("OTEL_EXPORTER_PROMETHEUS_HOST", "127.0.0.1"),
            ("OTEL_EXPORTER_PROMETHEUS_PORT", &port),
            ("OTEL_SERVICE_NAME", "env-test"),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(" span \"request\" kind=server"),
        "the span on the console:\n{stdout}"
    );
    assert!(
        stdout.contains(" WARN env: slow lookup key=items trace_id="),
        "the event as a log record with its span's ids:\n{stdout}"
    );
    assert!(
        stdout.contains(" WARN oxtel: OTEL_TRACES_EXPORTER=zipkin isn't supported; ignored"),
        "the unsupported exporter reported through the pipeline:\n{stdout}"
    );
}

#[test]
fn otel_sdk_disabled_turns_everything_off() {
    if in_child() {
        let guard = oxtel::init().expect("install");
        assert!(guard.tracer_provider().is_none());
        assert!(guard.logger_provider().is_none());
        assert!(guard.meter_provider().is_none());
        tracing::info_span!("request").in_scope(|| tracing::warn!("nobody hears this"));
        metrics::counter!("requests.handled").increment(1);
        return;
    }
    let output = child(
        "otel_sdk_disabled_turns_everything_off",
        &[
            ("OTEL_SDK_DISABLED", "true"),
            ("OTEL_TRACES_EXPORTER", "console"),
            ("OTEL_LOGS_EXPORTER", "console"),
        ],
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("nobody hears this"));
}

#[test]
fn nothing_is_exported_until_configured() {
    if in_child() {
        let guard = oxtel::init().expect("install");
        assert!(guard.logger_provider().is_none(), "no log pipeline");
        assert!(guard.meter_provider().is_none(), "no metrics pipeline");
        tracing::info_span!("request").in_scope(|| tracing::info!("handled"));
        metrics::counter!("requests.handled").increment(1);
        // OTLP to a missing collector would retry until the deadline.
        let started = std::time::Instant::now();
        guard.shutdown().unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "nothing waited to be sent"
        );
        return;
    }
    child("nothing_is_exported_until_configured", &[]);
}

#[test]
fn logs_are_written_locally_by_default() {
    if in_child() {
        let _guard = oxtel::init().expect("install");
        tracing::info_span!("request", http.route = "/items")
            .in_scope(|| tracing::warn!(key = "items", "slow lookup"));
        return;
    }
    // Captured output isn't a terminal, so it's JSON, with the span's ids.
    let output = child("logs_are_written_locally_by_default", &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find(|l| l.contains("slow lookup"))
        .unwrap_or_else(|| panic!("no log line: {stderr}"));
    assert!(line.starts_with(r#"{"timestamp":""#), "{line}");
    assert!(line.contains(r#""trace_id":""#), "{line}");
    assert!(
        line.ends_with(r#""http.route":"/items","key":"items"}"#),
        "{line}"
    );
    // And it said so.
    assert!(
        stderr.contains(
            r#""level":"INFO","target":"oxtel","message":"log lines: standard error, as JSON; traces, metrics and logs: not exported (set OTEL_EXPORTER_OTLP_ENDPOINT to send them to a collector)""#
        ),
        "{stderr}"
    );
}

#[test]
#[cfg(feature = "otlp")]
fn the_summary_names_each_destination() {
    if in_child() {
        let telemetry = oxtel::builder()
            .with_shutdown_timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("build");
        assert_eq!(
            telemetry.summary(),
            "log lines: standard error, as JSON; \
             traces: http://collector.invalid:4318/v1/traces (OTLP); \
             metrics: http://collector.invalid:4318/v1/metrics (OTLP/JSON); \
             logs: not exported"
        );
        assert!(
            telemetry.warnings().is_empty(),
            "{:?}",
            telemetry.warnings()
        );
        return;
    }
    child(
        "the_summary_names_each_destination",
        &[
            (
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "http://user:secret@collector.invalid:4318",
            ),
            ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "http/json"),
            ("OTEL_LOGS_EXPORTER", "none"),
        ],
    );
}

#[test]
fn a_program_can_turn_the_prometheus_endpoint_on() {
    if in_child() {
        let telemetry = oxtel::builder()
            .with_prometheus("localhost:0")
            .build()
            .expect("build");
        let env_port: u16 = std::env::var("ENV_PORT").unwrap().parse().unwrap();
        let guard = telemetry.guard();
        let addrs = guard.prometheus_addrs();
        assert!(!addrs.is_empty());
        assert_eq!(guard.prometheus_addr(), Some(addrs[0]));
        let port = addrs[0].port();
        assert_ne!(port, env_port, "the program's address wins");
        assert!(
            addrs
                .iter()
                .all(|a| a.port() == port && a.ip().is_loopback())
        );
        assert!(
            addrs.iter().any(|a| a.is_ipv4()),
            "127.0.0.1 answers too: {addrs:?}"
        );
        let urls: Vec<String> = addrs
            .iter()
            .map(|a| format!("http://{a}/metrics"))
            .collect();
        assert!(
            telemetry.summary().contains(&format!(
                "metrics: a Prometheus scrape endpoint at {}",
                urls.join(" and ")
            )),
            "{}",
            telemetry.summary()
        );
        metrics::with_local_recorder(telemetry.recorder().unwrap(), || {
            metrics::counter!("requests.handled").increment(1);
        });
        let response = scrape(port);
        assert!(response.contains("requests_handled_total"), "{response}");
        assert!(
            TcpStream::connect(("127.0.0.1", env_port)).is_err(),
            "one endpoint"
        );
        return;
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    child(
        "a_program_can_turn_the_prometheus_endpoint_on",
        &[
            ("OTEL_METRICS_EXPORTER", "prometheus"),
            ("OTEL_EXPORTER_PROMETHEUS_HOST", "127.0.0.1"),
            ("OTEL_EXPORTER_PROMETHEUS_PORT", &port),
            ("ENV_PORT", &port),
        ],
    );
}

#[test]
fn pull_metrics_come_with_an_exporter_to_serve() {
    if in_child() {
        let telemetry = oxtel::builder()
            .with_pull_metrics()
            .with_default_service_name("pull")
            .build()
            .expect("build");
        assert_eq!(telemetry.guard().prometheus_addr(), None);
        assert!(telemetry.guard().prometheus_addrs().is_empty());
        metrics::with_local_recorder(telemetry.recorder().unwrap(), || {
            metrics::counter!("jobs.done").increment(2);
        });
        let exporter = telemetry
            .guard()
            .prometheus_exporter()
            .expect("a metrics pipeline");
        let (_, body) = exporter.render(None);
        assert!(body.contains("jobs_done_total"), "{body}");
        assert!(body.contains("service_name=\"pull\""), "{body}");
        return;
    }
    child("pull_metrics_come_with_an_exporter_to_serve", &[]);
}

#[test]
fn the_environment_moves_or_reshapes_local_logs() {
    if in_child() {
        let _guard = oxtel::builder().install().expect("install");
        tracing::warn!("moved");
        return;
    }
    let output = child(
        "the_environment_moves_or_reshapes_local_logs",
        &[("OXTEL_LOG_OUTPUT", "stdout"), ("OXTEL_LOG_FORMAT", "text")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(" WARN env: moved"), "{stdout}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("moved"));
}

#[test]
fn a_program_can_turn_local_logs_off() {
    if in_child() {
        let _guard = oxtel::builder()
            .without_local_logs()
            .install()
            .expect("install");
        tracing::warn!("unheard");
        return;
    }
    let output = child("a_program_can_turn_local_logs_off", &[]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("unheard"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("unheard"));
}

#[test]
#[cfg(feature = "otlp")]
fn a_failed_export_says_so_locally() {
    if in_child() {
        let guard = oxtel::init().expect("install");
        tracing::info_span!("request").in_scope(|| {});
        // Shutting down sends the span, which fails.
        let _ = guard.shutdown();
        return;
    }
    // Nothing listens on port 1, so the connection is refused at once.
    let output = child(
        "a_failed_export_says_so_locally",
        &[
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://127.0.0.1:1/v1/traces",
            ),
            ("OTEL_EXPORTER_OTLP_TIMEOUT", "300"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            r#""level":"WARN","target":"oxtel","message":"couldn't send 1 span to http://127.0.0.1:1/v1/traces (OTLP): "#
        ),
        "{stderr}"
    );
    assert!(stderr.contains("Is the receiver running, and reachable from here?"));
}

#[test]
#[cfg(feature = "otlp")]
fn the_grpc_port_gets_a_warning() {
    if in_child() {
        let telemetry = oxtel::builder()
            .with_shutdown_timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("build");
        let fix = if oxtel::otlp::Protocol::from_name("grpc").is_some() {
            "set OTEL_EXPORTER_OTLP_PROTOCOL=grpc, or use port 4318 for OTLP over HTTP"
        } else {
            "OTLP over HTTP is usually on port 4318, and gRPC needs oxtel's `grpc` feature"
        };
        assert_eq!(
            telemetry.warnings(),
            [format!(
                "http://collector.invalid:4317/v1/traces (OTLP) sends OTLP over HTTP to port \
                 4317, where collectors take OTLP over gRPC; {fix}"
            )]
        );
        return;
    }
    child(
        "the_grpc_port_gets_a_warning",
        &[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://collector.invalid:4317",
        )],
    );
}

#[test]
fn init_refuses_to_replace_another_subscriber() {
    if in_child() {
        tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
        assert_eq!(
            oxtel::init().err(),
            Some(oxtel::Error::SubscriberAlreadySet)
        );
        return;
    }
    child(
        "init_refuses_to_replace_another_subscriber",
        &[
            ("OTEL_TRACES_EXPORTER", "none"),
            ("OTEL_METRICS_EXPORTER", "none"),
            ("OTEL_LOGS_EXPORTER", "none"),
        ],
    );
}

#[test]
fn local_output_survives_a_disabled_sdk_and_follows_oxtel_log_format() {
    if in_child() {
        // The program asks for text; the environment says JSON.
        let _guard = oxtel::builder()
            .with_local_logs(oxtel::sdk::logs::LocalFormat::Text)
            .install()
            .expect("install");
        tracing::warn!(key = "items", "still visible");
        return;
    }
    let output = child(
        "local_output_survives_a_disabled_sdk_and_follows_oxtel_log_format",
        &[("OTEL_SDK_DISABLED", "true"), ("OXTEL_LOG_FORMAT", "json")],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(r#""level":"WARN","target":"env","message":"still visible","key":"items""#),
        "{stderr}"
    );
}

/// A configuration file in the temporary directory, unique to this run.
#[cfg(feature = "config")]
fn config_file(name: &str, text: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "oxtel-{name}-{}-{}.yaml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, text).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
#[cfg(feature = "config")]
fn a_configuration_file_replaces_the_environment() {
    if in_child() {
        let guard = oxtel::init().expect("install");
        let port: u16 = std::env::var("PROMETHEUS_PORT").unwrap().parse().unwrap();
        assert_eq!(guard.prometheus_addr().map(|a| a.port()), Some(port));
        tracing::info_span!("request").in_scope(|| {
            tracing::warn!("slow lookup");
            metrics::counter!("requests.handled").increment(1);
        });
        let response = scrape(port);
        assert!(response.contains("requests_handled_total"), "{response}");
        assert!(
            response.contains("service_name=\"from-the-file\""),
            "{response}"
        );
        assert!(!response.contains("otel_scope_name"), "without_scope_info");
        guard.shutdown().unwrap();
        return;
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let path = config_file(
        "file",
        r#"
file_format: "1.2"
resource:
  attributes:
    - name: service.name
      value: ${CHECKOUT_NAME:-unnamed}
propagator:
  composite: [{tracecontext: }]
tracer_provider:
  sampler:
    always_on:
  processors:
    - simple:
        exporter:
          console:
logger_provider:
  processors:
    - simple:
        exporter:
          console:
attribute_limits:
  attribute_value_length_limit: 4096
meter_provider:
  readers:
    - pull:
        exporter:
          prometheus/development:
            host: 127.0.0.1
            port: ${PROMETHEUS_PORT}
            without_scope_info: true
"#,
    );
    let output = child(
        "a_configuration_file_replaces_the_environment",
        &[
            ("OTEL_CONFIG_FILE", &path),
            ("CHECKOUT_NAME", "from-the-file"),
            ("PROMETHEUS_PORT", &port),
            // Ignored: the file is the configuration.
            ("OTEL_TRACES_EXPORTER", "none"),
            ("OTEL_LOGS_EXPORTER", "none"),
            ("OTEL_SERVICE_NAME", "from-the-environment"),
        ],
    );
    let _ = std::fs::remove_file(&path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(" span \"request\""), "{stdout}");
    assert!(stdout.contains(" WARN env: slow lookup"), "{stdout}");
    assert!(
        stdout.contains("`attribute_limits.attribute_value_length_limit` isn't supported yet"),
        "the file's unsupported parts are reported: {stdout}"
    );
}

#[test]
#[cfg(all(feature = "config", feature = "otlp"))]
fn otlp_file_writes_each_signal_as_json_lines() {
    if in_child() {
        let guard = oxtel::init().unwrap();
        assert!(
            guard.summary().contains("(OTLP/JSON lines)"),
            "{}",
            guard.summary()
        );
        tracing::info_span!("request").in_scope(|| tracing::warn!(attempt = 2, "slow lookup"));
        metrics::counter!("requests.handled").increment(1);
        guard.shutdown().unwrap();
        return;
    }
    let dir = std::env::temp_dir().join(format!("oxtel-jsonl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |signal: &str| dir.join(format!("{signal}.jsonl"));
    let path = config_file(
        "jsonl",
        r#"
file_format: "1.2"
tracer_provider:
  processors:
    - batch:
        exporter:
          otlp_file/development:
            output_stream: file://${TRACES}
logger_provider:
  processors:
    - batch:
        exporter:
          otlp_file/development:
            output_stream: file://${LOGS}
meter_provider:
  readers:
    - periodic:
        exporter:
          otlp_file/development:
            output_stream: file://${METRICS}
"#,
    );
    let traces = file("traces").to_string_lossy().into_owned();
    let logs = file("logs").to_string_lossy().into_owned();
    let metrics = file("metrics").to_string_lossy().into_owned();
    child(
        "otlp_file_writes_each_signal_as_json_lines",
        &[
            ("OTEL_CONFIG_FILE", &path),
            ("TRACES", &traces),
            ("LOGS", &logs),
            ("METRICS", &metrics),
        ],
    );
    let _ = std::fs::remove_file(&path);
    let read = |path: &str| -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is JSON"))
            .collect()
    };
    let (traces, logs, metrics) = (read(&traces), read(&logs), read(&metrics));
    let _ = std::fs::remove_dir_all(&dir);
    let span = &traces[0]["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["name"], "request");
    // The first record is oxtel's own startup line.
    let record = logs
        .iter()
        .flat_map(|request| request["resourceLogs"].as_array().into_iter().flatten())
        .flat_map(|rl| rl["scopeLogs"].as_array().into_iter().flatten())
        .flat_map(|sl| sl["logRecords"].as_array().into_iter().flatten())
        .find(|record| record["body"]["stringValue"] == "slow lookup")
        .expect("the program's log record");
    assert_eq!(record["traceId"], span["traceId"]);
    assert!(
        metrics.iter().any(|request| {
            request["resourceMetrics"][0]["scopeMetrics"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|scope| scope["metrics"].as_array().into_iter().flatten())
                .any(|metric| metric["name"] == "requests.handled")
        }),
        "{metrics:#?}"
    );
}

#[test]
#[cfg(feature = "config")]
fn a_configuration_file_s_views_apply() {
    if in_child() {
        let telemetry = oxtel::builder().build().unwrap();
        assert!(
            telemetry.warnings().is_empty(),
            "{:?}",
            telemetry.warnings()
        );
        let guard = telemetry.install().unwrap();
        metrics::counter!("requests.handled", "url.path" => "/a", "method" => "GET").increment(2);
        metrics::counter!("noise").increment(1);
        guard.shutdown().unwrap();
        return;
    }
    let path = config_file(
        "views",
        r#"
file_format: "1.2"
meter_provider:
  views:
    - selector: {instrument_name: noise}
      stream: {aggregation: {drop: }}
    - selector: {instrument_name: requests.*, instrument_type: counter}
      stream:
        name: handled
        attribute_keys: {excluded: [url.path]}
  readers:
    - periodic:
        interval: 3600000
        exporter:
          console:
"#,
    );
    let output = child(
        "a_configuration_file_s_views_apply",
        &[("OTEL_CONFIG_FILE", &path)],
    );
    let _ = std::fs::remove_file(&path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(" metric handled{method=GET} 2"), "{stdout}");
    assert!(!stdout.contains("noise"), "dropped: {stdout}");
    assert!(!stdout.contains("url.path"), "{stdout}");
}

#[test]
#[cfg(feature = "config")]
fn a_configuration_file_that_cant_be_read_is_an_error() {
    if in_child() {
        let error = oxtel::init().err().expect("an error");
        let oxtel::Error::Config(message) = error else {
            panic!("{error:?}")
        };
        assert!(message.contains("file_format"), "{message}");
        return;
    }
    let path = config_file("bad", "file_format: \"2.0\"\n");
    child(
        "a_configuration_file_that_cant_be_read_is_an_error",
        &[("OTEL_CONFIG_FILE", &path)],
    );
    let _ = std::fs::remove_file(&path);
}
