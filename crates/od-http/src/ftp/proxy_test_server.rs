//! Loopback-only tunnel proxy for FTP integration tests.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

#[derive(Default)]
pub struct Config {
    pub socks: bool,
    pub tls: Option<tokio_rustls::TlsAcceptor>,
    pub credentials: Option<(String, String)>,
    pub control_port: u16,
    pub reject_data: bool,
    pub response_override: Option<Vec<u8>>,
    pub stall: bool,
}

#[derive(Default)]
pub struct Stats {
    pub targets: Mutex<Vec<(u8, String, u16)>>,
    pub authenticated: AtomicUsize,
    pub rejected: AtomicUsize,
    pub active: AtomicUsize,
    pub accepted: AtomicUsize,
}

pub struct TestProxy {
    pub endpoint: String,
    pub stats: Arc<Stats>,
    task: JoinHandle<()>,
}

impl Drop for TestProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}
type Socket = Box<dyn Stream>;

struct Active(Arc<Stats>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TestProxy {
    pub async fn start(config: Config) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let scheme = if config.socks {
            "socks5h"
        } else if config.tls.is_some() {
            "https"
        } else {
            "http"
        };
        let endpoint = format!("{scheme}://{}", listener.local_addr()?);
        let config = Arc::new(config);
        let stats = Arc::new(Stats::default());
        let observed = stats.clone();
        let task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break; };
                        let config = config.clone();
                        let stats = observed.clone();
                        sessions.spawn(async move {
                            stats.active.fetch_add(1, Ordering::SeqCst);
                            stats.accepted.fetch_add(1, Ordering::SeqCst);
                            let _active = Active(stats.clone());
                            let socket: Socket = if let Some(tls) = &config.tls {
                                let Ok(socket) = tls.accept(socket).await else { return; };
                                Box::new(socket)
                            } else { Box::new(socket) };
                            let _ = serve(socket, &config, &stats).await;
                        });
                    }
                    _ = sessions.join_next(), if !sessions.is_empty() => {},
                }
            }
        });
        Ok(Self {
            endpoint,
            stats,
            task,
        })
    }
}

async fn serve(mut socket: Socket, config: &Config, stats: &Stats) -> io::Result<()> {
    if config.stall {
        let mut buffer = [0; 256];
        while socket.read(&mut buffer).await? != 0 {}
        return Ok(());
    }
    let (kind, host, port) = if config.socks {
        socks(&mut socket, config, stats).await?
    } else {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            if request.len() > 32 * 1024 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            request.push(socket.read_u8().await?);
        }
        if let Some(response) = &config.response_override {
            socket.write_all(response).await?;
            return Ok(());
        }
        let head = String::from_utf8(request).map_err(|_| io::ErrorKind::InvalidData)?;
        let mut first = head
            .lines()
            .next()
            .ok_or(io::ErrorKind::InvalidData)?
            .split_ascii_whitespace();
        if first.next() != Some("CONNECT") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let authority = first.next().ok_or(io::ErrorKind::InvalidData)?;
        let target = url::Url::parse(&format!("http://{authority}"))
            .map_err(|_| io::ErrorKind::InvalidData)?;
        if let Some((username, password)) = &config.credentials {
            let expected = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
            );
            let supplied = head
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("proxy-authorization"))
                .map(|(_, value)| value.trim());
            if supplied != Some(&expected) {
                stats.rejected.fetch_add(1, Ordering::SeqCst);
                socket
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await?;
                return Ok(());
            }
            stats.authenticated.fetch_add(1, Ordering::SeqCst);
        }
        (
            3,
            target
                .host_str()
                .ok_or(io::ErrorKind::InvalidData)?
                .trim_matches(['[', ']'])
                .to_owned(),
            target
                .port_or_known_default()
                .ok_or(io::ErrorKind::InvalidData)?,
        )
    };
    stats
        .targets
        .lock()
        .unwrap()
        .push((kind, host.clone(), port));
    // Even deliberately unresolvable test domains only target our loopback fixture.
    if !["origin.invalid", "localhost", "127.0.0.1", "::1"].contains(&host.as_str()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if config.reject_data && port != config.control_port {
        stats.rejected.fetch_add(1, Ordering::SeqCst);
        if config.socks {
            socket.write_all(&[5, 2, 0, 1, 127, 0, 0, 1, 0, 0]).await?;
        } else {
            socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await?;
        }
        return Ok(());
    }
    let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
    if config.socks {
        socket.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await?;
    } else {
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
    }
    tokio::io::copy_bidirectional(&mut socket, &mut upstream).await?;
    Ok(())
}

async fn socks(
    socket: &mut Socket,
    config: &Config,
    stats: &Stats,
) -> io::Result<(u8, String, u16)> {
    if socket.read_u8().await? != 5 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let length = usize::from(socket.read_u8().await?);
    let mut methods = vec![0; length];
    socket.read_exact(&mut methods).await?;
    let method = if config.credentials.is_some() { 2 } else { 0 };
    if !methods.contains(&method) {
        socket.write_all(&[5, 255]).await?;
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    socket.write_all(&[5, method]).await?;
    if let Some((username, password)) = &config.credentials {
        if socket.read_u8().await? != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let length = usize::from(socket.read_u8().await?);
        let mut user = vec![0; length];
        socket.read_exact(&mut user).await?;
        let length = usize::from(socket.read_u8().await?);
        let mut secret = vec![0; length];
        socket.read_exact(&mut secret).await?;
        if user != username.as_bytes() || secret != password.as_bytes() {
            stats.rejected.fetch_add(1, Ordering::SeqCst);
            socket.write_all(&[1, 1]).await?;
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        stats.authenticated.fetch_add(1, Ordering::SeqCst);
        socket.write_all(&[1, 0]).await?;
    }
    let mut prefix = [0; 4];
    socket.read_exact(&mut prefix).await?;
    if prefix[..3] != [5, 1, 0] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let host = match prefix[3] {
        1 => {
            let mut bytes = [0; 4];
            socket.read_exact(&mut bytes).await?;
            std::net::Ipv4Addr::from(bytes).to_string()
        }
        4 => {
            let mut bytes = [0; 16];
            socket.read_exact(&mut bytes).await?;
            std::net::Ipv6Addr::from(bytes).to_string()
        }
        3 => {
            let length = usize::from(socket.read_u8().await?);
            let mut host = vec![0; length];
            socket.read_exact(&mut host).await?;
            String::from_utf8(host).map_err(|_| io::ErrorKind::InvalidData)?
        }
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    let port = socket.read_u16().await?;
    Ok((prefix[3], host, port))
}
