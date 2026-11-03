//! Keychain work completes off the controller; only this thread attaches references.

use super::*;
use crate::model::NewTask;
use crate::secrets::{
    LoginVersion, RequestHeaders, SealedHeaders, SecretError, SecretId, SiteLoginInput,
    normalize_prefix, seal_headers,
};

pub(super) enum PreparedSecret {
    Written,
    Headers(Box<SealedHeaders>),
    Deleted,
}

enum PendingAction {
    Add(Box<NewTask>),
    Headers {
        id: TaskId,
        revision: u64,
    },
    Login {
        prefix: String,
        username: String,
        expected: LoginExpectation,
    },
    ProxyLogin {
        endpoint: String,
        username: String,
        expected: LoginExpectation,
    },
    Delete,
}

#[derive(Clone, Copy)]
pub(super) enum LoginExpectation {
    Any,
    Unchanged(Option<LoginVersion>),
}

impl LoginExpectation {
    fn matches(self, current: Option<LoginVersion>) -> bool {
        match self {
            Self::Any => true,
            Self::Unchanged(expected) => {
                expected == current
                    && expected.is_none_or(|value| value.id > 0 && value.revision > 0)
            }
        }
    }
}

pub(super) struct PendingSecret {
    key: SecretId,
    action: PendingAction,
    reply: Option<Reply>,
}

impl PendingSecret {
    pub(super) fn is_task_update(&self) -> bool {
        matches!(self.action, PendingAction::Headers { .. })
    }
}

impl Controller {
    fn check_site_login(
        &self,
        prefix: &str,
        expected: LoginExpectation,
    ) -> Result<(), CommandError> {
        let current = self
            .store
            .site_logins()
            .map_err(|_| CommandError::Storage)?
            .into_iter()
            .find(|login| login.url_prefix == prefix)
            .map(|login| login.version());
        if expected.matches(current) {
            Ok(())
        } else {
            Err(CommandError::Conflict)
        }
    }

    fn check_proxy_login(
        &self,
        endpoint: &str,
        expected: LoginExpectation,
    ) -> Result<(), CommandError> {
        let current = self
            .store
            .proxy_logins()
            .map_err(|_| CommandError::Storage)?
            .into_iter()
            .find(|login| login.endpoint == endpoint)
            .map(|login| login.version());
        if expected.matches(current) {
            Ok(())
        } else {
            Err(CommandError::Conflict)
        }
    }

    fn proxy_endpoint_busy(&self, endpoint: &str) -> bool {
        self.pending_secrets.values().any(|job| matches!(&job.action, PendingAction::ProxyLogin { endpoint: pending, .. } if pending == endpoint))
    }

    pub(super) fn put_proxy_login(
        &mut self,
        mut input: crate::proxy::ProxyLoginInput,
        expected: LoginExpectation,
        reply: Reply,
    ) {
        let mut prepare = || -> Result<_, CommandError> {
            input.validate().map_err(|_| CommandError::InvalidRequest)?;
            input.endpoint = crate::proxy::normalize_endpoint(&input.endpoint)
                .map_err(|_| CommandError::InvalidRequest)?;
            if self.proxy_endpoint_busy(&input.endpoint) {
                return Err(CommandError::Conflict);
            }
            self.check_proxy_login(&input.endpoint, expected)?;
            self.prepare_secret()
        };
        let key = match prepare() {
            Ok(key) => key,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let store = self.secrets.clone();
        let work_key = key.clone();
        let handle = self.secret_jobs.spawn_blocking(move || {
            store.put(&work_key, input.password.expose().as_bytes())?;
            Ok(PreparedSecret::Written)
        });
        self.pending_secrets.insert(
            handle.id(),
            PendingSecret {
                key,
                action: PendingAction::ProxyLogin {
                    endpoint: input.endpoint,
                    username: input.username,
                    expected,
                },
                reply: Some(reply),
            },
        );
    }

    pub(super) fn remove_proxy_login(
        &mut self,
        id: i64,
        expected: Option<LoginVersion>,
        reply: Reply,
    ) {
        let mut prepare = || -> Result<_, CommandError> {
            if self.secret_jobs.len() >= 16 {
                return Err(CommandError::Conflict);
            }
            let login = self
                .store
                .proxy_logins()
                .map_err(|_| CommandError::Storage)?
                .into_iter()
                .find(|login| login.id == id)
                .ok_or(CommandError::NotFound)?;
            if self.proxy_endpoint_busy(&login.endpoint)
                || expected.is_some_and(|expected| expected != login.version())
            {
                return Err(CommandError::Conflict);
            }
            self.store
                .remove_proxy_login(id)
                .map_err(|_| CommandError::Storage)
        };
        match prepare() {
            Ok(key) => self.dispatch_delete(key, Some(reply)),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    pub(super) fn secret_task_busy(&self, id: TaskId) -> bool {
        self.pending_secrets.values().any(
            |job| matches!(job.action, PendingAction::Headers { id: pending, .. } if pending == id),
        )
    }

    fn secret_prefix_busy(&self, prefix: &str) -> bool {
        self.pending_secrets.values().any(|job| matches!(&job.action, PendingAction::Login { prefix: pending, .. } if pending == prefix))
    }

    fn prepare_secret(&mut self) -> Result<SecretId, CommandError> {
        if self.secret_jobs.len() >= 16 {
            return Err(CommandError::Conflict);
        }
        let key = SecretId::random().map_err(|_| CommandError::Credentials)?;
        self.store
            .register_secret(&key)
            .map_err(|_| CommandError::Storage)?;
        Ok(key)
    }

    pub(super) fn put_site_login(
        &mut self,
        mut input: SiteLoginInput,
        expected: LoginExpectation,
        reply: Reply,
    ) {
        let mut prepare = || -> Result<_, CommandError> {
            input.validate().map_err(|_| CommandError::InvalidRequest)?;
            input.url_prefix =
                normalize_prefix(&input.url_prefix).map_err(|_| CommandError::InvalidRequest)?;
            if self.secret_prefix_busy(&input.url_prefix) {
                return Err(CommandError::Conflict);
            }
            self.check_site_login(&input.url_prefix, expected)?;
            self.prepare_secret()
        };
        let key = match prepare() {
            Ok(key) => key,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let store = self.secrets.clone();
        let work_key = key.clone();
        let handle = self.secret_jobs.spawn_blocking(move || {
            store.put(&work_key, input.password.expose().as_bytes())?;
            Ok(PreparedSecret::Written)
        });
        self.pending_secrets.insert(
            handle.id(),
            PendingSecret {
                key,
                action: PendingAction::Login {
                    prefix: input.url_prefix,
                    username: input.username,
                    expected,
                },
                reply: Some(reply),
            },
        );
    }

    pub(super) fn add_with_request(&mut self, mut task: NewTask, reply: Reply) {
        let mut prepare = || -> Result<_, CommandError> {
            self.validate_category(task.category_id)?;
            let source = validate_source(&task.source).map_err(|_| CommandError::InvalidRequest)?;
            if !matches!(source.scheme(), "http" | "https") {
                return Err(CommandError::InvalidRequest);
            }
            crate::model::path_text(&task.save_dir).map_err(|_| CommandError::InvalidRequest)?;
            task.headers
                .validate()
                .map_err(|_| CommandError::InvalidRequest)?;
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
            Ok((source, self.prepare_secret()?))
        };
        let (source, key) = match prepare() {
            Ok(value) => value,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let headers = std::mem::take(&mut task.headers);
        self.dispatch_headers(
            source,
            headers,
            key,
            PendingAction::Add(Box::new(task)),
            reply,
        );
    }

    pub(super) fn set_request_headers(
        &mut self,
        id: TaskId,
        headers: RequestHeaders,
        reply: Reply,
    ) {
        let prepare = || -> Result<_, CommandError> {
            headers
                .validate()
                .map_err(|_| CommandError::InvalidRequest)?;
            let task = self.find(id)?;
            if self.secret_task_busy(id)
                || !matches!(
                    task.state,
                    TaskState::Paused | TaskState::Failed | TaskState::Queued
                )
            {
                return Err(CommandError::Conflict);
            }
            let source = validate_source(&task.source).map_err(|_| CommandError::Storage)?;
            if !headers.is_empty() && !matches!(source.scheme(), "http" | "https") {
                return Err(CommandError::InvalidRequest);
            }
            Ok((task, source))
        };
        let (task, source) = match prepare() {
            Ok(task) => task,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if headers.is_empty() {
            let result = self
                .store
                .replace_headers(id, None, self.clock.unix_millis())
                .map_err(|_| CommandError::Storage)
                .map(|task| {
                    self.changed(&task);
                    task_response(&task)
                });
            self.secret_retry_at = std::time::Instant::now();
            let _ = reply.send(result);
            return;
        }
        let key = match self.prepare_secret() {
            Ok(key) => key,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        self.dispatch_headers(
            source,
            headers,
            key,
            PendingAction::Headers {
                id,
                revision: task.revision,
            },
            reply,
        );
    }

    fn dispatch_headers(
        &mut self,
        source: url::Url,
        headers: RequestHeaders,
        key: SecretId,
        action: PendingAction,
        reply: Reply,
    ) {
        let store = self.secrets.clone();
        let work_key = key.clone();
        let handle = self.secret_jobs.spawn_blocking(move || {
            seal_headers(store.as_ref(), work_key, &source, &headers)
                .map(|sealed| PreparedSecret::Headers(Box::new(sealed)))
        });
        self.pending_secrets.insert(
            handle.id(),
            PendingSecret {
                key,
                action,
                reply: Some(reply),
            },
        );
    }

    pub(super) fn remove_site_login(
        &mut self,
        id: i64,
        expected: Option<LoginVersion>,
        reply: Reply,
    ) {
        let mut prepare = || -> Result<_, CommandError> {
            if self.secret_jobs.len() >= 16 {
                return Err(CommandError::Conflict);
            }
            let login = self
                .store
                .site_logins()
                .map_err(|_| CommandError::Storage)?
                .into_iter()
                .find(|login| login.id == id)
                .ok_or(CommandError::NotFound)?;
            if self.secret_prefix_busy(&login.url_prefix)
                || expected.is_some_and(|expected| expected != login.version())
            {
                return Err(CommandError::Conflict);
            }
            self.store
                .remove_site_login(id)
                .map_err(|_| CommandError::Storage)
        };
        match prepare() {
            Ok(key) => self.dispatch_delete(key, Some(reply)),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn dispatch_delete(&mut self, key: SecretId, reply: Option<Reply>) {
        let store = self.secrets.clone();
        let work_key = key.clone();
        let handle = self.secret_jobs.spawn_blocking(move || {
            store.delete(&work_key)?;
            Ok(PreparedSecret::Deleted)
        });
        self.pending_secrets.insert(
            handle.id(),
            PendingSecret {
                key,
                action: PendingAction::Delete,
                reply,
            },
        );
    }

    pub(super) fn schedule_secret_cleanup(&mut self) -> anyhow::Result<()> {
        if std::time::Instant::now() < self.secret_retry_at {
            return Ok(());
        }
        self.secret_retry_at = std::time::Instant::now() + Duration::from_secs(30);
        for key in self.store.pending_secret_cleanup()? {
            if self.secret_jobs.len() >= 16 {
                break;
            }
            if !self.pending_secrets.values().any(|job| job.key == key) {
                self.dispatch_delete(key, None);
            }
        }
        Ok(())
    }

    pub(super) fn secret_finished(
        &mut self,
        joined: Result<(Id, Result<PreparedSecret, SecretError>), JoinError>,
    ) {
        let (id, result) = match joined {
            Ok(joined) => joined,
            Err(error) => (error.id(), Err(SecretError::Unavailable)),
        };
        let Some(pending) = self.pending_secrets.remove(&id) else {
            return;
        };
        let was_delete = matches!(pending.action, PendingAction::Delete);
        let succeeded = result.is_ok();
        let result = if self.stopping && !was_delete {
            Err(CommandError::Unavailable)
        } else {
            result
                .map_err(|_| CommandError::Credentials)
                .and_then(|prepared| self.attach_secret(&pending, prepared))
        };
        if !was_delete || succeeded {
            self.secret_retry_at = std::time::Instant::now();
        }
        if let Some(reply) = pending.reply {
            let _ = reply.send(result);
        }
    }

    fn attach_secret(
        &mut self,
        pending: &PendingSecret,
        prepared: PreparedSecret,
    ) -> CommandResult {
        let now = self.clock.unix_millis();
        match (&pending.action, prepared) {
            (PendingAction::Add(task), PreparedSecret::Headers(sealed)) => {
                let task = self
                    .store
                    .add_with_headers((**task).clone(), &sealed, now)
                    .map_err(|_| CommandError::Storage)?;
                self.emit(Event::TaskAdded {
                    task: Box::new(task.snapshot()),
                });
                Ok(task_response(&task))
            }
            (PendingAction::Headers { id, revision }, PreparedSecret::Headers(sealed)) => {
                let before = self.find(*id)?;
                if before.revision != *revision {
                    return Err(CommandError::Conflict);
                }
                let task = self
                    .store
                    .replace_headers(*id, Some(&sealed), now)
                    .map_err(|_| CommandError::Storage)?;
                self.changed(&task);
                Ok(task_response(&task))
            }
            (
                PendingAction::Login {
                    prefix,
                    username,
                    expected,
                },
                PreparedSecret::Written,
            ) => {
                self.check_site_login(prefix, *expected)?;
                let login = self
                    .store
                    .put_site_login(prefix, username, &pending.key)
                    .map_err(|_| CommandError::Storage)?;
                Ok(Response::SiteLogin { login })
            }
            (
                PendingAction::ProxyLogin {
                    endpoint,
                    username,
                    expected,
                },
                PreparedSecret::Written,
            ) => {
                self.check_proxy_login(endpoint, *expected)?;
                let login = self
                    .store
                    .put_proxy_login(endpoint, username, &pending.key)
                    .map_err(|_| CommandError::Storage)?;
                Ok(Response::ProxyLogin { login })
            }
            (PendingAction::Delete, PreparedSecret::Deleted) => {
                self.store
                    .acknowledge_secret_cleanup(&pending.key)
                    .map_err(|_| CommandError::Storage)?;
                Ok(Response::Ack)
            }
            _ => Err(CommandError::Storage),
        }
    }
}
