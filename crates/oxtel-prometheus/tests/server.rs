//! The built-in `/metrics` endpoint, over real sockets.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use oxtel_prometheus::{PrometheusExporter, PrometheusServer};
use oxtel_sdk::Resource;
use oxtel_sdk::metrics::MeterProvider;

fn server() -> PrometheusServer {
    let meters = MeterProvider::builder().build();
    metrics::with_local_recorder(&meters.recorder(), || {
        metrics::counter!("jobs.done").increment(3);
    });
    let resource = Resource::builder()
        .without_env()
        .with_service_name("svc")
        .build();
    PrometheusServer::serve("127.0.0.1:0", PrometheusExporter::new(meters, resource)).unwrap()
}

/// Send `request` and read the whole response.
fn send(addr: SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.write_all(request).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn scrapes_get_the_format_they_ask_for() {
    let server = server();
    let text = send(
        server.local_addr(),
        b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n",
    );
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(
        text.contains("Content-Type: text/plain; version=0.0.4"),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("jobs_done_total{") && l.ends_with(" 3")),
        "{text}"
    );
    assert!(text.contains("service_name=\"svc\""));

    let open = send(
        server.local_addr(),
        b"GET /metrics?x=1 HTTP/1.1\r\nAccept: application/openmetrics-text;version=1.0.0\r\n\r\n",
    );
    assert!(
        open.contains("Content-Type: application/openmetrics-text"),
        "{open}"
    );
    assert!(open.trim_end().ends_with("# EOF"));
}

#[test]
fn head_sends_no_body_and_other_requests_are_refused() {
    let server = server();
    let head = send(server.local_addr(), b"HEAD /metrics HTTP/1.1\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200 OK"));
    assert!(head.ends_with("\r\n\r\n"), "no body: {head:?}");
    let missing = send(server.local_addr(), b"GET / HTTP/1.1\r\n\r\n");
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    let post = send(server.local_addr(), b"POST /metrics HTTP/1.1\r\n\r\n");
    assert!(post.starts_with("HTTP/1.1 405"), "{post}");
    assert!(post.contains("Allow: GET, HEAD"));
}

#[test]
fn oversized_or_silent_requests_dont_block_the_endpoint() {
    let server = server();
    let mut huge = b"GET /metrics HTTP/1.1\r\n".to_vec();
    for i in 0..1000 {
        huge.extend_from_slice(format!("X-Filler-{i}: {}\r\n", "a".repeat(20)).as_bytes());
    }
    huge.extend_from_slice(b"\r\n");
    let refused = send(server.local_addr(), &huge);
    assert!(refused.starts_with("HTTP/1.1 431"), "{refused}");

    // A client that connects and says nothing is dropped after the read
    // timeout; meanwhile the next scrape waits, then succeeds.
    let _silent = TcpStream::connect(server.local_addr()).unwrap();
    let started = Instant::now();
    let text = send(server.local_addr(), b"GET /metrics HTTP/1.1\r\n\r\n");
    assert!(text.starts_with("HTTP/1.1 200"));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn dropping_the_server_stops_it() {
    let server = server();
    let addr = server.local_addr();
    drop(server);
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
}

fn exporter() -> PrometheusExporter {
    let meters = MeterProvider::builder().build();
    metrics::with_local_recorder(&meters.recorder(), || {
        metrics::counter!("jobs.done").increment(1);
    });
    PrometheusExporter::for_provider(&meters)
}

fn scrapes(addr: SocketAddr) -> bool {
    send(addr, b"GET /metrics HTTP/1.1\r\n\r\n").contains("jobs_done_total")
}

#[test]
fn a_host_name_is_served_on_every_address_it_resolves_to() {
    // On macOS `localhost` resolves to [::1] first, and a scraper pointed
    // at 127.0.0.1 used to be refused.
    let server = PrometheusServer::serve("localhost:0", exporter()).unwrap();
    let port = server.local_addr().port();
    let mut resolved: Vec<SocketAddr> = ("localhost", port).to_socket_addrs().unwrap().collect();
    resolved.dedup();
    // Where IPv6 is off, [::1] can't be bound and is skipped.
    resolved.retain(|a| a.is_ipv4() || TcpListener::bind((a.ip(), 0)).is_ok());
    let mut served = server.local_addrs().to_vec();
    served.sort();
    resolved.sort();
    assert_eq!(served, resolved, "every address, all on one port");
    for addr in server.local_addrs() {
        assert!(scrapes(*addr), "{addr} answers");
    }
}

#[test]
fn both_loopback_addresses_answer_where_ipv6_is_on() {
    let v4: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let v6: SocketAddr = "[::1]:0".parse().unwrap();
    let ipv6 = TcpListener::bind(v6).is_ok();
    let server = PrometheusServer::serve(&[v6, v4][..], exporter()).unwrap();
    let port = server.local_addr().port();
    assert!(scrapes(SocketAddr::new(v4.ip(), port)), "127.0.0.1");
    if ipv6 {
        assert_eq!(server.local_addrs().len(), 2);
        assert!(scrapes(SocketAddr::new(v6.ip(), port)), "[::1]");
    }
    let addrs = server.local_addrs().to_vec();
    drop(server);
    for addr in addrs {
        assert!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err(),
            "{addr} stopped"
        );
    }
}

#[test]
fn an_address_in_use_is_skipped_but_none_bound_is_an_error() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken_addr = taken.local_addr().unwrap();
    let free: SocketAddr = "127.0.0.2:0".parse().unwrap();
    // 127.0.0.2 is loopback on Linux but not configured by default on macOS.
    if TcpListener::bind(free).is_ok() {
        let server = PrometheusServer::serve(&[taken_addr, free][..], exporter()).unwrap();
        assert_eq!(server.local_addrs().len(), 1);
        assert_eq!(server.local_addr().ip(), free.ip());
    }
    let error = PrometheusServer::serve(taken_addr, exporter())
        .err()
        .expect("the only address is in use");
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    let nothing: &[SocketAddr] = &[];
    assert!(PrometheusServer::serve(nothing, exporter()).is_err());
}
