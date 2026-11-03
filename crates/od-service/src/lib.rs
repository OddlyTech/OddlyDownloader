//! Common engine assembly for native and headless frontends.

mod credentials;
pub mod desktop;
mod driver;
mod frontend;
pub mod ipc;
pub mod startup;
pub mod update;

use std::sync::Arc;

use od_core::engine::{Engine, EngineHandle};
use od_core::protocol::{Command, Response};
use od_core::settings::AppPaths;
use od_platform::ipc::{Endpoint, Listener};

pub use credentials::SystemSecrets;
pub use driver::HttpDriver;

#[derive(Clone)]
pub enum Client {
    Local(EngineHandle),
    Remote(Endpoint),
}

impl Client {
    pub async fn execute(&self, command: Command) -> anyhow::Result<Response> {
        match self {
            Self::Local(handle) => handle.execute(command).await.map_err(Into::into),
            Self::Remote(endpoint) => ipc::exchange(endpoint.connect().await?, command).await,
        }
    }

    pub async fn subscribe(
        &self,
    ) -> anyhow::Result<async_channel::Receiver<od_core::protocol::Event>> {
        match self {
            Self::Local(handle) => handle.subscribe().await.map_err(Into::into),
            Self::Remote(endpoint) => ipc::subscribe(endpoint).await,
        }
    }

    /// Requires a Tokio runtime only on the service side, never on the GUI thread.
    pub async fn subscribe_interactive(
        &self,
    ) -> anyhow::Result<async_channel::Receiver<od_core::protocol::Event>> {
        match self {
            Self::Local(handle) => handle.subscribe_interactive().await.map_err(Into::into),
            Self::Remote(endpoint) => ipc::subscribe_interactive(endpoint).await,
        }
    }

    /// Requires a Tokio runtime only on the service side, never on the GUI thread.
    pub fn frontend(&self) -> od_core::frontend::Frontend {
        frontend::attach(self.clone())
    }
}

pub struct Service {
    engine: Engine,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Service {
    pub async fn start(paths: AppPaths) -> anyhow::Result<Self> {
        let endpoint = Endpoint::for_directory(&paths.data_dir)?;
        let engine = Engine::with_secret_store(
            paths,
            Arc::new(HttpDriver::default()),
            Arc::new(SystemSecrets),
        )?;
        Self::with_engine(engine, endpoint).await
    }

    pub async fn with_engine(engine: Engine, endpoint: Endpoint) -> anyhow::Result<Self> {
        let listener = match Listener::bind(&endpoint).await {
            Ok(listener) => listener,
            Err(error) => {
                let _ = engine.handle.execute(Command::Shutdown).await;
                tokio::task::spawn_blocking(move || engine.join()).await??;
                return Err(error.into());
            }
        };
        let handle = engine.handle.clone();
        let server = tokio::spawn(ipc::serve(listener, handle));
        Ok(Self { engine, server })
    }

    pub fn client(&self) -> Client {
        Client::Local(self.engine.handle.clone())
    }

    /// Wait until an IPC shutdown, Ctrl+C, or a service failure stops the engine.
    pub async fn wait(self) -> anyhow::Result<()> {
        let result = self.server.await;
        if !self.engine.handle.is_closed() {
            let _ = self.engine.handle.execute(Command::Shutdown).await;
        }
        let joined = tokio::task::spawn_blocking(move || self.engine.join()).await?;
        result??;
        joined
    }

    pub async fn shutdown(self) -> anyhow::Result<()> {
        if !self.engine.handle.is_closed() {
            let _ = self.engine.handle.execute(Command::Shutdown).await;
        }
        self.wait().await
    }
}

pub async fn serve(paths: AppPaths) -> anyhow::Result<()> {
    Service::start(paths).await?.wait().await
}

#[cfg(test)]
mod tests;
