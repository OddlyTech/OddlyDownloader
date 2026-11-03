//! Persistent task commands; all operations go through the controller.

use std::io::Write as _;
use std::path::PathBuf;

use anyhow::bail;
use clap::Args;
use od_core::model::{Allocation, NewTask, TaskOptions};
use od_core::protocol::{Command, Response};
use od_core::settings::{AppPaths, Settings};

#[derive(Args)]
pub struct AddArgs {
    pub source: String,
    #[arg(long)]
    pub dir: Option<PathBuf>,
    #[arg(long)]
    pub name: Option<String>,
    /// Save the task paused, without starting a transfer.
    #[arg(long)]
    pub queued: bool,
    #[arg(long)]
    pub connections: Option<usize>,
    #[arg(long)]
    pub retries: Option<u32>,
    #[arg(long, conflicts_with = "proxy")]
    pub no_proxy: bool,
    /// Use system, direct, or an HTTP/HTTPS/SOCKS5 proxy URL without credentials.
    #[arg(long)]
    pub proxy: Option<String>,
    /// File allocation strategy; omitted values inherit the current settings.
    #[arg(long, value_enum)]
    pub allocation: Option<AllocationArg>,
    /// Verify the completed file: md5:<hex>, sha1:<hex> or sha256:<hex>.
    #[arg(long)]
    pub checksum: Option<od_core::checksum::Checksum>,
    #[command(flatten)]
    pub headers: crate::credentials::HeaderInput,
}

#[derive(Args)]
pub struct RefreshArgs {
    pub id: i64,
    pub source: String,
    /// Save the new source without immediately resuming the task.
    #[arg(long)]
    pub paused: bool,
}

impl std::fmt::Debug for RefreshArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshArgs")
            .field("id", &self.id)
            .field("source", &od_core::redact_source(&self.source))
            .field("paused", &self.paused)
            .finish()
    }
}

pub async fn refresh(paths: &AppPaths, args: RefreshArgs, auto_start: bool) -> anyhow::Result<()> {
    od_core::model::validate_source(&args.source)?;
    send(
        paths,
        Command::RefreshSource {
            id: args.id,
            update: od_core::model::SourceUpdate {
                source: args.source,
                start: !args.paused,
            },
        },
        auto_start,
    )
    .await
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum AllocationArg {
    Sparse,
    Full,
}

impl From<AllocationArg> for Allocation {
    fn from(value: AllocationArg) -> Self {
        match value {
            AllocationArg::Sparse => Self::Sparse,
            AllocationArg::Full => Self::Full,
        }
    }
}

impl std::fmt::Debug for AddArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddArgs")
            .field("source", &od_core::redact_source(&self.source))
            .field("dir", &self.dir)
            .field("name", &self.name)
            .field("queued", &self.queued)
            .field("connections", &self.connections)
            .field("retries", &self.retries)
            .field("no_proxy", &self.no_proxy)
            .field("allocation", &self.allocation)
            .field("checksum", &self.checksum)
            .finish()
    }
}

#[derive(Args)]
pub struct SettingsArgs {
    /// Default for newly added tasks: system, direct, or a proxy URL.
    #[arg(long)]
    pub proxy: Option<String>,
    #[arg(long, value_parser = ["zh-CN", "en-US", "zh-TW", "ja-JP"])]
    pub locale: Option<String>,
    #[arg(long)]
    pub download_dir: Option<PathBuf>,
    #[arg(long)]
    pub max_parallel: Option<usize>,
    /// Set a fixed default count; zero restores automatic selection.
    #[arg(long)]
    pub connections: Option<usize>,
    #[arg(long)]
    pub retries: Option<u32>,
    #[arg(long, value_enum)]
    pub allocation: Option<AllocationArg>,
}

impl std::fmt::Debug for SettingsArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsArgs")
            .field("proxy", &self.proxy.as_deref().map(od_core::redact_source))
            .field("locale", &self.locale)
            .field("download_dir", &self.download_dir)
            .field("max_parallel", &self.max_parallel)
            .field("connections", &self.connections)
            .field("retries", &self.retries)
            .field("allocation", &self.allocation)
            .finish()
    }
}

pub async fn add(paths: &AppPaths, args: AddArgs, auto_start: bool) -> anyhow::Result<()> {
    print(&create(paths, args, auto_start).await?)
}

async fn create(paths: &AppPaths, args: AddArgs, auto_start: bool) -> anyhow::Result<Response> {
    od_core::model::validate_source(&args.source)?;
    let headers = args.headers.read()?;
    let settings = current_settings(paths, auto_start).await?;
    let directory = match args.dir {
        Some(path) => std::path::absolute(path)?,
        None => paths.default_download_dir(&settings)?,
    };
    let options = TaskOptions {
        connections: args.connections.or(settings.connections),
        max_retries: args.retries.unwrap_or(settings.max_retries),
        no_proxy: args.no_proxy,
        proxy: match args.proxy {
            Some(value) => od_core::proxy::ProxyConfig::parse(&value)?,
            None => settings.proxy.clone(),
        },
        allocation: args
            .allocation
            .map(Allocation::from)
            .unwrap_or(settings.allocation),
        checksum: args.checksum,
    };
    options.validate()?;
    crate::service::request(
        paths,
        Command::AddTask {
            task: NewTask {
                interactive_name: false,
                category_id: None,
                source: args.source,
                save_dir: directory,
                file_name: args.name,
                options: Some(options),
                headers,
                start: !args.queued,
            },
        },
        auto_start,
    )
    .await
}

pub async fn idm(
    paths: &AppPaths,
    invocation: od_core::cli::IdmInvocation,
    auto_start: bool,
) -> anyhow::Result<()> {
    let mut response = None;
    if let Some(source) = invocation.source {
        response = Some(
            create(
                paths,
                AddArgs {
                    source,
                    dir: invocation.directory,
                    name: invocation.file_name,
                    queued: invocation.queued,
                    connections: None,
                    retries: None,
                    no_proxy: false,
                    proxy: None,
                    allocation: None,
                    checksum: None,
                    headers: Default::default(),
                },
                auto_start,
            )
            .await?,
        );
    }
    if invocation.start_queue {
        response = Some(
            crate::service::request(paths, Command::StartQueue { queue_id: 1 }, auto_start).await?,
        );
    }
    if !invocation.silent
        && let Some(response) = response
    {
        print(&response)?;
    }
    Ok(())
}

pub async fn settings(
    paths: &AppPaths,
    args: SettingsArgs,
    auto_start: bool,
) -> anyhow::Result<()> {
    let mut settings = current_settings(paths, auto_start).await?;
    let changed = args.locale.is_some()
        || args.download_dir.is_some()
        || args.max_parallel.is_some()
        || args.connections.is_some()
        || args.retries.is_some()
        || args.allocation.is_some()
        || args.proxy.is_some();
    if let Some(proxy) = args.proxy {
        settings.proxy = od_core::proxy::ProxyConfig::parse(&proxy)?;
    }
    if let Some(locale) = args.locale {
        settings.locale = locale;
    }
    if let Some(directory) = args.download_dir {
        settings.download_dir = Some(std::path::absolute(directory)?);
    }
    if let Some(count) = args.max_parallel {
        settings.max_parallel = count;
    }
    if let Some(count) = args.connections {
        settings.connections = (count != 0).then_some(count);
    }
    if let Some(retries) = args.retries {
        settings.max_retries = retries;
    }
    if let Some(allocation) = args.allocation {
        settings.allocation = allocation.into();
    }
    settings.validate()?;
    if changed {
        send(paths, Command::UpdateSettings { settings }, auto_start).await
    } else {
        print(&Response::Settings { settings })
    }
}

async fn current_settings(paths: &AppPaths, auto_start: bool) -> anyhow::Result<Settings> {
    match crate::service::request(paths, Command::GetSettings, auto_start).await? {
        Response::Settings { settings } => Ok(settings),
        _ => bail!("engine returned an unexpected response"),
    }
}

pub async fn send(paths: &AppPaths, command: Command, auto_start: bool) -> anyhow::Result<()> {
    print(&crate::service::request(paths, command, auto_start).await?)
}

fn print(response: &Response) -> anyhow::Result<()> {
    let mut output = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, response)?;
    writeln!(output)?;
    Ok(())
}
