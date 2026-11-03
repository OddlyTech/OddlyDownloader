use super::*;
use base64::Engine as _;
use std::net::SocketAddr;
use std::sync::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Http,
    Https,
    Socks,
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

#[derive(Default)]
pub(super) struct Stats {
    pub heads: Mutex<Vec<String>>,
    pub destinations: Mutex<Vec<(u8, String)>>,
    pub rejected: std::sync::atomic::AtomicUsize,
}

pub(super) struct Proxy {
    pub endpoint: String,
    pub certificate: Option<reqwest::Certificate>,
    pub stats: Arc<Stats>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) fn tls_config() -> (TlsAcceptor, reqwest::Certificate) {
    use tokio_rustls::rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    let certificate = reqwest::Certificate::from_der(cert.der().as_ref()).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
    )
    .unwrap();
    (TlsAcceptor::from(Arc::new(config)), certificate)
}

async fn head<S: AsyncRead + Unpin + ?Sized>(stream: &mut S) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await?;
        bytes.push(byte[0]);
        if bytes.len() > 32 * 1024 {
            return Err(std::io::Error::other("fixture request too large"));
        }
    }
    String::from_utf8(bytes).map_err(|_| std::io::Error::other("fixture request is not UTF-8"))
}

pub(super) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

impl Proxy {
    pub async fn start(
        kind: Kind,
        upstream: SocketAddr,
        authenticated: bool,
        redirect: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (acceptor, certificate) = if matches!(kind, Kind::Https) {
            let (a, c) = tls_config();
            (Some(a), Some(c))
        } else {
            (None, None)
        };
        let stats = Arc::new(Stats::default());
        let observed = stats.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let Ok((socket, _)) = result else { break; };
                        let acceptor = acceptor.clone();
                        let stats = observed.clone();
                        connections.spawn(async move {
                            let mut stream: Box<dyn Stream> = if let Some(acceptor) = acceptor {
                                let Ok(tls) = acceptor.accept(socket).await else { return; };
                                Box::new(tls)
                            } else { Box::new(socket) };
                            let result = if matches!(kind, Kind::Socks) {
                                socks(&mut stream, upstream, authenticated, &stats).await
                            } else {
                                http(&mut stream, upstream, authenticated, redirect, &stats).await
                            };
                            let _ = result;
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        let scheme = match kind {
            Kind::Http => "http",
            Kind::Https => "https",
            Kind::Socks => "socks5h",
        };
        Self {
            endpoint: format!("{scheme}://{addr}"),
            certificate,
            stats,
            task,
        }
    }

    pub fn credentials(&self) -> ProxyCredentials {
        ProxyCredentials {
            endpoint: self.endpoint.clone(),
            username: "proxy-user".into(),
            password: SecretText::new("fixture-proxy-password".into()),
        }
    }

    pub fn downloader(&self, authenticated: bool, trust: bool) -> Downloader {
        let mut builder = crate::client_builder();
        if trust && let Some(certificate) = &self.certificate {
            builder = builder.add_root_certificate(certificate.clone());
        }
        Downloader::configured(
            builder,
            Arc::new(ConnectionBudget::default()),
            &ProxyConfig::parse(&self.endpoint).unwrap(),
            authenticated.then(|| self.credentials()).as_ref(),
        )
        .unwrap()
    }
}

async fn http(
    stream: &mut Box<dyn Stream>,
    upstream: SocketAddr,
    authenticated: bool,
    redirect: bool,
    stats: &Stats,
) -> std::io::Result<()> {
    let request = head(stream).await?;
    stats.heads.lock().unwrap().push(request.clone());
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("proxy-user:fixture-proxy-password")
    );
    if authenticated && header(&request, "proxy-authorization") != Some(expected.as_str()) {
        stats.rejected.fetch_add(1, Ordering::SeqCst);
        stream.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"proxy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    }
    let mut parts = request.lines().next().unwrap().split_ascii_whitespace();
    let method = parts.next().unwrap();
    let target = parts.next().unwrap();
    if method == "CONNECT" {
        let mut destination = TcpStream::connect(upstream).await?;
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        tokio::io::copy_bidirectional(stream, &mut destination).await?;
        return Ok(());
    }
    let url = url::Url::parse(target).unwrap();
    if redirect && url.path() == "/redirect" {
        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://second-origin.invalid/file.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    }
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut forwarded = format!("{method} {path} HTTP/1.1\r\n");
    for line in request.lines().skip(1) {
        if let Some((name, _)) = line.split_once(':')
            && !["proxy-authorization", "proxy-connection", "connection"]
                .iter()
                .any(|v| name.eq_ignore_ascii_case(v))
        {
            forwarded.push_str(line);
            forwarded.push_str("\r\n");
        }
    }
    forwarded.push_str("Connection: close\r\n\r\n");
    let mut destination = TcpStream::connect(upstream).await?;
    destination.write_all(forwarded.as_bytes()).await?;
    tokio::io::copy_bidirectional(stream, &mut destination).await?;
    Ok(())
}

async fn socks(
    stream: &mut Box<dyn Stream>,
    upstream: SocketAddr,
    authenticated: bool,
    stats: &Stats,
) -> std::io::Result<()> {
    assert_eq!(stream.read_u8().await?, 5);
    let count = stream.read_u8().await? as usize;
    let mut methods = vec![0; count];
    stream.read_exact(&mut methods).await?;
    let selected = if authenticated { 2 } else { 0 };
    if !methods.contains(&selected) {
        stream.write_all(&[5, 255]).await?;
        return Ok(());
    }
    stream.write_all(&[5, selected]).await?;
    if authenticated {
        assert_eq!(stream.read_u8().await?, 1);
        let count = stream.read_u8().await? as usize;
        let mut username = vec![0; count];
        stream.read_exact(&mut username).await?;
        let count = stream.read_u8().await? as usize;
        let mut password = vec![0; count];
        stream.read_exact(&mut password).await?;
        let matches = username == b"proxy-user" && password == b"fixture-proxy-password";
        stream.write_all(&[1, u8::from(!matches)]).await?;
        if !matches {
            stats.rejected.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
    }
    let mut request = [0u8; 4];
    stream.read_exact(&mut request).await?;
    assert_eq!(&request[..3], &[5, 1, 0]);
    let address = match request[3] {
        1 => {
            let mut ip = [0; 4];
            stream.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        4 => {
            let mut ip = [0; 16];
            stream.read_exact(&mut ip).await?;
            std::net::Ipv6Addr::from(ip).to_string()
        }
        3 => {
            let count = stream.read_u8().await? as usize;
            let mut name = vec![0; count];
            stream.read_exact(&mut name).await?;
            String::from_utf8(name).unwrap()
        }
        _ => panic!("invalid SOCKS address type"),
    };
    let _port = stream.read_u16().await?;
    stats
        .destinations
        .lock()
        .unwrap()
        .push((request[3], address));
    let mut destination = TcpStream::connect(upstream).await?;
    stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await?;
    tokio::io::copy_bidirectional(stream, &mut destination).await?;
    Ok(())
}
