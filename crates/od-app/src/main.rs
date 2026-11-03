//! Desktop composition root with explicit headless and validation entry points.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::bail;
use clap::Parser;
use od_core::cli::IdmInvocation;
use od_core::model::NewTask;
use od_core::protocol::{Command, Response};
use od_core::settings::{AppPaths, Settings};
use od_service::desktop::{DesktopSession, DesktopStartup};

#[derive(Parser)]
#[command(
    name = "oddlydownloader",
    version,
    about = "OddlyDownloader desktop and download service"
)]
struct Args {
    /// Add a download, or open the existing desktop when omitted.
    source: Option<String>,
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    queued: bool,
    #[arg(long)]
    start_queue: bool,
    /// Keep the new desktop in the tray, or do not raise an existing window.
    #[arg(long)]
    silent: bool,
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    settings_file: Option<PathBuf>,
    #[arg(long, value_parser = ["zh-CN", "en-US", "zh-TW", "ja-JP"])]
    locale: Option<String>,
    /// Save progress and quit when the main window closes.
    #[arg(long)]
    no_tray: bool,
    /// Run only the service. This never initializes the graphics platform.
    #[arg(long, conflicts_with_all = ["probe", "tray_probe", "native_probe"])]
    headless: bool,
    /// Show the independent ten-thousand-row synthetic validation probe.
    #[arg(long)]
    probe: bool,
    #[arg(long)]
    tray_probe: bool,
    /// Write a headless startup acknowledgement to an existing probe file.
    #[arg(long, hide = true)]
    native_probe: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let original: Vec<OsString> = std::env::args_os().collect();
    let split = original
        .iter()
        .position(|argument| od_core::cli::is_idm_switch(argument))
        .unwrap_or(original.len());
    let args = match Args::try_parse_from(&original[..split]) {
        Ok(args) => args,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            error.exit()
        }
        Err(_) => bail!("invalid application arguments; use --help"),
    };
    if let Some(path) = args.native_probe {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)?;
        serde_json::to_writer(
            &mut file,
            &serde_json::json!({
                "v": od_core::PROTOCOL_VERSION, "app": "OddlyDownloader", "ready": true
            }),
        )?;
        file.sync_all()?;
        return Ok(());
    }
    if args.probe || args.tray_probe {
        od_ui::run_probe(args.locale.as_deref(), args.tray_probe);
        return Ok(());
    }
    let invocation = if split != original.len() {
        if args.source.is_some()
            || args.dir.is_some()
            || args.name.is_some()
            || args.queued
            || args.start_queue
            || args.silent
        {
            bail!("do not mix native download options and IDM switches");
        }
        od_core::cli::parse_idm(&original[split..])?
    } else {
        IdmInvocation {
            source: args.source,
            directory: args.dir,
            file_name: args.name,
            silent: args.silent,
            queued: args.queued,
            start_queue: args.start_queue,
        }
    };
    if let Some(source) = invocation.source.as_deref() {
        od_core::model::validate_source(source)?;
    }
    let mut paths = match args.data_dir {
        Some(directory) => AppPaths::in_directory(&directory)?,
        None => AppPaths::discover()?,
    };
    if let Some(path) = args.settings_file {
        paths.settings_file = std::path::absolute(path)?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    if args.headless {
        return runtime.block_on(async {
            let service = od_service::Service::start(paths.clone()).await?;
            if let Err(error) = invoke(&service.client(), &paths, invocation, args.locale).await {
                service.shutdown().await?;
                return Err(error);
            }
            service.wait().await
        });
    }
    match runtime.block_on(DesktopSession::open(paths.clone()))? {
        DesktopStartup::Existing(client) => runtime.block_on(async {
            let show = !invocation.silent;
            invoke(&client, &paths, invocation, args.locale).await?;
            if show {
                client.execute(Command::ShowWindow).await?;
            }
            Ok(())
        }),
        DesktopStartup::Primary(session) => {
            let show_window = !invocation.silent;
            let settings =
                match runtime.block_on(invoke(&session.client, &paths, invocation, args.locale)) {
                    Ok(settings) => settings,
                    Err(error) => {
                        runtime.block_on(session.finish())?;
                        return Err(error);
                    }
                };
            let frontend = runtime.block_on(async { session.client.frontend() });
            let startup = std::env::current_exe()
                .ok()
                .and_then(|executable| od_service::startup::start(&executable, &paths).ok());
            let (startup, startup_worker) = match startup {
                Some((frontend, worker)) => (Some(frontend), Some(worker)),
                None => (None, None),
            };
            let options = od_ui::DesktopOptions {
                download_dir: paths.default_download_dir(&Settings::default()).ok(),
                settings,
                tray: !args.no_tray,
                show_window,
                startup,
            };
            let result = od_ui::run_desktop(options, frontend);
            let stopped = runtime.block_on(session.finish());
            let startup_stopped = startup_worker
                .map(od_service::startup::StartupWorker::finish)
                .transpose();
            result?;
            startup_stopped?;
            stopped
        }
    }
}

async fn invoke(
    client: &od_service::Client,
    paths: &AppPaths,
    invocation: IdmInvocation,
    locale: Option<String>,
) -> anyhow::Result<Settings> {
    let Response::Settings { mut settings } = client.execute(Command::GetSettings).await? else {
        bail!("unexpected settings response");
    };
    if let Some(locale) = locale {
        settings.locale = locale;
        client
            .execute(Command::UpdateSettings {
                settings: settings.clone(),
            })
            .await?;
    }
    if let Some(source) = invocation.source {
        let directory = match invocation.directory {
            Some(path) => std::path::absolute(path)?,
            None => paths.default_download_dir(&settings)?,
        };
        client
            .execute(Command::AddTask {
                task: NewTask {
                    interactive_name: true,
                    category_id: None,
                    source,
                    save_dir: directory,
                    file_name: invocation.file_name,
                    options: None,
                    headers: Default::default(),
                    start: !invocation.queued,
                },
            })
            .await?;
    }
    if invocation.start_queue {
        client.execute(Command::StartQueue { queue_id: 1 }).await?;
    }
    Ok(settings)
}
