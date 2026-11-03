//! HTTP/FTP adapter; the core controller never depends on a concrete engine.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use od_core::engine::{
    DestinationResolver, PreviewFuture, TransferDriver, TransferFailure, TransferFuture,
    TransferOutcome, TransferProgress,
};
use od_core::model::TaskRecord;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct HttpDriver {
    budget: Arc<od_http::budget::ConnectionBudget>,
}

#[cfg(test)]
mod response_tests;

impl TransferDriver for HttpDriver {
    fn probe(
        &self,
        request: od_core::preview::ProbeRequest,
        access: od_core::secrets::TransferAccess,
        cancel: CancellationToken,
    ) -> PreviewFuture {
        let budget = self.budget.clone();
        Box::pin(async move {
            let url = request.validate().map_err(|_| TransferFailure::Network)?;
            let mut credentials = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransferFailure::Interrupted),
                result = access.load() => result.map_err(|_| TransferFailure::Credentials)?,
            };
            credentials.headers = request.headers;
            let task_options = request.options.unwrap_or_default();
            let options = od_http::DownloadOptions {
                max_retries: task_options.max_retries.min(1),
                checksum: task_options.checksum.clone(),
                ..Default::default()
            };
            let downloader =
                FileDownloader::configured(&url, &task_options, credentials, budget, None)?;
            downloader
                .preview(&url, &options, cancel)
                .await
                .map_err(|error| classify_failure(&error))
        })
    }

    fn restore_host_profiles(&self, profiles: Vec<od_core::hosts::HostProfile>) {
        self.budget.restore_profiles(profiles);
    }

    fn take_host_profiles(&self) -> Vec<od_core::hosts::HostProfile> {
        self.budget.take_updated_profiles()
    }

    fn transfer(
        &self,
        task: TaskRecord,
        sink: watch::Sender<TransferProgress>,
        cancel: CancellationToken,
        resolver: DestinationResolver,
        access: od_core::secrets::TransferAccess,
    ) -> TransferFuture {
        let budget = self.budget.clone();
        Box::pin(async move {
            let credentials = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(TransferOutcome::Cancelled),
                result = access.load() => result.map_err(|_| TransferFailure::Credentials)?,
            };
            let url = od_core::model::validate_source(&task.source)
                .map_err(|_| TransferFailure::Network)?;
            let destination = task.destination();
            let options = od_http::DownloadOptions {
                connections: task.options.connections.unwrap_or(4),
                adaptive: task.options.connections.is_none(),
                max_retries: task.options.max_retries,
                allocation: task.options.allocation,
                durable_completion: true,
                source_refreshed: task.source_refreshed,
                resume_only: task.resume_only,
                replacement: task.replacement,
                checksum: task.options.checksum.clone(),
                mark_origin: true,
                ..od_http::DownloadOptions::default()
            };
            let progress = Arc::new(od_http::Progress::default());
            let downloader = FileDownloader::for_task(&task, &url, credentials, budget, resolver)?;
            let transfer =
                downloader.download(&url, &destination, &options, progress.clone(), cancel);
            tokio::pin!(transfer);
            let mut ticker = tokio::time::interval(Duration::from_millis(100));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let update = || {
                let total = progress.total.load(Ordering::Relaxed);
                sink.send_replace(TransferProgress {
                    done: progress.completed.load(Ordering::Relaxed),
                    total: (total > 0).then_some(total),
                });
            };
            loop {
                tokio::select! {
                    result = &mut transfer => {
                        update();
                        return match result {
                            Ok(od_http::Outcome::Completed { bytes, .. }) => {
                                sink.send_replace(TransferProgress { done: bytes, total: Some(bytes) });
                                Ok(TransferOutcome::Completed { bytes })
                            }
                            Ok(od_http::Outcome::Cancelled { .. }) => Ok(TransferOutcome::Cancelled),
                            Err(error) => Err(classify_failure(&error)),
                        };
                    }
                    _ = ticker.tick() => update(),
                }
            }
        })
    }
}

enum FileDownloader {
    Http(od_http::Downloader),
    Ftp(od_http::ftp::Downloader),
}

impl FileDownloader {
    fn for_task(
        task: &TaskRecord,
        url: &url::Url,
        credentials: od_core::secrets::TransferCredentials,
        budget: Arc<od_http::budget::ConnectionBudget>,
        resolver: DestinationResolver,
    ) -> Result<Self, TransferFailure> {
        let resolve = !task.name_resolved && !task.source_refreshed;
        Self::configured(
            url,
            &task.options,
            credentials,
            budget,
            resolve.then_some(resolver),
        )
    }

    fn configured(
        url: &url::Url,
        options: &od_core::model::TaskOptions,
        credentials: od_core::secrets::TransferCredentials,
        budget: Arc<od_http::budget::ConnectionBudget>,
        resolver: Option<DestinationResolver>,
    ) -> Result<Self, TransferFailure> {
        if matches!(url.scheme(), "ftp" | "ftps") {
            if !credentials.headers.is_empty() {
                return Err(TransferFailure::Credentials);
            }
            let mut downloader = od_http::ftp::Downloader::configured(
                budget,
                &options.effective_proxy(),
                credentials.proxy.as_ref(),
            )
            .map_err(|error| classify_failure(&error.into()))?;
            if let Some(login) = credentials.login {
                downloader = downloader.with_site_login(login);
            }
            if let Some(resolver) = resolver {
                downloader = downloader.with_destination_resolver(resolver);
            }
            Ok(Self::Ftp(downloader))
        } else {
            let mut downloader = od_http::Downloader::configured(
                od_http::client_builder(),
                budget,
                &options.effective_proxy(),
                credentials.proxy.as_ref(),
            )
            .map_err(|error| classify_failure(&error.into()))?
            .with_request_headers(url, credentials.headers)
            .map_err(|_| TransferFailure::Credentials)?;
            if let Some(login) = credentials.login {
                downloader = downloader
                    .with_site_login(login)
                    .map_err(|_| TransferFailure::Credentials)?;
            }
            if let Some(resolver) = resolver {
                downloader = downloader.with_destination_resolver(resolver);
            }
            Ok(Self::Http(downloader))
        }
    }

    async fn preview(
        &self,
        url: &url::Url,
        options: &od_http::DownloadOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<od_core::preview::SourcePreview> {
        match self {
            Self::Http(client) => client.preview(url, options, cancel).await,
            Self::Ftp(client) => client.preview(url, options, cancel).await,
        }
    }

    async fn download(
        &self,
        url: &url::Url,
        destination: &std::path::Path,
        options: &od_http::DownloadOptions,
        progress: Arc<od_http::Progress>,
        cancel: CancellationToken,
    ) -> anyhow::Result<od_http::Outcome> {
        match self {
            Self::Http(client) => {
                client
                    .download(url, destination, options, progress, cancel)
                    .await
            }
            Self::Ftp(client) => {
                client
                    .download(url, destination, options, progress, cancel)
                    .await
            }
        }
    }
}

fn classify_failure(error: &anyhow::Error) -> TransferFailure {
    match error.downcast_ref::<od_core::checksum::ChecksumError>() {
        Some(od_core::checksum::ChecksumError::Mismatch) => {
            return TransferFailure::ChecksumMismatch;
        }
        Some(od_core::checksum::ChecksumError::Io(_)) => return TransferFailure::Io,
        _ => {}
    }
    match error.downcast_ref::<od_http::TransferError>() {
        Some(od_http::TransferError::UnsupportedProxy) => return TransferFailure::UnsupportedProxy,
        Some(od_http::TransferError::Authentication) => return TransferFailure::Authentication,
        Some(od_http::TransferError::ProxyAuthentication) => {
            return TransferFailure::ProxyAuthentication;
        }
        Some(od_http::TransferError::OriginMark) => return TransferFailure::OriginMark,
        Some(od_http::TransferError::Status(403 | 410)) => return TransferFailure::AddressExpired,
        Some(od_http::TransferError::SourceMismatch | od_http::TransferError::ResourceChanged) => {
            return TransferFailure::SourceMismatch;
        }
        _ => {}
    }
    if matches!(
        error.downcast_ref::<od_http::TransferError>(),
        Some(od_http::TransferError::DestinationExists)
    ) {
        TransferFailure::DestinationExists
    } else if let Some(error) = error.downcast_ref::<std::io::Error>() {
        match error.kind() {
            std::io::ErrorKind::WouldBlock => TransferFailure::DestinationBusy,
            std::io::ErrorKind::AlreadyExists => TransferFailure::DestinationExists,
            std::io::ErrorKind::StorageFull => TransferFailure::InsufficientSpace,
            _ => TransferFailure::Io,
        }
    } else {
        TransferFailure::Network
    }
}
