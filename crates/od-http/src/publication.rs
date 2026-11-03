//! Shared HTTP/FTP verification, origin marking and publication recovery.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{DownloadOptions, TransferError};

pub(crate) struct Publication {
    pub file: Arc<File>,
    pub source: String,
    pub part: PathBuf,
    pub destination: PathBuf,
    pub metadata: PathBuf,
    pub options: DownloadOptions,
    pub remote_sha256: Option<String>,
}

impl Publication {
    pub async fn publish(self, cancel: &CancellationToken) -> anyhow::Result<()> {
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            self.file.sync_all().context("syncing completed data")?;
            let digest = if self.options.durable_completion
                || self.options.checksum.is_some()
                || self.remote_sha256.is_some()
            {
                Some(od_core::checksum::inspect_with_cancel(
                    &self.part,
                    self.options.checksum.as_ref(),
                    &|| cancel.is_cancelled(),
                )?)
            } else {
                None
            };
            if let Some(expected) = &self.remote_sha256
                && !digest
                    .as_ref()
                    .is_some_and(|digest| digest.sha256.eq_ignore_ascii_case(expected))
            {
                return Err(TransferError::ResourceChanged.into());
            }
            if cancel.is_cancelled() {
                return Err(od_core::checksum::ChecksumError::Cancelled.into());
            }
            if self.options.mark_origin {
                let source = Url::parse(&self.source).map_err(|_| TransferError::Request)?;
                od_platform::origin::mark_download(&self.part, &source)
                    .map_err(|_| TransferError::OriginMark)?;
            }
            if let Some(replacement) = self.options.replacement {
                od_core::files::replacement::verify(&self.destination, replacement, &|| {
                    cancel.is_cancelled()
                })
                .map_err(replacement_error)?;
            }
            if let Some(digest) = digest
                && self.options.durable_completion
            {
                od_core::files::prepare_verified_replacement(
                    &self.destination,
                    &self.source,
                    &digest,
                    self.options.replacement.map(|replacement| replacement.id),
                )?;
            }
            if cancel.is_cancelled() {
                return Err(od_core::checksum::ChecksumError::Cancelled.into());
            }
            if let Some(replacement) = self.options.replacement {
                crate::storage::finish_replacement(
                    &self.part,
                    &self.destination,
                    &self.metadata,
                    replacement,
                )
            } else {
                crate::storage::finish(&self.part, &self.destination, &self.metadata)
            }
        })
        .await
        .context("publication task failed")?
    }
}

pub(crate) async fn recover(
    destination: &Path,
    source: &Url,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<u64>> {
    if !destination.try_exists()? {
        if options.replacement.is_some() {
            return Err(TransferError::DestinationExists.into());
        }
        return Ok(None);
    }
    if !options.durable_completion {
        return Err(TransferError::DestinationExists.into());
    }
    let destination = destination.to_owned();
    let source = source.clone();
    let expected = options.checksum.clone();
    let mark_origin = options.mark_origin;
    let cancelled = cancel.clone();
    let replacement = options.replacement;
    let recovered = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let recovered = od_core::files::recover_verified_replacement(
            &destination,
            source.as_str(),
            if replacement.is_some() {
                None
            } else {
                expected.as_ref()
            },
            replacement.map(|replacement| replacement.id),
            &|| cancelled.is_cancelled(),
        )?;
        if let Some(replacement) = replacement {
            if recovered.is_none() {
                od_core::files::replacement::prepare(&destination, replacement, &|| {
                    cancelled.is_cancelled()
                })
                .map_err(replacement_error)?;
                return Ok(None);
            }
            if expected.is_some() {
                od_core::checksum::inspect_with_cancel(&destination, expected.as_ref(), &|| {
                    cancelled.is_cancelled()
                })?;
            }
        }
        if recovered.is_some() && mark_origin {
            if cancelled.is_cancelled() {
                return Err(od_core::checksum::ChecksumError::Cancelled.into());
            }
            od_platform::origin::mark_download(&destination, &source)
                .map_err(|_| TransferError::OriginMark)?;
        }
        Ok(recovered)
    })
    .await??;
    if recovered.is_some() || replacement.is_some() {
        Ok(recovered)
    } else {
        Err(TransferError::DestinationExists.into())
    }
}

fn replacement_error(error: od_core::checksum::ChecksumError) -> anyhow::Error {
    if matches!(&error, od_core::checksum::ChecksumError::Io(error) if error.kind() == std::io::ErrorKind::AlreadyExists)
    {
        TransferError::DestinationExists.into()
    } else {
        error.into()
    }
}
