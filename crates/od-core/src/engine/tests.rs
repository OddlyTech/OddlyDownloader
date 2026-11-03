use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Semaphore;

use super::*;
use crate::model::{NewTask, TaskSnapshot};

#[path = "tests/accounts.rs"]
mod account_tests;
#[path = "tests/creation.rs"]
mod creation_tests;
#[path = "tests/file_actions.rs"]
mod file_action_tests;
#[path = "tests/overwrite.rs"]
mod overwrite_tests;
#[path = "tests/ownership.rs"]
mod ownership_tests;
#[path = "tests/preview.rs"]
mod preview_tests;
#[path = "tests/secrets.rs"]
mod secret_tests;
#[path = "tests/settings.rs"]
mod settings_tests;

#[path = "tests/response_names.rs"]
mod response_name_tests;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_failure_is_reported_when_joining_the_engine() {
    struct InvalidCompletion;
    impl TransferDriver for InvalidCompletion {
        fn transfer(
            &self,
            _task: TaskRecord,
            _progress: watch::Sender<TransferProgress>,
            _cancel: CancellationToken,
            _destination: DestinationResolver,
            _access: TransferAccess,
        ) -> TransferFuture {
            Box::pin(async { Ok(TransferOutcome::Completed { bytes: u64::MAX }) })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let engine = Engine::spawn(paths, Arc::new(InvalidCompletion)).unwrap();
    engine
        .handle
        .execute(add(directory.path(), true))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !engine.handle.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let error = tokio::task::spawn_blocking(move || engine.join())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CommandError>(),
        Some(CommandError::Storage)
    ));
    assert!(!format!("{error:#}").contains("private"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controller_persists_and_restores_driver_host_observations() {
    #[derive(Default)]
    struct ProfilesDriver {
        restored: std::sync::Mutex<Vec<HostProfile>>,
        pending: std::sync::Mutex<Vec<HostProfile>>,
    }
    impl TransferDriver for ProfilesDriver {
        fn restore_host_profiles(&self, profiles: Vec<HostProfile>) {
            *self.restored.lock().unwrap() = profiles;
        }
        fn take_host_profiles(&self) -> Vec<HostProfile> {
            std::mem::take(&mut *self.pending.lock().unwrap())
        }
        fn transfer(
            &self,
            _task: TaskRecord,
            _progress: watch::Sender<TransferProgress>,
            _cancel: CancellationToken,
            _destination: DestinationResolver,
            _access: TransferAccess,
        ) -> TransferFuture {
            Box::pin(async { Ok(TransferOutcome::Cancelled) })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let driver = Arc::new(ProfilesDriver::default());
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let mut profile = HostProfile::new("example.test".into());
    profile.best_connections = 8;
    profile.updated_at = 100;
    driver.pending.lock().unwrap().push(profile.clone());
    stop(engine).await;
    let restored_driver = Arc::new(ProfilesDriver::default());
    let engine = Engine::spawn(paths, restored_driver.clone()).unwrap();
    assert_eq!(*restored_driver.restored.lock().unwrap(), vec![profile]);
    stop(engine).await;
}

struct FixtureDriver {
    starts: mpsc::UnboundedSender<TaskId>,
    permits: Arc<Semaphore>,
    cancellations: Arc<AtomicUsize>,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

impl TransferDriver for FixtureDriver {
    fn transfer(
        &self,
        task: TaskRecord,
        progress: watch::Sender<TransferProgress>,
        cancel: CancellationToken,
        _destination: DestinationResolver,
        _access: TransferAccess,
    ) -> TransferFuture {
        let (starts, permits, cancellations, active, peak) = (
            self.starts.clone(),
            self.permits.clone(),
            self.cancellations.clone(),
            self.active.clone(),
            self.peak.clone(),
        );
        Box::pin(async move {
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let count = active.fetch_add(1, Ordering::SeqCst) + 1;
            let _guard = Guard(active);
            peak.fetch_max(count, Ordering::SeqCst);
            let _ = starts.send(task.id);
            progress.send_replace(TransferProgress {
                done: 1,
                total: Some(2),
            });
            tokio::select! {
                _ = cancel.cancelled() => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    cancellations.fetch_add(1, Ordering::SeqCst);
                    Ok(TransferOutcome::Cancelled)
                }
                permit = permits.acquire_owned() => {
                    permit.unwrap().forget();
                    std::fs::write(task.destination(), b"ok").map_err(|_| TransferFailure::Io)?;
                    progress.send_replace(TransferProgress { done: 2, total: Some(2) });
                    Ok(TransferOutcome::Completed { bytes: 2 })
                }
            }
        })
    }
}

fn fixture() -> (Arc<FixtureDriver>, mpsc::UnboundedReceiver<TaskId>) {
    let (starts, receiver) = mpsc::unbounded_channel();
    (
        Arc::new(FixtureDriver {
            starts,
            permits: Arc::new(Semaphore::new(0)),
            cancellations: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
        }),
        receiver,
    )
}

fn add(directory: &Path, start: bool) -> Command {
    Command::AddTask {
        task: NewTask {
            interactive_name: false,
            category_id: None,
            source: "https://example.test/file.bin?token=private".into(),
            save_dir: directory.join("downloads"),
            file_name: None,
            options: None,
            headers: Default::default(),
            start,
        },
    }
}

fn task(response: Response) -> TaskSnapshot {
    match response {
        Response::Task { task } => *task,
        _ => panic!("expected a task response"),
    }
}

async fn state(handle: &EngineHandle, id: TaskId, wanted: TaskState) -> TaskSnapshot {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let task = task(handle.execute(Command::Info { id }).await.unwrap());
            if task.state == wanted {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task state did not converge")
}

async fn stop(engine: Engine) {
    tokio::time::timeout(
        Duration::from_secs(10),
        engine.handle.execute(Command::Shutdown),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::task::spawn_blocking(move || engine.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_waits_for_writes_and_queue_respects_parallel_limit() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    Settings {
        max_parallel: 1,
        ..Settings::default()
    }
    .save(&paths.settings_file)
    .unwrap();
    let (driver, mut starts) = fixture();
    let engine = Engine::spawn(paths, driver.clone()).unwrap();
    let events = engine.handle.subscribe().await.unwrap();
    assert!(
        matches!(events.recv().await.unwrap(), Event::Snapshot { tasks, .. } if tasks.is_empty())
    );
    let first = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    assert_eq!(starts.recv().await.unwrap(), first.id);
    let second = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    assert_eq!(second.state, TaskState::Queued);
    assert!(starts.try_recv().is_err());
    let paused = task(
        engine
            .handle
            .execute(Command::Pause { id: first.id })
            .await
            .unwrap(),
    );
    assert_eq!(paused.state, TaskState::Paused);
    assert_eq!(driver.cancellations.load(Ordering::SeqCst), 1);
    assert_eq!(starts.recv().await.unwrap(), second.id);
    engine
        .handle
        .execute(Command::Pause { id: second.id })
        .await
        .unwrap();
    engine
        .handle
        .execute(Command::Start { id: first.id })
        .await
        .unwrap();
    assert_eq!(starts.recv().await.unwrap(), first.id);
    driver.permits.add_permits(1);
    let completed = state(&engine.handle, first.id, TaskState::Completed).await;
    assert_eq!(completed.done_bytes, 2);
    assert_eq!(driver.peak.load(Ordering::SeqCst), 1);
    let destination = completed.save_dir.join(&completed.file_name);
    engine
        .handle
        .execute(Command::Remove {
            id: first.id,
            delete_files: false,
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"ok");
    let restored = task(
        engine
            .handle
            .execute(Command::Restore { id: first.id })
            .await
            .unwrap(),
    );
    assert_eq!(restored.state, TaskState::Completed);
    engine
        .handle
        .execute(Command::Remove {
            id: first.id,
            delete_files: true,
        })
        .await
        .unwrap();
    assert!(!destination.exists());
    let restored = task(
        engine
            .handle
            .execute(Command::Restore { id: first.id })
            .await
            .unwrap(),
    );
    assert_eq!(restored.state, TaskState::Paused);
    assert_eq!(restored.done_bytes, 0);
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_survive_restart_and_supply_defaults_to_new_tasks() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let settings = Settings {
        connections: Some(9),
        max_retries: 2,
        ..Settings::default()
    };
    engine
        .handle
        .execute(Command::UpdateSettings {
            settings: settings.clone(),
        })
        .await
        .unwrap();
    let added = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    assert_eq!(added.options.connections, Some(9));
    assert_eq!(added.options.max_retries, 2);
    assert!(!serde_json::to_string(&added).unwrap().contains("private"));
    stop(engine).await;
    let engine = Engine::spawn(paths, driver).unwrap();
    let Response::Settings { settings: restored } =
        engine.handle.execute(Command::GetSettings).await.unwrap()
    else {
        panic!("expected settings");
    };
    assert_eq!(restored, settings);
    assert_eq!(
        task(
            engine
                .handle
                .execute(Command::Info { id: added.id })
                .await
                .unwrap()
        )
        .state,
        TaskState::Paused
    );
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_subscribers_are_disconnected_and_can_resnapshot() {
    let directory = tempfile::tempdir().unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(AppPaths::in_directory(directory.path()).unwrap(), driver).unwrap();
    let slow = engine.handle.subscribe().await.unwrap();
    for _ in 0..70 {
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap();
    }
    assert!(slow.is_closed());
    assert_eq!(slow.len(), 64);
    let fresh = engine.handle.subscribe().await.unwrap();
    assert!(
        matches!(fresh.recv().await.unwrap(), Event::Snapshot { tasks, .. } if tasks.len() == 70)
    );
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_persists_paused_state_after_driver_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, mut starts) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let added = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    assert_eq!(starts.recv().await.unwrap(), added.id);
    stop(engine).await;
    assert_eq!(driver.cancellations.load(Ordering::SeqCst), 1);
    let store = TaskStore::open(&paths.database()).unwrap();
    let saved = store.get(added.id).unwrap();
    assert_eq!(saved.state, TaskState::Paused);
    assert_eq!(saved.done_bytes, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_driver_fails_only_its_task() {
    struct PanicDriver;
    impl TransferDriver for PanicDriver {
        fn transfer(
            &self,
            _task: TaskRecord,
            _progress: watch::Sender<TransferProgress>,
            _cancel: CancellationToken,
            _destination: DestinationResolver,
            _access: TransferAccess,
        ) -> TransferFuture {
            Box::pin(async { panic!("synthetic driver failure") })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let engine = Engine::spawn(
        AppPaths::in_directory(directory.path()).unwrap(),
        Arc::new(PanicDriver),
    )
    .unwrap();
    let added = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    let failed = state(&engine.handle, added.id, TaskState::Failed).await;
    assert_eq!(failed.error_code.as_deref(), Some("io_error"));
    assert!(
        engine
            .handle
            .execute(Command::List {
                include_removed: false
            })
            .await
            .is_ok()
    );
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starting_a_queue_preserves_order_and_excludes_removed_and_completed_tasks() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    Settings {
        max_parallel: 1,
        ..Default::default()
    }
    .save(&paths.settings_file)
    .unwrap();
    let (driver, mut starts) = fixture();
    let engine = Engine::spawn(paths, driver.clone()).unwrap();
    let first = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    let second = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    let removed = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    engine
        .handle
        .execute(Command::Remove {
            id: removed.id,
            delete_files: false,
        })
        .await
        .unwrap();
    let Response::Tasks { tasks } = engine
        .handle
        .execute(Command::StartQueue { queue_id: 1 })
        .await
        .unwrap()
    else {
        panic!("expected queue entries");
    };
    assert_eq!(
        tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
        [first.id, second.id]
    );
    assert_eq!(starts.recv().await.unwrap(), first.id);
    assert!(starts.try_recv().is_err());
    driver.permits.add_permits(2);
    state(&engine.handle, second.id, TaskState::Completed).await;
    assert_eq!(starts.recv().await.unwrap(), second.id);
    assert_eq!(driver.peak.load(Ordering::SeqCst), 1);
    assert!(
        matches!(engine.handle.execute(Command::StartQueue { queue_id: 1 }).await.unwrap(), Response::Tasks { tasks } if tasks.is_empty())
    );
    assert!(matches!(
        engine
            .handle
            .execute(Command::StartQueue { queue_id: 99 })
            .await,
        Err(CommandError::NotFound)
    ));
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_file_removal_requires_a_lease_and_preserves_unrelated_final_files() {
    let directory = tempfile::tempdir().unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(AppPaths::in_directory(directory.path()).unwrap(), driver).unwrap();
    let added = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    let destination = added.save_dir.join(&added.file_name);
    let part = crate::files::sibling(&destination, ".odpart");
    std::fs::write(&part, b"partial task data").unwrap();
    std::fs::write(&destination, b"unrelated final file").unwrap();
    let lease = crate::files::DestinationLease::acquire(&destination).unwrap();
    assert!(
        engine
            .handle
            .execute(Command::Remove {
                id: added.id,
                delete_files: true
            })
            .await
            .is_err()
    );
    assert_eq!(
        task(
            engine
                .handle
                .execute(Command::Info { id: added.id })
                .await
                .unwrap()
        )
        .state,
        TaskState::Paused
    );
    assert!(part.exists());
    drop(lease);
    engine
        .handle
        .execute(Command::Remove {
            id: added.id,
            delete_files: true,
        })
        .await
        .unwrap();
    assert!(!part.exists());
    assert_eq!(std::fs::read(destination).unwrap(), b"unrelated final file");
    stop(engine).await;
}
