use super::*;
use crate::secrets::{
    RequestHeaders, SecretError, SecretId, SecretStore, SecretText, SiteLoginInput,
    tests::{MemorySecrets, headers},
};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};

#[derive(Default)]
struct GatedSecrets {
    memory: MemorySecrets,
    entered: AtomicBool,
    gate: (Mutex<bool>, Condvar),
    fail_delete: AtomicBool,
}

impl SecretStore for GatedSecrets {
    fn put(&self, id: &SecretId, value: &[u8]) -> Result<(), SecretError> {
        self.entered.store(true, Ordering::SeqCst);
        let (lock, notify) = &self.gate;
        let guard = lock.lock().unwrap();
        let _guard = notify.wait_while(guard, |open| !*open).unwrap();
        self.memory.put(id, value)
    }
    fn get(&self, id: &SecretId) -> Result<zeroize::Zeroizing<Vec<u8>>, SecretError> {
        self.memory.get(id)
    }
    fn delete(&self, id: &SecretId) -> Result<(), SecretError> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(SecretError::Unavailable);
        }
        self.memory.delete(id)
    }
}

impl GatedSecrets {
    fn release(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }
}

fn login() -> Command {
    Command::PutSiteLogin {
        login: SiteLoginInput {
            url_prefix: "https://example.test/".into(),
            username: "synthetic-user".into(),
            password: SecretText::new("fixture-secret-password".into()),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditional_account_writes_hold_the_scope_while_the_keychain_is_pending() {
    for proxy in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (driver, _) = fixture();
        let vault = Arc::new(GatedSecrets::default());
        vault.release();
        let engine = Engine::with_secret_store(
            AppPaths::in_directory(directory.path()).unwrap(),
            driver,
            vault.clone(),
        )
        .unwrap();
        let put = || {
            if proxy {
                Command::PutProxyLogin {
                    login: crate::proxy::ProxyLoginInput {
                        endpoint: "http://proxy.test:8080".into(),
                        username: "fixture-user".into(),
                        password: SecretText::new("synthetic-proxy-secret".into()),
                    },
                }
            } else {
                login()
            }
        };
        let expected = match engine.handle.execute(put()).await.unwrap() {
            Response::SiteLogin { login } => login.version(),
            Response::ProxyLogin { login } => login.version(),
            _ => panic!("expected account"),
        };
        let update = match put() {
            Command::PutSiteLogin { login } => Command::PutSiteLoginIfUnchanged {
                login,
                expected: Some(expected),
            },
            Command::PutProxyLogin { login } => Command::PutProxyLoginIfUnchanged {
                login,
                expected: Some(expected),
            },
            _ => unreachable!(),
        };
        *vault.gate.0.lock().unwrap() = false;
        vault.entered.store(false, Ordering::SeqCst);
        let handle = engine.handle.clone();
        let pending = tokio::spawn(async move { handle.execute(update).await });
        let checks = tokio::time::timeout(Duration::from_secs(5), async {
            while !vault.entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let remove = if proxy {
                Command::RemoveProxyLoginIfUnchanged { expected }
            } else {
                Command::RemoveSiteLoginIfUnchanged { expected }
            };
            let removed = engine.handle.execute(remove).await;
            let replaced = engine.handle.execute(put()).await;
            let settings = engine.handle.execute(Command::GetSettings).await;
            (removed, replaced, settings)
        })
        .await;
        // Release the blocking worker even when a controller regression times out.
        vault.release();
        let updated = pending.await.unwrap().unwrap();
        let (removed, replaced, settings) = checks.unwrap();
        assert_eq!(removed.unwrap_err(), CommandError::Conflict);
        assert_eq!(replaced.unwrap_err(), CommandError::Conflict);
        assert!(matches!(settings.unwrap(), Response::Settings { .. }));
        let version = match updated {
            Response::SiteLogin { login } => login.version(),
            Response::ProxyLogin { login } => login.version(),
            _ => panic!("expected updated account"),
        };
        assert_eq!(version.id, expected.id);
        assert!(version.revision > expected.revision);
        stop(engine).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_credentials_are_asynchronous_and_failed_deletions_replay_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let vault = Arc::new(GatedSecrets::default());
    let engine = Engine::with_secret_store(paths.clone(), driver.clone(), vault.clone()).unwrap();
    let handle = engine.handle.clone();
    let pending = tokio::spawn(async move {
        handle
            .execute(Command::PutProxyLogin {
                login: crate::proxy::ProxyLoginInput {
                    endpoint: "http://proxy.test:8080".into(),
                    username: "proxy-user".into(),
                    password: SecretText::new("synthetic-proxy-secret".into()),
                },
            })
            .await
    });
    wait_until(|| vault.entered.load(Ordering::SeqCst)).await;
    let settings = tokio::time::timeout(
        Duration::from_millis(500),
        engine.handle.execute(Command::GetSettings),
    )
    .await;
    vault.release();
    assert!(settings.unwrap().is_ok());
    let Response::ProxyLogin { login } = pending.await.unwrap().unwrap() else {
        panic!("proxy account expected")
    };
    assert_eq!(vault.memory.0.lock().unwrap().len(), 1);
    vault.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(
        engine
            .handle
            .execute(Command::RemoveProxyLogin { id: login.id })
            .await
            .unwrap_err(),
        CommandError::Credentials
    );
    let Response::ProxyLogins {
        logins,
        pending_cleanup,
    } = engine
        .handle
        .execute(Command::ListProxyLogins)
        .await
        .unwrap()
    else {
        panic!("proxy accounts expected")
    };
    assert!(logins.is_empty());
    assert_eq!(pending_cleanup, 1);
    engine.handle.execute(Command::Shutdown).await.unwrap();
    tokio::task::spawn_blocking(move || engine.join())
        .await
        .unwrap()
        .unwrap();
    vault.fail_delete.store(false, Ordering::SeqCst);
    let engine = Engine::with_secret_store(paths, driver, vault.clone()).unwrap();
    wait_until(|| vault.memory.0.lock().unwrap().is_empty()).await;
    engine.handle.execute(Command::Shutdown).await.unwrap();
    tokio::task::spawn_blocking(move || engine.join())
        .await
        .unwrap()
        .unwrap();
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_keychain_does_not_block_commands_and_cleanup_replays_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let vault = Arc::new(GatedSecrets::default());
    let engine = Engine::with_secret_store(paths.clone(), driver.clone(), vault.clone()).unwrap();
    let handle = engine.handle.clone();
    let pending = tokio::spawn(async move { handle.execute(login()).await });
    wait_until(|| vault.entered.load(Ordering::SeqCst)).await;
    let result = tokio::time::timeout(
        Duration::from_millis(500),
        engine.handle.execute(Command::GetSettings),
    )
    .await;
    // Always release the worker before asserting, so a failing test cannot hang runtime shutdown.
    vault.release();
    assert!(matches!(
        result.unwrap().unwrap(),
        Response::Settings { .. }
    ));
    let response = pending.await.unwrap().unwrap();
    assert!(!format!("{response:?}").contains("fixture-secret-password"));
    let Response::SiteLogin { login } = response else {
        panic!("unexpected response")
    };
    assert_eq!(vault.memory.0.lock().unwrap().len(), 1);
    vault.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(
        engine
            .handle
            .execute(Command::RemoveSiteLogin { id: login.id })
            .await
            .unwrap_err(),
        CommandError::Credentials
    );
    stop(engine).await;
    {
        let store = TaskStore::open(&paths.database()).unwrap();
        assert!(store.site_logins().unwrap().is_empty());
        assert_eq!(store.pending_secret_cleanup().unwrap().len(), 1);
    }
    assert!(
        !String::from_utf8_lossy(&std::fs::read(paths.database()).unwrap())
            .contains("fixture-secret-password")
    );
    vault.fail_delete.store(false, Ordering::SeqCst);
    let engine = Engine::with_secret_store(paths, driver, vault.clone()).unwrap();
    wait_until(|| vault.memory.0.lock().unwrap().is_empty()).await;
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_keychain_never_adds_plaintext_tasks_or_site_passwords() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver).unwrap();
    assert_eq!(
        engine.handle.execute(login()).await.unwrap_err(),
        CommandError::Credentials
    );
    let Command::AddTask { mut task } = add(directory.path(), true) else {
        unreachable!()
    };
    task.headers = headers();
    assert_eq!(
        engine
            .handle
            .execute(Command::AddTask { task })
            .await
            .unwrap_err(),
        CommandError::Credentials
    );
    let Response::Tasks { tasks } = engine
        .handle
        .execute(Command::List {
            include_removed: true,
        })
        .await
        .unwrap()
    else {
        panic!("unexpected response")
    };
    assert!(tasks.is_empty());
    stop(engine).await;
    assert!(
        !String::from_utf8_lossy(&std::fs::read(paths.database()).unwrap())
            .contains("fixture-secret")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_headers_are_loaded_after_restart_and_erased_at_completion() {
    struct AccessDriver(mpsc::UnboundedSender<RequestHeaders>);
    impl TransferDriver for AccessDriver {
        fn transfer(
            &self,
            task: TaskRecord,
            _: watch::Sender<TransferProgress>,
            _: CancellationToken,
            _: DestinationResolver,
            access: TransferAccess,
        ) -> TransferFuture {
            let sender = self.0.clone();
            Box::pin(async move {
                let credentials = access
                    .load()
                    .await
                    .map_err(|_| TransferFailure::Credentials)?;
                sender.send(credentials.headers).unwrap();
                std::fs::write(task.destination(), b"x").unwrap();
                Ok(TransferOutcome::Completed { bytes: 1 })
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let vault = Arc::new(MemorySecrets::default());
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let driver = Arc::new(AccessDriver(sender));
    let engine = Engine::with_secret_store(paths.clone(), driver.clone(), vault.clone()).unwrap();
    let Command::AddTask { mut task } = add(directory.path(), false) else {
        unreachable!()
    };
    task.headers = headers();
    let Response::Task { task } = engine
        .handle
        .execute(Command::AddTask { task })
        .await
        .unwrap()
    else {
        panic!("unexpected response")
    };
    assert!(task.has_request_headers);
    stop(engine).await;
    let engine = Engine::with_secret_store(paths, driver, vault.clone()).unwrap();
    engine
        .handle
        .execute(Command::Start { id: task.id })
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap(),
        headers()
    );
    wait_until(|| vault.0.lock().unwrap().is_empty()).await;
    let Response::Task { task } = engine
        .handle
        .execute(Command::Info { id: task.id })
        .await
        .unwrap()
    else {
        panic!("unexpected response")
    };
    assert_eq!(task.state, TaskState::Completed);
    assert!(!task.has_request_headers);
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_pending_secret_write_and_removes_unattached_credential() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let vault = Arc::new(GatedSecrets::default());
    let engine = Engine::with_secret_store(paths, driver, vault.clone()).unwrap();
    let handle = engine.handle.clone();
    let pending = tokio::spawn(async move { handle.execute(login()).await });
    wait_until(|| vault.entered.load(Ordering::SeqCst)).await;
    let handle = engine.handle.clone();
    let shutdown = tokio::spawn(async move { handle.execute(Command::Shutdown).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waited = !shutdown.is_finished();
    vault.release();
    assert!(waited);
    assert_eq!(
        pending.await.unwrap().unwrap_err(),
        CommandError::Unavailable
    );
    shutdown.await.unwrap().unwrap();
    tokio::task::spawn_blocking(move || engine.join())
        .await
        .unwrap()
        .unwrap();
    assert!(vault.memory.0.lock().unwrap().is_empty());
}
