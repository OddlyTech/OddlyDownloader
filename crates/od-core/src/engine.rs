//! A dedicated control thread owns the database and fans out bounded events.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{Id, JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::hosts::HostProfile;
use crate::model::{TaskId, TaskOptions, TaskRecord, TaskState, validate_source};
use crate::protocol::{Command, CommandError, CommandResult, Event, Response};
use crate::secrets::{SecretStore, TransferAccess, UnavailableSecrets};
use crate::settings::{AppPaths, Settings};
use crate::store::TaskStore;

mod creation;
mod naming;
mod preview;
mod secrets;
use naming::{PendingName, Subscriber};
use secrets::{LoginExpectation, PendingSecret, PreparedSecret};

#[derive(Debug, Default, Clone, Copy)]
pub struct TransferProgress {
    pub done: u64,
    pub total: Option<u64>,
}

#[derive(Debug)]
pub enum TransferOutcome {
    Completed { bytes: u64 },
    Cancelled,
}

pub use crate::model::TaskFailure as TransferFailure;

pub type TransferResult = Result<TransferOutcome, TransferFailure>;
pub type TransferFuture = Pin<Box<dyn Future<Output = TransferResult> + Send + 'static>>;
pub type PreviewFuture = Pin<
    Box<
        dyn Future<Output = Result<crate::preview::SourcePreview, TransferFailure>>
            + Send
            + 'static,
    >,
>;

pub trait TransferDriver: Send + Sync + 'static {
    fn probe(
        &self,
        _request: crate::preview::ProbeRequest,
        _access: TransferAccess,
        _cancel: CancellationToken,
    ) -> PreviewFuture {
        Box::pin(async { Err(TransferFailure::Network) })
    }

    fn restore_host_profiles(&self, _profiles: Vec<HostProfile>) {}

    fn take_host_profiles(&self) -> Vec<HostProfile> {
        Vec::new()
    }

    fn transfer(
        &self,
        task: TaskRecord,
        progress: watch::Sender<TransferProgress>,
        cancel: CancellationToken,
        destination: DestinationResolver,
        access: TransferAccess,
    ) -> TransferFuture;
}

/// A driver asks the controller to persist a name before opening its output.
#[derive(Clone)]
pub struct DestinationResolver {
    sender: mpsc::Sender<DestinationRequest>,
    id: TaskId,
    generation: u64,
}

impl DestinationResolver {
    pub async fn resolve(&self, suggested: String) -> Result<PathBuf, TransferFailure> {
        Ok(self.resolve_options(suggested).await?.path)
    }

    pub async fn resolve_options(
        &self,
        suggested: String,
    ) -> Result<ResolvedDestination, TransferFailure> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(DestinationRequest {
                id: self.id,
                generation: self.generation,
                suggested: crate::naming::sanitize_filename(&suggested),
                reply,
            })
            .await
            .map_err(|_| TransferFailure::Interrupted)?;
        receiver.await.map_err(|_| TransferFailure::Interrupted)?
    }
}

struct DestinationRequest {
    id: TaskId,
    generation: u64,
    suggested: String,
    reply: oneshot::Sender<Result<ResolvedDestination, TransferFailure>>,
}

#[derive(Debug, Clone)]
pub struct ResolvedDestination {
    pub path: PathBuf,
    pub resume_only: bool,
    pub replacement: Option<crate::files::replacement::Replacement>,
}

impl From<&TaskRecord> for ResolvedDestination {
    fn from(task: &TaskRecord) -> Self {
        Self {
            path: task.destination(),
            resume_only: task.resume_only,
            replacement: task.replacement,
        }
    }
}

pub trait Clock: Send + Sync + 'static {
    fn unix_millis(&self) -> i64;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn unix_millis(&self) -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX)
    }
}

type Reply = oneshot::Sender<CommandResult>;

enum Request {
    Execute(Box<Command>, Reply),
    Subscribe(
        bool,
        oneshot::Sender<Result<async_channel::Receiver<Event>, CommandError>>,
    ),
}

#[derive(Clone)]
pub struct EngineHandle {
    requests: mpsc::Sender<Request>,
}

impl EngineHandle {
    pub async fn execute(&self, command: Command) -> CommandResult {
        let (reply, receiver) = oneshot::channel();
        self.requests
            .send(Request::Execute(Box::new(command), reply))
            .await
            .map_err(|_| CommandError::Unavailable)?;
        receiver.await.map_err(|_| CommandError::Unavailable)?
    }

    pub async fn subscribe(&self) -> Result<async_channel::Receiver<Event>, CommandError> {
        self.subscribe_kind(false).await
    }

    pub async fn subscribe_interactive(
        &self,
    ) -> Result<async_channel::Receiver<Event>, CommandError> {
        self.subscribe_kind(true).await
    }

    async fn subscribe_kind(
        &self,
        interactive: bool,
    ) -> Result<async_channel::Receiver<Event>, CommandError> {
        let (reply, receiver) = oneshot::channel();
        self.requests
            .send(Request::Subscribe(interactive, reply))
            .await
            .map_err(|_| CommandError::Unavailable)?;
        receiver.await.map_err(|_| CommandError::Unavailable)?
    }

    pub fn is_closed(&self) -> bool {
        self.requests.is_closed()
    }
}

pub struct Engine {
    pub handle: EngineHandle,
    stop: CancellationToken,
    thread: Option<std::thread::JoinHandle<Result<(), CommandError>>>,
}

impl Engine {
    pub fn spawn(paths: AppPaths, driver: Arc<dyn TransferDriver>) -> anyhow::Result<Self> {
        Self::with_clock(paths, driver, Arc::new(SystemClock))
    }

    pub fn with_clock(
        paths: AppPaths,
        driver: Arc<dyn TransferDriver>,
        clock: Arc<dyn Clock>,
    ) -> anyhow::Result<Self> {
        Self::with_services(paths, driver, clock, Arc::new(UnavailableSecrets))
    }

    pub fn with_secret_store(
        paths: AppPaths,
        driver: Arc<dyn TransferDriver>,
        secrets: Arc<dyn SecretStore>,
    ) -> anyhow::Result<Self> {
        Self::with_services(paths, driver, Arc::new(SystemClock), secrets)
    }

    pub fn with_services(
        paths: AppPaths,
        driver: Arc<dyn TransferDriver>,
        clock: Arc<dyn Clock>,
        secrets: Arc<dyn SecretStore>,
    ) -> anyhow::Result<Self> {
        let (sender, receiver) = mpsc::channel(128);
        let (destination_sender, destinations) = mpsc::channel(32);
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let stop = CancellationToken::new();
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("od-controller".into())
            .spawn(move || {
                let initialize = || -> anyhow::Result<_> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let mut store = TaskStore::open(&paths.database())?;
                    store.recover_interrupted(clock.unix_millis())?;
                    let settings = Settings::load(&paths.settings_file)?;
                    driver.restore_host_profiles(store.host_profiles()?);
                    Ok((runtime, store, settings))
                };
                match initialize() {
                    Ok((runtime, store, settings)) => {
                        let _ = ready.send(Ok(()));
                        runtime.block_on(
                            Controller {
                                store,
                                settings,
                                settings_path: paths.settings_file,
                                clock,
                                driver,
                                secrets,
                                secret_jobs: JoinSet::new(),
                                pending_secrets: BTreeMap::new(),
                                secret_retry_at: std::time::Instant::now(),
                                requests: receiver,
                                destination_sender,
                                destinations,
                                stop: thread_stop,
                                workers: JoinSet::new(),
                                previews: JoinSet::new(),
                                active: BTreeMap::new(),
                                subscribers: Vec::new(),
                                pending_names: BTreeMap::new(),
                                stopping: false,
                                fatal: false,
                                shutdown_reply: None,
                            }
                            .run(),
                        )
                    }
                    Err(_) => {
                        let _ = ready.send(Err(CommandError::Storage));
                        Err(CommandError::Storage)
                    }
                }
            })
            .context("starting engine control thread")?;
        started.recv().context("engine initialization stopped")??;
        Ok(Self {
            handle: EngineHandle { requests: sender },
            stop,
            thread: Some(thread),
        })
    }

    /// Call after Shutdown has acknowledged that transfer writes have finished.
    pub fn join(mut self) -> anyhow::Result<()> {
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("engine control thread panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[derive(Clone, Copy)]
enum StopAction {
    Pause,
    Remove { delete_files: bool },
}

struct Active {
    join_id: Id,
    generation: u64,
    cancel: CancellationToken,
    progress: watch::Receiver<TransferProgress>,
    action: StopAction,
    replies: Vec<Reply>,
}

struct Controller {
    store: TaskStore,
    settings: Settings,
    settings_path: PathBuf,
    clock: Arc<dyn Clock>,
    driver: Arc<dyn TransferDriver>,
    secrets: Arc<dyn SecretStore>,
    secret_jobs: JoinSet<Result<PreparedSecret, crate::secrets::SecretError>>,
    pending_secrets: BTreeMap<Id, PendingSecret>,
    secret_retry_at: std::time::Instant,
    requests: mpsc::Receiver<Request>,
    destination_sender: mpsc::Sender<DestinationRequest>,
    destinations: mpsc::Receiver<DestinationRequest>,
    stop: CancellationToken,
    workers: JoinSet<(TaskId, TransferResult)>,
    previews: JoinSet<()>,
    active: BTreeMap<TaskId, Active>,
    subscribers: Vec<Subscriber>,
    pending_names: BTreeMap<TaskId, PendingName>,
    stopping: bool,
    fatal: bool,
    shutdown_reply: Option<Reply>,
}

impl Controller {
    async fn run(mut self) -> Result<(), CommandError> {
        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            self.maintain_names();
            if self.schedule_secret_cleanup().is_err() {
                self.fatal = true;
                self.begin_shutdown();
            }
            if !self.stopping && self.schedule().is_err() {
                self.fatal = true;
                self.begin_shutdown();
            }
            if self.stopping
                && self.workers.is_empty()
                && self.secret_jobs.is_empty()
                && self.previews.is_empty()
            {
                if self.persist_host_profiles().is_err() {
                    self.fatal = true;
                }
                break;
            }
            tokio::select! {
                _ = self.previews.join_next(), if !self.previews.is_empty() => {},
                Some(joined) = self.secret_jobs.join_next_with_id(), if !self.secret_jobs.is_empty() => self.secret_finished(joined),
                Some(request) = self.destinations.recv() => self.resolve_destination(request),
                request = self.requests.recv(), if !self.stopping => {
                    match request {
                        Some(Request::Execute(command, reply)) => self.command(*command, reply),
                        Some(Request::Subscribe(interactive, reply)) => {
                            let result = self.subscribe(interactive);
                            let _ = reply.send(result);
                        }
                        None => self.begin_shutdown(),
                    }
                }
                _ = self.stop.cancelled(), if !self.stopping => self.begin_shutdown(),
                joined = self.workers.join_next_with_id(), if !self.workers.is_empty() => {
                    if let Some(joined) = joined { self.finished(joined); }
                }
                _ = ticker.tick() => {
                    if self.poll_progress().is_err() {
                        self.fatal = true;
                        self.begin_shutdown();
                    }
                }
            }
        }
        self.emit(Event::EngineStopped { clean: !self.fatal });
        if let Some(reply) = self.shutdown_reply.take() {
            let _ = reply.send(if self.fatal {
                Err(CommandError::Storage)
            } else {
                Ok(Response::Ack)
            });
        }
        if self.fatal {
            Err(CommandError::Storage)
        } else {
            Ok(())
        }
    }

    fn subscribe(
        &mut self,
        interactive: bool,
    ) -> Result<async_channel::Receiver<Event>, CommandError> {
        self.subscribers
            .retain(|subscriber| !subscriber.sender.is_closed());
        if self.subscribers.len() >= 8 {
            return Err(CommandError::Conflict);
        }
        let tasks = self.store.list(true).map_err(|_| CommandError::Storage)?;
        let (sender, receiver) = async_channel::bounded(64);
        sender
            .try_send(Event::Snapshot {
                tasks: tasks.iter().map(TaskRecord::snapshot).collect(),
                settings: self.settings.clone(),
            })
            .map_err(|_| CommandError::Unavailable)?;
        if interactive {
            for pending in self.pending_names.values() {
                sender
                    .try_send(Event::ResponseNameRequested {
                        prompt: Box::new(pending.prompt.clone()),
                    })
                    .map_err(|_| CommandError::Unavailable)?;
            }
        }
        self.subscribers.push(Subscriber {
            sender,
            interactive,
        });
        Ok(receiver)
    }

    fn emit(&mut self, event: Event) {
        // A slow consumer must reconnect and obtain a fresh snapshot.
        let interactive = matches!(
            event,
            Event::ResponseNameRequested { .. } | Event::ResponseNameEnded { .. }
        );
        self.subscribers.retain(|subscriber| {
            if interactive && !subscriber.interactive {
                !subscriber.sender.is_closed()
            } else {
                subscriber.sender.try_send(event.clone()).is_ok()
            }
        });
    }

    fn changed(&mut self, task: &TaskRecord) {
        self.emit(Event::TaskChanged {
            task: Box::new(task.snapshot()),
        });
    }

    fn schedule(&mut self) -> anyhow::Result<()> {
        let available = self.settings.max_parallel.saturating_sub(self.active.len());
        if available == 0 {
            return Ok(());
        }
        let queued = self.store.queued(available + self.pending_secrets.len())?;
        for queued in queued
            .into_iter()
            .filter(|task| !self.secret_task_busy(task.id))
            .take(available)
            .collect::<Vec<_>>()
        {
            let source = validate_source(&queued.source)?;
            let access = TransferAccess {
                store: self.secrets.clone(),
                headers: self.store.request_headers(queued.id)?,
                login: self.store.matching_login(&source)?,
                proxy: self
                    .store
                    .matching_proxy_login(&queued.options.effective_proxy())?,
            };
            let task =
                self.store
                    .transition(queued.id, TaskState::Running, self.clock.unix_millis())?;
            let id = task.id;
            let generation = task.revision;
            self.changed(&task);
            let cancel = CancellationToken::new();
            let (progress, observations) = watch::channel(TransferProgress::default());
            let (driver, worker_cancel) = (self.driver.clone(), cancel.clone());
            let destination = DestinationResolver {
                sender: self.destination_sender.clone(),
                id,
                generation,
            };
            let joined = self.workers.spawn(async move {
                (
                    id,
                    driver
                        .transfer(task, progress, worker_cancel, destination, access)
                        .await,
                )
            });
            self.active.insert(
                id,
                Active {
                    join_id: joined.id(),
                    generation,
                    cancel,
                    progress: observations,
                    action: StopAction::Pause,
                    replies: Vec::new(),
                },
            );
        }
        Ok(())
    }

    fn begin_shutdown(&mut self) {
        self.stopping = true;
        self.stop.cancel();
        for id in self.active.keys().copied().collect::<Vec<_>>() {
            if let Ok(task) = self.store.get(id)
                && task.state == TaskState::Running
            {
                match self
                    .store
                    .transition(id, TaskState::Pausing, self.clock.unix_millis())
                {
                    Ok(task) => self.changed(&task),
                    Err(_) => self.fatal = true,
                }
            }
            if let Some(active) = self.active.get(&id) {
                active.cancel.cancel();
            }
        }
    }

    fn poll_progress(&mut self) -> anyhow::Result<()> {
        self.persist_host_profiles()?;
        let observations: Vec<_> = self
            .active
            .iter()
            .map(|(&id, job)| (id, *job.progress.borrow()))
            .collect();
        for (id, progress) in observations {
            let before = self.store.get(id)?;
            if matches!(before.state, TaskState::Running | TaskState::Pausing) {
                match self.store.progress(
                    id,
                    progress.done,
                    progress.total,
                    self.clock.unix_millis(),
                ) {
                    Ok(task) if task.revision != before.revision => self.changed(&task),
                    Ok(_) => {}
                    Err(_) => {
                        let task =
                            self.store
                                .fail(id, TransferFailure::Io, self.clock.unix_millis())?;
                        self.changed(&task);
                        if let Some(active) = self.active.get(&id) {
                            active.cancel.cancel();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn command(&mut self, command: Command, reply: Reply) {
        if matches!(command, Command::Shutdown) {
            self.shutdown_reply = Some(reply);
            self.begin_shutdown();
            return;
        }
        let command = match command {
            Command::CreateTask {
                task,
                choice,
                remember_numbering,
            } => match self.prepare_creation(task, choice, remember_numbering) {
                Ok(creation::PreparedCreation::New(task)) => Command::AddTask { task: *task },
                Ok(creation::PreparedCreation::Reply(response)) => {
                    let _ = reply.send(Ok(*response));
                    return;
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return;
                }
            },
            other => other,
        };
        let command = match command {
            Command::ChooseResponseName {
                id,
                nonce,
                choice,
                remember_numbering,
            } => {
                self.choose_response_name(id, nonce, choice, remember_numbering, reply);
                return;
            }
            Command::ProbeSource { request } => {
                self.probe_source(request, reply);
                return;
            }
            Command::PutProxyLogin { login } => {
                self.put_proxy_login(login, LoginExpectation::Any, reply);
                return;
            }
            Command::PutProxyLoginIfUnchanged { login, expected } => {
                self.put_proxy_login(login, LoginExpectation::Unchanged(expected), reply);
                return;
            }
            Command::RemoveProxyLogin { id } => {
                self.remove_proxy_login(id, None, reply);
                return;
            }
            Command::RemoveProxyLoginIfUnchanged { expected } => {
                self.remove_proxy_login(expected.id, Some(expected), reply);
                return;
            }
            Command::PutSiteLogin { login } => {
                self.put_site_login(login, LoginExpectation::Any, reply);
                return;
            }
            Command::PutSiteLoginIfUnchanged { login, expected } => {
                self.put_site_login(login, LoginExpectation::Unchanged(expected), reply);
                return;
            }
            Command::RemoveSiteLogin { id } => {
                self.remove_site_login(id, None, reply);
                return;
            }
            Command::RemoveSiteLoginIfUnchanged { expected } => {
                self.remove_site_login(expected.id, Some(expected), reply);
                return;
            }
            Command::SetRequestHeaders { id, headers } => {
                self.set_request_headers(id, headers, reply);
                return;
            }
            Command::AddTask { task } if !task.headers.is_empty() => {
                self.add_with_request(task, reply);
                return;
            }
            other => other,
        };
        let mutating_id = match &command {
            Command::Start { id }
            | Command::Pause { id }
            | Command::Remove { id, .. }
            | Command::Restore { id }
            | Command::RefreshSource { id, .. } => Some(*id),
            _ => None,
        };
        if mutating_id.is_some_and(|id| self.secret_task_busy(id))
            || (matches!(command, Command::StartQueue { .. })
                && self
                    .pending_secrets
                    .values()
                    .any(PendingSecret::is_task_update))
        {
            let _ = reply.send(Err(CommandError::Conflict));
            return;
        }
        let stop = match command {
            Command::Pause { id } => Some((id, StopAction::Pause)),
            Command::Remove { id, delete_files } => Some((id, StopAction::Remove { delete_files })),
            _ => None,
        };
        if let Some((id, action)) = stop
            && self.active.contains_key(&id)
        {
            self.stop_task(id, action, reply);
            return;
        }
        let result = self.execute(command);
        let _ = reply.send(result);
    }

    fn execute(&mut self, command: Command) -> CommandResult {
        let now = self.clock.unix_millis();
        match command {
            Command::ShowWindow => {
                self.emit(Event::ShowWindow);
                Ok(Response::Ack)
            }
            Command::Subscribe | Command::SubscribeInteractive => Err(CommandError::InvalidRequest),
            Command::AddTask { mut task } => {
                validate_source(&task.source).map_err(|_| CommandError::InvalidRequest)?;
                self.validate_category(task.category_id)?;
                task.options
                    .get_or_insert(TaskOptions {
                        connections: self.settings.connections,
                        max_retries: self.settings.max_retries,
                        no_proxy: false,
                        proxy: self.settings.proxy.clone(),
                        allocation: self.settings.allocation,
                        checksum: None,
                    })
                    .validate()
                    .map_err(|_| CommandError::InvalidRequest)?;
                let task = self
                    .store
                    .add(task, now)
                    .map_err(|_| CommandError::Storage)?;
                self.emit(Event::TaskAdded {
                    task: Box::new(task.snapshot()),
                });
                Ok(task_response(&task))
            }
            Command::List { include_removed } => {
                let tasks = self
                    .store
                    .list(include_removed)
                    .map_err(|_| CommandError::Storage)?;
                Ok(Response::Tasks {
                    tasks: tasks.iter().map(TaskRecord::snapshot).collect(),
                })
            }
            Command::Info { id } => Ok(task_response(&self.find(id)?)),
            Command::ResolveTaskFile { id, revision } => {
                let task = self.find(id)?;
                if task.revision != revision
                    || task.state != TaskState::Completed
                    || !self
                        .store
                        .owns_destination(id)
                        .map_err(|_| CommandError::Storage)?
                {
                    return Err(CommandError::Conflict);
                }
                let path = task.destination();
                let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        CommandError::NotFound
                    } else {
                        CommandError::Storage
                    }
                })?;
                if !metadata.file_type().is_file() {
                    return Err(CommandError::Conflict);
                }
                Ok(Response::TaskFile { id, revision, path })
            }
            Command::Start { id } => {
                let task = self.find(id)?;
                if matches!(task.state, TaskState::Running | TaskState::Queued) {
                    return Ok(task_response(&task));
                }
                if !matches!(task.state, TaskState::Paused | TaskState::Failed) {
                    return Err(CommandError::Conflict);
                }
                let task = self
                    .store
                    .transition(id, TaskState::Queued, now)
                    .map_err(|_| CommandError::Storage)?;
                self.changed(&task);
                Ok(task_response(&task))
            }
            Command::RefreshSource { id, update } => {
                validate_source(&update.source).map_err(|_| CommandError::InvalidRequest)?;
                let before = self.find(id)?;
                if !matches!(
                    before.state,
                    TaskState::Paused | TaskState::Failed | TaskState::Queued
                ) || (before.replacement.is_none()
                    && before
                        .destination()
                        .try_exists()
                        .map_err(|_| CommandError::Storage)?)
                {
                    return Err(CommandError::Conflict);
                }
                let task = self
                    .store
                    .refresh_source(id, &update.source, update.start, now)
                    .map_err(|_| CommandError::Storage)?;
                self.changed(&task);
                Ok(task_response(&task))
            }
            Command::StartQueue { queue_id } => {
                if !self
                    .store
                    .queue_exists(queue_id)
                    .map_err(|_| CommandError::Storage)?
                {
                    return Err(CommandError::NotFound);
                }
                let tasks = self
                    .store
                    .start_queue(queue_id, now)
                    .map_err(|_| CommandError::Storage)?;
                for task in &tasks {
                    self.changed(task);
                }
                Ok(Response::Tasks {
                    tasks: tasks.iter().map(TaskRecord::snapshot).collect(),
                })
            }
            Command::Pause { id } => {
                let task = self.find(id)?;
                if task.state == TaskState::Paused {
                    return Ok(task_response(&task));
                }
                if task.state != TaskState::Queued {
                    return Err(CommandError::Conflict);
                }
                let task = self
                    .store
                    .transition(id, TaskState::Paused, now)
                    .map_err(|_| CommandError::Storage)?;
                self.changed(&task);
                Ok(task_response(&task))
            }
            Command::Remove { id, delete_files } => {
                let task = self.find(id)?;
                if delete_files
                    && !self
                        .store
                        .owns_destination(id)
                        .map_err(|_| CommandError::Storage)?
                {
                    return Err(CommandError::Conflict);
                }
                if !task.state.can_transition_to(TaskState::Removed)
                    && task.state != TaskState::Removed
                {
                    return Err(CommandError::Conflict);
                }
                let task = self
                    .remove(task, delete_files)
                    .map_err(|_| CommandError::Storage)?;
                self.changed(&task);
                Ok(task_response(&task))
            }
            Command::Restore { id } => {
                let mut task = self.find(id)?;
                if task.state != TaskState::Removed
                    || !self
                        .store
                        .owns_destination(id)
                        .map_err(|_| CommandError::Storage)?
                {
                    return Err(CommandError::Conflict);
                }
                if task.previous_state == Some(TaskState::Completed)
                    && !task
                        .destination()
                        .try_exists()
                        .map_err(|_| CommandError::Storage)?
                {
                    task = self
                        .store
                        .forget_removed_files(id, now)
                        .map_err(|_| CommandError::Storage)?;
                }
                let restored = if task.previous_state == Some(TaskState::Completed) {
                    TaskState::Completed
                } else {
                    TaskState::Paused
                };
                let task = self
                    .store
                    .transition(id, restored, now)
                    .map_err(|_| CommandError::Conflict)?;
                self.changed(&task);
                Ok(task_response(&task))
            }
            Command::GetSettings => Ok(Response::Settings {
                settings: self.settings.clone(),
            }),
            Command::ListSiteLogins => Ok(Response::SiteLogins {
                logins: self
                    .store
                    .site_logins()
                    .map_err(|_| CommandError::Storage)?,
                pending_cleanup: self
                    .store
                    .pending_secret_cleanup()
                    .map_err(|_| CommandError::Storage)?
                    .len(),
            }),
            Command::ListProxyLogins => Ok(Response::ProxyLogins {
                logins: self
                    .store
                    .proxy_logins()
                    .map_err(|_| CommandError::Storage)?,
                pending_cleanup: self
                    .store
                    .pending_secret_cleanup()
                    .map_err(|_| CommandError::Storage)?
                    .len(),
            }),
            Command::UpdateSettingsIfUnchanged { settings, expected } => {
                if *expected != self.settings {
                    return Err(CommandError::Conflict);
                }
                self.execute(Command::UpdateSettings { settings })
            }
            Command::UpdateSettings { settings } => {
                settings
                    .validate()
                    .map_err(|_| CommandError::InvalidRequest)?;
                settings
                    .save(&self.settings_path)
                    .map_err(|_| CommandError::Storage)?;
                self.settings = settings;
                self.emit(Event::SettingsChanged {
                    settings: self.settings.clone(),
                });
                Ok(Response::Settings {
                    settings: self.settings.clone(),
                })
            }
            Command::Shutdown
            | Command::ChooseResponseName { .. }
            | Command::CreateTask { .. }
            | Command::ProbeSource { .. }
            | Command::PutSiteLogin { .. }
            | Command::PutSiteLoginIfUnchanged { .. }
            | Command::RemoveSiteLogin { .. }
            | Command::RemoveSiteLoginIfUnchanged { .. }
            | Command::PutProxyLogin { .. }
            | Command::PutProxyLoginIfUnchanged { .. }
            | Command::RemoveProxyLogin { .. }
            | Command::RemoveProxyLoginIfUnchanged { .. }
            | Command::SetRequestHeaders { .. } => Err(CommandError::Unavailable),
        }
    }

    fn find(&self, id: TaskId) -> Result<TaskRecord, CommandError> {
        self.store.get(id).map_err(|_| CommandError::NotFound)
    }

    fn validate_category(&self, category_id: Option<i64>) -> Result<(), CommandError> {
        if let Some(id) = category_id
            && !self
                .store
                .category_exists(id)
                .map_err(|_| CommandError::Storage)?
        {
            return Err(CommandError::InvalidRequest);
        }
        Ok(())
    }

    fn stop_task(&mut self, id: TaskId, action: StopAction, reply: Reply) {
        let prepare = || -> Result<_, CommandError> {
            let task = self.find(id)?;
            if self
                .active
                .get(&id)
                .is_none_or(|job| job.replies.len() >= 32)
                || !matches!(
                    task.state,
                    TaskState::Running | TaskState::Pausing | TaskState::Failed
                )
            {
                return Err(CommandError::Conflict);
            }
            Ok(task)
        };
        let task = match prepare() {
            Ok(task) => task,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if task.state == TaskState::Running {
            match self
                .store
                .transition(id, TaskState::Pausing, self.clock.unix_millis())
            {
                Ok(task) => self.changed(&task),
                Err(_) => {
                    let _ = reply.send(Err(CommandError::Storage));
                    return;
                }
            }
        }
        if let Some(job) = self.active.get_mut(&id) {
            job.action = match (job.action, action) {
                (
                    StopAction::Remove {
                        delete_files: first,
                    },
                    StopAction::Remove {
                        delete_files: second,
                    },
                ) => StopAction::Remove {
                    delete_files: first || second,
                },
                (existing @ StopAction::Remove { .. }, _) => existing,
                (_, action) => action,
            };
            job.replies.push(reply);
            job.cancel.cancel();
        }
    }

    fn finished(&mut self, joined: Result<(Id, (TaskId, TransferResult)), JoinError>) {
        let (id, result) = match joined {
            Ok((_, result)) => result,
            Err(error) => {
                let Some((&id, _)) = self
                    .active
                    .iter()
                    .find(|(_, job)| job.join_id == error.id())
                else {
                    self.fatal = true;
                    self.begin_shutdown();
                    return;
                };
                (id, Err(TransferFailure::Io))
            }
        };
        let Some(job) = self.active.remove(&id) else {
            return;
        };
        self.end_name(id, Err(TransferFailure::Interrupted));
        let progress = *job.progress.borrow();
        let result = self.finalize(id, progress, result, job.action);
        let response = match result {
            Ok(task) => {
                self.changed(&task);
                Ok(task_response(&task))
            }
            Err(_) => {
                self.fatal = true;
                self.begin_shutdown();
                Err(CommandError::Storage)
            }
        };
        for reply in job.replies {
            let _ = reply.send(response.clone());
        }
    }

    fn finalize(
        &mut self,
        id: TaskId,
        progress: TransferProgress,
        result: TransferResult,
        action: StopAction,
    ) -> anyhow::Result<TaskRecord> {
        self.persist_host_profiles()?;
        let now = self.clock.unix_millis();
        let mut task = self.store.get(id)?;
        if task.state != TaskState::Failed {
            match result {
                Ok(TransferOutcome::Completed { bytes }) => {
                    self.store.progress(id, bytes, Some(bytes), now)?;
                    task = self.store.transition(id, TaskState::Completed, now)?;
                    self.secret_retry_at = std::time::Instant::now();
                    let _ = crate::files::acknowledge_completion(&task.destination(), &task.source);
                }
                Ok(TransferOutcome::Cancelled) => {
                    self.store
                        .progress(id, progress.done, progress.total, now)?;
                    if task.state == TaskState::Running {
                        self.store.transition(id, TaskState::Pausing, now)?;
                    }
                    task = self.store.transition(id, TaskState::Paused, now)?;
                }
                Err(error) => {
                    self.store
                        .progress(id, progress.done, progress.total, now)?;
                    task = self.store.fail(id, error, now)?;
                }
            }
        }
        if let StopAction::Remove { delete_files } = action {
            task = self.remove(task, delete_files)?;
        }
        Ok(task)
    }

    fn persist_host_profiles(&mut self) -> anyhow::Result<()> {
        let profiles = self.driver.take_host_profiles();
        if !profiles.is_empty() {
            self.store.save_host_profiles(&profiles)?;
        }
        Ok(())
    }

    fn remove(&mut self, task: TaskRecord, delete_files: bool) -> anyhow::Result<TaskRecord> {
        let now = self.clock.unix_millis();
        if delete_files && !self.store.owns_destination(task.id)? {
            anyhow::bail!("the destination is no longer owned by this task");
        }
        let _lease = if delete_files {
            Some(crate::files::DestinationLease::acquire(
                &task.destination(),
            )?)
        } else {
            None
        };
        let removed = if task.state == TaskState::Removed {
            task
        } else {
            self.store.transition(task.id, TaskState::Removed, now)?
        };
        self.secret_retry_at = std::time::Instant::now();
        if !delete_files {
            return Ok(removed);
        }
        // Marking the task removed first prevents automatic restart after a crash.
        let mut paths = Vec::new();
        if removed.previous_state == Some(TaskState::Completed)
            || crate::files::recover_verified_replacement(
                &removed.destination(),
                &removed.source,
                None,
                removed.replacement.map(|replacement| replacement.id),
                &|| false,
            )?
            .is_some()
        {
            paths.push(removed.destination());
        }
        for suffix in [".odpart", ".odpart.json", crate::files::RECEIPT_SUFFIX] {
            let mut path = removed.destination().into_os_string();
            path.push(suffix);
            paths.push(PathBuf::from(path));
        }
        for path in paths {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(replacement) = removed.replacement {
            crate::files::replacement::acknowledge(&removed.destination(), replacement.id)?;
        }
        self.store.forget_removed_files(removed.id, now)
    }
}

fn task_response(task: &TaskRecord) -> Response {
    Response::Task {
        task: Box::new(task.snapshot()),
    }
}

#[cfg(test)]
mod tests;
