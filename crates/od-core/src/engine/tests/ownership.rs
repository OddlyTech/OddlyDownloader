use super::*;
use crate::creation::CreationChoice;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_adoption_locks_the_path_and_persists_its_resume_requirement() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let Command::AddTask { task: input } = add(directory.path(), false) else {
        unreachable!()
    };
    std::fs::create_dir_all(&input.save_dir).unwrap();
    let destination = input.save_dir.join("file.bin");
    std::fs::write(
        crate::files::sibling(&destination, ".odpart"),
        b"untouched data",
    )
    .unwrap();
    std::fs::write(
        crate::files::sibling(&destination, ".odpart.json"),
        b"unverified checkpoint",
    )
    .unwrap();
    let lease = crate::files::DestinationLease::acquire(&destination).unwrap();
    let command = Command::CreateTask {
        task: input,
        choice: CreationChoice::ContinuePartial,
        remember_numbering: false,
    };
    assert_eq!(
        engine.handle.execute(command.clone()).await.unwrap_err(),
        CommandError::Conflict
    );
    drop(lease);
    let adopted = task(engine.handle.execute(command).await.unwrap());
    assert_eq!(adopted.file_name, "file.bin");
    stop(engine).await;
    let store = TaskStore::open(&paths.database()).unwrap();
    let stored = store.get(adopted.id).unwrap();
    assert!(stored.resume_only && stored.name_resolved);
    assert!(store.owns_destination(adopted.id).unwrap());
    assert_eq!(
        std::fs::read(crate::files::sibling(&destination, ".odpart")).unwrap(),
        b"untouched data"
    );
    assert_eq!(
        std::fs::read(crate::files::sibling(&destination, ".odpart.json")).unwrap(),
        b"unverified checkpoint"
    );
    drop(store);
    let engine = Engine::spawn(paths.clone(), driver).unwrap();
    engine
        .handle
        .execute(Command::Remove {
            id: adopted.id,
            delete_files: true,
        })
        .await
        .unwrap();
    engine
        .handle
        .execute(Command::Restore { id: adopted.id })
        .await
        .unwrap();
    stop(engine).await;
    let store = TaskStore::open(&paths.database()).unwrap();
    assert!(!store.get(adopted.id).unwrap().resume_only);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_history_cannot_delete_or_restore_files_owned_by_a_later_task() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    driver.permits.add_permits(1);
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let original = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    let original = state(&engine.handle, original.id, TaskState::Completed).await;
    engine
        .handle
        .execute(Command::Remove {
            id: original.id,
            delete_files: false,
        })
        .await
        .unwrap();
    let destination = original.save_dir.join(&original.file_name);
    assert_eq!(std::fs::read(&destination).unwrap(), b"ok");
    std::fs::remove_file(&destination).unwrap();
    let replacement = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    assert_eq!(replacement.file_name, original.file_name);
    for (suffix, bytes) in [
        ("", b"new final".as_slice()),
        (".odpart", b"new partial".as_slice()),
        (".odpart.json", b"new checkpoint".as_slice()),
    ] {
        std::fs::write(crate::files::sibling(&destination, suffix), bytes).unwrap();
    }
    stop(engine).await;
    let engine = Engine::spawn(paths, driver).unwrap();
    assert_eq!(
        engine
            .handle
            .execute(Command::Remove {
                id: original.id,
                delete_files: true
            })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    assert_eq!(
        engine
            .handle
            .execute(Command::Restore { id: original.id })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    engine
        .handle
        .execute(Command::Remove {
            id: replacement.id,
            delete_files: false,
        })
        .await
        .unwrap();
    // A freed unique index must not give the older history row its ownership back.
    assert_eq!(
        engine
            .handle
            .execute(Command::Restore { id: original.id })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    let restored = task(
        engine
            .handle
            .execute(Command::Restore { id: replacement.id })
            .await
            .unwrap(),
    );
    assert_eq!(restored.state, TaskState::Paused);
    for (suffix, bytes) in [
        ("", b"new final".as_slice()),
        (".odpart", b"new partial".as_slice()),
        (".odpart.json", b"new checkpoint".as_slice()),
    ] {
        assert_eq!(
            std::fs::read(crate::files::sibling(&destination, suffix)).unwrap(),
            bytes
        );
    }
    stop(engine).await;
}
