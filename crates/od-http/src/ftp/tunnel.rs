//! Proxy handshakes preserve the byte stream and never expose credentials.

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use base64::Engine as _;
use od_core::proxy::{ProxyConfig, ProxyCredentials, normalize_endpoint};
use od_core::secrets::SecretText;
use suppaftp::tokio::{TokioSocket, TokioTransport};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use url::Url;
use zeroize::Zeroizing;

use super::transport::io_error;
use crate::TransferError;

#[derive(Clone, Default)]
pub(super) enum Route {
    #[default]
    Direct,
    System,
    Proxy(Arc<Proxy>),
}

pub(super) struct Proxy {
    endpoint: Url,
    login: Option<Login>,
}

struct Login {
    username: String,
    password: SecretText,
}

impl Route {
    pub fn configured(
        config: &ProxyConfig,
        credentials: Option<&ProxyCredentials>,
    ) -> Result<Self, TransferError> {
        match config {
            ProxyConfig::Direct => Ok(Self::Direct),
            ProxyConfig::System => Ok(Self::System),
            ProxyConfig::Manual { url } => {
                let normalized =
                    normalize_endpoint(url).map_err(|_| TransferError::UnsupportedProxy)?;
                let login = credentials
                    .map(|value| {
                        if normalize_endpoint(&value.endpoint).ok().as_ref() != Some(&normalized) {
                            return Err(TransferError::ProxyAuthentication);
                        }
                        Ok(Login {
                            username: value.username.clone(),
                            password: value.password.clone(),
                        })
                    })
                    .transpose()?;
                Proxy::create(&normalized, login).map(|proxy| Self::Proxy(Arc::new(proxy)))
            }
        }
    }

    pub fn resolve(self, source: &Url) -> Result<Self, TransferError> {
        if !matches!(self, Self::System) {
            return Ok(self);
        }
        let Some(endpoint) = super::system::endpoint(source)? else {
            return Ok(Self::Direct);
        };
        let mut url = Url::parse(&endpoint).map_err(|_| TransferError::UnsupportedProxy)?;
        let login = if !url.username().is_empty() || url.password().is_some() {
            let username = percent_encoding::percent_decode_str(url.username())
                .decode_utf8()
                .map_err(|_| TransferError::ProxyAuthentication)?
                .into_owned();
            let password = percent_encoding::percent_decode_str(url.password().unwrap_or(""))
                .decode_utf8()
                .map_err(|_| TransferError::ProxyAuthentication)?
                .into_owned();
            Some(Login {
                username,
                password: SecretText::new(password),
            })
        } else {
            None
        };
        url.set_username("")
            .map_err(|_| TransferError::UnsupportedProxy)?;
        url.set_password(None)
            .map_err(|_| TransferError::UnsupportedProxy)?;
        Proxy::create(url.as_str(), login).map(|proxy| Self::Proxy(Arc::new(proxy)))
    }

    pub fn is_direct(&self) -> bool {
        matches!(self, Self::Direct)
    }

    pub async fn connect(
        &self,
        host: &str,
        port: u16,
        tls: Option<Arc<rustls::ClientConfig>>,
    ) -> Result<TokioSocket, TransferError> {
        match self {
            Self::Direct => TcpStream::connect((host, port))
                .await
                .map(Into::into)
                .map_err(io_error),
            Self::System => Err(TransferError::UnsupportedProxy),
            Self::Proxy(proxy) => proxy.connect(host, port, tls).await,
        }
    }
}

impl Proxy {
    fn create(endpoint: &str, login: Option<Login>) -> Result<Self, TransferError> {
        let endpoint =
            Url::parse(&normalize_endpoint(endpoint).map_err(|_| TransferError::UnsupportedProxy)?)
                .map_err(|_| TransferError::UnsupportedProxy)?;
        if let Some(login) = &login {
            let socks = endpoint.scheme().starts_with("socks5");
            if login.username.is_empty()
                || login.username.len() > 255
                || login.username.chars().any(|c| c.is_control() || c == ':')
                || login.password.expose().chars().any(char::is_control)
                || login.password.expose().len() > od_core::secrets::MAX_SECRET_BYTES
                || (socks && login.password.expose().len() > 255)
            {
                return Err(TransferError::ProxyAuthentication);
            }
        }
        Ok(Self { endpoint, login })
    }

    async fn connect(
        &self,
        host: &str,
        port: u16,
        tls: Option<Arc<rustls::ClientConfig>>,
    ) -> Result<TokioSocket, TransferError> {
        let proxy_host = self
            .endpoint
            .host_str()
            .ok_or(TransferError::UnsupportedProxy)?
            .trim_matches(['[', ']']);
        let proxy_port = self.endpoint.port_or_known_default().unwrap_or(1080);
        let socket = TcpStream::connect((proxy_host, proxy_port))
            .await
            .map_err(io_error)?;
        let mut socket = if self.endpoint.scheme() == "https" {
            let name = rustls::pki_types::ServerName::try_from(proxy_host.to_owned())
                .map_err(|_| TransferError::Tls)?;
            let config = match tls {
                Some(config) => config,
                None => super::transport::platform_tls()?,
            };
            let stream = tokio_rustls::TlsConnector::from(config)
                .connect(name, socket)
                .await
                .map_err(|_| TransferError::Tls)?;
            TokioSocket::tunnel(EncryptedProxy(stream))
        } else {
            socket.into()
        };
        if self.endpoint.scheme().starts_with("socks5") {
            self.socks(&mut socket, host, port).await?;
        } else {
            self.http(&mut socket, host, port).await?;
        }
        Ok(socket)
    }

    async fn http(
        &self,
        stream: &mut TokioSocket,
        host: &str,
        port: u16,
    ) -> Result<(), TransferError> {
        let authority = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let mut request = Zeroizing::new(format!(
            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n"
        ));
        if let Some(login) = &self.login {
            let userinfo =
                Zeroizing::new(format!("{}:{}", login.username, login.password.expose()));
            let encoded = Zeroizing::new(
                base64::engine::general_purpose::STANDARD.encode(userinfo.as_bytes()),
            );
            request.push_str("Proxy-Authorization: Basic ");
            request.push_str(&encoded);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(io_error)?;
        stream.flush().await.map_err(io_error)?;
        // Read precisely through the header terminator. The FTP greeting may
        // already follow it in the same TCP/TLS record and must not be consumed.
        let mut head = Vec::new();
        loop {
            if head.len() >= 32 * 1024 {
                return Err(TransferError::ProxyProtocol);
            }
            head.push(stream.read_u8().await.map_err(io_error)?);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let first = head
            .split(|byte| *byte == b'\n')
            .next()
            .ok_or(TransferError::ProxyProtocol)?;
        if first.len() < 13
            || !matches!(&first[..9], b"HTTP/1.1 " | b"HTTP/1.0 ")
            || first[12] != b' '
            || !first[9..12].iter().all(u8::is_ascii_digit)
        {
            return Err(TransferError::ProxyProtocol);
        }
        let status = u16::from(first[9] - b'0') * 100
            + u16::from(first[10] - b'0') * 10
            + u16::from(first[11] - b'0');
        match status {
            200..=299 => Ok(()),
            407 => Err(TransferError::ProxyAuthentication),
            _ => Err(TransferError::ProxyStatus(status)),
        }
    }

    async fn socks(
        &self,
        stream: &mut TokioSocket,
        host: &str,
        port: u16,
    ) -> Result<(), TransferError> {
        let greeting: &[u8] = if self.login.is_some() {
            &[5, 2, 0, 2]
        } else {
            &[5, 1, 0]
        };
        stream.write_all(greeting).await.map_err(io_error)?;
        stream.flush().await.map_err(io_error)?;
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.map_err(io_error)?;
        if reply[0] != 5 {
            return Err(TransferError::ProxyProtocol);
        }
        match reply[1] {
            0 => {}
            2 => {
                let login = self
                    .login
                    .as_ref()
                    .ok_or(TransferError::ProxyAuthentication)?;
                let mut auth = Zeroizing::new(vec![1, login.username.len() as u8]);
                auth.extend_from_slice(login.username.as_bytes());
                auth.push(login.password.expose().len() as u8);
                auth.extend_from_slice(login.password.expose().as_bytes());
                stream.write_all(&auth).await.map_err(io_error)?;
                stream.flush().await.map_err(io_error)?;
                stream.read_exact(&mut reply).await.map_err(io_error)?;
                if reply != [1, 0] {
                    return Err(TransferError::ProxyAuthentication);
                }
            }
            _ => return Err(TransferError::ProxyAuthentication),
        }
        let mut request = vec![5, 1, 0];
        let ip = if let Ok(ip) = host.parse::<IpAddr>() {
            Some(ip)
        } else if self.endpoint.scheme() == "socks5" {
            Some(
                tokio::net::lookup_host((host, port))
                    .await
                    .map_err(io_error)?
                    .next()
                    .ok_or(TransferError::Connection)?
                    .ip(),
            )
        } else {
            None
        };
        match ip {
            Some(IpAddr::V4(ip)) => {
                request.push(1);
                request.extend_from_slice(&ip.octets());
            }
            Some(IpAddr::V6(ip)) => {
                request.push(4);
                request.extend_from_slice(&ip.octets());
            }
            None => {
                let length = u8::try_from(host.len()).map_err(|_| TransferError::ProxyProtocol)?;
                if length == 0 {
                    return Err(TransferError::ProxyProtocol);
                }
                request.extend_from_slice(&[3, length]);
                request.extend_from_slice(host.as_bytes());
            }
        }
        request.extend_from_slice(&port.to_be_bytes());
        stream.write_all(&request).await.map_err(io_error)?;
        stream.flush().await.map_err(io_error)?;
        let mut prefix = [0u8; 4];
        stream.read_exact(&mut prefix).await.map_err(io_error)?;
        if prefix[0] != 5 || prefix[2] != 0 {
            return Err(TransferError::ProxyProtocol);
        }
        if prefix[1] != 0 {
            return Err(TransferError::ProxyProtocol);
        }
        let length = match prefix[3] {
            1 => 4,
            4 => 16,
            3 => usize::from(stream.read_u8().await.map_err(io_error)?),
            _ => return Err(TransferError::ProxyProtocol),
        };
        if length == 0 {
            return Err(TransferError::ProxyProtocol);
        }
        let mut ignored = vec![0; length + 2];
        stream.read_exact(&mut ignored).await.map_err(io_error)?;
        Ok(())
    }
}

#[derive(Debug)]
struct EncryptedProxy(tokio_rustls::client::TlsStream<TcpStream>);

impl TokioTransport for EncryptedProxy {
    fn get_ref(&self) -> &TcpStream {
        self.0.get_ref().0
    }
}

impl AsyncRead for EncryptedProxy {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for EncryptedProxy {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}
