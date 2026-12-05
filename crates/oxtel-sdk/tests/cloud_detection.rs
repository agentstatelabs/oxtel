//! The cloud detectors against mock metadata services: each answers the
//! way its provider's does, and checks the headers the provider requires.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use oxtel_sdk::resource::{AwsDetector, AzureDetector, Detector, GcpDetector};
use oxtel_sdk::{KeyValue, Value};

/// A request as the mock saw it: method, path and headers (lower case).
struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// A response: status, extra headers and body. `chunked` sends the body in
/// two chunks.
struct Reply {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
    chunked: bool,
}

fn reply(status: u16, body: impl Into<String>) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.into(),
        chunked: false,
    }
}

/// Serve `handler` on a local port; returns the address to point a
/// detector at.
fn serve(handler: impl Fn(&Request) -> Reply + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            if let Some(request) = read_request(&stream) {
                write_reply(stream, handler(&request));
            }
        }
    });
    addr
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    Some(Request {
        method,
        path,
        headers,
    })
}

fn write_reply(mut stream: TcpStream, reply: Reply) {
    let mut out = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", reply.status);
    for (name, value) in &reply.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if reply.chunked {
        let (a, b) = reply.body.split_at(reply.body.len() / 2);
        out.push_str(&format!(
            "Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
            a.len(),
            b.len()
        ));
    } else {
        out.push_str(&format!(
            "Content-Length: {}\r\n\r\n{}",
            reply.body.len(),
            reply.body
        ));
    }
    let _ = stream.write_all(out.as_bytes());
}

/// The detected attributes, as strings by key.
fn found(detector: &impl Detector) -> HashMap<String, String> {
    detector
        .detect()
        .into_iter()
        .map(|KeyValue { key, value }| {
            let Value::String(value) = value else {
                panic!("{key} isn't a string");
            };
            (key.into_owned(), value)
        })
        .collect()
}

fn in_kubernetes() -> bool {
    std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
}

const IDENTITY_DOCUMENT: &str = r#"{
  "accountId" : "123456789012",
  "architecture" : "arm64",
  "availabilityZone" : "eu-west-1b",
  "billingProducts" : null,
  "devpayProductCodes" : null,
  "marketplaceProductCodes" : null,
  "imageId" : "ami-0abcdef1234567890",
  "instanceId" : "i-0123456789abcdef0",
  "instanceType" : "m7g.large",
  "kernelId" : null,
  "pendingTime" : "2026-12-01T10:00:00Z",
  "privateIp" : "10.0.1.20",
  "ramdiskId" : null,
  "region" : "eu-west-1",
  "version" : "2017-09-30"
}"#;

/// IMDSv2: a token from a PUT, then the token on every GET.
fn aws(request: &Request) -> Reply {
    match (request.method.as_str(), request.path.as_str()) {
        ("PUT", "/latest/api/token") => {
            if request
                .header("x-aws-ec2-metadata-token-ttl-seconds")
                .is_none()
            {
                return reply(400, "");
            }
            reply(200, "AQAEAtoken==")
        }
        (_, _) if request.header("x-aws-ec2-metadata-token") != Some("AQAEAtoken==") => {
            reply(401, "")
        }
        ("GET", "/latest/dynamic/instance-identity/document") => reply(200, IDENTITY_DOCUMENT),
        ("GET", "/latest/meta-data/hostname") => {
            reply(200, "ip-10-0-1-20.eu-west-1.compute.internal")
        }
        _ => reply(404, ""),
    }
}

#[test]
fn aws_reads_the_instance_identity_document_with_an_imdsv2_token() {
    let found = found(&AwsDetector::default().with_endpoint(serve(aws)));
    let platform = if in_kubernetes() {
        "aws_eks"
    } else {
        "aws_ec2"
    };
    for (key, value) in [
        ("cloud.provider", "aws"),
        ("cloud.platform", platform),
        ("cloud.region", "eu-west-1"),
        ("cloud.availability_zone", "eu-west-1b"),
        ("cloud.account.id", "123456789012"),
        ("host.id", "i-0123456789abcdef0"),
        ("host.type", "m7g.large"),
        ("host.image.id", "ami-0abcdef1234567890"),
        ("host.name", "ip-10-0-1-20.eu-west-1.compute.internal"),
    ] {
        assert_eq!(found.get(key).map(String::as_str), Some(value), "{key}");
    }
    assert_eq!(found.len(), 9);
}

#[test]
fn aws_finds_nothing_without_a_token() {
    // IMDSv1 only, or another provider's service: the PUT is refused.
    let addr = serve(|r| match r.method.as_str() {
        "PUT" => reply(405, ""),
        _ => reply(200, IDENTITY_DOCUMENT),
    });
    assert!(
        AwsDetector::default()
            .with_endpoint(addr)
            .detect()
            .is_empty()
    );
}

/// Google's metadata server: plain text, and `Metadata-Flavor: Google` both
/// ways.
fn gcp(request: &Request) -> Reply {
    if request.header("metadata-flavor") != Some("Google") {
        return reply(403, "");
    }
    let body = match request.path.as_str() {
        "/computeMetadata/v1/project/project-id" => "shop-prod-4711",
        "/computeMetadata/v1/instance/zone" => "projects/918273645/zones/us-central1-a",
        "/computeMetadata/v1/instance/id" => "4520031799277581759",
        "/computeMetadata/v1/instance/name" => "checkout-7f9c",
        "/computeMetadata/v1/instance/machine-type" => {
            "projects/918273645/machineTypes/e2-standard-4"
        }
        _ => return reply(404, ""),
    };
    Reply {
        headers: vec![("Metadata-Flavor", "Google")],
        ..reply(200, body)
    }
}

#[test]
fn gcp_reads_the_metadata_server() {
    let found = found(&GcpDetector::default().with_endpoint(serve(gcp)));
    let platform = if in_kubernetes() {
        "gcp_kubernetes_engine"
    } else {
        "gcp_compute_engine"
    };
    for (key, value) in [
        ("cloud.provider", "gcp"),
        ("cloud.platform", platform),
        ("cloud.account.id", "shop-prod-4711"),
        ("cloud.region", "us-central1"),
        ("cloud.availability_zone", "us-central1-a"),
        ("host.id", "4520031799277581759"),
        ("host.name", "checkout-7f9c"),
        ("host.type", "e2-standard-4"),
    ] {
        assert_eq!(found.get(key).map(String::as_str), Some(value), "{key}");
    }
    assert_eq!(found.len(), 8);
}

#[test]
fn gcp_finds_nothing_from_a_server_that_isnt_googles() {
    // Answers everything, but without `Metadata-Flavor: Google`.
    let addr = serve(|_| reply(200, "something"));
    assert!(
        GcpDetector::default()
            .with_endpoint(addr)
            .detect()
            .is_empty()
    );
}

const COMPUTE: &str = r#"{
  "azEnvironment": "AzurePublicCloud",
  "location": "westeurope",
  "name": "checkout-vm-2",
  "osType": "Linux",
  "resourceGroupName": "shop",
  "resourceId": "/subscriptions/8d10da13-8125-4ba9-a717-bf7490507b3d/resourceGroups/shop/providers/Microsoft.Compute/virtualMachines/checkout-vm-2",
  "subscriptionId": "8d10da13-8125-4ba9-a717-bf7490507b3d",
  "tags": "",
  "tagsList": [{"name": "team", "value": "checkout"}],
  "vmId": "02aab8a4-74ef-476e-8182-f6d2ba4166a6",
  "vmScaleSetName": "",
  "vmSize": "Standard_D2s_v5",
  "zone": "1"
}"#;

/// Azure's IMDS: JSON, with `Metadata: true` and an API version required.
fn azure(request: &Request) -> Reply {
    if request.header("metadata") != Some("true") {
        return reply(
            400,
            r#"{"error": "Bad request. Required metadata header not specified"}"#,
        );
    }
    match request.path.split_once('?') {
        Some(("/metadata/instance/compute", query)) if query.contains("api-version=") => Reply {
            chunked: true,
            ..reply(200, COMPUTE)
        },
        _ => reply(400, ""),
    }
}

#[test]
fn azure_reads_the_instance_metadata_service() {
    let found = found(&AzureDetector::default().with_endpoint(serve(azure)));
    let platform = if in_kubernetes() {
        "azure.aks"
    } else {
        "azure.vm"
    };
    for (key, value) in [
        ("cloud.provider", "azure"),
        ("cloud.platform", platform),
        ("cloud.region", "westeurope"),
        ("cloud.account.id", "8d10da13-8125-4ba9-a717-bf7490507b3d"),
        (
            "cloud.resource_id",
            "/subscriptions/8d10da13-8125-4ba9-a717-bf7490507b3d/resourceGroups/shop/providers/Microsoft.Compute/virtualMachines/checkout-vm-2",
        ),
        ("host.id", "02aab8a4-74ef-476e-8182-f6d2ba4166a6"),
        ("host.name", "checkout-vm-2"),
        ("host.type", "Standard_D2s_v5"),
    ] {
        assert_eq!(found.get(key).map(String::as_str), Some(value), "{key}");
    }
    assert_eq!(found.len(), 8);
}

#[test]
fn azure_finds_nothing_in_another_providers_answer() {
    let addr = serve(|_| reply(200, r#"{"region": "eu-west-1"}"#));
    assert!(
        AzureDetector::default()
            .with_endpoint(addr)
            .detect()
            .is_empty()
    );
}

#[test]
fn every_detector_gives_up_in_time() {
    // Accepts connections, never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    // Nothing listening.
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    let timeout = Duration::from_millis(200);
    for addr in [silent, closed] {
        let detectors: [Box<dyn Detector>; 3] = [
            Box::new(
                AwsDetector::default()
                    .with_endpoint(&addr)
                    .with_timeout(timeout),
            ),
            Box::new(
                GcpDetector::default()
                    .with_endpoint(&addr)
                    .with_timeout(timeout),
            ),
            Box::new(
                AzureDetector::default()
                    .with_endpoint(&addr)
                    .with_timeout(timeout),
            ),
        ];
        for detector in detectors {
            let start = Instant::now();
            assert!(detector.detect().is_empty());
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "took {:?}",
                start.elapsed()
            );
        }
    }
}
