//! Bounded HTTPS update retrieval. Downloaded packages are never executed here.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use od_core::proxy::{ProxyConfig, ProxyCredentials};
use od_core::update::{
    ManifestVerifier, PackageFormat, ReleaseChannel, ReleaseCheck, UpdateContext, UpdateError,
    VerifiedUpdate,
};
use reqwest::{Client, Response, StatusCode, header};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use url::Url;

const MANIFEST_LIMIT: u64 = 96 * 1024;
const REDIRECT_LIMIT: usize = 5;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const PACKAGE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("update source is not configured safely")]
    Configuration,
    #[error("update connection failed")]
    Network,
    #[error("update redirect is unsafe or exceeds the limit")]
    Redirect,
    #[error("update server did not return a complete response")]
    Status,
    #[error("update response uses an unsupported encoding")]
    Encoding,
    #[error("update response exceeds its size limit")]
    Size,
    #[error("update temporary file could not be stored")]
    Storage,
    #[error("update operation was cancelled")]
    Cancelled,
    #[error("{0}")]
    Verification(#[from] UpdateError),
}

/// Supplied only by trusted application composition, not an engine or UI message.
pub struct UpdateSource {
    pub manifest_url: Url,
    pub verifier: ManifestVerifier,
    pub current_version: String,
    pub channel: ReleaseChannel,
    pub target: String,
}

pub struct UpdateClient {
    source: UpdateSource,
    client: Client,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownloadProgress {
    pub received: u64,
    pub total: u64,
}

/// Owns a unique temporary directory; dropping it removes only this attempt's files.
/// A verified descriptor and a staged file do not authorize installation.
pub struct StagedPackage {
    release: Arc<VerifiedUpdate>,
    package_index: usize,
    path: PathBuf,
    _directory: Arc<tempfile::TempDir>,
}

impl StagedPackage {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> &str {
        self.release.version()
    }

    pub fn format(&self) -> PackageFormat {
        self.release.packages()[self.package_index].format()
    }

    /// Repeat this immediately before a separately authorized installation step.
    pub async fn verify(&self, now: u64, cancel: &CancellationToken) -> Result<(), FetchError> {
        ensure_active(cancel)?;
        let release = self.release.clone();
        let index = self.package_index;
        let path = self.path.clone();
        let cancel = cancel.clone();
        let directory = self._directory.clone();
        // Wait for the blocking reader to close its handle even when cancelled.
        tokio::task::spawn_blocking(move || {
            let _directory = directory;
            ensure_active(&cancel)?;
            let metadata = std::fs::symlink_metadata(&path).map_err(|_| FetchError::Storage)?;
            if !metadata.file_type().is_file() {
                return Err(FetchError::Storage);
            }
            let file = std::fs::File::open(path).map_err(|_| FetchError::Storage)?;
            let result = release.packages()[index].verify_package(
                CancelRead {
                    inner: file,
                    cancel: &cancel,
                },
                now,
            );
            ensure_active(&cancel)?;
            result.map_err(FetchError::from)
        })
        .await
        .map_err(|_| FetchError::Storage)?
    }
}

struct CancelRead<'a, R> {
    inner: R,
    cancel: &'a CancellationToken,
}

impl<R: Read> Read for CancelRead<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            // Interrupted is retried by the verifier, so use a terminal error.
            return Err(io::Error::other("update verification cancelled"));
        }
        self.inner.read(buffer)
    }
}

impl UpdateClient {
    pub fn new(
        source: UpdateSource,
        proxy: &ProxyConfig,
        credentials: Option<&ProxyCredentials>,
    ) -> Result<Self, FetchError> {
        let builder =
            od_http::proxy::configure(od_http::download::client_builder(), proxy, credentials)
                .map_err(|_| FetchError::Configuration)?;
        Self::from_builder(source, builder)
    }

    fn from_builder(
        source: UpdateSource,
        builder: reqwest::ClientBuilder,
    ) -> Result<Self, FetchError> {
        if !safe_url(&source.manifest_url) {
            return Err(FetchError::Configuration);
        }
        let client = builder
            .https_only(true)
            .referer(false)
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .user_agent(concat!("OddlyDownloader/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| FetchError::Configuration)?;
        Ok(Self {
            source,
            client,
            now: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            }),
        })
    }

    pub async fn check(&self, cancel: &CancellationToken) -> Result<ReleaseCheck, FetchError> {
        let response = self
            .request(&self.source.manifest_url, MANIFEST_TIMEOUT, cancel)
            .await?;
        check_response(&response, MANIFEST_LIMIT)?;
        let mut response = response;
        let mut envelope = Vec::new();
        while let Some(bytes) = chunk(&mut response, cancel).await? {
            if (envelope.len() as u64).saturating_add(bytes.len() as u64) > MANIFEST_LIMIT {
                return Err(FetchError::Size);
            }
            envelope.extend_from_slice(&bytes);
        }
        ensure_active(cancel)?;
        self.source
            .verifier
            .check(
                &envelope,
                UpdateContext {
                    current_version: &self.source.current_version,
                    channel: self.source.channel,
                    target: &self.source.target,
                    now: (self.now)(),
                },
            )
            .map_err(FetchError::from)
    }

    pub async fn download(
        &self,
        release: Arc<VerifiedUpdate>,
        format: PackageFormat,
        cache: &Path,
        cancel: &CancellationToken,
        progress: Option<&watch::Sender<DownloadProgress>>,
    ) -> Result<StagedPackage, FetchError> {
        ensure_active(cancel)?;
        if (self.now)() >= release.expires_at() {
            return Err(UpdateError::Time.into());
        }
        let index = release
            .packages()
            .iter()
            .position(|package| {
                package.format() == format && package.target() == self.source.target
            })
            .ok_or(UpdateError::Target)?;
        let package = &release.packages()[index];
        let mut response = self.request(package.url(), PACKAGE_TIMEOUT, cancel).await?;
        check_response(&response, package.bytes())?;
        if response
            .content_length()
            .is_some_and(|length| length != package.bytes())
        {
            return Err(UpdateError::PackageSize.into());
        }
        ensure_active(cancel)?;
        tokio::fs::create_dir_all(cache)
            .await
            .map_err(|_| FetchError::Storage)?;
        let directory = tempfile::Builder::new()
            .prefix(".oddlydownloader-update-")
            .tempdir_in(cache)
            .map_err(|_| FetchError::Storage)?;
        let extension = match format {
            PackageFormat::Nsis => "exe",
            PackageFormat::Zip => "zip",
            PackageFormat::Dmg => "dmg",
            PackageFormat::AppImage => "AppImage",
            PackageFormat::Deb => "deb",
        };
        let path = directory.path().join(format!("package.{extension}"));
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|_| FetchError::Storage)?;
        let mut received = 0_u64;
        if let Some(progress) = progress {
            progress.send_replace(DownloadProgress {
                received,
                total: package.bytes(),
            });
        }
        let transfer = async {
            while let Some(bytes) = chunk(&mut response, cancel).await? {
                received = received.saturating_add(bytes.len() as u64);
                if received > package.bytes() {
                    return Err(FetchError::Size);
                }
                // Never abandon an in-flight disk write before cleaning up its directory.
                file.write_all(&bytes)
                    .await
                    .map_err(|_| FetchError::Storage)?;
                if let Some(progress) = progress {
                    progress.send_replace(DownloadProgress {
                        received,
                        total: package.bytes(),
                    });
                }
            }
            if received != package.bytes() {
                return Err(UpdateError::PackageSize.into());
            }
            ensure_active(cancel)
        }
        .await;
        // Tokio may have accepted the last write while its blocking I/O is still active.
        // Drain it on failure as well, before TempDir can remove the attempt directory.
        let flushed = file.flush().await.map_err(|_| FetchError::Storage);
        let synced = if transfer.is_ok() && flushed.is_ok() {
            file.sync_all().await.map_err(|_| FetchError::Storage)
        } else {
            Ok(())
        };
        drop(file);
        transfer?;
        flushed?;
        synced?;
        let staged = StagedPackage {
            release,
            package_index: index,
            path,
            _directory: Arc::new(directory),
        };
        staged.verify((self.now)(), cancel).await?;
        if (self.now)() >= staged.release.expires_at() {
            return Err(UpdateError::Time.into());
        }
        ensure_active(cancel)?;
        Ok(staged)
    }

    async fn request(
        &self,
        url: &Url,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Response, FetchError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut url = url.clone();
        for redirect in 0..=REDIRECT_LIMIT {
            ensure_active(cancel)?;
            if !safe_url(&url) {
                return Err(FetchError::Redirect);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(FetchError::Network);
            }
            let send = self
                .client
                .get(url.clone())
                .header(header::ACCEPT_ENCODING, "identity")
                .header(header::ACCEPT, "application/octet-stream, application/json")
                .timeout(remaining)
                .send();
            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(FetchError::Cancelled),
                result = send => result.map_err(|_| FetchError::Network)?,
            };
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if redirect == REDIRECT_LIMIT {
                    return Err(FetchError::Redirect);
                }
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or(FetchError::Redirect)?;
                url = url.join(location).map_err(|_| FetchError::Redirect)?;
                continue;
            }
            return Ok(response);
        }
        Err(FetchError::Redirect)
    }
}

fn safe_url(url: &Url) -> bool {
    url.as_str().len() <= 4096
        && url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.port() != Some(0)
}

fn ensure_active(cancel: &CancellationToken) -> Result<(), FetchError> {
    if cancel.is_cancelled() {
        Err(FetchError::Cancelled)
    } else {
        Ok(())
    }
}

fn check_response(response: &Response, limit: u64) -> Result<(), FetchError> {
    if response.status() != StatusCode::OK {
        return Err(FetchError::Status);
    }
    if response
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(FetchError::Encoding);
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(FetchError::Size);
    }
    Ok(())
}

async fn chunk(
    response: &mut Response,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, FetchError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(FetchError::Cancelled),
        result = response.chunk() => result
            .map(|bytes| bytes.map(|bytes| bytes.to_vec()))
            .map_err(|_| FetchError::Network),
    }
}

#[cfg(test)]
mod tests;
