use super::*;
use crate::creation::{ConflictKind, CreationChoice, NameConflict, NameConflictDefault};

fn create(directory: &Path, choice: CreationChoice) -> Command {
    let Command::AddTask { task } = add(directory, false) else {
        unreachable!()
    };
    Command::CreateTask {
        task,
        choice,
        remember_numbering: false,
    }
}

fn conflict(response: Response) -> NameConflict {
    let Response::NameConflict { conflict } = response else {
        panic!("expected a name conflict")
    };
    conflict
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creation_asks_without_adding_and_numbering_keeps_every_existing_file() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths, driver).unwrap();
    let downloads = directory.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    for (suffix, expected) in [
        ("", ConflictKind::File),
        (".odpart", ConflictKind::Partial),
        (".odpart.json", ConflictKind::Partial),
        (crate::files::RECEIPT_SUFFIX, ConflictKind::Partial),
    ] {
        let existing = downloads.join(format!("file.bin{suffix}"));
        std::fs::write(&existing, b"keep this data").unwrap();
        let found = conflict(
            engine
                .handle
                .execute(create(directory.path(), CreationChoice::Ask))
                .await
                .unwrap(),
        );
        assert_eq!(found.kind, expected);
        assert!(!found.can_resume);
        assert!(found.existing_task.is_none());
        assert!(!serde_json::to_string(&found).unwrap().contains("private"));
        let Response::Tasks { tasks } = engine
            .handle
            .execute(Command::List {
                include_removed: true,
            })
            .await
            .unwrap()
        else {
            panic!("expected tasks")
        };
        assert!(tasks.is_empty());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep this data");
        std::fs::remove_file(existing).unwrap();
    }
    let blocked = downloads.join("file.bin");
    std::fs::create_dir(&blocked).unwrap();
    let found = conflict(
        engine
            .handle
            .execute(create(directory.path(), CreationChoice::Ask))
            .await
            .unwrap(),
    );
    assert_eq!(found.kind, ConflictKind::Other);
    let numbered = task(
        engine
            .handle
            .execute(create(directory.path(), CreationChoice::Number))
            .await
            .unwrap(),
    );
    assert_eq!(numbered.file_name, "file (1).bin");
    let cli = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    assert_eq!(cli.file_name, "file (2).bin");
    assert!(blocked.is_dir());
    stop(engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creation_resumes_the_same_task_and_rechecks_its_revision_and_source() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, mut started) = fixture();
    let engine = Engine::spawn(paths, driver).unwrap();
    let original = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    let found = conflict(
        engine
            .handle
            .execute(create(directory.path(), CreationChoice::Ask))
            .await
            .unwrap(),
    );
    assert!(found.can_resume);
    let existing = found.existing_task.unwrap();
    assert_eq!(existing.id, original.id);
    let resumed = task(
        engine
            .handle
            .execute(create(
                directory.path(),
                CreationChoice::Resume {
                    id: existing.id,
                    revision: existing.revision,
                },
            ))
            .await
            .unwrap(),
    );
    assert_eq!(resumed.id, original.id);
    assert_eq!(resumed.state, TaskState::Paused);
    assert_eq!(resumed.revision, original.revision);
    let Command::CreateTask {
        task: mut input, ..
    } = create(directory.path(), CreationChoice::Ask)
    else {
        unreachable!()
    };
    input.source = "https://example.test/file.bin?token=different".into();
    let found = conflict(
        engine
            .handle
            .execute(Command::CreateTask {
                task: input,
                choice: CreationChoice::Resume {
                    id: existing.id,
                    revision: existing.revision,
                },
                remember_numbering: false,
            })
            .await
            .unwrap(),
    );
    assert!(!found.can_resume);
    engine
        .handle
        .execute(Command::Start { id: original.id })
        .await
        .unwrap();
    assert_eq!(started.recv().await, Some(original.id));
    engine
        .handle
        .execute(Command::Pause { id: original.id })
        .await
        .unwrap();
    let stale = conflict(
        engine
            .handle
            .execute(create(
                directory.path(),
                CreationChoice::Resume {
                    id: existing.id,
                    revision: existing.revision,
                },
            ))
            .await
            .unwrap(),
    );
    assert!(stale.can_resume);
    assert!(stale.existing_task.as_ref().unwrap().revision > existing.revision);
    let current = stale.existing_task.unwrap();
    let Command::CreateTask { mut task, .. } = create(directory.path(), CreationChoice::Ask) else {
        unreachable!()
    };
    task.start = true;
    task.options = Some(TaskOptions {
        connections: Some(17),
        ..Default::default()
    });
    task.category_id = Some(4);
    let reused = super::task(
        engine
            .handle
            .execute(Command::CreateTask {
                task,
                choice: CreationChoice::Resume {
                    id: current.id,
                    revision: current.revision,
                },
                remember_numbering: false,
            })
            .await
            .unwrap(),
    );
    assert_eq!(reused.id, original.id);
    assert_eq!(reused.category_id, original.category_id);
    assert_eq!(started.recv().await, Some(original.id));
    stop(engine).await;
    let store = TaskStore::open(&directory.path().join("oddlydownloader.sqlite3")).unwrap();
    assert_eq!(store.list(true).unwrap().len(), 1);
    assert_ne!(
        store.get(original.id).unwrap().options.connections,
        Some(17)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remembered_numbering_survives_reopening_and_invalid_choices_have_no_effect() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let Command::CreateTask { task: input, .. } = create(directory.path(), CreationChoice::Ask)
    else {
        unreachable!()
    };
    assert_eq!(
        engine
            .handle
            .execute(Command::CreateTask {
                task: input.clone(),
                choice: CreationChoice::Ask,
                remember_numbering: true
            })
            .await
            .unwrap_err(),
        CommandError::InvalidRequest
    );
    assert!(!directory.path().join("downloads").exists());
    engine
        .handle
        .execute(Command::CreateTask {
            task: input,
            choice: CreationChoice::Number,
            remember_numbering: true,
        })
        .await
        .unwrap();
    stop(engine).await;
    let engine = Engine::spawn(paths, driver).unwrap();
    let Response::Settings { settings } =
        engine.handle.execute(Command::GetSettings).await.unwrap()
    else {
        panic!("expected settings")
    };
    assert_eq!(settings.name_conflict, NameConflictDefault::Number);
    let numbered = task(
        engine
            .handle
            .execute(add(directory.path(), false))
            .await
            .unwrap(),
    );
    assert_eq!(numbered.file_name, "file (1).bin");
    stop(engine).await;
}

#[test]
fn creation_protocol_defaults_to_asking_and_old_add_commands_still_decode() {
    let directory = Path::new("downloads");
    let original = create(directory, CreationChoice::Number);
    let mut json = serde_json::to_value(original).unwrap();
    json.as_object_mut().unwrap().remove("choice");
    json.as_object_mut().unwrap().remove("remember_numbering");
    assert!(matches!(
        serde_json::from_value::<Command>(json).unwrap(),
        Command::CreateTask {
            choice: CreationChoice::Ask,
            remember_numbering: false,
            ..
        }
    ));
    let json = serde_json::to_value(add(directory, false)).unwrap();
    assert!(matches!(
        serde_json::from_value::<Command>(json).unwrap(),
        Command::AddTask { .. }
    ));
}
