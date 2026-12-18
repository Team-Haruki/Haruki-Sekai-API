//! Egress relay: the other end of a `servers.<region>.egress` route.
//!
//! A relay node lends its IP to the account node and nothing else. It accepts
//! `CONNECT host:443` from a caller that presents the relay token, checks the
//! host against an allowlist (the game API hosts), and then copies bytes in
//! both directions. TLS runs end to end between the account node and the game,
//! so the relay never sees a session token, a request, or a response, and it
//! holds no accounts and no keys. It is not a general proxy: no plain HTTP
//! forwarding, no other hosts, no other ports.
//!
//! The one other request it answers is `GET /metrics` (Prometheus, the
//! `haruki_sekai_relay_*` metrics), gated by the `metrics` capability token
//! ([`Relay::with_metrics_tokens`]; 404 without one).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::config::EgressRelayConfig;
use crate::telemetry;

/// Upper bound for the CONNECT request head.
const MAX_HEAD_BYTES: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Share of the dial deadline one resolved address may use, so an address
/// that hangs does not keep a reachable one from being tried.
const DIAL_PER_ADDRESS: Duration = Duration::from_secs(4);
/// After one side of a tunnel has closed, how long the other side may keep
/// sending before the tunnel is torn down. Without a bound, a peer that
/// stays open but silent holds both sockets and a tunnel slot forever.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Tunnels open at once. The account node keeps a few pooled connections per
/// region, so this is far above real use and only bounds a runaway caller.
const MAX_TUNNELS: usize = 512;
/// The only port a tunnel may target unless an allowlist entry names another.
const DEFAULT_PORT: u16 = 443;

/// A validated relay configuration.
pub struct Relay {
    token: String,
    /// Lowercased `host:port` targets.
    allowed: Vec<String>,
    /// Bearer tokens `GET /metrics` accepts; none: it answers 404.
    metrics_tokens: Vec<String>,
}

impl Relay {
    pub fn new(config: &EgressRelayConfig) -> Result<Self, String> {
        if config.token.is_empty() {
            return Err("egress_relay.token must be set".to_string());
        }
        if config.allow_hosts.is_empty() {
            return Err("egress_relay.allow_hosts must list at least one host".to_string());
        }
        let allowed = config
            .allow_hosts
            .iter()
            .map(|entry| {
                let entry = entry.trim().to_ascii_lowercase();
                if entry.contains(':') {
                    entry
                } else {
                    format!("{entry}:{DEFAULT_PORT}")
                }
            })
            .collect();
        Ok(Self {
            token: config.token.clone(),
            allowed,
            metrics_tokens: Vec::new(),
        })
    }

    /// Answer `GET /metrics` for a bearer of one of `tokens` (empty ones are
    /// ignored; with none left it stays 404).
    pub fn with_metrics_tokens(mut self, tokens: Vec<String>) -> Self {
        self.metrics_tokens = tokens.into_iter().filter(|t| !t.is_empty()).collect();
        self
    }

    fn authorized(&self, header: Option<&str>) -> bool {
        let Some(encoded) = header.and_then(|value| {
            let (scheme, rest) = value.trim().split_once(' ')?;
            scheme.eq_ignore_ascii_case("basic").then(|| rest.trim())
        }) else {
            return false;
        };
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
            return false;
        };
        // `user:password`; only the password (the relay token) matters.
        let password = match decoded.iter().position(|byte| *byte == b':') {
            Some(index) => &decoded[index + 1..],
            None => return false,
        };
        constant_time_eq(password, self.token.as_bytes())
    }

    fn allows(&self, target: &str) -> bool {
        self.allowed.contains(&target.to_ascii_lowercase())
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

/// TCP keepalive on both ends of a tunnel (the settings the API server uses).
/// A peer that vanished without closing (the account node lost power or its
/// link, which is exactly when failover is in play) is dropped by the kernel
/// after about two minutes, and the tunnel and its two sockets are released
/// instead of piling up.
fn enable_keepalive(stream: &TcpStream) {
    if let Err(e) =
        sekai_http::server::set_tcp_keepalive(stream, &sekai_http::server::default_keepalive())
    {
        debug!("Relay could not enable TCP keepalive: {}", e);
    }
}

/// Accept tunnels until `shutdown` resolves.
pub async fn serve(
    listener: TcpListener,
    relay: Arc<Relay>,
    shutdown: impl std::future::Future<Output = ()>,
) {
    let tunnels = Arc::new(tokio::sync::Semaphore::new(MAX_TUNNELS));
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, peer)) => {
                let Ok(permit) = tunnels.clone().try_acquire_owned() else {
                    warn!("Relay at {} tunnels, refusing {}", MAX_TUNNELS, peer);
                    telemetry::relay_tunnel("over_capacity");
                    continue;
                };
                enable_keepalive(&stream);
                let relay = relay.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle(stream, &relay).await {
                        debug!("Relay connection from {} ended: {}", peer, e);
                    }
                });
            }
            Err(e) => {
                warn!("Relay accept failed: {}", e);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    info!("Egress relay stopped accepting connections");
}

async fn reject(stream: &mut TcpStream, status: &str, extra: &str) -> std::io::Result<()> {
    let response =
        format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// What reading a request head found.
enum Head {
    /// The head and whatever the client already sent after it.
    Request(String, Vec<u8>),
    /// The peer closed without sending a byte (a TCP port probe).
    Closed,
    /// Not a usable head: oversized, not UTF-8, or cut off by the peer.
    Invalid,
}

/// Read up to the end of the request head.
async fn read_head(stream: &mut TcpStream) -> std::io::Result<Head> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            return Ok(match String::from_utf8(buffer) {
                Ok(head) => Head::Request(head, rest),
                Err(_) => Head::Invalid,
            });
        }
        if buffer.len() >= MAX_HEAD_BYTES {
            return Ok(Head::Invalid);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(if buffer.is_empty() {
                Head::Closed
            } else {
                Head::Invalid
            });
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn handle(mut inbound: TcpStream, relay: &Relay) -> std::io::Result<()> {
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut inbound)).await {
        Ok(Ok(Head::Request(head, rest))) => (head, rest),
        Ok(Ok(Head::Closed)) => {
            // Nobody to answer.
            telemetry::relay_tunnel("closed");
            return Ok(());
        }
        Ok(Ok(Head::Invalid)) => {
            telemetry::relay_tunnel("bad_request");
            return reject(&mut inbound, "400 Bad Request", "").await;
        }
        Ok(Err(e)) => {
            telemetry::relay_tunnel("error");
            return Err(e);
        }
        Err(_) => {
            telemetry::relay_tunnel("bad_request");
            return reject(&mut inbound, "408 Request Timeout", "").await;
        }
    };
    let (head, early_bytes) = head;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (
        request_line.next().unwrap_or_default(),
        request_line.next().unwrap_or_default(),
    );
    let header_lines: Vec<&str> = lines.collect();
    let header = |wanted: &str| {
        header_lines.iter().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim().eq_ignore_ascii_case(wanted).then_some(value)
        })
    };
    if method == "GET" && target.split('?').next() == Some("/metrics") {
        return serve_metrics(&mut inbound, relay, header("authorization")).await;
    }
    if !relay.authorized(header("proxy-authorization")) {
        telemetry::relay_tunnel("unauthorized");
        return reject(
            &mut inbound,
            "407 Proxy Authentication Required",
            "Proxy-Authenticate: Basic realm=\"haruki-egress\"\r\n",
        )
        .await;
    }
    if method != "CONNECT" {
        telemetry::relay_tunnel("bad_request");
        return reject(&mut inbound, "405 Method Not Allowed", "Allow: CONNECT\r\n").await;
    }
    if !relay.allows(target) {
        warn!("Relay refused a tunnel to {}", target);
        telemetry::relay_tunnel("forbidden");
        return reject(&mut inbound, "403 Forbidden", "").await;
    }
    let dial_started = Instant::now();
    let dialled = tokio::time::timeout(DIAL_TIMEOUT, dial(target)).await;
    let timed_out = match &dialled {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.kind() == std::io::ErrorKind::TimedOut),
        Err(_) => Some(true),
    };
    let dial_result = match timed_out {
        None => "ok",
        Some(true) => "timeout",
        Some(false) => "unreachable",
    };
    telemetry::relay_dial(dial_result, dial_started.elapsed());
    let mut outbound = match dialled {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) if e.kind() != std::io::ErrorKind::TimedOut => {
            warn!("Relay could not reach {}: {}", target, e);
            telemetry::relay_tunnel("unreachable");
            return reject(&mut inbound, "502 Bad Gateway", "").await;
        }
        Ok(Err(_)) | Err(_) => {
            warn!("Relay timed out reaching {}", target);
            telemetry::relay_tunnel("timeout");
            return reject(&mut inbound, "504 Gateway Timeout", "").await;
        }
    };
    let _ = inbound.set_nodelay(true);
    let _ = outbound.set_nodelay(true);
    enable_keepalive(&outbound);
    telemetry::relay_tunnel("established");
    let _open = OpenTunnel::new();
    inbound
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    if !early_bytes.is_empty() {
        outbound.write_all(&early_bytes).await?;
        telemetry::relay_bytes("upstream", early_bytes.len() as u64);
    }
    let (upstream, downstream) = pipe(inbound, outbound, DRAIN_TIMEOUT).await;
    telemetry::relay_bytes("upstream", upstream);
    telemetry::relay_bytes("downstream", downstream);
    Ok(())
}

/// Counts one open tunnel in `haruki_sekai_relay_open_tunnels` while it
/// lives.
struct OpenTunnel;

impl OpenTunnel {
    fn new() -> Self {
        telemetry::relay_open_tunnels(1.0);
        Self
    }
}

impl Drop for OpenTunnel {
    fn drop(&mut self) {
        telemetry::relay_open_tunnels(-1.0);
    }
}

/// `GET /metrics` on the relay's listener: 404 without a metrics token, 401
/// unless `authorization` is `Bearer <token>`, else the text exposition.
async fn serve_metrics(
    stream: &mut TcpStream,
    relay: &Relay,
    authorization: Option<&str>,
) -> std::io::Result<()> {
    if relay.metrics_tokens.is_empty() {
        return reject(stream, "404 Not Found", "").await;
    }
    let authorization = authorization.map(str::trim);
    if !sekai_http::telemetry::bearer_authorized(&relay.metrics_tokens, authorization) {
        return reject(stream, "401 Unauthorized", "").await;
    }
    let body = sekai_http::telemetry::render_installed();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nCache-Control: no-store\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        sekai_http::telemetry::CONTENT_TYPE,
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

/// Connect to `target`, giving each resolved address a bounded attempt. A
/// plain `TcpStream::connect` tries addresses one after another with no
/// per-address limit, so one hanging address would use up the whole deadline.
async fn dial(target: &str) -> std::io::Result<TcpStream> {
    let mut last_error = std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "the host resolved to no address",
    );
    for address in tokio::net::lookup_host(target).await? {
        match tokio::time::timeout(DIAL_PER_ADDRESS, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_error = e,
            Err(_) => {
                last_error = std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out")
            }
        }
    }
    Err(last_error)
}

/// Copy both directions until both are done. Once one direction reaches EOF
/// (or fails) its write side is shut down and the other direction gets
/// `drain` to finish. Returns the bytes copied upstream (inbound to
/// outbound) and downstream, a direction cut off by the drain included up
/// to where it was cut.
async fn pipe(mut inbound: TcpStream, mut outbound: TcpStream, drain: Duration) -> (u64, u64) {
    let (mut inbound_read, mut inbound_write) = inbound.split();
    let (mut outbound_read, mut outbound_write) = outbound.split();
    let (up_bytes, down_bytes) = (AtomicU64::new(0), AtomicU64::new(0));
    let upstream = async {
        copy_counted(&mut inbound_read, &mut outbound_write, &up_bytes).await;
        let _ = outbound_write.shutdown().await;
    };
    let downstream = async {
        copy_counted(&mut outbound_read, &mut inbound_write, &down_bytes).await;
        let _ = inbound_write.shutdown().await;
    };
    tokio::pin!(upstream, downstream);
    tokio::select! {
        _ = &mut upstream => {
            let _ = tokio::time::timeout(drain, &mut downstream).await;
        }
        _ = &mut downstream => {
            let _ = tokio::time::timeout(drain, &mut upstream).await;
        }
    }
    (
        up_bytes.load(Ordering::Relaxed),
        down_bytes.load(Ordering::Relaxed),
    )
}

/// Size of a tunnel direction's copy buffer (`tokio::io::copy`'s).
const COPY_BUFFER: usize = 8 * 1024;

/// Copy `reader` to `writer` until EOF or an error, adding every byte
/// written to `copied` as it goes (so a copy cut off midway still counts
/// what it moved).
async fn copy_counted<R, W>(reader: &mut R, writer: &mut W, copied: &AtomicU64)
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
    W: tokio::io::AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = vec![0u8; COPY_BUFFER];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        if writer.write_all(&buffer[..read]).await.is_err() {
            return;
        }
        copied.fetch_add(read as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(allow: &[&str]) -> EgressRelayConfig {
        EgressRelayConfig {
            listen: "127.0.0.1:0".to_string(),
            token: "relay-token".to_string(),
            allow_hosts: allow.iter().map(|host| host.to_string()).collect(),
        }
    }

    fn basic(user: &str, password: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
        )
    }

    /// An HTTP/1.1 target that answers every request with a fixed body.
    async fn spawn_target() -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new().fallback(|| async { "through the tunnel" });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (address, task)
    }

    async fn spawn_relay(allow: &[&str]) -> (String, tokio::task::JoinHandle<()>) {
        let relay = Arc::new(Relay::new(&config(allow)).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(serve(listener, relay, std::future::pending()));
        (address, task)
    }

    /// Send one request head to the relay and return everything it answers
    /// until it closes or `expect` shows up.
    async fn exchange(relay: &str, request: &str, expect: &str) -> String {
        let mut stream = TcpStream::connect(relay).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut received = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("relay answered in time")
                .unwrap();
            if read == 0 {
                break;
            }
            received.extend_from_slice(&chunk[..read]);
            if String::from_utf8_lossy(&received).contains(expect) {
                break;
            }
        }
        String::from_utf8_lossy(&received).into_owned()
    }

    #[test]
    fn config_requires_a_token_and_hosts_and_defaults_the_port() {
        let mut bad = config(&["game.example"]);
        bad.token.clear();
        assert!(Relay::new(&bad).is_err());
        assert!(Relay::new(&config(&[])).is_err());

        let relay = Relay::new(&config(&["Game.Example", "other.example:8443"])).unwrap();
        assert!(relay.allows("game.example:443"));
        assert!(relay.allows("GAME.example:443"));
        assert!(relay.allows("other.example:8443"));
        assert!(!relay.allows("game.example:80"));
        assert!(!relay.allows("other.example:443"));
        assert!(!relay.allows("evil.example:443"));
        assert!(!relay.allows("game.example"));
    }

    #[test]
    fn authorization_checks_only_the_token() {
        let relay = Relay::new(&config(&["game.example"])).unwrap();
        assert!(relay.authorized(Some(&basic("anyone", "relay-token"))));
        assert!(relay.authorized(Some(&basic("", "relay-token"))));
        assert!(relay.authorized(Some(&basic("x", "relay-token").replace("Basic", "basic"))));
        assert!(!relay.authorized(Some(&basic("relay-token", "wrong"))));
        assert!(!relay.authorized(Some(&basic("x", "relay-token-longer"))));
        assert!(!relay.authorized(Some("Bearer relay-token")));
        assert!(!relay.authorized(Some("Basic !!!")));
        assert!(
            !relay.authorized(Some("Basic cmVsYXktdG9rZW4=")),
            "no colon"
        );
        assert!(!relay.authorized(None));
    }

    // The relay's whole job: an authorized CONNECT to an allowed host becomes
    // a byte pipe, and everything else is refused before any dial.
    #[tokio::test]
    async fn tunnels_allowed_targets_and_refuses_everything_else() {
        let (target, target_task) = spawn_target().await;
        let (relay, relay_task) = spawn_relay(&[&target]).await;
        let auth = basic("relay", "relay-token");

        // Bytes sent right behind the CONNECT head must reach the target too.
        let tunnelled = exchange(
            &relay,
            &format!(
                "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {auth}\r\n\r\n\
                 GET / HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n"
            ),
            "through the tunnel",
        )
        .await;
        assert!(tunnelled.starts_with("HTTP/1.1 200 Connection Established\r\n\r\n"));
        assert!(tunnelled.contains("through the tunnel"));

        let cases = [
            (
                format!("CONNECT {target} HTTP/1.1\r\n\r\n"),
                "407 Proxy Authentication Required",
            ),
            (
                format!(
                    "CONNECT {target} HTTP/1.1\r\nProxy-Authorization: {}\r\n\r\n",
                    basic("relay", "wrong")
                ),
                "407 Proxy Authentication Required",
            ),
            (
                format!("CONNECT 127.0.0.1:1 HTTP/1.1\r\nProxy-Authorization: {auth}\r\n\r\n"),
                "403 Forbidden",
            ),
            (
                format!("GET http://{target}/ HTTP/1.1\r\nProxy-Authorization: {auth}\r\n\r\n"),
                "405 Method Not Allowed",
            ),
        ];
        for (request, expected) in cases {
            let answer = exchange(&relay, &request, "\r\n\r\n").await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {expected}")),
                "{answer}"
            );
        }

        let oversized = format!(
            "CONNECT {target} HTTP/1.1\r\nX: {}",
            "a".repeat(MAX_HEAD_BYTES)
        );
        assert!(exchange(&relay, &oversized, "\r\n\r\n")
            .await
            .starts_with("HTTP/1.1 400 Bad Request"));
        relay_task.abort();
        target_task.abort();
    }

    // Every way a connection ends is counted, and the tunnel's bytes in
    // both directions once it closes.
    #[tokio::test]
    async fn tunnels_are_counted_by_result_with_their_bytes() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        let (target, target_task) = spawn_target().await;
        let (relay, relay_task) = spawn_relay(&[&target]).await;
        let auth = basic("relay", "relay-token");
        let request = format!("GET / HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n");
        let answer = exchange(
            &relay,
            &format!("CONNECT {target} HTTP/1.1\r\nProxy-Authorization: {auth}\r\n\r\n{request}"),
            "through the tunnel",
        )
        .await;
        assert!(answer.contains("through the tunnel"));
        for request in [
            format!("CONNECT {target} HTTP/1.1\r\n\r\n"),
            format!("CONNECT 127.0.0.1:1 HTTP/1.1\r\nProxy-Authorization: {auth}\r\n\r\n"),
            format!("GET / HTTP/1.1\r\nProxy-Authorization: {auth}\r\n\r\n"),
        ] {
            exchange(&relay, &request, "\r\n\r\n").await;
        }
        // The tunnel task records its bytes after both sides closed.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while capture.counter(names::RELAY_BYTES, &[("direction", "downstream")]) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "tunnel bytes recorded"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A port probe: connect and close without a byte.
        drop(TcpStream::connect(&relay).await.unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while capture.counter(names::RELAY_TUNNELS, &[("result", "closed")]) == 0 {
            assert!(std::time::Instant::now() < deadline, "probe counted");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let tunnels = |result| capture.counter(names::RELAY_TUNNELS, &[("result", result)]);
        assert_eq!(tunnels("closed"), 1);
        assert_eq!(tunnels("established"), 1);
        assert_eq!(tunnels("unauthorized"), 1);
        assert_eq!(tunnels("forbidden"), 1);
        assert_eq!(tunnels("bad_request"), 1);
        assert_eq!(
            capture.counter(names::RELAY_BYTES, &[("direction", "upstream")]),
            request.len() as u64
        );
        assert_eq!(
            capture.histogram_count(names::RELAY_DIAL_DURATION, &[("result", "ok")]),
            1
        );
        assert_eq!(capture.gauge(names::RELAY_OPEN_TUNNELS, &[]), Some(0.0));
        relay_task.abort();
        target_task.abort();
    }

    // `GET /metrics` on the relay: 404 without a metrics token, 401 without
    // the right bearer (the relay token is not one), else the exposition.
    #[tokio::test]
    async fn metrics_are_served_to_a_metrics_bearer_only() {
        let (closed, closed_task) = spawn_relay(&["game.example"]).await;
        let answer = exchange(&closed, "GET /metrics HTTP/1.1\r\n\r\n", "\r\n\r\n").await;
        assert!(answer.starts_with("HTTP/1.1 404 Not Found"), "{answer}");
        closed_task.abort();

        let relay = Arc::new(
            Relay::new(&config(&["game.example"]))
                .unwrap()
                .with_metrics_tokens(vec![String::new(), "scrape".to_string()]),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(serve(listener, relay, std::future::pending()));
        for auth in [
            "",
            "Authorization: Bearer relay-token\r\n",
            "Authorization: scrape\r\n",
        ] {
            let answer = exchange(
                &address,
                &format!("GET /metrics HTTP/1.1\r\n{auth}\r\n"),
                "\r\n\r\n",
            )
            .await;
            assert!(answer.starts_with("HTTP/1.1 401 Unauthorized"), "{answer}");
        }
        let mut stream = TcpStream::connect(&address).await.unwrap();
        stream
            .write_all(b"GET /metrics?x=1 HTTP/1.1\r\nauthorization:  Bearer scrape\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut answer))
            .await
            .unwrap()
            .unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.contains("Content-Type: text/plain; version=0.0.4"));
        assert!(answer.contains("Cache-Control: no-store"));
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.contains(&format!("Content-Length: {}", body.len())));
        task.abort();
    }

    // A client that closes its side while the target stays open and silent
    // must not hold the tunnel forever: the drain is bounded.
    #[tokio::test]
    async fn a_half_closed_tunnel_is_released_after_the_drain_timeout() {
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_address = silent.local_addr().unwrap();
        let client_side = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_address = client_side.local_addr().unwrap();

        let mut client = TcpStream::connect(client_address).await.unwrap();
        let (inbound, _) = client_side.accept().await.unwrap();
        let outbound = TcpStream::connect(silent_address).await.unwrap();
        // The target accepts and then never reads, writes or closes.
        let (_held_open, _) = silent.accept().await.unwrap();

        let drain = Duration::from_millis(200);
        let started = std::time::Instant::now();
        let tunnel = tokio::spawn(pipe(inbound, outbound, drain));
        client.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), tunnel)
            .await
            .expect("the tunnel ends once the drain timeout has passed")
            .unwrap();
        assert!(started.elapsed() >= drain, "it waited for the drain first");
    }

    #[tokio::test]
    async fn dial_reports_a_refused_target_and_reaches_a_live_one() {
        let dead = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().to_string()
        };
        assert!(dial(&dead).await.is_err());
        let (target, task) = spawn_target().await;
        assert!(dial(&target).await.is_ok());
        task.abort();
    }

    #[tokio::test]
    async fn unreachable_target_is_a_bad_gateway_and_shutdown_stops_the_loop() {
        let dead = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().to_string()
        };
        let relay = Arc::new(Relay::new(&config(&[&dead])).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve(listener, relay, async {
            let _ = stopped.await;
        }));
        let answer = exchange(
            &address,
            &format!(
                "CONNECT {dead} HTTP/1.1\r\nProxy-Authorization: {}\r\n\r\n",
                basic("relay", "relay-token")
            ),
            "\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway"), "{answer}");
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("serve returns after shutdown")
            .unwrap();
    }

    // Real TLS through the relay with the account node's own egress client:
    // reqwest must send the token from the route URL on CONNECT and complete
    // the handshake end to end. Needs outbound network, so it is not run in CI:
    // `cargo test --lib relay -- --ignored`.
    #[tokio::test]
    #[ignore = "needs outbound network"]
    async fn real_https_request_goes_through_the_relay() {
        let (relay, relay_task) = spawn_relay(&["example.com"]).await;
        let client = crate::client::SekaiClient::build_egress_http_client(&format!(
            "http://relay:relay-token@{relay}"
        ))
        .unwrap();
        let response = client.get("https://example.com/").send().await.unwrap();
        assert_eq!(response.status(), 200);

        let refused = client.get("https://example.org/").send().await;
        assert!(
            refused.is_err(),
            "a host off the allowlist is not tunnelled"
        );

        let wrong_token = crate::client::SekaiClient::build_egress_http_client(&format!(
            "http://relay:wrong@{relay}"
        ))
        .unwrap();
        assert!(wrong_token
            .get("https://example.com/")
            .send()
            .await
            .is_err());
        relay_task.abort();
    }

    // The account node's side of the route: its egress client must get
    // through the relay with the token carried in the route URL.
    #[tokio::test]
    async fn egress_client_authenticates_with_the_token_in_the_route_url() {
        let (target, target_task) = spawn_target().await;
        let (relay, relay_task) = spawn_relay(&[&target]).await;
        // reqwest tunnels (CONNECT) only for https targets, so drive the
        // handshake it would send: the same Basic credentials it derives from
        // the route URL's userinfo.
        let url = reqwest::Url::parse(&format!("http://relay:relay-token@{relay}")).unwrap();
        let auth = basic(url.username(), url.password().unwrap());
        let answer = exchange(
            &relay,
            &format!("CONNECT {target} HTTP/1.1\r\nProxy-Authorization: {auth}\r\n\r\n"),
            "\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(crate::client::SekaiClient::build_egress_http_client(url.as_str()).is_ok());
        relay_task.abort();
        target_task.abort();
    }
}
