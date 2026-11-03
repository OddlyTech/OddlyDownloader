//! A small HTTP/1.1 server for tests and benchmarks.
//!
//! It serves one synthetic resource whose bytes are a pure function of their
//! offset, so clients can verify downloads without storing a reference file.
//! It can throttle each connection (the situation where many connections pay
//! off), refuse ranges, change its ETag, and drop or fail early requests.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

mod authentication;
pub use authentication::{AuthConfig, AuthScheme};

/// The byte the test resource holds at `offset`.
pub fn content_byte(offset: u64) -> u8 {
    let mut x = offset.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 29;
    (x.wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 56) as u8
}

/// Fills `buffer` with the resource bytes starting at `offset`.
pub fn fill_content(offset: u64, buffer: &mut [u8]) {
    for (i, byte) in buffer.iter_mut().enumerate() {
        *byte = content_byte(offset + i as u64);
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub size: u64,
    /// Bytes per second per connection; `None` for unthrottled.
    pub per_connection_bps: Option<u64>,
    pub accept_ranges: bool,
    pub etag: String,
    pub last_modified: Option<String>,
    pub date: Option<String>,
    pub content_type: String,
    pub content_disposition: Option<String>,
    /// Change only the name after the first request, including resume probes.
    pub subsequent_disposition: Option<String>,
    /// Reject requests missing a synthetic authentication/session header.
    pub required_headers: od_core::secrets::RequestHeaders,
    pub authentication: Option<AuthConfig>,
    /// Omit Content-Length and close the connection after the body.
    pub unknown_length: bool,
    /// Requests (numbered from 0 in arrival order) that misbehave.
    pub faulty: std::ops::Range<usize>,
    /// How a faulty request misbehaves.
    pub fault: Fault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Close the connection after this many body bytes.
    DropAfter(u64),
    /// Answer `503 Service Unavailable`.
    Unavailable,
    RateLimited,
    Forbidden,
    WrongRange,
    ChangedTotal,
    ChangedValidator,
    /// Return different bytes after the probe, keeping the resource size.
    ChangedBody,
    /// Declare a shorter range than the body actually contains.
    ShortDeclaredRange,
    /// Ignore the client's identity content-coding requirement.
    EncodedBody,
    /// Append bytes beyond the declared representation length.
    ExtraBody(u64),
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            size: 8 * 1024 * 1024,
            per_connection_bps: None,
            accept_ranges: true,
            etag: "\"v1\"".to_owned(),
            last_modified: None,
            date: Some("Wed, 21 Oct 2015 07:30:00 GMT".to_owned()),
            content_type: "application/octet-stream".into(),
            content_disposition: None,
            subsequent_disposition: None,
            required_headers: Default::default(),
            authentication: None,
            unknown_length: false,
            faulty: 0..0,
            fault: Fault::Unavailable,
        }
    }
}

#[derive(Debug, Default)]
pub struct ServerStats {
    pub requests: AtomicUsize,
    pub body_bytes: AtomicU64,
    pub open_connections: AtomicUsize,
    pub max_open_connections: AtomicUsize,
    pub if_range_requests: AtomicUsize,
    pub active_requests: AtomicUsize,
    pub max_active_requests: AtomicUsize,
    pub rejected_credentials: AtomicUsize,
    pub authenticated_requests: AtomicUsize,
    pub auth_challenges: AtomicUsize,
    pub received_proxy_authorization: AtomicUsize,
    nonce_expired: std::sync::atomic::AtomicBool,
    nonce_counts: std::sync::Mutex<std::collections::BTreeSet<(String, u32)>>,
}

pub struct TestServer {
    pub url: url::Url,
    pub stats: Arc<ServerStats>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestServer {
    /// Starts serving on an ephemeral loopback port.
    pub async fn start(config: ServerConfig) -> std::io::Result<Self> {
        if config.per_connection_bps == Some(0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rate must be positive",
            ));
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let stats = Arc::new(ServerStats::default());
        let config = Arc::new(config);
        let task = {
            let stats = stats.clone();
            tokio::spawn(async move {
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    let stream = tokio::select! {
                        accepted = listener.accept() => match accepted {
                            Ok((stream, _)) => stream,
                            Err(_) => break,
                        },
                        _ = connections.join_next(), if !connections.is_empty() => continue,
                    };
                    let stats = stats.clone();
                    let config = config.clone();
                    connections.spawn(async move {
                        let open = stats.open_connections.fetch_add(1, Ordering::SeqCst) + 1;
                        let _guard = ConnectionGuard(stats.clone());
                        stats.max_open_connections.fetch_max(open, Ordering::SeqCst);
                        let _ = serve_connection(stream, &config, &stats).await;
                    });
                }
            })
        };
        let url = url::Url::parse(&format!("http://{addr}/file.bin")).expect("valid URL");
        Ok(Self { url, stats, task })
    }
}

struct ConnectionGuard(Arc<ServerStats>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.open_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Request {
    target: String,
    range: Option<(u64, Option<u64>)>,
    if_range: Option<String>,
    close: bool,
    headers: std::collections::BTreeMap<String, String>,
}

struct RequestGuard<'a>(&'a ServerStats);
impl Drop for RequestGuard<'_> {
    fn drop(&mut self) {
        self.0.active_requests.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await? == 0 {
            return Ok(None);
        }
        head.push(byte[0]);
        if head.len() > 16 * 1024 {
            return Ok(None);
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut request = Request {
        target: text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_owned(),
        range: None,
        if_range: None,
        close: false,
        headers: Default::default(),
    };
    for line in text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        request
            .headers
            .insert(name.trim().to_ascii_lowercase(), value.to_owned());
        match name.trim().to_ascii_lowercase().as_str() {
            "range" => {
                request.range = value.strip_prefix("bytes=").and_then(|spec| {
                    let (first, last) = spec.split_once('-')?;
                    let first = first.parse().ok()?;
                    let last = if last.is_empty() {
                        None
                    } else {
                        Some(last.parse().ok()?)
                    };
                    Some((first, last))
                });
            }
            "if-range" => request.if_range = Some(value.to_owned()),
            "connection" => request.close = value.eq_ignore_ascii_case("close"),
            _ => {}
        }
    }
    Ok(Some(request))
}

async fn serve_connection(
    mut stream: TcpStream,
    config: &ServerConfig,
    stats: &ServerStats,
) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    while let Some(request) = read_request(&mut stream).await? {
        let active = stats.active_requests.fetch_add(1, Ordering::SeqCst) + 1;
        stats
            .max_active_requests
            .fetch_max(active, Ordering::SeqCst);
        let _request_guard = RequestGuard(stats);
        let number = stats.requests.fetch_add(1, Ordering::SeqCst);
        if request
            .headers
            .get("proxy-authorization")
            .is_some_and(|value| !value.is_empty())
        {
            stats
                .received_proxy_authorization
                .fetch_add(1, Ordering::SeqCst);
        }
        if let Some(auth) = &config.authentication
            && let Err(challenge) = auth.authorize(&request, stats)
        {
            stats.auth_challenges.fetch_add(1, Ordering::SeqCst);
            stream.write_all(format!("HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {challenge}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await?;
            return Ok(());
        }
        if config.required_headers.0.iter().any(|(name, value)| {
            request
                .headers
                .get(&name.to_ascii_lowercase())
                .is_none_or(|actual| actual != value.expose())
        }) {
            stats.rejected_credentials.fetch_add(1, Ordering::SeqCst);
            stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            return Ok(());
        }
        if request.if_range.is_some() {
            stats.if_range_requests.fetch_add(1, Ordering::SeqCst);
        }
        if request.target.starts_with("/redirect") {
            stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /file.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            return Ok(());
        }
        let fault = config.faulty.contains(&number).then_some(config.fault);
        if matches!(
            fault,
            Some(Fault::Unavailable | Fault::RateLimited | Fault::Forbidden)
        ) {
            let status = match fault {
                Some(Fault::RateLimited) => "429 Too Many Requests",
                Some(Fault::Forbidden) => "403 Forbidden",
                _ => "503 Service Unavailable",
            };
            stream
                .write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await?;
            return Ok(());
        }

        let ranged = config.accept_ranges
            && request.range.is_some()
            && request.if_range.as_deref().is_none_or(|validator| {
                validator == config.etag || Some(validator) == config.last_modified.as_deref()
            });
        let (first, last) = match request.range.filter(|_| ranged) {
            Some((first, last)) => {
                let last = last.unwrap_or(u64::MAX).min(config.size.saturating_sub(1));
                if first >= config.size || first > last {
                    let head = format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\n\r\n",
                        config.size
                    );
                    stream.write_all(head.as_bytes()).await?;
                    continue;
                }
                (first, last)
            }
            None => (0, config.size.saturating_sub(1)),
        };
        let length = if config.size == 0 {
            0
        } else {
            last - first + 1
        };
        let mut head = if ranged {
            let advertised_first = if fault == Some(Fault::WrongRange) {
                first + 1
            } else {
                first
            };
            let advertised_total = if fault == Some(Fault::ChangedTotal) {
                config.size + 17
            } else {
                config.size
            };
            let advertised_last = if fault == Some(Fault::ShortDeclaredRange) {
                first + (last - first) / 2
            } else {
                last
            };
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {advertised_first}-{advertised_last}/{advertised_total}\r\n"
            )
        } else {
            "HTTP/1.1 200 OK\r\n".to_owned()
        };
        if config.unknown_length {
            head.push_str("Connection: close\r\n");
        } else {
            head.push_str(&format!("Content-Length: {length}\r\n"));
        }
        let etag = if fault == Some(Fault::ChangedValidator) {
            "\"changed\""
        } else {
            &config.etag
        };
        if !etag.is_empty() {
            head.push_str(&format!("ETag: {etag}\r\n"));
        }
        if let Some(modified) = &config.last_modified {
            head.push_str(&format!("Last-Modified: {modified}\r\n"));
        }
        if let Some(date) = &config.date {
            head.push_str(&format!("Date: {date}\r\n"));
        }
        if fault == Some(Fault::EncodedBody) {
            head.push_str("Content-Encoding: gzip\r\n");
        }
        head.push_str(&format!("Content-Type: {}\r\n", config.content_type));
        let disposition = if number > 0 {
            config
                .subsequent_disposition
                .as_ref()
                .or(config.content_disposition.as_ref())
        } else {
            config.content_disposition.as_ref()
        };
        if let Some(disposition) = disposition {
            head.push_str(&format!("Content-Disposition: {disposition}\r\n"));
        }
        if config.accept_ranges {
            head.push_str("Accept-Ranges: bytes\r\n");
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await?;

        let drop_after = match fault {
            Some(Fault::DropAfter(limit)) => Some(limit),
            _ => None,
        };
        let started = Instant::now();
        let mut sent = 0_u64;
        let mut buffer = vec![0_u8; 16 * 1024];
        let body_length = match fault {
            Some(Fault::ExtraBody(extra)) => length.saturating_add(extra),
            _ => length,
        };
        while sent < body_length {
            if drop_after.is_some_and(|limit| sent >= limit) {
                return Ok(());
            }
            let n = (body_length - sent).min(buffer.len() as u64) as usize;
            fill_content(first + sent, &mut buffer[..n]);
            if fault == Some(Fault::ChangedBody) {
                for byte in &mut buffer[..n] {
                    *byte ^= 0xff;
                }
            }
            stream.write_all(&buffer[..n]).await?;
            sent += n as u64;
            stats.body_bytes.fetch_add(n as u64, Ordering::Relaxed);
            if let Some(bps) = config.per_connection_bps {
                let due = Duration::from_secs_f64(sent as f64 / bps as f64);
                if let Some(wait) = due.checked_sub(started.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
            }
        }
        if request.close || config.unknown_length {
            return Ok(());
        }
    }
    Ok(())
}
