//! Passive FTP sessions. Raw protocol errors must never escape this boundary.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use od_core::checksum::{Checksum, HashAlgorithm};
use od_core::secrets::{SiteCredentials, scope_matches};
use suppaftp::tokio::{
    AsyncRustlsConnector, AsyncRustlsFtpStream, AsyncRustlsStream, TransferStream,
};
use suppaftp::{FtpError, FtpResult, Mode, Status};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::TransferError;
use crate::budget::{ConnectionBudget, ConnectionPermit};

pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct Connector {
    pub budget: Arc<ConnectionBudget>,
    pub login: Option<Arc<SiteCredentials>>,
    pub tls: Option<Arc<tokio_rustls::rustls::ClientConfig>>,
    pub proxy_tls: Option<Arc<tokio_rustls::rustls::ClientConfig>>,
    pub route: super::tunnel::Route,
    pub active: Arc<AtomicUsize>,
}

pub(super) struct Session {
    stream: AsyncRustlsFtpStream,
    _permit: ConnectionPermit,
    passive_fallback: bool,
    active: Arc<AtomicUsize>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Metadata {
    pub total: Option<u64>,
    pub modified: Option<String>,
    pub sha256: Option<Checksum>,
    pub rest: bool,
}

impl Metadata {
    pub fn checksum(&self, expected: Option<&Checksum>) -> Option<Checksum> {
        self.sha256.clone().or_else(|| expected.cloned())
    }
}

impl Connector {
    pub async fn open(
        &self,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Result<Session, TransferError> {
        let permit = self
            .budget
            .acquire_slots(url, 2, cancel)
            .await
            .map_err(|_| {
                if cancel.is_cancelled() {
                    TransferError::Cancelled
                } else {
                    TransferError::FtpProtocol
                }
            })?;
        let host = url
            .host_str()
            .ok_or(TransferError::FtpProtocol)?
            .trim_matches(['[', ']']);
        let socket = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TransferError::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(15), self.route.connect(host, url.port().unwrap_or(21), self.proxy_tls.clone())) => {
                result.map_err(|_| TransferError::Timeout)??
            }
        };
        let peer = socket.get_ref().peer_addr().map_err(io_error)?;
        let mut stream =
            operation(AsyncRustlsFtpStream::connect_with_socket(socket), cancel).await?;
        if url.scheme() == "ftps" {
            let config = match &self.tls {
                Some(config) => config.clone(),
                None => platform_tls()?,
            };
            let connector = AsyncRustlsConnector::from(tokio_rustls::TlsConnector::from(config));
            stream = operation(stream.into_secure(connector, host), cancel).await?;
        }
        stream.set_mode(Mode::ExtendedPassive);
        stream.set_passive_nat_workaround(true);
        let data_host = if self.route.is_direct() {
            peer.ip().to_string()
        } else {
            host.to_owned()
        };
        let data_route = self.route.clone();
        let proxy_tls = self.proxy_tls.clone();
        let control_port = url.port().unwrap_or(21);
        stream = stream.passive_socket_builder(move |address| {
            let host = data_host.clone();
            let route = data_route.clone();
            let tls = proxy_tls.clone();
            Box::pin(async move {
                if address.ip() != peer.ip()
                    || address.port() == 0
                    || address.port() == control_port
                {
                    return Err(FtpError::BadResponse);
                }
                tokio::time::timeout(
                    Duration::from_secs(15),
                    route.connect(&host, address.port(), tls),
                )
                .await
                .map_err(|_| FtpError::ConnectionError(std::io::ErrorKind::TimedOut.into()))?
                .map_err(|error| FtpError::ConnectionError(std::io::Error::other(error)))
            })
        });
        let (username, password) = match &self.login {
            Some(login) if scope_matches(&login.url_prefix, url) => {
                if login.username.is_empty()
                    || login.username.len() > od_core::secrets::MAX_SECRET_BYTES
                    || login.password.expose().len() > od_core::secrets::MAX_SECRET_BYTES
                    || login.username.chars().any(char::is_control)
                    || login.password.expose().chars().any(char::is_control)
                {
                    return Err(TransferError::Authentication);
                }
                (login.username.as_str(), login.password.expose())
            }
            Some(_) => return Err(TransferError::Authentication),
            None => ("anonymous", "oddlydownloader@"),
        };
        operation(stream.login(username, password), cancel).await?;
        operation(
            stream.transfer_type(suppaftp::types::FileType::Binary),
            cancel,
        )
        .await?;
        self.active.fetch_add(1, Ordering::AcqRel);
        Ok(Session {
            stream,
            _permit: permit,
            passive_fallback: false,
            active: self.active.clone(),
        })
    }
}

pub(super) fn platform_tls() -> Result<Arc<tokio_rustls::rustls::ClientConfig>, TransferError> {
    use rustls_platform_verifier::BuilderVerifierExt as _;
    use tokio_rustls::rustls::{ClientConfig, crypto::aws_lc_rs};
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| TransferError::Tls)?
        .with_platform_verifier()
        .map_err(|_| TransferError::Tls)?
        .with_no_client_auth();
    Ok(Arc::new(config))
}

impl Session {
    pub async fn metadata(
        &mut self,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Metadata, TransferError> {
        let total = match operation(self.stream.size(path), cancel).await {
            Ok(size) => Some(size as u64),
            Err(error) if optional_command(&error) => None,
            Err(error) => return Err(error),
        };
        let modified = self.modified(path, cancel).await?;
        let sha256 = self.hash(path, total, cancel).await?;
        let rest = if total.is_some_and(|size| size > 0) {
            match operation(
                self.stream
                    .custom_command("REST 1", &[Status::RequestFilePending]),
                cancel,
            )
            .await
            {
                Ok(_) => {
                    operation(
                        self.stream
                            .custom_command("REST 0", &[Status::RequestFilePending]),
                        cancel,
                    )
                    .await?;
                    true
                }
                Err(error) if optional_command(&error) => false,
                Err(error) => return Err(error),
            }
        } else {
            false
        };
        Ok(Metadata {
            total,
            modified,
            sha256,
            rest,
        })
    }

    async fn modified(
        &mut self,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, TransferError> {
        match operation(self.stream.mdtm(path), cancel).await {
            Ok(date) => Ok(Some(date.to_string())),
            Err(error) if optional_command(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn check_metadata(
        &mut self,
        path: &str,
        expected: &Metadata,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError> {
        if let Some(total) = expected.total {
            let actual = operation(self.stream.size(path), cancel).await? as u64;
            if actual != total {
                return Err(TransferError::ResourceChanged);
            }
        }
        if expected.modified.is_some() && self.modified(path, cancel).await? != expected.modified {
            return Err(TransferError::ResourceChanged);
        }
        Ok(())
    }

    pub async fn hash(
        &mut self,
        path: &str,
        total: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Option<Checksum>, TransferError> {
        match operation(
            self.stream
                .custom_command("OPTS HASH SHA-256", &[Status::CommandOk]),
            cancel,
        )
        .await
        {
            Ok(_) => {}
            Err(error) if optional_command(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        let response = match operation(
            self.stream
                .custom_command(format!("HASH {path}"), &[Status::File]),
            cancel,
        )
        .await
        {
            Ok(response) => response,
            Err(error) if optional_command(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        parse_hash(&response.body, total).map(Some)
    }

    pub async fn retrieve(
        &mut self,
        path: &str,
        offset: u64,
        cancel: &CancellationToken,
    ) -> Result<TransferStream<AsyncRustlsStream>, TransferError> {
        let offset = usize::try_from(offset).map_err(|_| TransferError::FtpProtocol)?;
        operation(self.stream.resume_transfer(offset), cancel).await?;
        match operation(self.stream.retr_as_stream(path), cancel).await {
            Ok(stream) => Ok(stream),
            Err(TransferError::FtpStatus(500 | 501 | 502 | 504)) if !self.passive_fallback => {
                self.passive_fallback = true;
                self.stream.set_mode(Mode::Passive);
                operation(self.stream.resume_transfer(offset), cancel).await?;
                operation(self.stream.retr_as_stream(path), cancel).await
            }
            Err(error) => Err(error),
        }
    }
}

pub(super) async fn operation<T>(
    future: impl Future<Output = FtpResult<T>>,
    cancel: &CancellationToken,
) -> Result<T, TransferError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TransferError::Cancelled),
        result = tokio::time::timeout(IO_TIMEOUT, future) => {
            result.map_err(|_| TransferError::Timeout)?.map_err(protocol_error)
        }
    }
}

fn optional_command(error: &TransferError) -> bool {
    matches!(error, TransferError::FtpStatus(500 | 501 | 502 | 504 | 550))
}

fn protocol_error(error: FtpError) -> TransferError {
    match error {
        FtpError::ConnectionError(error) => io_error(error),
        FtpError::SecureError(_) => TransferError::Tls,
        FtpError::UnexpectedResponse(response) => match response.status as u32 {
            430 | 530 | 532 => TransferError::Authentication,
            code => TransferError::FtpStatus(code as u16),
        },
        _ => TransferError::FtpProtocol,
    }
}

pub(super) fn io_error(error: std::io::Error) -> TransferError {
    if let Some(error) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<TransferError>())
    {
        return *error;
    }
    match error.kind() {
        std::io::ErrorKind::TimedOut => TransferError::Timeout,
        std::io::ErrorKind::ConnectionRefused => TransferError::ConnectionRefused,
        std::io::ErrorKind::ConnectionReset => TransferError::ConnectionReset,
        std::io::ErrorKind::UnexpectedEof => TransferError::Interrupted,
        _ => TransferError::Connection,
    }
}

fn parse_hash(body: &[u8], total: Option<u64>) -> Result<Checksum, TransferError> {
    let text = std::str::from_utf8(body).map_err(|_| TransferError::FtpProtocol)?;
    let mut fields = text.trim_end_matches(['\r', '\n']).splitn(5, ' ');
    if fields.next() != Some("213") {
        return Err(TransferError::FtpProtocol);
    }
    let first = fields.next().ok_or(TransferError::FtpProtocol)?;
    let value = if first.eq_ignore_ascii_case("SHA-256") {
        let range = fields.next().ok_or(TransferError::FtpProtocol)?;
        let total = total.ok_or(TransferError::FtpProtocol)?;
        if range != format!("0-{}", total.saturating_sub(1)) {
            return Err(TransferError::FtpProtocol);
        }
        fields.next().ok_or(TransferError::FtpProtocol)?
    } else {
        // Some servers return only the digest after a successful OPTS HASH.
        if fields.next().is_some() {
            return Err(TransferError::FtpProtocol);
        }
        first
    };
    let checksum = Checksum {
        algorithm: HashAlgorithm::Sha256,
        value: value.to_ascii_lowercase(),
    };
    checksum
        .validate()
        .map_err(|_| TransferError::FtpProtocol)?;
    Ok(checksum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_responses_require_the_selected_algorithm_full_range_and_complete_digest() {
        let digest = "a".repeat(64);
        for body in [
            format!("213 {digest}\r\n"),
            format!("213 SHA-256 0-1023 {digest} file name.bin\r\n"),
        ] {
            assert_eq!(
                parse_hash(body.as_bytes(), Some(1024)).unwrap().value,
                digest
            );
        }
        for body in [
            format!("213 SHA-256 1-1023 {digest} file"),
            format!("213 SHA-1 0-1023 {digest} file"),
            "213 wrong".into(),
            format!("213 {digest}\r\n213 {digest}"),
        ] {
            assert!(parse_hash(body.as_bytes(), Some(1024)).is_err());
        }
    }
}
