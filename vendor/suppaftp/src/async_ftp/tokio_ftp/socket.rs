//! Connected transports for FTP, including authenticated proxy tunnels.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// An established transport that retains access to its underlying socket.
///
/// TLS to a proxy is part of this transport, independent of FTP's own TLS.
pub trait TokioTransport: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug {
    fn get_ref(&self) -> &TcpStream;
}

/// A direct socket or an established tunnel. No local relay is created.
pub enum TokioSocket {
    Tcp(TcpStream),
    Tunnel(Box<dyn TokioTransport>),
}

impl fmt::Debug for TokioSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokioSocket(..)")
    }
}

impl From<TcpStream> for TokioSocket {
    fn from(stream: TcpStream) -> Self {
        Self::Tcp(stream)
    }
}

impl TokioSocket {
    pub fn tunnel(transport: impl TokioTransport + 'static) -> Self {
        Self::Tunnel(Box::new(transport))
    }

    pub fn get_ref(&self) -> &TcpStream {
        match self {
            Self::Tcp(stream) => stream,
            Self::Tunnel(stream) => stream.get_ref(),
        }
    }

    /// A tunnel cannot be unwrapped without silently discarding its protection.
    pub fn into_tcp_stream(self) -> crate::FtpResult<TcpStream> {
        match self {
            Self::Tcp(stream) => Ok(stream),
            Self::Tunnel(_) => Err(crate::FtpError::ConnectionError(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "cannot discard an established tunnel",
            ))),
        }
    }
}

impl AsyncRead for TokioSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tunnel(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TokioSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tunnel(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tunnel(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tunnel(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}
