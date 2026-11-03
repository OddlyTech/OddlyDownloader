//! Persistent task data and transport-safe snapshots.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::redact_source;

pub type TaskId = i64;

/// Known failures are shared by drivers and storage; arbitrary server text is never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskFailure {
    Network,
    Io,
    DestinationExists,
    DestinationBusy,
    InsufficientSpace,
    AddressExpired,
    SourceMismatch,
    ChecksumMismatch,
    OriginMark,
    Credentials,
    Authentication,
    ProxyAuthentication,
    UnsupportedProxy,
    Interrupted,
}

impl TaskFailure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Network => "transfer_failed",
            Self::Io => "io_error",
            Self::DestinationExists => "destination_exists",
            Self::DestinationBusy => "destination_busy",
            Self::InsufficientSpace => "insufficient_space",
            Self::AddressExpired => "address_expired",
            Self::SourceMismatch => "source_mismatch",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::OriginMark => "origin_mark_failed",
            Self::Credentials => "credentials_unavailable",
            Self::Authentication => "authentication_failed",
            Self::ProxyAuthentication => "proxy_authentication_failed",
            Self::UnsupportedProxy => "proxy_unsupported",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Running,
    Pausing,
    Paused,
    Completed,
    Failed,
    Removed,
}

impl TaskState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Removed => "removed",
        }
    }

    pub const fn can_transition_to(self, next: Self) -> bool {
        use TaskState::*;
        matches!(
            (self, next),
            (Queued, Running | Paused | Removed)
                | (Running, Pausing | Completed | Failed)
                | (Pausing, Paused | Completed | Failed)
                | (Paused | Failed, Queued | Removed)
                | (Completed, Removed)
                | (Removed, Paused | Completed)
        )
    }
}

impl FromStr for TaskState {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "pausing" => Ok(Self::Pausing),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "removed" => Ok(Self::Removed),
            _ => Err(ValidationError::State),
        }
    }
}

const fn default_retries() -> u32 {
    5
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Allocation {
    #[default]
    Sparse,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOptions {
    /// None selects adaptive connection management.
    #[serde(default)]
    pub connections: Option<usize>,
    #[serde(default = "default_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub no_proxy: bool,
    #[serde(default)]
    pub proxy: crate::proxy::ProxyConfig,
    #[serde(default)]
    pub allocation: Allocation,
    #[serde(default)]
    pub checksum: Option<crate::checksum::Checksum>,
}

impl Default for TaskOptions {
    fn default() -> Self {
        Self {
            connections: None,
            max_retries: default_retries(),
            no_proxy: false,
            proxy: crate::proxy::ProxyConfig::default(),
            allocation: Allocation::default(),
            checksum: None,
        }
    }
}

impl TaskOptions {
    pub fn effective_proxy(&self) -> crate::proxy::ProxyConfig {
        if self.no_proxy {
            crate::proxy::ProxyConfig::Direct
        } else {
            self.proxy.clone()
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        self.proxy
            .validate()
            .map_err(|_| ValidationError::Options)?;
        if let Some(checksum) = &self.checksum {
            checksum.validate().map_err(|_| ValidationError::Checksum)?;
        }
        if self
            .connections
            .is_some_and(|count| !(1..=32).contains(&count))
            || self.max_retries > 20
        {
            return Err(ValidationError::Options);
        }
        Ok(())
    }
}

const fn start_immediately() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
pub struct NewTask {
    #[serde(default)]
    pub interactive_name: bool,
    pub source: String,
    pub save_dir: PathBuf,
    #[serde(default)]
    pub category_id: Option<i64>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub options: Option<TaskOptions>,
    #[serde(default)]
    pub headers: crate::secrets::RequestHeaders,
    #[serde(default = "start_immediately")]
    pub start: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SourceUpdate {
    pub source: String,
    #[serde(default = "start_immediately")]
    pub start: bool,
}

impl fmt::Debug for SourceUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceUpdate")
            .field("source", &redact_source(&self.source))
            .field("start", &self.start)
            .finish()
    }
}

impl fmt::Debug for NewTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewTask")
            .field("source", &redact_source(&self.source))
            .field("save_dir", &self.save_dir)
            .field("category_id", &self.category_id)
            .field("file_name", &self.file_name)
            .field("options", &self.options)
            .field("headers", &self.headers)
            .field("start", &self.start)
            .field("interactive_name", &self.interactive_name)
            .finish()
    }
}

/// The original source is private to persistence and the download driver.
#[derive(Clone)]
pub struct TaskRecord {
    pub id: TaskId,
    pub source: String,
    pub save_dir: PathBuf,
    pub file_name: String,
    pub state: TaskState,
    pub category_id: i64,
    pub category_auto: bool,
    pub queue_id: i64,
    pub queue_pos: i64,
    pub total_bytes: Option<u64>,
    pub done_bytes: u64,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub previous_state: Option<TaskState>,
    pub error_code: Option<String>,
    pub revision: u64,
    pub options: TaskOptions,
    pub source_refreshed: bool,
    /// Explicit, migrated or already negotiated names stay stable across restarts.
    pub name_resolved: bool,
    pub interactive_name: bool,
    pub has_request_headers: bool,
    /// Explicitly adopted checkpoints must never be silently discarded.
    pub resume_only: bool,
    pub replacement: Option<crate::files::replacement::Replacement>,
}

impl TaskRecord {
    pub fn destination(&self) -> PathBuf {
        self.save_dir.join(&self.file_name)
    }

    pub fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            id: self.id,
            source: redact_source(&self.source),
            save_dir: self.save_dir.clone(),
            file_name: self.file_name.clone(),
            state: self.state,
            category_id: self.category_id,
            queue_id: self.queue_id,
            total_bytes: self.total_bytes,
            done_bytes: self.done_bytes,
            created_at: self.created_at,
            finished_at: self.finished_at,
            error_code: self.error_code.clone(),
            revision: self.revision,
            options: self.options.clone(),
            has_request_headers: self.has_request_headers,
        }
    }
}

impl fmt::Debug for TaskRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.snapshot().fmt(f)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub id: TaskId,
    pub source: String,
    pub save_dir: PathBuf,
    pub file_name: String,
    pub state: TaskState,
    pub category_id: i64,
    pub queue_id: i64,
    pub total_bytes: Option<u64>,
    pub done_bytes: u64,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub error_code: Option<String>,
    pub revision: u64,
    pub options: TaskOptions,
    #[serde(default)]
    pub has_request_headers: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    #[error("invalid or unsupported download source")]
    Source,
    #[error("URL credentials must be supplied through the credential manager")]
    UrlCredentials,
    #[error("invalid connection or retry settings")]
    Options,
    #[error("invalid expected checksum")]
    Checksum,
    #[error("invalid task state")]
    State,
    #[error("invalid download directory")]
    Directory,
}

pub fn validate_source(source: &str) -> Result<Url, ValidationError> {
    if source.len() > 16 * 1024 || source.chars().any(char::is_control) {
        return Err(ValidationError::Source);
    }
    let mut url = Url::parse(source).map_err(|_| ValidationError::Source)?;
    if !matches!(url.scheme(), "http" | "https" | "ftp" | "ftps") || url.host_str().is_none() {
        return Err(ValidationError::Source);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ValidationError::UrlCredentials);
    }
    if matches!(url.scheme(), "ftp" | "ftps") {
        let path = percent_encoding::percent_decode_str(url.path())
            .decode_utf8()
            .map_err(|_| ValidationError::Source)?;
        if url.query().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
            || path.is_empty()
            || path.chars().any(char::is_control)
        {
            return Err(ValidationError::Source);
        }
        let host = url::Host::parse(url.host_str().ok_or(ValidationError::Source)?)
            .map_err(|_| ValidationError::Source)?
            .to_string();
        url.set_host(Some(&host))
            .map_err(|_| ValidationError::Source)?;
    }
    Ok(url)
}

pub fn path_text(path: &Path) -> Result<&str, ValidationError> {
    path.to_str()
        .filter(|value| !value.is_empty() && !value.contains('\0'))
        .ok_or(ValidationError::Directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_options_and_new_task_load_with_defaults() {
        let options: TaskOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(options, TaskOptions::default());
        assert!(!options.no_proxy);
        assert_eq!(options.proxy, crate::proxy::ProxyConfig::System);
        let legacy: TaskOptions = serde_json::from_str(r#"{"no_proxy":true}"#).unwrap();
        assert_eq!(legacy.effective_proxy(), crate::proxy::ProxyConfig::Direct);
        assert_eq!(options.allocation, Allocation::Sparse);
        assert_eq!(options.checksum, None);
        let task: NewTask = serde_json::from_str(
            r#"{"source":"https://example.test/file","save_dir":"downloads"}"#,
        )
        .unwrap();
        assert!(task.start);
        assert!(!task.interactive_name);
        assert_eq!(task.options, None);
        assert!(task.headers.is_empty());
        assert_eq!(task.category_id, None);
        let update: SourceUpdate =
            serde_json::from_str(r#"{"source":"https://example.test/new?token=secret"}"#).unwrap();
        assert!(update.start);
        assert!(!format!("{update:?}").contains("secret"));
    }

    #[test]
    fn credentials_and_secrets_are_never_in_validation_or_debug() {
        let source = "https://alice:password@example.test/file?token=secret";
        let error = validate_source(source).unwrap_err();
        assert!(!format!("{error:?} {error}").contains("password"));
        let task = NewTask {
            interactive_name: false,
            category_id: None,
            source: source.into(),
            save_dir: PathBuf::from("downloads"),
            file_name: None,
            options: None,
            headers: Default::default(),
            start: false,
        };
        assert!(!format!("{task:?}").contains("secret"));
        assert!(!format!("{task:?}").contains("alice"));
        assert!(!format!("{task:?}").contains("password"));
    }

    #[test]
    fn terminal_and_running_states_require_explicit_transitions() {
        assert!(!TaskState::Completed.can_transition_to(TaskState::Running));
        assert!(!TaskState::Running.can_transition_to(TaskState::Removed));
        assert!(TaskState::Running.can_transition_to(TaskState::Pausing));
        assert!(TaskState::Pausing.can_transition_to(TaskState::Completed));
        assert!(TaskState::Removed.can_transition_to(TaskState::Paused));
    }
}
