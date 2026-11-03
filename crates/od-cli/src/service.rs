//! CLI-only startup policy; transport and engine assembly are shared.

use std::io;
use std::time::Duration;

use anyhow::Context as _;
use od_core::protocol::{Command, Response};
use od_core::settings::AppPaths;
use od_platform::ipc::Endpoint;
use od_service::ipc::unavailable;

pub use od_service::serve;

pub async fn request(
    paths: &AppPaths,
    command: Command,
    auto_start: bool,
) -> anyhow::Result<Response> {
    let endpoint = Endpoint::for_directory(&paths.data_dir)?;
    let stream = match endpoint.connect().await {
        Ok(stream) => stream,
        Err(error) if auto_start && unavailable(&error) => {
            launch(paths)?;
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    match endpoint.connect().await {
                        Ok(stream) => return Ok::<_, io::Error>(stream),
                        Err(error) if unavailable(&error) => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        Err(error) => return Err(error),
                    }
                }
            })
            .await
            .context("engine did not start in time")??
        }
        Err(error) => return Err(error).context("connecting to the engine"),
    };
    od_service::ipc::exchange(stream, command).await
}

fn launch(paths: &AppPaths) -> anyhow::Result<()> {
    od_platform::process::spawn_background(
        &std::env::current_exe()?,
        &[
            "--data-dir".into(),
            paths.data_dir.as_os_str().into(),
            "--settings-file".into(),
            paths.settings_file.as_os_str().into(),
            "daemon".into(),
        ],
    )
    .context("starting the background engine")
}
