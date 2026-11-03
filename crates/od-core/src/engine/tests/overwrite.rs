use super::*;
use crate::creation::{CreationChoice, NameConflict};

fn choice(conflict: &NameConflict) -> CreationChoice {
    CreationChoice::Overwrite {
        original: conflict.overwrite.expect("replaceable file"),
        existing: conflict.existing_task,
    }
}

async fn ask(handle: &EngineHandle, input: NewTask) -> NameConflict {
    let Response::NameConflict { conflict } = handle
        .execute(Command::CreateTask {
            task: input,
            choice: CreationChoice::Ask,
            remember_numbering: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected conflict")
    };
    conflict
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overwrite_rechecks_stale_choices_and_keeps_original_through_removal_and_restore() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let Command::AddTask { task: input } = add(directory.path(), false) else {
        unreachable!()
    };
    std::fs::create_dir_all(&input.save_dir).unwrap();
    let destination = input.save_dir.join("file.bin");
    std::fs::write(&destination, b"original").unwrap();
    let first = ask(&engine.handle, input.clone()).await;
    std::fs::write(&destination, b"edited original").unwrap();
    let response = engine
        .handle
        .execute(Command::CreateTask {
            task: input.clone(),
            choice: choice(&first),
            remember_numbering: false,
        })
        .await
        .unwrap();
    assert!(matches!(response, Response::NameConflict { .. }));
    let conflict = ask(&engine.handle, input.clone()).await;
    let lease = crate::files::DestinationLease::acquire(&destination).unwrap();
    let create = Command::CreateTask {
        task: input,
        choice: choice(&conflict),
        remember_numbering: false,
    };
    assert_eq!(
        engine.handle.execute(create.clone()).await.unwrap_err(),
        CommandError::Conflict
    );
    drop(lease);
    let created = task(engine.handle.execute(create).await.unwrap());
    stop(engine).await;
    let store = TaskStore::open(&paths.database()).unwrap();
    let registered = store.get(created.id).unwrap();
    let replacement = registered.replacement.unwrap();
    assert!(store.owns_destination(created.id).unwrap());
    drop(store);
    crate::files::replacement::prepare(&destination, replacement, &|| false).unwrap();
    for suffix in [".odpart", ".odpart.json"] {
        std::fs::write(crate::files::sibling(&destination, suffix), b"partial").unwrap();
    }
    // A crash after preparing an identical replacement must not transfer ownership
    // of the original before the atomic rename has actually removed the partial.
    let partial = crate::files::sibling(&destination, ".odpart");
    std::fs::write(&partial, b"edited original").unwrap();
    let digest = crate::checksum::inspect(&partial, None).unwrap();
    crate::files::prepare_verified_replacement(
        &destination,
        &registered.source,
        &digest,
        Some(replacement.id),
    )
    .unwrap();
    let engine = Engine::spawn(paths.clone(), driver).unwrap();
    engine
        .handle
        .execute(Command::Remove {
            id: created.id,
            delete_files: true,
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"edited original");
    for suffix in [
        ".odpart",
        ".odpart.json",
        crate::files::replacement::PROOF_SUFFIX,
    ] {
        assert!(!crate::files::sibling(&destination, suffix).exists());
    }
    engine
        .handle
        .execute(Command::Restore { id: created.id })
        .await
        .unwrap();
    stop(engine).await;
    let store = TaskStore::open(&paths.database()).unwrap();
    assert_eq!(
        store.get(created.id).unwrap().replacement,
        Some(replacement)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_completed_task_transfers_ownership_without_removing_the_original_file() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    driver.permits.add_permits(1);
    let engine = Engine::spawn(paths.clone(), driver).unwrap();
    let original = task(
        engine
            .handle
            .execute(add(directory.path(), true))
            .await
            .unwrap(),
    );
    let original = state(&engine.handle, original.id, TaskState::Completed).await;
    let Command::AddTask { task: input } = add(directory.path(), false) else {
        unreachable!()
    };
    let conflict = ask(&engine.handle, input.clone()).await;
    assert_eq!(conflict.existing_task.unwrap().id, original.id);
    let replacement = task(
        engine
            .handle
            .execute(Command::CreateTask {
                task: input,
                choice: choice(&conflict),
                remember_numbering: false,
            })
            .await
            .unwrap(),
    );
    state(&engine.handle, original.id, TaskState::Removed).await;
    assert_eq!(replacement.file_name, original.file_name);
    assert_eq!(
        std::fs::read(original.save_dir.join(&original.file_name)).unwrap(),
        b"ok"
    );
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
    stop(engine).await;
    let store = TaskStore::open(&paths.database()).unwrap();
    assert!(!store.owns_destination(original.id).unwrap());
    assert!(store.owns_destination(replacement.id).unwrap());
    assert_eq!(
        store.get(original.id).unwrap().previous_state,
        Some(TaskState::Completed)
    );
}
