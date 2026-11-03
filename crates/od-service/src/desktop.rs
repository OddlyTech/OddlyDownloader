//! Desktop ownership is independent of the persistent engine owner lock.

use std::fs::{File, OpenOptions};
use std::io;
use std::time::Duration;

use od_core::protocol::{Command, Response};
use od_core::settings::{AppPaths, Settings};
use od_platform::ipc::Endpoint;

use crate::{Client, Service, ipc};

pub enum DesktopStartup {
    Primary(DesktopSession),
    Existing(Client),
}

pub struct DesktopSession {
    pub client: Client,
    pub settings: Settings,
    service: Option<Service>,
    _lease: File,
}

impl DesktopSession {
    pub async fn open(paths: AppPaths) -> anyhow::Result<DesktopStartup> {
        let endpoint = Endpoint::for_directory(&paths.data_dir)?;
        let path = endpoint.directory.join("desktop.lock");
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "desktop lock is not a regular file",
                )
                .into());
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let lease = options.open(path)?;
        match lease.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                wait_for_endpoint(&endpoint).await?;
                return Ok(DesktopStartup::Existing(Client::Remote(endpoint)));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let (client, service) = match endpoint.connect().await {
            Ok(stream) => {
                drop(stream);
                (Client::Remote(endpoint.clone()), None)
            }
            Err(error) if ipc::unavailable(&error) => {
                match Service::start(paths).await {
                    Ok(service) => (service.client(), Some(service)),
                    Err(start_error) => {
                        // A CLI daemon may have won the engine lock concurrently.
                        if wait_for_endpoint(&endpoint).await.is_err() {
                            return Err(start_error);
                        }
                        (Client::Remote(endpoint), None)
                    }
                }
            }
            Err(error) => return Err(error.into()),
        };
        let settings = match client.execute(Command::GetSettings).await {
            Ok(Response::Settings { settings }) => settings,
            result => {
                if let Some(service) = service {
                    service.shutdown().await?;
                }
                result?;
                anyhow::bail!("unexpected engine settings response");
            }
        };
        Ok(DesktopStartup::Primary(Self {
            client,
            settings,
            service,
            _lease: lease,
        }))
    }

    /// Called after the GUI loop ends, including unexpected window-loop exits.
    pub async fn finish(self) -> anyhow::Result<()> {
        if let Some(service) = self.service {
            service.shutdown().await?;
        }
        Ok(())
    }
}

async fn wait_for_endpoint(endpoint: &Endpoint) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match endpoint.connect().await {
                Ok(stream) => {
                    drop(stream);
                    return Ok::<_, io::Error>(());
                }
                Err(error) if ipc::unavailable(&error) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await??;
    Ok(())
}
