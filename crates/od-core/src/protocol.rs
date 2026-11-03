//! Versioned commands and redacted events shared by all front ends.

use serde::{Deserialize, Serialize};

use crate::model::{NewTask, SourceUpdate, TaskId, TaskSnapshot};
use crate::settings::Settings;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Handled by the local transport; the first event is a complete snapshot.
    Subscribe,
    /// Opts into response-name prompts; ordinary subscribers keep their event set.
    SubscribeInteractive,
    ChooseResponseName {
        id: TaskId,
        nonce: [u8; 16],
        choice: Option<crate::creation::CreationChoice>,
        #[serde(default)]
        remember_numbering: bool,
    },
    ShowWindow,
    ProbeSource {
        request: crate::preview::ProbeRequest,
    },
    AddTask {
        task: NewTask,
    },
    CreateTask {
        task: NewTask,
        #[serde(default)]
        choice: crate::creation::CreationChoice,
        #[serde(default)]
        remember_numbering: bool,
    },
    List {
        #[serde(default)]
        include_removed: bool,
    },
    Info {
        id: TaskId,
    },
    /// Resolves a completed file only while the task and its path ownership still match.
    ResolveTaskFile {
        id: TaskId,
        revision: u64,
    },
    Start {
        id: TaskId,
    },
    RefreshSource {
        id: TaskId,
        update: SourceUpdate,
    },
    StartQueue {
        queue_id: i64,
    },
    Pause {
        id: TaskId,
    },
    Remove {
        id: TaskId,
        #[serde(default)]
        delete_files: bool,
    },
    Restore {
        id: TaskId,
    },
    GetSettings,
    ListSiteLogins,
    ListProxyLogins,
    PutProxyLogin {
        login: crate::proxy::ProxyLoginInput,
    },
    PutProxyLoginIfUnchanged {
        login: crate::proxy::ProxyLoginInput,
        expected: Option<crate::secrets::LoginVersion>,
    },
    RemoveProxyLogin {
        id: i64,
    },
    RemoveProxyLoginIfUnchanged {
        expected: crate::secrets::LoginVersion,
    },
    PutSiteLogin {
        login: crate::secrets::SiteLoginInput,
    },
    PutSiteLoginIfUnchanged {
        login: crate::secrets::SiteLoginInput,
        expected: Option<crate::secrets::LoginVersion>,
    },
    RemoveSiteLogin {
        id: i64,
    },
    RemoveSiteLoginIfUnchanged {
        expected: crate::secrets::LoginVersion,
    },
    SetRequestHeaders {
        id: TaskId,
        headers: crate::secrets::RequestHeaders,
    },
    UpdateSettings {
        settings: Settings,
    },
    UpdateSettingsIfUnchanged {
        settings: Settings,
        expected: Box<Settings>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Subscribed,
    ResponseNamePending {
        prompt: Box<crate::creation::ResponseNamePrompt>,
    },
    NameConflict {
        conflict: crate::creation::NameConflict,
    },
    SourcePreview {
        preview: crate::preview::SourcePreview,
    },
    Task {
        task: Box<TaskSnapshot>,
    },
    Tasks {
        tasks: Vec<TaskSnapshot>,
    },
    TaskFile {
        id: TaskId,
        revision: u64,
        path: std::path::PathBuf,
    },
    Settings {
        settings: Settings,
    },
    SiteLogin {
        login: crate::secrets::SiteLogin,
    },
    SiteLogins {
        logins: Vec<crate::secrets::SiteLogin>,
        pending_cleanup: usize,
    },
    ProxyLogin {
        login: crate::proxy::ProxyLogin,
    },
    ProxyLogins {
        logins: Vec<crate::proxy::ProxyLogin>,
        pending_cleanup: usize,
    },
    Ack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ResponseNameRequested {
        prompt: Box<crate::creation::ResponseNamePrompt>,
    },
    ResponseNameEnded {
        id: TaskId,
        nonce: [u8; 16],
    },
    ShowWindow,
    EngineStopped {
        clean: bool,
    },
    Snapshot {
        tasks: Vec<TaskSnapshot>,
        settings: Settings,
    },
    TaskAdded {
        task: Box<TaskSnapshot>,
    },
    TaskChanged {
        task: Box<TaskSnapshot>,
    },
    SettingsChanged {
        settings: Settings,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum CommandError {
    #[error("engine is unavailable")]
    Unavailable,
    #[error("invalid command")]
    InvalidRequest,
    #[error("source inspection failed")]
    ProbeFailed { failure: crate::model::TaskFailure },
    #[error("task not found")]
    NotFound,
    #[error("command conflicts with the current task state")]
    Conflict,
    #[error("local storage operation failed")]
    Storage,
    #[error("system credential operation failed")]
    Credentials,
    #[error("incompatible protocol version")]
    Version,
}

pub type CommandResult = Result<Response, CommandError>;

#[derive(Debug, Serialize, Deserialize)]
pub struct CommandEnvelope {
    pub v: u16,
    pub command: Command,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReplyEnvelope {
    pub v: u16,
    pub result: CommandResult,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub v: u16,
    pub event: Event,
}
