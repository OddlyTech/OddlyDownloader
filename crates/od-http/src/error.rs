//! Transport errors intentionally contain no request URLs or header values.

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum TransferError {
    #[error("destination already exists")]
    DestinationExists,
    #[error("the download origin could not be marked on the file")]
    OriginMark,
    #[error("server authentication failed")]
    Authentication,
    #[error("FTP request returned status {0}")]
    FtpStatus(u16),
    #[error("invalid FTP response or unsupported FTP operation")]
    FtpProtocol,
    #[error("TLS negotiation or certificate validation failed")]
    Tls,
    #[error("the selected proxy is not supported for this protocol")]
    UnsupportedProxy,
    #[error("proxy authentication failed")]
    ProxyAuthentication,
    #[error("invalid or unsupported proxy handshake")]
    ProxyProtocol,
    #[error("proxy CONNECT returned status {0}")]
    ProxyStatus(u16),
    #[error("HTTP request returned status {0}")]
    Status(u16),
    #[error("HTTP connection failed")]
    Connection,
    #[error("HTTP connection was refused")]
    ConnectionRefused,
    #[error("HTTP connection was reset")]
    ConnectionReset,
    #[error("HTTP request timed out")]
    Timeout,
    #[error("HTTP response body was interrupted")]
    Interrupted,
    #[error("HTTP request could not be completed")]
    Request,
    #[error("resource changed during a ranged download")]
    ResourceChanged,
    #[error("refreshed source cannot be verified against the existing partial download")]
    SourceMismatch,
    #[error("server returned an inconsistent byte range")]
    InvalidRange,
    #[error("HTTP response body exceeds the expected length")]
    InvalidLength,
    #[error("download cancelled")]
    Cancelled,
}

impl TransferError {
    pub(crate) fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Connection
                | Self::ConnectionRefused
                | Self::ConnectionReset
                | Self::Timeout
                | Self::Interrupted
        ) || matches!(
            self,
            Self::Status(429 | 500..=599) | Self::FtpStatus(421 | 425 | 426 | 450..=452)
        )
    }
}

impl From<reqwest::Error> for TransferError {
    fn from(error: reqwest::Error) -> Self {
        // Never retain the original error as a source: error chains may carry
        // a signed URL even when the outer error's Display looks harmless.
        let mut cause = std::error::Error::source(&error);
        while let Some(source) = cause {
            if let Some(io) = source.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    std::io::ErrorKind::ConnectionRefused => return Self::ConnectionRefused,
                    std::io::ErrorKind::ConnectionReset => return Self::ConnectionReset,
                    _ => {}
                }
            }
            cause = source.source();
        }
        if error.is_timeout() {
            Self::Timeout
        } else if error.is_connect() {
            Self::Connection
        } else if error.is_body() || error.is_decode() {
            Self::Interrupted
        } else {
            Self::Request
        }
    }
}
