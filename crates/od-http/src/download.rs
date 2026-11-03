//! HTTP/1.1 transfers with dynamic segments and durable resume checkpoints.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use od_core::engine::DestinationResolver;
use od_core::files::{DestinationLease, destination_occupied};
use od_core::privacy::RedactedUrl;
use reqwest::header::{ACCEPT_ENCODING, IF_RANGE, RANGE};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::adaptive::AdaptiveSettings;
use crate::budget::ConnectionBudget;
use crate::error::TransferError;
use crate::probe::{ProbeInfo, interpret_probe};
use crate::runtime_control::{ConnectionFeedback, RuntimeControl};
use crate::segments::{Segment, SegmentPlan};
use crate::storage::{
    Checkpoint, ResumeMeta, WRITE_BUFFER, create_part_file, read_meta, write_all_at,
};
pub use crate::storage::{CheckpointMetrics, META_SUFFIX, PART_SUFFIX, sidecar};
use crate::transport::{Response, Transport};

const PERSIST_INTERVAL: Duration = Duration::from_secs(2);

const fn default_connections() -> usize {
    4
}
const fn default_min_split() -> u64 {
    1024 * 1024
}
const fn default_retries() -> u32 {
    5
}
const fn maximum_connections() -> usize {
    32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadOptions {
    /// Initial count when adaptive; otherwise the fixed count, at most 32.
    #[serde(default = "default_connections")]
    pub connections: usize,
    #[serde(default)]
    pub adaptive: bool,
    #[serde(default = "maximum_connections")]
    pub max_connections: usize,
    #[serde(default = "default_min_split")]
    pub min_split: u64,
    #[serde(default = "default_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub allocation: od_core::model::Allocation,
    /// Keep publication proof until the task controller acknowledges completion.
    #[serde(default)]
    pub durable_completion: bool,
    /// An explicit source refresh must never discard unverified partial bytes.
    #[serde(default)]
    pub source_refreshed: bool,
    /// Preserve an explicitly adopted checkpoint if any validation fails.
    #[serde(default)]
    pub resume_only: bool,
    #[serde(default)]
    pub replacement: Option<od_core::files::replacement::Replacement>,
    #[serde(default)]
    pub checksum: Option<od_core::checksum::Checksum>,
    #[serde(default)]
    pub mark_origin: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            connections: default_connections(),
            adaptive: false,
            max_connections: maximum_connections(),
            min_split: default_min_split(),
            max_retries: default_retries(),
            allocation: od_core::model::Allocation::default(),
            durable_completion: false,
            source_refreshed: false,
            resume_only: false,
            replacement: None,
            checksum: None,
            mark_origin: false,
        }
    }
}

/// Read-only observations for callers; UI integration will use core events.
#[derive(Debug, Default)]
pub struct Progress {
    pub completed: AtomicU64,
    pub total: AtomicU64,
    pub received: AtomicU64,
    pub active_connections: Arc<AtomicUsize>,
    pub target_connections: AtomicUsize,
    pub checkpoints: Arc<CheckpointMetrics>,
    feedback: Mutex<ConnectionFeedback>,
}

impl Progress {
    pub fn connection_feedback(&self) -> ConnectionFeedback {
        *self.feedback.lock().expect("connection feedback lock")
    }
}

struct ControlProgress {
    control: Arc<RuntimeControl>,
    progress: Arc<Progress>,
}

impl Drop for ControlProgress {
    fn drop(&mut self) {
        self.progress
            .target_connections
            .store(self.control.target(), Ordering::Relaxed);
        *self
            .progress
            .feedback
            .lock()
            .expect("connection feedback lock") = self.control.feedback();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Completed {
        bytes: u64,
        ranged: bool,
        resumed_bytes: u64,
        restarted: bool,
    },
    Cancelled {
        completed: u64,
    },
}

/// Disables transparent decoding so ranges always refer to on-disk bytes.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(0)
}

pub fn client() -> reqwest::Result<reqwest::Client> {
    client_builder().build()
}

struct Start {
    plan: SegmentPlan,
    first: Option<usize>,
    response: Response,
    info: ProbeInfo,
    file: File,
}

/// Downloads to a sibling `.odpart` file and publishes without overwriting.
/// Invalid or unverifiable partial state is restarted, never trusted blindly.
pub async fn download(
    client: &reqwest::Client,
    url: &Url,
    dest: &Path,
    options: &DownloadOptions,
    progress: Arc<Progress>,
    cancel: CancellationToken,
) -> anyhow::Result<Outcome> {
    Downloader::new(client.clone(), Arc::new(ConnectionBudget::default()))
        .download(url, dest, options, progress, cancel)
        .await
}

/// One shared budget covers all tasks using this downloader's engine instance.
#[derive(Clone)]
pub struct Downloader {
    transport: Transport,
    destination: Option<DestinationResolver>,
}

impl Downloader {
    /// Clients must use client_builder so redirects are accounted for per hop.
    pub fn new(client: reqwest::Client, budget: Arc<ConnectionBudget>) -> Self {
        Self {
            transport: Transport {
                client,
                budget,
                control: None,
                headers: None,
                authentication: None,
                connector_proxy_auth: false,
            },
            destination: None,
        }
    }

    pub fn with_destination_resolver(mut self, resolver: DestinationResolver) -> Self {
        self.destination = Some(resolver);
        self
    }

    /// Apply routing before building the client. Supply origin secrets through scoped APIs.
    pub fn configured(
        builder: reqwest::ClientBuilder,
        budget: Arc<ConnectionBudget>,
        proxy: &od_core::proxy::ProxyConfig,
        credentials: Option<&od_core::proxy::ProxyCredentials>,
    ) -> Result<Self, TransferError> {
        let client = crate::proxy::configure(builder, proxy, credentials)?
            .build()
            .map_err(TransferError::from)?;
        let mut downloader = Self::new(client, budget);
        downloader.transport.connector_proxy_auth =
            !matches!(proxy, od_core::proxy::ProxyConfig::Direct);
        Ok(downloader)
    }

    pub fn with_request_headers(
        mut self,
        source: &Url,
        headers: od_core::secrets::RequestHeaders,
    ) -> Result<Self, TransferError> {
        self.transport.headers = Some(Arc::new(crate::transport::ScopedHeaders::new(
            source, headers,
        )?));
        Ok(self)
    }

    pub fn with_site_login(
        mut self,
        credentials: od_core::secrets::SiteCredentials,
    ) -> Result<Self, TransferError> {
        self.transport.authentication =
            Some(Arc::new(crate::auth::Authentication::new(credentials)?));
        Ok(self)
    }

    /// Read response metadata without reserving a destination or consuming the body.
    pub async fn preview(
        &self,
        url: &Url,
        options: &DownloadOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<od_core::preview::SourcePreview> {
        let (response, info) = fresh_probe(&self.transport, url, options, &cancel).await?;
        Ok(od_core::preview::SourcePreview {
            file_name: crate::probe::response_filename(response.headers(), response.url()),
            total_bytes: info.total,
            supports_resume: info.ranged
                && info.total.is_some_and(|total| total > 0)
                && info.validator().is_some(),
        })
    }

    pub async fn download(
        &self,
        url: &Url,
        dest: &Path,
        options: &DownloadOptions,
        progress: Arc<Progress>,
        cancel: CancellationToken,
    ) -> anyhow::Result<Outcome> {
        let result = transfer(
            &self.transport,
            url,
            dest,
            options,
            progress.clone(),
            cancel,
            self.destination.as_ref(),
        )
        .await;
        match result {
            Err(error)
                if matches!(
                    error.downcast_ref::<od_core::checksum::ChecksumError>(),
                    Some(od_core::checksum::ChecksumError::Cancelled)
                ) =>
            {
                Ok(Outcome::Cancelled {
                    completed: progress.completed.load(Ordering::Relaxed),
                })
            }
            result => result,
        }
    }
}

async fn transfer(
    client: &Transport,
    url: &Url,
    dest: &Path,
    options: &DownloadOptions,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    resolver: Option<&DestinationResolver>,
) -> anyhow::Result<Outcome> {
    if let Some(checksum) = &options.checksum {
        checksum.validate()?;
    }
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only HTTP and HTTPS are supported by this prototype");
    }
    if !(1..=32).contains(&options.connections) || options.min_split == 0 {
        bail!("connections must be 1..=32 and min_split must be positive");
    }
    if !(options.connections..=32).contains(&options.max_connections) {
        bail!("max_connections must be between the initial connection count and 32");
    }
    let control = Arc::new(RuntimeControl::new(
        AdaptiveSettings {
            initial_connections: options.connections,
            max_connections: options.max_connections,
            fixed: !options.adaptive,
        },
        client.budget.clone(),
        progress.clone(),
    ));
    let _final_observation = ControlProgress {
        control: control.clone(),
        progress: progress.clone(),
    };
    let transport = Transport {
        control: Some(control.clone()),
        ..client.clone()
    };
    let client = &transport;
    if cancel.is_cancelled() {
        return Ok(Outcome::Cancelled { completed: 0 });
    }
    let mut destination = dest.to_owned();
    let mut selected_options = options.clone();
    let mut named = false;
    let initial_path = destination.clone();
    let mut lease =
        tokio::task::spawn_blocking(move || DestinationLease::acquire(&initial_path)).await??;
    if let Some(bytes) = crate::publication::recover(dest, url, options, &cancel).await? {
        progress.total.store(bytes, Ordering::Relaxed);
        progress.completed.store(bytes, Ordering::Relaxed);
        return Ok(Outcome::Completed {
            bytes,
            ranged: false,
            resumed_bytes: bytes,
            restarted: false,
        });
    }
    tracing::debug!(source = %RedactedUrl(url), "starting HTTP transfer");
    let mut prepared = None;
    if let Some(resolver) = resolver
        && !destination_occupied(dest)?
    {
        let naming = async {
            let (response, info) = fresh_probe(client, url, options, &cancel).await?;
            let name = crate::probe::response_filename(response.headers(), response.url());
            let resolved = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransferError::Cancelled.into()),
                result = resolver.resolve_options(name) => result.map_err(|_| std::io::Error::other("cannot reserve response filename"))?,
            };
            if resolved.path != destination {
                let path = resolved.path.clone();
                let next_lease = tokio::task::spawn_blocking(move || DestinationLease::acquire(&path)).await??;
                lease = next_lease;
                destination = resolved.path;
            }
            selected_options.resume_only = resolved.resume_only;
            selected_options.replacement = resolved.replacement;
            if !selected_options.resume_only && selected_options.replacement.is_none()
                && destination_occupied(&destination)? {
                return Err(TransferError::DestinationExists.into());
            }
            // Resume requests must not wait for the lease held by this first response.
            if selected_options.resume_only {
                drop(response);
                Ok::<_, anyhow::Error>(None)
            } else {
                Ok(Some((response, info)))
            }
        }.await;
        match naming {
            Ok(probe) => {
                named = true;
                prepared = probe;
            }
            Err(_) if cancel.is_cancelled() => return Ok(Outcome::Cancelled { completed: 0 }),
            Err(error) => return Err(error),
        }
    }
    let dest = destination.as_path();
    let _lease = lease;
    let options = &selected_options;
    if named && let Some(bytes) = crate::publication::recover(dest, url, options, &cancel).await? {
        progress.total.store(bytes, Ordering::Relaxed);
        progress.completed.store(bytes, Ordering::Relaxed);
        return Ok(Outcome::Completed {
            bytes,
            ranged: false,
            resumed_bytes: bytes,
            restarted: false,
        });
    }
    let part_path = sidecar(dest, PART_SUFFIX);
    let meta_path = sidecar(dest, META_SUFFIX);
    let had_partial = part_path.try_exists()? || meta_path.try_exists()?;
    let previous = {
        let path = meta_path.clone();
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
    let preparation = async {
        if let Some(meta) =
            previous.filter(|meta| meta.url == url.as_str() || options.source_refreshed)
            && let Some(start) = try_resume(client, url, &part_path, meta, options, &cancel).await?
        {
            return Ok::<_, anyhow::Error>((start, false));
        }
        if options.resume_only || (options.source_refreshed && had_partial) {
            return Err(TransferError::SourceMismatch.into());
        }
        Ok((
            fresh_start(client, url, &part_path, options, &cancel, prepared).await?,
            had_partial,
        ))
    }
    .await;
    let (start, restarted) = match preparation {
        Ok(start) => start,
        Err(_) if cancel.is_cancelled() => return Ok(Outcome::Cancelled { completed: 0 }),
        Err(error) => return Err(error),
    };
    let Start {
        plan,
        first,
        response,
        info,
        file,
    } = start;
    let resumed_bytes = plan.completed_bytes();
    control.ranges(info.ranged, info.validator().is_some());
    progress.total.store(plan.total(), Ordering::Relaxed);
    progress.completed.store(resumed_bytes, Ordering::Relaxed);
    progress.received.store(0, Ordering::Relaxed);
    let checkpoints = progress.checkpoints.clone();
    let active_connections = progress.active_connections.clone();
    let shared = Arc::new(Shared {
        plan: Mutex::new(plan),
        progress,
        checkpoint: Checkpoint::new(
            file,
            ResumeMeta {
                version: 1,
                url: url.to_string(),
                total: info.total.unwrap_or(0),
                etag: info.etag.clone(),
                last_modified: info.last_modified.clone(),
                date: info.date.clone(),
                ftp: None,
                segments: Vec::new(),
            },
            meta_path.clone(),
            checkpoints,
            active_connections,
        ),
        control,
    });

    if !info.ranged || info.validator().is_none() {
        match tokio::fs::remove_file(&meta_path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("removing stale resume data"),
        }
        if let Some(bytes) = single_stream(response, &shared, info.total, &cancel).await? {
            publish(
                &shared,
                part_path,
                dest.to_owned(),
                meta_path,
                options,
                &cancel,
            )
            .await?;
            return Ok(Outcome::Completed {
                bytes,
                ranged: false,
                resumed_bytes: 0,
                restarted,
            });
        }
        return Ok(Outcome::Cancelled {
            completed: shared.progress.completed.load(Ordering::Relaxed),
        });
    }

    shared.checkpoint.save(&shared.plan, true).await?;
    let stop = cancel.child_token();
    let mut workers = JoinSet::new();
    let mut active = BTreeMap::new();
    let mut initial = first.map(|index| (index, Some(response)));
    let mut ticker = tokio::time::interval(PERSIST_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut first_error = None;
    let mut last_received = 0;
    let mut last_sample = tokio::time::Instant::now();
    loop {
        let target = shared.control.target();
        shared
            .progress
            .target_connections
            .store(target, Ordering::Relaxed);
        *shared
            .progress
            .feedback
            .lock()
            .expect("connection feedback lock") = shared.control.feedback();
        for token in active
            .values()
            .rev()
            .take(active.len().saturating_sub(target))
        {
            CancellationToken::cancel(token);
        }
        while !stop.is_cancelled() && active.len() < target {
            let assignment = initial.take().or_else(|| {
                shared
                    .plan
                    .lock()
                    .expect("plan lock")
                    .acquire(options.min_split)
                    .map(|index| (index, None))
            });
            let Some(assignment) = assignment else {
                break;
            };
            let (client, url, shared, options, worker_stop) = (
                client.clone(),
                url.clone(),
                shared.clone(),
                options.clone(),
                stop.child_token(),
            );
            let token = worker_stop.clone();
            let worker = workers.spawn(async move {
                worker(&client, &url, &shared, &options, &worker_stop, assignment).await
            });
            active.insert(worker.id(), token);
        }
        if workers.is_empty() {
            break;
        }
        let error = tokio::select! {
            joined = workers.join_next_with_id() => match joined {
                Some(Ok((id, result))) => { active.remove(&id); result.err() },
                Some(Err(error)) => { active.remove(&error.id()); Some(anyhow::anyhow!("download worker failed")) },
                None => None,
            },
            _ = ticker.tick(), if first_error.is_none() => {
                let now = tokio::time::Instant::now();
                let received = shared.progress.received.load(Ordering::Relaxed);
                let seconds = now.duration_since(last_sample).as_secs_f64();
                let speed = (received.saturating_sub(last_received) as f64 / seconds) as u64;
                shared.control.observe(speed);
                last_received = received;
                last_sample = now;
                shared.checkpoint.save(&shared.plan, true).await.err()
            },
            _ = shared.control.changed(), if first_error.is_none() => None,
        };
        if let Some(error) = error {
            first_error.get_or_insert(error);
            stop.cancel();
        }
    }
    // All positional writes are joined before the final checkpoint or rename.
    shared.checkpoint.save(&shared.plan, true).await?;
    if let Some(error) = first_error {
        return Err(error);
    }
    let (complete, completed) = {
        let plan = shared.plan.lock().expect("plan lock");
        (plan.is_complete(), plan.completed_bytes())
    };
    if complete {
        publish(
            &shared,
            part_path,
            dest.to_owned(),
            meta_path,
            options,
            &cancel,
        )
        .await?;
        return Ok(Outcome::Completed {
            bytes: completed,
            ranged: true,
            resumed_bytes,
            restarted,
        });
    }
    if cancel.is_cancelled() {
        return Ok(Outcome::Cancelled { completed });
    }
    bail!("download stopped with segments left")
}

async fn publish(
    shared: &Shared,
    part: PathBuf,
    dest: PathBuf,
    meta: PathBuf,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    crate::publication::Publication {
        file: shared.checkpoint.file.clone(),
        source: shared.checkpoint.meta.url.clone(),
        part,
        destination: dest,
        metadata: meta,
        options: options.clone(),
        remote_sha256: None,
    }
    .publish(cancel)
    .await
}

fn request(client: &Transport, url: &Url, range: String) -> reqwest::RequestBuilder {
    client
        .client
        .get(url.clone())
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, range)
}

async fn send_probe(
    client: &Transport,
    request: reqwest::RequestBuilder,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<Response> {
    for attempt in 0..=options.max_retries {
        let result = client
            .send(
                request.try_clone().context("cannot repeat probe request")?,
                cancel,
            )
            .await;
        match result {
            Ok(response) => return Ok(response),
            Err(error) if error.retryable() && attempt < options.max_retries => {
                retry_delay(attempt, cancel).await
            }
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("probe retry loop always returns")
}

async fn retry_delay(attempt: u32, cancel: &CancellationToken) {
    let delay = Duration::from_millis(250) * (1 << attempt.min(6));
    tokio::select! {
        () = tokio::time::sleep(delay) => {},
        () = cancel.cancelled() => {},
    }
}

async fn try_resume(
    client: &Transport,
    url: &Url,
    part_path: &Path,
    meta: ResumeMeta,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<Start>> {
    let Some(validator) = meta.validator() else {
        return Ok(None);
    };
    let Ok(mut plan) = SegmentPlan::from_segments(meta.total, meta.segments.clone()) else {
        return Ok(None);
    };
    let path = part_path.to_owned();
    let expected_length = meta.total;
    let remaining = meta.total - plan.completed_bytes();
    let file = tokio::task::spawn_blocking(move || -> std::io::Result<Option<File>> {
        let file = match od_platform::disk::open_partial(&path, false) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if file.metadata()?.len() != expected_length {
            return Ok(None);
        }
        od_platform::disk::check_space(path.parent().unwrap_or(Path::new(".")), remaining)?;
        Ok(Some(file))
    })
    .await??;
    let Some(file) = file else {
        return Ok(None);
    };
    let first = plan.acquire(options.min_split);
    let offset = first.map(|index| plan.segment(index).done).unwrap_or(0);
    let range = if first.is_some() {
        format!("bytes={offset}-")
    } else {
        "bytes=0-0".to_owned()
    };
    let response = send_probe(
        client,
        request(client, url, range).header(IF_RANGE, validator.value()),
        options,
        cancel,
    )
    .await?;
    let info = match interpret_probe(response.status(), response.headers()) {
        Ok(info) => info,
        Err(_) if response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if !info.ranged
        || info.body_offset != offset
        || info.body_end != Some(if first.is_some() { meta.total } else { 1 })
        || info.total != Some(meta.total)
        || !validator_matches(&meta, &info)
    {
        return Ok(None);
    }
    Ok(Some(Start {
        plan,
        first,
        response,
        info,
        file,
    }))
}

fn validator_matches(meta: &ResumeMeta, info: &ProbeInfo) -> bool {
    meta.validator()
        .is_some_and(|validator| Some(validator) == info.validator())
}

async fn fresh_probe(
    client: &Transport,
    url: &Url,
    options: &DownloadOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<(Response, ProbeInfo)> {
    let response = send_probe(
        client,
        request(client, url, "bytes=0-".to_owned()),
        options,
        cancel,
    )
    .await?;
    let info = interpret_probe(response.status(), response.headers())?;
    if info.body_offset != 0 || (info.ranged && info.body_end != info.total) {
        return Err(TransferError::InvalidRange.into());
    }
    Ok((response, info))
}

async fn fresh_start(
    client: &Transport,
    url: &Url,
    part_path: &Path,
    options: &DownloadOptions,
    cancel: &CancellationToken,
    prepared: Option<(Response, ProbeInfo)>,
) -> anyhow::Result<Start> {
    let (response, info) = match prepared {
        Some(prepared) => prepared,
        None => fresh_probe(client, url, options, cancel).await?,
    };
    let path = part_path.to_owned();
    let length = info.total;
    let allocation = options.allocation;
    let file =
        tokio::task::spawn_blocking(move || create_part_file(&path, length, allocation)).await??;
    Ok(Start {
        plan: SegmentPlan::new_assigned(info.total.unwrap_or(0)),
        first: Some(0),
        response,
        info,
        file,
    })
}

struct Shared {
    plan: Mutex<SegmentPlan>,
    progress: Arc<Progress>,
    checkpoint: Checkpoint,
    control: Arc<RuntimeControl>,
}

async fn worker(
    client: &Transport,
    url: &Url,
    shared: &Shared,
    options: &DownloadOptions,
    cancel: &CancellationToken,
    initial: (usize, Option<Response>),
) -> anyhow::Result<()> {
    let mut failures = 0;
    let mut initial = Some(initial);
    loop {
        if cancel.is_cancelled() && initial.is_none() {
            return Ok(());
        }
        let (index, response) = match initial.take() {
            Some(assignment) => assignment,
            None => {
                let index = shared
                    .plan
                    .lock()
                    .expect("plan lock")
                    .acquire(options.min_split);
                let Some(index) = index else {
                    return Ok(());
                };
                (index, None)
            }
        };
        let result = fetch_segment(client, url, shared, index, response, cancel).await;
        shared.plan.lock().expect("plan lock").release(index);
        match result {
            Ok(()) => failures = 0,
            Err(_) if cancel.is_cancelled() => return Ok(()),
            Err(error) => {
                let retryable = error
                    .downcast_ref::<TransferError>()
                    .is_some_and(TransferError::retryable);
                if !retryable || failures >= options.max_retries {
                    return Err(error);
                }
                tracing::debug!(segment = index, failures, "retrying interrupted segment");
                retry_delay(failures, cancel).await;
                failures += 1;
            }
        }
    }
}

async fn fetch_segment(
    client: &Transport,
    url: &Url,
    shared: &Shared,
    index: usize,
    response: Option<Response>,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let segment = shared.plan.lock().expect("plan lock").segment(index);
    if segment.is_complete() {
        return Ok(());
    }
    let mut response = match response {
        Some(response) => response,
        None => {
            let mut request = request(
                client,
                url,
                format!("bytes={}-{}", segment.done, segment.end - 1),
            );
            if let Some(validator) = shared.checkpoint.meta.validator() {
                request = request.header(IF_RANGE, validator.value());
            }
            let response = client.send(request, cancel).await?;
            check_range_response(&response, segment, &shared.checkpoint.meta)?;
            response
        }
    };
    let response_host = od_core::hosts::host_key(response.url()).unwrap_or_default();
    let mut position = segment.done;
    let mut buffer = Vec::with_capacity(WRITE_BUFFER);
    let mut buffer_start = position;
    loop {
        let end = shared.plan.lock().expect("plan lock").end_of(index);
        if position >= end || cancel.is_cancelled() {
            return flush(shared, Some(index), &mut buffer, &mut buffer_start).await;
        }
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk.map_err(TransferError::from),
            () = cancel.cancelled() => Ok(None),
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            other => {
                if let Err(error) = &other {
                    shared.control.failure(&response_host, error);
                }
                flush(shared, Some(index), &mut buffer, &mut buffer_start).await?;
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let end = shared.plan.lock().expect("plan lock").end_of(index);
                if position >= end {
                    return Ok(());
                }
                return Err(other.err().unwrap_or(TransferError::Interrupted).into());
            }
        };
        shared
            .progress
            .received
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let mut chunk_offset = 0;
        while chunk_offset < chunk.len() {
            let available = (WRITE_BUFFER - buffer.len()).min(chunk.len() - chunk_offset);
            let (usable, end) = shared.plan.lock().expect("plan lock").record_received(
                index,
                position,
                available as u64,
            );
            let usable = usable as usize;
            buffer.extend_from_slice(&chunk[chunk_offset..chunk_offset + usable]);
            position += usable as u64;
            chunk_offset += usable;
            if position >= end {
                return flush(shared, Some(index), &mut buffer, &mut buffer_start).await;
            }
            if buffer.len() == WRITE_BUFFER {
                flush(shared, Some(index), &mut buffer, &mut buffer_start).await?;
            }
        }
    }
}

fn check_range_response(
    response: &reqwest::Response,
    segment: Segment,
    meta: &ResumeMeta,
) -> anyhow::Result<()> {
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(TransferError::ResourceChanged.into());
    }
    let info = interpret_probe(response.status(), response.headers())?;
    if info.total != Some(meta.total) || !validator_matches(meta, &info) {
        return Err(TransferError::ResourceChanged.into());
    }
    if info.body_offset != segment.done || info.body_end != Some(segment.end) {
        return Err(TransferError::InvalidRange.into());
    }
    Ok(())
}

async fn flush(
    shared: &Shared,
    index: Option<usize>,
    buffer: &mut Vec<u8>,
    buffer_start: &mut u64,
) -> anyhow::Result<()> {
    if buffer.is_empty() {
        return Ok(());
    }
    let data = std::mem::replace(buffer, Vec::with_capacity(WRITE_BUFFER));
    let offset = *buffer_start;
    let length = data.len() as u64;
    let file = shared.checkpoint.file.clone();
    tokio::task::spawn_blocking(move || write_all_at(&file, &data, offset))
        .await
        .context("writer task failed")??;
    *buffer_start += length;
    if let Some(index) = index {
        shared
            .plan
            .lock()
            .expect("plan lock")
            .record_written(index, *buffer_start);
    }
    shared
        .progress
        .completed
        .fetch_add(length, Ordering::Relaxed);
    if index.is_some() {
        shared.checkpoint.save(&shared.plan, false).await?;
    }
    Ok(())
}

async fn single_stream(
    mut response: Response,
    shared: &Shared,
    expected: Option<u64>,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<u64>> {
    let mut written = 0;
    let mut buffer = Vec::with_capacity(WRITE_BUFFER);
    loop {
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk.map_err(TransferError::from)?,
            () = cancel.cancelled() => None,
        };
        match chunk {
            None => {
                flush(shared, None, &mut buffer, &mut written).await?;
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                if expected.is_some_and(|length| length != written) {
                    return Err(TransferError::Interrupted.into());
                }
                return Ok(Some(written));
            }
            Some(chunk) => {
                shared
                    .progress
                    .received
                    .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                if expected.is_some_and(|length| {
                    chunk.len() as u64 > length.saturating_sub(written + buffer.len() as u64)
                }) {
                    return Err(TransferError::InvalidLength.into());
                }
                let mut remaining = chunk.as_ref();
                while !remaining.is_empty() {
                    let count = (WRITE_BUFFER - buffer.len()).min(remaining.len());
                    buffer.extend_from_slice(&remaining[..count]);
                    remaining = &remaining[count..];
                    if buffer.len() == WRITE_BUFFER {
                        flush(shared, None, &mut buffer, &mut written).await?;
                    }
                }
            }
        }
    }
}
