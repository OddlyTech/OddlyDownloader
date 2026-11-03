//! Passive FTP/explicit FTPS downloads with verified REST and durable checkpoints.

use std::fs::File;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use od_core::engine::DestinationResolver;
use od_core::files::{DestinationLease, destination_occupied};
use od_core::secrets::SiteCredentials;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::budget::ConnectionBudget;
use crate::segments::SegmentPlan;
use crate::storage::{
    Checkpoint, FtpResume, META_SUFFIX, PART_SUFFIX, ResumeMeta, create_part_file, read_meta,
    sidecar,
};
use crate::{DownloadOptions, Outcome, Progress, TransferError};

#[cfg(any(test, feature = "test-server"))]
pub mod proxy_test_server;
mod system;
#[cfg(any(test, feature = "test-server"))]
pub mod test_server;
#[cfg(test)]
mod tests;
mod transport;
mod tunnel;
mod workers;
use transport::{Connector, Metadata, Session};

/// The default connector is direct; applications can configure a proxy route.
#[derive(Clone)]
pub struct Downloader {
    connector: Connector,
    destination: Option<DestinationResolver>,
}

impl Downloader {
    pub fn configured(
        budget: Arc<ConnectionBudget>,
        proxy: &od_core::proxy::ProxyConfig,
        credentials: Option<&od_core::proxy::ProxyCredentials>,
    ) -> Result<Self, TransferError> {
        let mut downloader = Self::new(budget);
        downloader.connector.route = tunnel::Route::configured(proxy, credentials)?;
        Ok(downloader)
    }

    pub fn new(budget: Arc<ConnectionBudget>) -> Self {
        Self {
            connector: Connector {
                budget,
                login: None,
                tls: None,
                proxy_tls: None,
                route: tunnel::Route::Direct,
                active: Arc::default(),
            },
            destination: None,
        }
    }

    pub fn with_site_login(mut self, credentials: SiteCredentials) -> Self {
        self.connector.login = Some(Arc::new(credentials));
        self
    }

    /// Applications may supply a private trust store without changing OS settings.
    pub fn with_tls_config(mut self, config: Arc<tokio_rustls::rustls::ClientConfig>) -> Self {
        self.connector.tls = Some(config);
        self
    }

    /// Keep private proxy trust separate from the FTP server's trust store.
    pub fn with_proxy_tls_config(
        mut self,
        config: Arc<tokio_rustls::rustls::ClientConfig>,
    ) -> Self {
        self.connector.proxy_tls = Some(config);
        self
    }

    pub fn with_destination_resolver(mut self, resolver: DestinationResolver) -> Self {
        self.destination = Some(resolver);
        self
    }

    /// Query the control connection only; do not request a data connection or RETR.
    pub async fn preview(
        &self,
        url: &Url,
        options: &DownloadOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<od_core::preview::SourcePreview> {
        let path = remote_path(url)?;
        let route = self.connector.route.clone();
        let source = url.clone();
        let route = tokio::task::spawn_blocking(move || route.resolve(&source)).await??;
        let connector = Connector {
            route,
            ..self.connector.clone()
        };
        let (_session, info) = probe(&connector, url, &path, options, &cancel).await?;
        Ok(od_core::preview::SourcePreview {
            file_name: od_core::naming::suggested_filename(None, url, None),
            total_bytes: info.total,
            supports_resume: info.rest
                && info.total.is_some_and(|total| total > 0)
                && info.checksum(options.checksum.as_ref()).is_some(),
        })
    }

    pub async fn download(
        &self,
        url: &Url,
        destination: &Path,
        options: &DownloadOptions,
        progress: Arc<Progress>,
        cancel: CancellationToken,
    ) -> anyhow::Result<Outcome> {
        let result = self
            .transfer(url, destination, options, progress.clone(), &cancel)
            .await;
        match result {
            Err(error)
                if matches!(
                    error.downcast_ref::<TransferError>(),
                    Some(TransferError::Cancelled)
                ) || matches!(
                    error.downcast_ref::<od_core::checksum::ChecksumError>(),
                    Some(od_core::checksum::ChecksumError::Cancelled)
                ) =>
            {
                Ok(Outcome::Cancelled {
                    completed: progress.completed.load(Ordering::Relaxed),
                })
            }
            other => other,
        }
    }

    async fn transfer(
        &self,
        url: &Url,
        destination: &Path,
        options: &DownloadOptions,
        progress: Arc<Progress>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Outcome> {
        let path = remote_path(url)?;
        if !(1..=32).contains(&options.connections)
            || options.min_split == 0
            || options.max_retries > 20
        {
            return Err(TransferError::FtpProtocol.into());
        }
        if let Some(checksum) = &options.checksum {
            checksum.validate()?;
        }
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled.into());
        }
        let target = destination.to_owned();
        let mut lease =
            tokio::task::spawn_blocking(move || DestinationLease::acquire(&target)).await??;
        if let Some(bytes) = crate::publication::recover(destination, url, options, cancel).await? {
            progress.total.store(bytes, Ordering::Relaxed);
            progress.completed.store(bytes, Ordering::Relaxed);
            return Ok(Outcome::Completed {
                bytes,
                ranged: false,
                resumed_bytes: bytes,
                restarted: false,
            });
        }
        let route = self.connector.route.clone();
        let route_source = url.clone();
        let route = tokio::task::spawn_blocking(move || route.resolve(&route_source)).await??;
        let connector = Connector {
            route,
            active: progress.active_connections.clone(),
            ..self.connector.clone()
        };
        let (session, info) = probe(&connector, url, &path, options, cancel).await?;
        let mut destination = destination.to_owned();
        let mut selected_options = options.clone();
        let mut named = false;
        if let Some(resolver) = &self.destination
            && !destination_occupied(&destination)?
        {
            let name = od_core::naming::suggested_filename(None, url, None);
            let resolved = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransferError::Cancelled.into()),
                result = resolver.resolve_options(name) => result.map_err(|_| std::io::Error::other("cannot reserve FTP filename"))?,
            };
            if resolved.path != destination {
                let target = resolved.path.clone();
                lease = tokio::task::spawn_blocking(move || DestinationLease::acquire(&target))
                    .await??;
                destination = resolved.path;
            }
            selected_options.resume_only = resolved.resume_only;
            selected_options.replacement = resolved.replacement;
            if !selected_options.resume_only
                && selected_options.replacement.is_none()
                && destination_occupied(&destination)?
            {
                return Err(TransferError::DestinationExists.into());
            }
            named = true;
        }
        let _lease = lease;
        let options = &selected_options;
        if named
            && let Some(bytes) =
                crate::publication::recover(&destination, url, options, cancel).await?
        {
            progress.total.store(bytes, Ordering::Relaxed);
            progress.completed.store(bytes, Ordering::Relaxed);
            return Ok(Outcome::Completed {
                bytes,
                ranged: false,
                resumed_bytes: bytes,
                restarted: false,
            });
        }
        let part = sidecar(&destination, PART_SUFFIX);
        let metadata = sidecar(&destination, META_SUFFIX);
        let had_partial = part.try_exists()? || metadata.try_exists()?;
        let previous = {
            let path = metadata.clone();
            tokio::task::spawn_blocking(move || read_meta(&path)).await?
        };
        if options.durable_completion
            && !options.source_refreshed
            && previous
                .as_ref()
                .is_some_and(|meta| meta.url != url.as_str())
        {
            return Err(TransferError::SourceMismatch.into());
        }
        let checksum = info.checksum(options.checksum.as_ref());
        let ranged = info.rest && checksum.is_some() && info.total.is_some_and(|total| total > 0);
        let restored = previous.and_then(|meta| {
            let total = info.total?;
            if !ranged
                || meta.total != total
                || (meta.url != url.as_str() && !options.source_refreshed)
                || meta.ftp.as_ref().map(|ftp| &ftp.checksum) != checksum.as_ref()
                || std::fs::metadata(&part).ok()?.len() != total
            {
                return None;
            }
            SegmentPlan::from_segments(total, meta.segments).ok()
        });
        if (options.resume_only || (options.source_refreshed && had_partial)) && restored.is_none()
        {
            return Err(TransferError::SourceMismatch.into());
        }
        let restarted = had_partial && restored.is_none();
        let resumed_bytes = restored.as_ref().map_or(0, SegmentPlan::completed_bytes);
        let (file, plan) = if let Some(plan) = restored {
            let target = part.clone();
            let pending = info.total.unwrap_or(0).saturating_sub(resumed_bytes);
            let file = tokio::task::spawn_blocking(move || -> anyhow::Result<File> {
                od_platform::disk::check_space(target.parent().unwrap_or(Path::new(".")), pending)?;
                Ok(od_platform::disk::open_partial(&target, false)?)
            })
            .await??;
            (file, plan)
        } else {
            let target = part.clone();
            let allocation = options.allocation;
            let total = info.total;
            let file =
                tokio::task::spawn_blocking(move || create_part_file(&target, total, allocation))
                    .await??;
            let mut plan = SegmentPlan::new_assigned(total.unwrap_or(0));
            plan.release(0);
            (file, plan)
        };
        progress
            .total
            .store(info.total.unwrap_or(0), Ordering::Relaxed);
        progress.completed.store(resumed_bytes, Ordering::Relaxed);
        let checkpoint = Checkpoint::new(
            file,
            ResumeMeta {
                version: 1,
                url: url.to_string(),
                total: info.total.unwrap_or(0),
                etag: None,
                last_modified: None,
                date: None,
                ftp: checksum.map(|checksum| FtpResume { checksum }),
                segments: Vec::new(),
            },
            metadata.clone(),
            progress.checkpoints.clone(),
            progress.active_connections.clone(),
        );
        let shared = Arc::new(Shared {
            plan: Mutex::new(plan),
            checkpoint,
            progress: progress.clone(),
            ranged,
            info: info.clone(),
        });
        if ranged {
            shared.checkpoint.save(&shared.plan, true).await?;
            workers::segmented(
                &connector,
                url,
                &path,
                session,
                shared.clone(),
                options,
                cancel,
            )
            .await?;
        } else {
            let checkpoint_path = metadata.clone();
            tokio::task::spawn_blocking(move || match std::fs::remove_file(checkpoint_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            })
            .await??;
            progress.target_connections.store(1, Ordering::Relaxed);
            workers::single(session, &path, &shared, cancel).await?;
        }
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled.into());
        }
        // Per-session SIZE/MDTM checks detect changes early. Only this whole-file
        // checksum can establish that several RETR streams formed one version.
        if let Some(expected) = &info.sha256 {
            let mut final_session = connector.open(url, cancel).await?;
            final_session.check_metadata(&path, &info, cancel).await?;
            if final_session
                .hash(&path, info.total, cancel)
                .await?
                .as_ref()
                != Some(expected)
            {
                return Err(TransferError::ResourceChanged.into());
            }
        }
        let bytes = progress.completed.load(Ordering::Relaxed);
        crate::publication::Publication {
            file: shared.checkpoint.file.clone(),
            source: url.to_string(),
            part,
            destination,
            metadata,
            options: options.clone(),
            remote_sha256: info.sha256.map(|sum| sum.value),
        }
        .publish(cancel)
        .await?;
        Ok(Outcome::Completed {
            bytes,
            ranged,
            resumed_bytes,
            restarted,
        })
    }
}

struct Shared {
    plan: Mutex<SegmentPlan>,
    checkpoint: Checkpoint,
    progress: Arc<Progress>,
    ranged: bool,
    info: Metadata,
}

async fn probe(
    connector: &Connector,
    url: &Url,
    path: &str,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<(Session, Metadata)> {
    for failure in 0..=options.max_retries {
        let result = async {
            let mut session = connector.open(url, cancel).await?;
            let metadata = session.metadata(path, cancel).await?;
            Ok::<_, TransferError>((session, metadata))
        }
        .await;
        match result {
            Ok(probe) => return Ok(probe),
            Err(error) if error.retryable() && failure < options.max_retries => {
                retry_delay(failure, cancel).await
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(TransferError::FtpProtocol.into())
}

async fn retry_delay(attempt: u32, cancel: &CancellationToken) {
    tokio::select! {
        () = cancel.cancelled() => {},
        () = tokio::time::sleep(Duration::from_millis(100 * (1u64 << attempt.min(6)))) => {},
    }
}

fn remote_path(url: &Url) -> Result<String, TransferError> {
    if !matches!(url.scheme(), "ftp" | "ftps")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(TransferError::FtpProtocol);
    }
    let path = percent_encoding::percent_decode_str(url.path())
        .decode_utf8()
        .map_err(|_| TransferError::FtpProtocol)?;
    if path.is_empty() || path.len() > 16 * 1024 || path.chars().any(char::is_control) {
        return Err(TransferError::FtpProtocol);
    }
    Ok(path.into_owned())
}
