//! Bounded RETR workers. Cancellation always joins positional writes before return.

use super::*;
use crate::storage::{WRITE_BUFFER, write_all_at};
use anyhow::Context as _;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::task::JoinSet;

pub(super) async fn segmented(
    connector: &Connector,
    url: &Url,
    path: &str,
    session: Session,
    shared: Arc<Shared>,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    if shared.plan.lock().expect("FTP plan lock").is_complete() {
        return confirm_completed_checkpoint(session, path, &shared, cancel).await;
    }
    let stopping = cancel.child_token();
    let mut workers = JoinSet::new();
    let mut first_session = Some(session);
    for _ in 0..options.connections {
        let Some(index) = shared
            .plan
            .lock()
            .expect("FTP plan lock")
            .acquire(options.min_split)
        else {
            break;
        };
        let connector = connector.clone();
        let url = url.clone();
        let path = path.to_owned();
        let shared = shared.clone();
        let options = options.clone();
        let cancel = stopping.clone();
        let initial = first_session.take();
        workers.spawn(async move {
            worker(
                &connector,
                &url,
                &path,
                shared,
                &options,
                &cancel,
                (index, initial),
            )
            .await
        });
    }
    drop(first_session);
    shared
        .progress
        .target_connections
        .store(workers.len(), Ordering::Relaxed);
    let mut first_error = None;
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !workers.is_empty() {
        tokio::select! {
            result = workers.join_next() => {
                let error = match result {
                    Some(Ok(Err(error))) => Some(error),
                    Some(Err(_)) => Some(TransferError::FtpProtocol.into()),
                    _ => None,
                };
                if let Some(error) = error {
                    if first_error.is_none() { first_error = Some(error); }
                    stopping.cancel();
                }
            }
            _ = ticker.tick() => {
                if let Err(error) = shared.checkpoint.save(&shared.plan, true).await {
                    if first_error.is_none() { first_error = Some(error); }
                    stopping.cancel();
                }
            }
            () = cancel.cancelled(), if !stopping.is_cancelled() => stopping.cancel(),
        }
    }
    shared.checkpoint.save(&shared.plan, true).await?;
    if let Some(error) = first_error {
        return Err(error);
    }
    if cancel.is_cancelled() {
        return Err(TransferError::Cancelled.into());
    }
    if !shared.plan.lock().expect("FTP plan lock").is_complete() {
        return Err(TransferError::FtpProtocol.into());
    }
    Ok(())
}

async fn worker(
    connector: &Connector,
    url: &Url,
    path: &str,
    shared: Arc<Shared>,
    options: &DownloadOptions,
    cancel: &CancellationToken,
    initial: (usize, Option<Session>),
) -> anyhow::Result<()> {
    let mut initial = Some(initial);
    let mut failures = 0;
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let (index, session) = match initial.take() {
            Some(initial) => initial,
            None => {
                let Some(index) = shared
                    .plan
                    .lock()
                    .expect("FTP plan lock")
                    .acquire(options.min_split)
                else {
                    return Ok(());
                };
                (index, None)
            }
        };
        let result = async {
            let mut session = match session {
                Some(session) => session,
                None => connector.open(url, cancel).await?,
            };
            session.check_metadata(path, &shared.info, cancel).await?;
            segment(session, path, &shared, index, cancel).await
        }
        .await;
        shared.plan.lock().expect("FTP plan lock").release(index);
        match result {
            Ok(()) => failures = 0,
            Err(_) if cancel.is_cancelled() => return Ok(()),
            Err(error) => {
                if !error
                    .downcast_ref::<TransferError>()
                    .is_some_and(TransferError::retryable)
                    || failures >= options.max_retries
                {
                    return Err(error);
                }
                retry_delay(failures, cancel).await;
                failures += 1;
            }
        }
    }
}

async fn segment(
    mut session: Session,
    path: &str,
    shared: &Shared,
    index: usize,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let start = shared
        .plan
        .lock()
        .expect("FTP plan lock")
        .segment(index)
        .done;
    let mut stream = session.retrieve(path, start, cancel).await?;
    let mut position = start;
    let mut offset = start;
    let mut buffer = vec![0; WRITE_BUFFER];
    let mut used = 0;
    loop {
        let end = shared.plan.lock().expect("FTP plan lock").end_of(index);
        if cancel.is_cancelled() {
            if position < end || Some(end) != shared.info.total {
                flush(shared, Some(index), &mut buffer, &mut used, &mut offset).await?;
            }
            return Err(TransferError::Cancelled.into());
        }
        if position >= end {
            if end == shared.info.total.unwrap_or(0) {
                // Keep the final buffer uncommitted until EOF and 226 succeed.
                confirm_end(&mut stream, cancel).await?;
                transport::operation(stream.finish(), cancel).await?;
            }
            // Intermediate ranges deliberately close their session. It is never
            // reused with the transfer reply still pending on its control socket.
            return flush(shared, Some(index), &mut buffer, &mut used, &mut offset).await;
        }
        let capacity = (WRITE_BUFFER - used).min((end - position).min(usize::MAX as u64) as usize);
        let count = match read(&mut stream, &mut buffer[used..used + capacity], cancel).await {
            Ok(0) => {
                flush(shared, Some(index), &mut buffer, &mut used, &mut offset).await?;
                return Err(TransferError::Interrupted.into());
            }
            Ok(count) => count,
            Err(error) => {
                flush(shared, Some(index), &mut buffer, &mut used, &mut offset).await?;
                return Err(error.into());
            }
        };
        shared
            .progress
            .received
            .fetch_add(count as u64, Ordering::Relaxed);
        let (usable, end) = shared.plan.lock().expect("FTP plan lock").record_received(
            index,
            position,
            count as u64,
        );
        position += usable;
        used += usable as usize;
        if used == WRITE_BUFFER && position < end {
            flush(shared, Some(index), &mut buffer, &mut used, &mut offset).await?;
        }
    }
}

async fn confirm_completed_checkpoint(
    mut session: Session,
    path: &str,
    shared: &Shared,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let last = shared
        .info
        .total
        .and_then(|total| total.checked_sub(1))
        .ok_or(TransferError::FtpProtocol)?;
    let file = shared.checkpoint.file.clone();
    let expected = tokio::task::spawn_blocking(move || -> std::io::Result<u8> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut file = file.try_clone()?;
        file.seek(SeekFrom::Start(last))?;
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte)?;
        Ok(byte[0])
    })
    .await??;
    let mut stream = session.retrieve(path, last, cancel).await?;
    let mut byte = [0u8; 1];
    if read(&mut stream, &mut byte, cancel).await? != 1 {
        return Err(TransferError::Interrupted.into());
    }
    shared.progress.received.fetch_add(1, Ordering::Relaxed);
    confirm_end(&mut stream, cancel).await?;
    transport::operation(stream.finish(), cancel).await?;
    if byte[0] != expected {
        return Err(TransferError::ResourceChanged.into());
    }
    Ok(())
}

pub(super) async fn single(
    mut session: Session,
    path: &str,
    shared: &Shared,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let mut stream = session.retrieve(path, 0, cancel).await?;
    let mut offset = 0;
    let mut position = 0;
    let mut used = 0;
    let mut buffer = vec![0; WRITE_BUFFER];
    loop {
        if cancel.is_cancelled() {
            flush(shared, None, &mut buffer, &mut used, &mut offset).await?;
            return Err(TransferError::Cancelled.into());
        }
        if shared.info.total == Some(position) {
            confirm_end(&mut stream, cancel).await?;
            transport::operation(stream.finish(), cancel).await?;
            break;
        }
        let remaining = shared
            .info
            .total
            .map_or(WRITE_BUFFER as u64, |total| total - position);
        let capacity = (WRITE_BUFFER - used).min(remaining.min(usize::MAX as u64) as usize);
        let count = match read(&mut stream, &mut buffer[used..used + capacity], cancel).await {
            Ok(count) => count,
            Err(error) => {
                flush(shared, None, &mut buffer, &mut used, &mut offset).await?;
                return Err(error.into());
            }
        };
        if count == 0 {
            if shared.info.total.is_some_and(|total| total != position) {
                flush(shared, None, &mut buffer, &mut used, &mut offset).await?;
                return Err(TransferError::Interrupted.into());
            }
            transport::operation(stream.finish(), cancel).await?;
            break;
        }
        position += count as u64;
        used += count;
        shared
            .progress
            .received
            .fetch_add(count as u64, Ordering::Relaxed);
        if used == WRITE_BUFFER && shared.info.total != Some(position) {
            flush(shared, None, &mut buffer, &mut used, &mut offset).await?;
        }
    }
    session.check_metadata(path, &shared.info, cancel).await?;
    flush(shared, None, &mut buffer, &mut used, &mut offset).await?;
    shared.progress.total.store(position, Ordering::Relaxed);
    Ok(())
}

async fn confirm_end(
    stream: &mut (impl AsyncRead + Unpin),
    cancel: &CancellationToken,
) -> Result<(), TransferError> {
    if read(stream, &mut [0u8; 1], cancel).await? != 0 {
        return Err(TransferError::InvalidLength);
    }
    Ok(())
}

async fn read(
    stream: &mut (impl AsyncRead + Unpin),
    buffer: &mut [u8],
    cancel: &CancellationToken,
) -> Result<usize, TransferError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TransferError::Cancelled),
        result = tokio::time::timeout(transport::IO_TIMEOUT, stream.read(buffer)) => {
            result.map_err(|_| TransferError::Timeout)?.map_err(transport::io_error)
        }
    }
}

async fn flush(
    shared: &Shared,
    index: Option<usize>,
    buffer: &mut Vec<u8>,
    used: &mut usize,
    offset: &mut u64,
) -> anyhow::Result<()> {
    if *used == 0 {
        return Ok(());
    }
    let data = std::mem::replace(buffer, vec![0; WRITE_BUFFER]);
    let length = *used;
    let at = *offset;
    let file = shared.checkpoint.file.clone();
    tokio::task::spawn_blocking(move || write_all_at(&file, &data[..length], at))
        .await
        .context("FTP writer task failed")??;
    *offset += length as u64;
    *used = 0;
    if let Some(index) = index {
        shared
            .plan
            .lock()
            .expect("FTP plan lock")
            .record_written(index, *offset);
    }
    shared
        .progress
        .completed
        .fetch_add(length as u64, Ordering::Relaxed);
    if shared.ranged {
        shared.checkpoint.save(&shared.plan, false).await?;
    }
    Ok(())
}
