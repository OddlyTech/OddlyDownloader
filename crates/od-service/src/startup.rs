//! One bounded worker owns startup operations for a specific desktop installation.

use std::io;
use std::path::Path;

use od_core::settings::AppPaths;
use od_core::startup::{
    StartupCommand, StartupError, StartupFrontend, StartupReply, StartupRequest, StartupState,
};
use od_platform::startup::{RegistrationState, StartupRegistration};

pub struct StartupWorker {
    requests: async_channel::Receiver<StartupRequest>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StartupWorker {
    /// Finish every accepted user operation before the desktop process exits.
    pub fn finish(mut self) -> io::Result<()> {
        self.requests.close();
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| io::Error::other("startup worker failed"))?;
        }
        Ok(())
    }
}

impl Drop for StartupWorker {
    fn drop(&mut self) {
        self.requests.close();
    }
}

pub fn start(executable: &Path, paths: &AppPaths) -> io::Result<(StartupFrontend, StartupWorker)> {
    spawn(StartupRegistration::discover(
        executable,
        &paths.data_dir,
        &paths.settings_file,
    )?)
}

trait Backend: Send + 'static {
    fn execute(&mut self, command: StartupCommand) -> Result<StartupState, StartupError>;
}

impl Backend for StartupRegistration {
    fn execute(&mut self, command: StartupCommand) -> Result<StartupState, StartupError> {
        let result = match command {
            StartupCommand::Read => self.state(),
            StartupCommand::Set { expected, enabled } => self.set(
                match expected {
                    StartupState::Disabled => RegistrationState::Disabled,
                    StartupState::Enabled => RegistrationState::Enabled,
                    StartupState::Occupied => RegistrationState::Occupied,
                },
                enabled,
            ),
        };
        result
            .map(|state| match state {
                RegistrationState::Disabled => StartupState::Disabled,
                RegistrationState::Enabled => StartupState::Enabled,
                RegistrationState::Occupied => StartupState::Occupied,
            })
            .map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    StartupError::Conflict
                } else {
                    StartupError::Storage
                }
            })
    }
}

fn spawn(mut backend: impl Backend) -> io::Result<(StartupFrontend, StartupWorker)> {
    let (frontend, port) = od_core::startup::channel();
    let requests = port.requests.clone();
    let thread = std::thread::Builder::new()
        .name("od-startup".into())
        .spawn(move || {
            while let Ok(request) = port.requests.recv_blocking() {
                let result = backend.execute(request.command);
                if port
                    .replies
                    .try_send(StartupReply {
                        id: request.id,
                        result,
                    })
                    .is_err()
                {
                    // Stop accepting requests but finish every operation already queued.
                    // The UI may have gone away while the platform call was in progress.
                    port.requests.close();
                }
            }
        })?;
    Ok((
        frontend,
        StartupWorker {
            requests,
            thread: Some(thread),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct GatedBackend {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        hold_at: usize,
        ready: std::sync::mpsc::SyncSender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Backend for GatedBackend {
        fn execute(&mut self, command: StartupCommand) -> Result<StartupState, StartupError> {
            assert!(matches!(command, StartupCommand::Set { .. }));
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if call == self.hold_at {
                self.ready.send(()).map_err(|_| StartupError::Storage)?;
                self.release.recv().map_err(|_| StartupError::Storage)?;
            }
            Ok(StartupState::Enabled)
        }
    }

    #[test]
    fn shutdown_drains_accepted_operations_when_replies_are_full_or_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for close_replies in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let hold_at = if close_replies { 1 } else { 5 };
            let (ready, started) = std::sync::mpsc::sync_channel(1);
            let (release, wait) = std::sync::mpsc::channel();
            let (frontend, worker) = spawn(GatedBackend {
                calls: calls.clone(),
                hold_at,
                ready,
                release: wait,
            })
            .unwrap();
            let request = |id| StartupRequest {
                id,
                command: StartupCommand::Set {
                    expected: StartupState::Disabled,
                    enabled: true,
                },
            };
            for id in 1..=hold_at {
                frontend.requests.send_blocking(request(id as u64)).unwrap();
            }
            started
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            for id in hold_at + 1..=hold_at + 4 {
                frontend.requests.try_send(request(id as u64)).unwrap();
            }
            if close_replies {
                frontend.replies.close();
            }
            release.send(()).unwrap();
            worker.finish().unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), hold_at + 4);
            assert!(frontend.requests.is_closed());
        }
    }

    struct MemoryBackend(Arc<Mutex<(StartupState, usize)>>);
    impl Backend for MemoryBackend {
        fn execute(&mut self, command: StartupCommand) -> Result<StartupState, StartupError> {
            let mut stored = self.0.lock().unwrap();
            if let StartupCommand::Set { expected, enabled } = command {
                if stored.0 != expected || expected == StartupState::Occupied {
                    return Err(StartupError::Conflict);
                }
                stored.0 = if enabled {
                    StartupState::Enabled
                } else {
                    StartupState::Disabled
                };
                stored.1 += 1;
            }
            Ok(stored.0)
        }
    }

    #[tokio::test]
    async fn startup_worker_is_read_only_until_an_explicit_conditional_request() {
        let state = Arc::new(Mutex::new((StartupState::Disabled, 0)));
        let (frontend, worker) = spawn(MemoryBackend(state.clone())).unwrap();
        assert_eq!(state.lock().unwrap().1, 0);
        for (id, command, expected) in [
            (1, StartupCommand::Read, Ok(StartupState::Disabled)),
            (
                2,
                StartupCommand::Set {
                    expected: StartupState::Disabled,
                    enabled: true,
                },
                Ok(StartupState::Enabled),
            ),
            (
                3,
                StartupCommand::Set {
                    expected: StartupState::Disabled,
                    enabled: false,
                },
                Err(StartupError::Conflict),
            ),
            (4, StartupCommand::Read, Ok(StartupState::Enabled)),
        ] {
            frontend
                .requests
                .send(StartupRequest { id, command })
                .await
                .unwrap();
            let reply =
                tokio::time::timeout(std::time::Duration::from_secs(5), frontend.replies.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(reply.id, id);
            assert_eq!(reply.result, expected);
        }
        assert_eq!(*state.lock().unwrap(), (StartupState::Enabled, 1));
        worker.finish().unwrap();
        assert!(frontend.requests.is_closed());
        assert!(frontend.replies.recv().await.is_err());
    }
}
