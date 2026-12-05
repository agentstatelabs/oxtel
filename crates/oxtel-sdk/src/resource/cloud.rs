//! Cloud resource detectors: AWS, Google Cloud and Azure, from each
//! provider's instance metadata service.
//!
//! These are the only detectors that use the network, so none runs unless
//! asked for: by name in `OTEL_EXPERIMENTAL_RESOURCE_DETECTORS` (`aws`,
//! `gcp`, `azure`), or with
//! [`ResourceBuilder::with_detector`](crate::resource::ResourceBuilder::with_detector).
//! Each asks only its provider's link-local metadata address, over plain
//! HTTP with the standard library, and gives up after a short time: off its
//! cloud, it finds nothing and adds nothing.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::value::KeyValue;

use super::detect::{Detector, env};

/// Where every provider's instance metadata service answers.
const METADATA_ADDR: &str = "169.254.169.254:80";
/// How long a detector may take in all, by default.
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);
/// The most of a response that's read.
const MAX_RESPONSE: u64 = 64 * 1024;

/// A plain HTTP/1.1 client for one metadata service, within a time limit.
struct Metadata {
    addr: String,
    host: &'static str,
    deadline: Instant,
}

/// A response: the status, the headers (names in lower case) and the body.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The body of a successful response, trimmed, unless it's empty.
    fn ok(self) -> Option<String> {
        let body = self.body.trim();
        (self.status == 200 && !body.is_empty()).then(|| body.to_string())
    }
}

impl Metadata {
    fn new(addr: &str, host: &'static str, timeout: Duration) -> Self {
        Metadata {
            addr: addr.to_string(),
            host,
            deadline: Instant::now() + timeout,
        }
    }

    fn remaining(&self) -> Option<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }

    /// Send a request and read the response, or `None` if anything fails or
    /// time runs out.
    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Option<Response> {
        let addr: SocketAddr = self.addr.to_socket_addrs().ok()?.next()?;
        let mut stream = TcpStream::connect_timeout(&addr, self.remaining()?).ok()?;
        stream.set_write_timeout(Some(self.remaining()?)).ok()?;
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: */*\r\n",
            self.host
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        if method != "GET" {
            request.push_str("Content-Length: 0\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).ok()?;
        let mut raw = Vec::new();
        let mut limited = (&stream).take(MAX_RESPONSE);
        let mut buf = [0u8; 4096];
        loop {
            stream.set_read_timeout(Some(self.remaining()?)).ok()?;
            match limited.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(_) => return None,
            }
        }
        parse_response(&raw)
    }

    fn get(&self, path: &str, headers: &[(&str, &str)]) -> Option<Response> {
        self.request("GET", path, headers)
    }
}

/// Parse an HTTP/1.1 response read to its end.
fn parse_response(raw: &[u8]) -> Option<Response> {
    let text = std::str::from_utf8(raw).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()?
        .strip_prefix("HTTP/1.")?
        .get(2..)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let chunked = headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v.eq_ignore_ascii_case("chunked"));
    let body = if chunked {
        dechunk(body)?
    } else {
        match headers.iter().find(|(n, _)| n == "content-length") {
            Some((_, len)) => body.get(..len.parse::<usize>().ok()?)?.to_string(),
            None => body.to_string(),
        }
    };
    Some(Response {
        status,
        headers,
        body,
    })
}

/// The body of a chunked response.
fn dechunk(mut rest: &str) -> Option<String> {
    let mut body = String::new();
    loop {
        let (size, after) = rest.split_once("\r\n")?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        if size == 0 {
            return Some(body);
        }
        body.push_str(after.get(..size)?);
        rest = after.get(size..)?.strip_prefix("\r\n")?;
    }
}

/// The string members of a JSON object, such as an instance identity
/// document. Members of other types are skipped; `None` if it isn't an
/// object or doesn't parse.
fn json_object_strings(text: &str) -> Option<Vec<(String, String)>> {
    let mut p = Json {
        s: text.as_bytes(),
        i: 0,
    };
    let mut out = Vec::new();
    p.ws();
    p.eat(b'{')?;
    p.ws();
    if p.peek() == Some(b'}') {
        p.i += 1;
    } else {
        loop {
            p.ws();
            let key = p.string()?;
            p.ws();
            p.eat(b':')?;
            p.ws();
            if p.peek() == Some(b'"') {
                out.push((key, p.string()?));
            } else {
                p.skip_value(0)?;
            }
            p.ws();
            match p.bump()? {
                b',' => continue,
                b'}' => break,
                _ => return None,
            }
        }
    }
    p.ws();
    (p.i == p.s.len()).then_some(out)
}

/// The most nesting [`json_object_strings`] skips through.
const MAX_DEPTH: usize = 32;

struct Json<'a> {
    s: &'a [u8],
    i: usize,
}

impl Json<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.i += 1;
        Some(b)
    }

    fn eat(&mut self, b: u8) -> Option<()> {
        (self.bump()? == b).then_some(())
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        loop {
            let start = self.i;
            while !matches!(self.peek()?, b'"' | b'\\') {
                if self.peek()? < 0x20 {
                    return None;
                }
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.s[start..self.i]).ok()?);
            if self.bump()? == b'"' {
                return Some(out);
            }
            match self.bump()? {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{8}'),
                b'f' => out.push('\u{c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let high = self.hex4()?;
                    let c = if (0xd800..0xdc00).contains(&high) {
                        self.eat(b'\\')?;
                        self.eat(b'u')?;
                        let low = self.hex4()?;
                        if !(0xdc00..0xe000).contains(&low) {
                            return None;
                        }
                        char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00))?
                    } else {
                        char::from_u32(high)?
                    };
                    out.push(c);
                }
                _ => return None,
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.s.get(self.i..self.i + 4)?;
        self.i += 4;
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            b'"' => self.string().map(drop),
            b'{' | b'[' => {
                let close = if self.bump()? == b'{' { b'}' } else { b']' };
                self.ws();
                if self.peek() == Some(close) {
                    self.i += 1;
                    return Some(());
                }
                loop {
                    self.ws();
                    if close == b'}' {
                        self.string()?;
                        self.ws();
                        self.eat(b':')?;
                        self.ws();
                    }
                    self.skip_value(depth + 1)?;
                    self.ws();
                    match self.bump()? {
                        b',' => continue,
                        b if b == close => return Some(()),
                        _ => return None,
                    }
                }
            }
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'n' => self.literal(b"null"),
            b'-' | b'0'..=b'9' => {
                let start = self.i;
                while matches!(
                    self.peek(),
                    Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                ) {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i])
                    .ok()?
                    .parse::<f64>()
                    .ok()
                    .map(drop)
            }
            _ => None,
        }
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        let end = self.i + word.len();
        (self.s.get(self.i..end)? == word).then(|| self.i = end)
    }
}

/// The value of `key` among `fields`, unless it's empty.
fn field<'a>(fields: &'a [(String, String)], key: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

/// Push `key` with `value`, if there is one.
fn push(out: &mut Vec<KeyValue>, key: &'static str, value: Option<&str>) {
    if let Some(v) = value {
        out.push(KeyValue::new(key, v.to_string()));
    }
}

fn in_kubernetes() -> bool {
    env("KUBERNETES_SERVICE_HOST").is_some()
}

/// Amazon EC2, from the instance metadata service (IMDSv2):
/// `cloud.provider` `aws`, `cloud.platform` `aws_ec2` (`aws_eks` inside
/// Kubernetes), `cloud.region`, `cloud.availability_zone`,
/// `cloud.account.id`, `host.id`, `host.type`, `host.image.id` and
/// `host.name`.
///
/// Inside a container, IMDSv2 answers only if the instance allows a hop
/// limit of 2 or more.
#[derive(Debug, Clone)]
pub struct AwsDetector {
    addr: String,
    timeout: Duration,
}

impl Default for AwsDetector {
    fn default() -> Self {
        AwsDetector {
            addr: METADATA_ADDR.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl AwsDetector {
    /// Ask the metadata service at `addr` (`host:port`) instead, as tests
    /// do.
    pub fn with_endpoint(mut self, addr: impl Into<String>) -> Self {
        self.addr = addr.into();
        self
    }

    /// How long detection may take in all. Default: 500 ms.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Detector for AwsDetector {
    fn detect(&self) -> Vec<KeyValue> {
        let imds = Metadata::new(&self.addr, "169.254.169.254", self.timeout);
        let Some(token) = imds
            .request(
                "PUT",
                "/latest/api/token",
                &[("X-aws-ec2-metadata-token-ttl-seconds", "60")],
            )
            .and_then(Response::ok)
        else {
            return Vec::new();
        };
        let auth = [("X-aws-ec2-metadata-token", token.as_str())];
        let Some(document) = imds
            .get("/latest/dynamic/instance-identity/document", &auth)
            .and_then(Response::ok)
            .and_then(|d| json_object_strings(&d))
        else {
            return Vec::new();
        };
        let mut out = vec![
            KeyValue::new("cloud.provider", "aws"),
            KeyValue::new(
                "cloud.platform",
                if in_kubernetes() {
                    "aws_eks"
                } else {
                    "aws_ec2"
                },
            ),
        ];
        push(&mut out, "cloud.region", field(&document, "region"));
        push(
            &mut out,
            "cloud.availability_zone",
            field(&document, "availabilityZone"),
        );
        push(&mut out, "cloud.account.id", field(&document, "accountId"));
        push(&mut out, "host.id", field(&document, "instanceId"));
        push(&mut out, "host.type", field(&document, "instanceType"));
        push(&mut out, "host.image.id", field(&document, "imageId"));
        let hostname = imds
            .get("/latest/meta-data/hostname", &auth)
            .and_then(Response::ok);
        push(&mut out, "host.name", hostname.as_deref());
        out
    }
}

/// Google Cloud, from the metadata server: `cloud.provider` `gcp`,
/// `cloud.platform` `gcp_compute_engine` (`gcp_kubernetes_engine` inside
/// Kubernetes), `cloud.account.id` (the project), `cloud.region`,
/// `cloud.availability_zone`, `host.id`, `host.name` and `host.type`.
#[derive(Debug, Clone)]
pub struct GcpDetector {
    addr: String,
    timeout: Duration,
}

impl Default for GcpDetector {
    fn default() -> Self {
        GcpDetector {
            addr: METADATA_ADDR.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl GcpDetector {
    /// Ask the metadata server at `addr` (`host:port`) instead, as tests do.
    pub fn with_endpoint(mut self, addr: impl Into<String>) -> Self {
        self.addr = addr.into();
        self
    }

    /// How long detection may take in all. Default: 500 ms.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Detector for GcpDetector {
    fn detect(&self) -> Vec<KeyValue> {
        let server = Metadata::new(&self.addr, "metadata.google.internal", self.timeout);
        let get = |path: &str| {
            server
                .get(
                    &format!("/computeMetadata/v1/{path}"),
                    &[("Metadata-Flavor", "Google")],
                )
                // Only Google's metadata server says it's Google's.
                .filter(|r| r.header("metadata-flavor") == Some("Google"))
                .and_then(Response::ok)
        };
        let Some(project) = get("project/project-id") else {
            return Vec::new();
        };
        let mut out = vec![
            KeyValue::new("cloud.provider", "gcp"),
            KeyValue::new(
                "cloud.platform",
                if in_kubernetes() {
                    "gcp_kubernetes_engine"
                } else {
                    "gcp_compute_engine"
                },
            ),
            KeyValue::new("cloud.account.id", project),
        ];
        // `projects/<number>/zones/us-central1-a`, in the region `us-central1`.
        let zone = get("instance/zone").and_then(|z| z.rsplit('/').next().map(str::to_string));
        if let Some(zone) = &zone {
            if let Some((region, _)) = zone.rsplit_once('-') {
                out.push(KeyValue::new("cloud.region", region.to_string()));
            }
            out.push(KeyValue::new("cloud.availability_zone", zone.clone()));
        }
        push(&mut out, "host.id", get("instance/id").as_deref());
        push(&mut out, "host.name", get("instance/name").as_deref());
        let machine_type = get("instance/machine-type");
        push(
            &mut out,
            "host.type",
            machine_type.as_deref().and_then(|t| t.rsplit('/').next()),
        );
        out
    }
}

/// Azure virtual machines, from the instance metadata service:
/// `cloud.provider` `azure`, `cloud.platform` `azure.vm` (`azure.aks`
/// inside Kubernetes), `cloud.region`, `cloud.account.id` (the
/// subscription), `cloud.resource_id`, `host.id`, `host.name` and
/// `host.type`.
#[derive(Debug, Clone)]
pub struct AzureDetector {
    addr: String,
    timeout: Duration,
}

impl Default for AzureDetector {
    fn default() -> Self {
        AzureDetector {
            addr: METADATA_ADDR.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl AzureDetector {
    /// Ask the metadata service at `addr` (`host:port`) instead, as tests
    /// do.
    pub fn with_endpoint(mut self, addr: impl Into<String>) -> Self {
        self.addr = addr.into();
        self
    }

    /// How long detection may take in all. Default: 500 ms.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Detector for AzureDetector {
    fn detect(&self) -> Vec<KeyValue> {
        let imds = Metadata::new(&self.addr, "169.254.169.254", self.timeout);
        let Some(compute) = imds
            .get(
                "/metadata/instance/compute?api-version=2021-12-13&format=json",
                &[("Metadata", "true")],
            )
            .and_then(Response::ok)
            .and_then(|c| json_object_strings(&c))
        else {
            return Vec::new();
        };
        // Another provider's service at the same address answers with
        // something else.
        let Some(vm_id) = field(&compute, "vmId") else {
            return Vec::new();
        };
        let mut out = vec![
            KeyValue::new("cloud.provider", "azure"),
            KeyValue::new(
                "cloud.platform",
                if in_kubernetes() {
                    "azure.aks"
                } else {
                    "azure.vm"
                },
            ),
            KeyValue::new("host.id", vm_id.to_string()),
        ];
        push(&mut out, "cloud.region", field(&compute, "location"));
        push(
            &mut out,
            "cloud.account.id",
            field(&compute, "subscriptionId"),
        );
        push(&mut out, "cloud.resource_id", field(&compute, "resourceId"));
        push(&mut out, "host.name", field(&compute, "name"));
        push(&mut out, "host.type", field(&compute, "vmSize"));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_objects_give_their_string_members() {
        let doc = r#"{
            "accountId" : "123456789012",
            "architecture" : "arm64",
            "billingProducts" : null,
            "devpayProductCodes" : [ "a", {"b": [1, 2.5e3, true]} ],
            "pendingTime" : "2026-12-01T10:00:00Z",
            "escaped" : "a\"b\\c\/dé😀\n",
            "version" : 2017
        }"#;
        let fields = json_object_strings(doc).unwrap();
        assert_eq!(field(&fields, "accountId"), Some("123456789012"));
        assert_eq!(field(&fields, "escaped"), Some("a\"b\\c/dé😀\n"));
        assert_eq!(field(&fields, "version"), None, "not a string");
        assert_eq!(json_object_strings("{}").unwrap(), vec![]);
        let deep = format!("{{\"a\": {}{}}}", "[".repeat(100), "]".repeat(100));
        for bad in [
            "",
            "[]",
            "{",
            r#"{"a" "b"}"#,
            r#"{"a": "b",}"#,
            r#"{"a": tru}"#,
            r#"{"a": "\ud800"}"#,
            r#"{"a": "b"} x"#,
            deep.as_str(),
        ] {
            assert_eq!(json_object_strings(bad), None, "{bad}");
        }
    }

    #[test]
    fn responses_are_read_with_a_length_chunked_or_to_the_end() {
        let fixed = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokEXTRA").unwrap();
        assert_eq!((fixed.status, fixed.body.as_str()), (200, "ok"));
        let chunked = parse_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(chunked.body, "abcde");
        let closed = parse_response(b"HTTP/1.0 404 Not Found\r\nX: y\r\n\r\nnope").unwrap();
        assert_eq!(closed.status, 404);
        assert_eq!(closed.ok(), None);
        assert!(parse_response(b"garbage").is_none());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").is_none());
    }
}
