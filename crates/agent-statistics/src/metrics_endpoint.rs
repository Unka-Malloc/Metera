//! A small, dependency-free read-only `/metrics` HTTP listener.
//!
//! The listener is intentionally narrow: it accepts `GET` and `HEAD` on
//! `/metrics`, renders the text the host supplied, and closes the connection.
//! Every other path is `404`; every other method is `405`. There is no request
//! body interpretation, no administrative operation and no reverse write path.
//! The implementation uses only `std::net`, so embedding this surface does not
//! add an HTTP framework or an upstream component dependency to Metera.
//!
//! The host still owns deployment security. Prefer a loopback bind, a Unix
//! host firewall or the authenticated reverse proxy the component already
//! uses: Prometheus text can carry operational source and scope identifiers.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// The scrape path this listener serves.
pub const METRICS_PATH: &str = "/metrics";

/// The media type a Prometheus or OpenMetrics scraper should receive.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// The largest request head read before the connection is refused. Querying a
/// metrics document never needs a large head or a body.
pub const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;

/// The most simultaneous scrape connections. Excess connections receive a
/// bounded `503` rather than turning a scrape burst into unbounded threads.
pub const MAX_CONNECTIONS: usize = 16;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(10);

type Renderer = Arc<dyn Fn() -> String + Send + Sync + 'static>;

/// A running read-only metrics listener. Dropping it stops the accept loop.
pub struct MetricsEndpoint {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl MetricsEndpoint {
    /// Bind an explicit socket address. Port `0` is supported and the selected
    /// port is available through [`Self::local_addr`].
    ///
    /// `render` is called once per scrape. It is an `Fn`, not `FnMut`: the
    /// rendering surface has no endpoint-owned mutable state. Hosts should
    /// handle their own projection errors inside the closure and render the
    /// health shape they want a scraper to see.
    pub fn bind(
        address: SocketAddr,
        render: impl Fn() -> String + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let renderer: Renderer = Arc::new(render);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_active = Arc::clone(&active);
        let accept_thread =
            thread::spawn(move || accept_loop(listener, renderer, thread_shutdown, thread_active));
        Ok(Self {
            local_addr,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// Bind the IPv4 loopback interface. This is the safest default for a
    /// host-local observer or an authenticated host proxy.
    pub fn loopback(
        port: u16,
        render: impl Fn() -> String + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            render,
        )
    }

    /// The bound local address, including the kernel-selected port when the
    /// listener was bound with port `0`.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stop accepting and wait for the accept loop to exit. In-flight scrape
    /// connections finish under their short I/O timeout; they hold no mutable
    /// endpoint state.
    pub fn close(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MetricsEndpoint {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(
    listener: TcpListener,
    renderer: Renderer,
    shutdown: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if !acquire_connection(&active) {
                    write_simple_response(
                        stream,
                        "503 Service Unavailable",
                        "scrape concurrency limit reached",
                    );
                    continue;
                }
                let renderer = Arc::clone(&renderer);
                let active = Arc::clone(&active);
                thread::spawn(move || {
                    handle_connection(stream, renderer);
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
            }
            Err(_) if shutdown.load(Ordering::SeqCst) => break,
            Err(_) => thread::sleep(ACCEPT_POLL),
        }
    }
}

fn acquire_connection(active: &AtomicUsize) -> bool {
    loop {
        let count = active.load(Ordering::SeqCst);
        if count >= MAX_CONNECTIONS {
            return false;
        }
        if active
            .compare_exchange(count, count + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return true;
        }
    }
}

fn handle_connection(mut stream: TcpStream, renderer: Renderer) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Some(head) = read_head(&mut stream) else {
        return;
    };
    let Some(request) = parse_request(&head) else {
        write_simple_response(stream, "400 Bad Request", "malformed request");
        return;
    };
    let head_only = request.method == "HEAD";
    if !matches!(request.method, "GET" | "HEAD") {
        write_response(
            stream,
            "405 Method Not Allowed",
            "method not allowed",
            head_only,
            &[("Allow", "GET, HEAD")],
        );
        return;
    }
    if request.path != METRICS_PATH {
        write_response(stream, "404 Not Found", "not found", head_only, &[]);
        return;
    }
    let body = match catch_unwind(AssertUnwindSafe(|| renderer())) {
        Ok(body) => body,
        Err(_) => {
            write_simple_response(stream, "500 Internal Server Error", "metrics render failed");
            return;
        }
    };
    write_response(
        stream,
        "200 OK",
        &body,
        head_only,
        &[("Content-Type", CONTENT_TYPE)],
    );
}

struct Request<'a> {
    method: &'a str,
    path: &'a str,
}

fn parse_request(head: &[u8]) -> Option<Request<'_>> {
    let text = std::str::from_utf8(head).ok()?;
    let line = text.split("\r\n").next()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return None;
    }
    if method.len() > 16 || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    if path.is_empty() || !path.starts_with('/') || path.bytes().any(|byte| byte < 0x20) {
        return None;
    }
    Some(Request { method, path })
}

fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Some(head);
        }
        if head.len() >= MAX_REQUEST_HEAD_BYTES {
            write_simple_response(
                stream.try_clone().ok()?,
                "431 Request Header Fields Too Large",
                "request head too large",
            );
            return None;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        head.extend_from_slice(&chunk[..read]);
    }
}

fn write_simple_response(stream: TcpStream, status: &str, body: &str) {
    write_response(stream, status, body, false, &[]);
}

fn write_response(
    mut stream: TcpStream,
    status: &str,
    body: &str,
    head_only: bool,
    extra_headers: &[(&str, &str)],
) {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    if !head_only {
        response.push_str(body);
    }
    let _ = stream.write_all(response.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn endpoint() -> MetricsEndpoint {
        MetricsEndpoint::loopback(0, || {
            "# HELP metera_test Whether the endpoint renders.\n# TYPE metera_test gauge\nmetera_test{} 1\n# EOF\n".to_owned()
        })
        .expect("loopback endpoint")
    }

    fn request(endpoint: &MetricsEndpoint, request: &str) -> String {
        let mut stream = TcpStream::connect(endpoint.local_addr()).expect("connect");
        stream.write_all(request.as_bytes()).expect("write");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("read");
        String::from_utf8(response).expect("utf8 response")
    }

    #[test]
    fn get_metrics_renders_openmetrics_text() {
        let endpoint = endpoint();
        let response = request(
            &endpoint,
            "GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8"));
        assert!(response.contains("metera_test{} 1"));
        assert!(response.ends_with("# EOF\n"));
    }

    #[test]
    fn head_metrics_carries_length_without_body_and_query_is_accepted() {
        let endpoint = endpoint();
        let response = request(
            &endpoint,
            "HEAD /metrics?scrape=test HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        let (head, body) = response.split_once("\r\n\r\n").expect("headers");
        assert!(body.is_empty(), "HEAD emits no body: {response:?}");
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .expect("content length");
        assert_eq!(
            length.parse::<usize>().expect("number"),
            "# HELP metera_test Whether the endpoint renders.\n# TYPE metera_test gauge\nmetera_test{} 1\n# EOF\n"
                .len()
        );
    }

    #[test]
    fn head_unknown_path_carries_no_body() {
        let endpoint = endpoint();
        let response = request(&endpoint, "HEAD /admin HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
        let (_, body) = response.split_once("\r\n\r\n").expect("headers");
        assert!(body.is_empty(), "HEAD errors emit no body: {response:?}");
    }

    #[test]
    fn mutation_methods_are_refused_and_unknown_paths_are_not_found() {
        let endpoint = endpoint();
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let response = request(
                &endpoint,
                &format!("{method} /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            );
            assert!(
                response.starts_with("HTTP/1.1 405 Method Not Allowed"),
                "{response}"
            );
            assert!(response.contains("Allow: GET, HEAD"), "{response}");
        }
        let response = request(&endpoint, "GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
    }

    #[test]
    fn malformed_requests_are_refused_without_calling_the_renderer() {
        let endpoint = endpoint();
        let response = request(&endpoint, "not-a-request\r\n\r\n");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
    }

    #[test]
    fn a_request_written_after_connect_is_not_closed_early() {
        let endpoint = endpoint();
        let mut stream = TcpStream::connect(endpoint.local_addr()).expect("connect");
        thread::sleep(Duration::from_millis(100));
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read response");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("metera_test{} 1"), "{response}");
    }

    #[test]
    fn get_metrics_serves_probe_token_balance_and_process_counters() {
        use crate::probe::{
            BalanceGauge, ProbeCollector, ProbeNumber, ProbeReading, ProbeTarget, ProcessResources,
            StaticProbe, TokenCounter, exposition_renderer,
        };

        let number = |text| ProbeNumber::parse(text).expect("exact fixture");
        let reading = ProbeReading {
            tokens: vec![TokenCounter::new("input", number("120"))],
            balances: vec![BalanceGauge {
                metric: "balance.example/credit.remaining".to_owned(),
                value: number("4.25"),
                unit: "USD".to_owned(),
                scope: None,
            }],
            process: ProcessResources {
                cpu_seconds_total: Some(number("12.5")),
                resident_memory_bytes: Some(4096),
                ..ProcessResources::default()
            },
            ..ProbeReading::default()
        };
        let probes =
            ProbeCollector::new([
                ProbeTarget::new("a4aa", "agent-1", StaticProbe::new(reading)).expect("target"),
            ])
            .expect("collector");
        let endpoint =
            MetricsEndpoint::loopback(0, exposition_renderer(probes)).expect("loopback endpoint");
        let response = request(
            &endpoint,
            "GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        for expected in [
            "metera_upstream_tokens_total{component=\"a4aa\",instance=\"agent-1\",kind=\"input\"} 120",
            "metera_upstream_balance_remaining{component=\"a4aa\",instance=\"agent-1\",metric=\"balance.example/credit.remaining\",unit=\"USD\"} 4.25",
            "metera_upstream_process_cpu_seconds_total{component=\"a4aa\",instance=\"agent-1\"} 12.5",
            "metera_upstream_process_resident_memory_bytes{component=\"a4aa\",instance=\"agent-1\"} 4096",
        ] {
            assert!(
                response.contains(expected),
                "missing {expected} in {response}"
            );
        }
    }
}
