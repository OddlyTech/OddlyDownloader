//! Headless command-line front end, used by tests, scripts and CI smoke runs.

mod bt;
mod credentials;
mod http;
mod managed;
mod service;

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use od_bt::trackers;
use od_core::protocol::Command as EngineCommand;
use od_core::settings::AppPaths;
use tracing_subscriber::prelude::*;

#[derive(Debug, Parser)]
#[command(
    name = "od-cli",
    version,
    about = "OddlyDownloader command-line interface"
)]
struct Cli {
    /// Use an isolated data/settings directory, including the local engine endpoint.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[arg(long, global = true, hide = true)]
    settings_file: Option<PathBuf>,
    /// Fail if no engine is running instead of starting one.
    #[arg(long, global = true)]
    no_start: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print build information, or inspect a persistent task by ID.
    Info { id: Option<i64> },
    /// Add a persistent HTTP or FTP task and start downloading in the background.
    Add(managed::AddArgs),
    /// List persistent tasks.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Pause a task and wait for its pending writes.
    Pause { id: i64 },
    /// Start or resume a persistent task.
    Resume { id: i64 },
    /// Replace an expired URL, retaining partial bytes until the new source is verified.
    Refresh(managed::RefreshArgs),
    /// Resume paused and failed entries in a queue (default queue: 1).
    StartQueue {
        #[arg(default_value_t = 1)]
        queue_id: i64,
    },
    #[command(skip)]
    Idm(od_core::cli::IdmInvocation),
    /// Move a task to the recycle bin; keep files unless explicitly requested.
    Remove {
        id: i64,
        #[arg(long)]
        delete_files: bool,
    },
    /// Restore a task from the recycle bin.
    Restore { id: i64 },
    /// Read or update persistent settings.
    Settings(managed::SettingsArgs),
    /// Manage site logins in the system credential store.
    Login {
        #[command(subcommand)]
        command: credentials::LoginCommand,
    },
    /// Replace or clear encrypted request headers for an inactive task.
    Headers(credentials::HeadersArgs),
    /// Manage credentials that are sent only to a configured proxy.
    ProxyLogin {
        #[command(subcommand)]
        command: credentials::ProxyLoginCommand,
    },
    /// Gracefully stop the background engine.
    #[command(alias = "stop")]
    Shutdown,
    #[command(hide = true)]
    Daemon,
    /// Download or resume one HTTP URL (P0 experiment; no task database).
    Http(http::DownloadArgs),
    /// Compare one and eight connections against a loopback fixture.
    HttpBench(http::BenchArgs),
    /// Fetch the default tracker subscriptions and report their results.
    Trackers,
    /// Benchmark magnet resolution and download speed (P0 experiment).
    BtBench(bt::BenchArgs),
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                    metadata.target().starts_with("od_")
                })),
        )
        .init();
    let cli = parse_arguments(std::env::args_os().collect()).unwrap_or_else(|error| error.exit());
    let paths = || -> anyhow::Result<AppPaths> {
        let mut paths = match cli.data_dir.as_deref() {
            Some(path) => AppPaths::in_directory(path)?,
            None => AppPaths::discover()?,
        };
        if let Some(path) = &cli.settings_file {
            paths.settings_file = std::path::absolute(path)?;
        }
        Ok(paths)
    };
    let auto_start = !cli.no_start;
    match cli.command {
        Command::Info { id: None } => {
            println!("od-cli {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Info { id: Some(id) } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::Info { id },
            auto_start,
        )),
        Command::Add(args) => runtime()?.block_on(managed::add(&paths()?, args, auto_start)),
        Command::List { all } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::List {
                include_removed: all,
            },
            auto_start,
        )),
        Command::Pause { id } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::Pause { id },
            auto_start,
        )),
        Command::Resume { id } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::Start { id },
            auto_start,
        )),
        Command::Refresh(args) => {
            runtime()?.block_on(managed::refresh(&paths()?, args, auto_start))
        }
        Command::StartQueue { queue_id } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::StartQueue { queue_id },
            auto_start,
        )),
        Command::Idm(invocation) => {
            runtime()?.block_on(managed::idm(&paths()?, invocation, auto_start))
        }
        Command::Remove { id, delete_files } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::Remove { id, delete_files },
            auto_start,
        )),
        Command::Restore { id } => runtime()?.block_on(managed::send(
            &paths()?,
            EngineCommand::Restore { id },
            auto_start,
        )),
        Command::Settings(args) => {
            runtime()?.block_on(managed::settings(&paths()?, args, auto_start))
        }
        Command::Login { command } => {
            runtime()?.block_on(credentials::login(&paths()?, command, auto_start))
        }
        Command::ProxyLogin { command } => {
            runtime()?.block_on(credentials::proxy_login(&paths()?, command, auto_start))
        }
        Command::Headers(args) => {
            runtime()?.block_on(credentials::headers(&paths()?, args, auto_start))
        }
        Command::Shutdown => {
            runtime()?.block_on(managed::send(&paths()?, EngineCommand::Shutdown, false))
        }
        Command::Daemon => runtime()?.block_on(service::serve(paths()?)),
        Command::Trackers => runtime()?.block_on(show_trackers()),
        Command::Http(args) => runtime()?.block_on(http::download(args)),
        Command::HttpBench(args) => runtime()?.block_on(http::benchmark(args)),
        Command::BtBench(args) => runtime()?.block_on(bt::benchmark(args)),
    }
}

fn parse_arguments(arguments: Vec<OsString>) -> Result<Cli, clap::Error> {
    let mut start = 1;
    while let Some(argument) = arguments.get(start).and_then(|value| value.to_str()) {
        if matches!(argument, "--data-dir" | "--settings-file") {
            start += 2;
        } else if argument == "--no-start"
            || argument.starts_with("--data-dir=")
            || argument.starts_with("--settings-file=")
        {
            start += 1;
        } else {
            break;
        }
    }
    if arguments
        .get(start)
        .is_some_and(|arg| od_core::cli::is_idm_switch(arg))
    {
        let invocation = od_core::cli::parse_idm(&arguments[start..])
            .map_err(|error| clap::Error::raw(clap::error::ErrorKind::ValueValidation, error))?;
        let mut globals = arguments[..start].to_vec();
        globals.push("info".into());
        let mut cli = Cli::try_parse_from(globals)?;
        cli.command = Command::Idm(invocation);
        Ok(cli)
    } else {
        Cli::try_parse_from(arguments)
    }
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("starting the async runtime")
}

async fn show_trackers() -> anyhow::Result<()> {
    let (merged, reports) =
        trackers::fetch_subscriptions(trackers::DEFAULT_SOURCES, Duration::from_secs(15)).await;
    for report in &reports {
        match &report.result {
            Ok(count) => println!("{count:>5}  {}", report.source),
            Err(error) => println!("ERROR  {}  ({error})", report.source),
        }
    }
    println!("{:>5}  merged, unique", merged.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn router_mapping_and_utp_require_an_explicit_listener() {
        for flag in ["--upnp", "--utp"] {
            assert!(Cli::try_parse_from(["od-cli", "bt-bench", "magnet:?xt=test", flag]).is_err());
        }
    }

    #[test]
    fn idm_arguments_coexist_with_global_options_and_modern_path_values() {
        let arguments = [
            "od-cli",
            "--data-dir",
            "a b",
            "--no-start",
            "/d",
            "https://example.test/file",
            "/a",
        ];
        let cli = parse_arguments(arguments.into_iter().map(OsString::from).collect()).unwrap();
        assert!(cli.no_start);
        assert_eq!(cli.data_dir, Some("a b".into()));
        assert!(matches!(cli.command, Command::Idm(args) if args.queued));
        let arguments = ["od-cli", "add", "https://example.test/file", "--dir", "/a"];
        let cli = parse_arguments(arguments.into_iter().map(OsString::from).collect()).unwrap();
        assert!(matches!(cli.command, Command::Add(args) if args.dir == Some("/a".into())));
    }
}
