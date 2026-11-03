use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_actions_require_the_current_completed_regular_file() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let pending = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    assert_eq!(
        engine
            .handle
            .execute(Command::ResolveTaskFile {
                id: pending.id,
                revision: pending.revision
            })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    driver.permits.add_permits(1);
    engine
        .handle
        .execute(Command::Start { id: pending.id })
        .await
        .unwrap();
    let completed = state(&engine.handle, pending.id, TaskState::Completed).await;
    let resolve = Command::ResolveTaskFile {
        id: completed.id,
        revision: completed.revision,
    };
    let destination = completed.save_dir.join(&completed.file_name);
    let Response::TaskFile { id, revision, path } =
        engine.handle.execute(resolve.clone()).await.unwrap()
    else {
        panic!("expected a checked file");
    };
    assert_eq!(
        (id, revision, path),
        (completed.id, completed.revision, destination.clone())
    );
    assert_eq!(
        engine
            .handle
            .execute(Command::ResolveTaskFile {
                id: completed.id,
                revision: completed.revision - 1
            })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    std::fs::remove_file(&destination).unwrap();
    assert_eq!(
        engine.handle.execute(resolve.clone()).await.unwrap_err(),
        CommandError::NotFound
    );
    std::fs::create_dir(&destination).unwrap();
    assert_eq!(
        engine.handle.execute(resolve.clone()).await.unwrap_err(),
        CommandError::Conflict
    );
    std::fs::remove_dir(&destination).unwrap();
    #[cfg(unix)]
    {
        let other = directory.path().join("other-file");
        std::fs::write(&other, b"unrelated").unwrap();
        std::os::unix::fs::symlink(&other, &destination).unwrap();
        assert_eq!(
            engine.handle.execute(resolve.clone()).await.unwrap_err(),
            CommandError::Conflict
        );
        std::fs::remove_file(&destination).unwrap();
    }
    std::fs::write(&destination, b"ok").unwrap();
    engine
        .handle
        .execute(Command::Remove {
            id,
            delete_files: false,
        })
        .await
        .unwrap();
    assert_eq!(
        engine.handle.execute(resolve).await.unwrap_err(),
        CommandError::Conflict
    );
    let removed = task(engine.handle.execute(Command::Info { id }).await.unwrap());
    assert_eq!(
        engine
            .handle
            .execute(Command::ResolveTaskFile {
                id,
                revision: removed.revision
            })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    assert_eq!(std::fs::read(destination).unwrap(), b"ok");
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_record_without_path_ownership_cannot_open_a_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    driver.permits.add_permits(1);
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let created = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    let completed = state(&engine.handle, created.id, TaskState::Completed).await;
    stop(engine).await;
    // An ownership transfer must be enforced even if a stale record still says completed.
    let database = rusqlite::Connection::open(paths.database()).unwrap();
    database
        .execute(
            "DELETE FROM destination_owners WHERE task_id=?1",
            [completed.id],
        )
        .unwrap();
    drop(database);
    let engine = Engine::spawn(paths, driver).unwrap();
    assert_eq!(
        engine
            .handle
            .execute(Command::ResolveTaskFile {
                id: completed.id,
                revision: completed.revision
            })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    assert_eq!(
        std::fs::read(completed.save_dir.join(completed.file_name)).unwrap(),
        b"ok"
    );
    stop(engine).await;
}
