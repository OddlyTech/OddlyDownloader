use super::*;

#[test]
fn replacement_registration_rolls_back_old_history_if_the_new_task_is_invalid() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
    let mut input = tests::input(directory.path());
    input.file_name = Some("file.bin".into());
    let task = store.add(input.clone(), 1).unwrap();
    store.transition(task.id, TaskState::Running, 2).unwrap();
    store.progress(task.id, 2, Some(2), 3).unwrap();
    let completed = store.transition(task.id, TaskState::Completed, 4).unwrap();
    std::fs::write(completed.destination(), b"ok").unwrap();
    let conflict = store.creation_conflict(&input).unwrap().unwrap();
    input.category_id = Some(i64::MAX);
    assert!(
        store
            .replace_file(
                input,
                conflict.overwrite.unwrap(),
                conflict.existing_task,
                5
            )
            .is_err()
    );
    assert_eq!(store.get(task.id).unwrap().state, TaskState::Completed);
    assert!(store.owns_destination(task.id).unwrap());
    assert_eq!(store.list(true).unwrap().len(), 1);
    assert_eq!(std::fs::read(completed.destination()).unwrap(), b"ok");
}

#[test]
fn version_nine_migration_never_grants_existing_tasks_permission_to_overwrite() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tasks.sqlite3");
    let legacy = Connection::open(&path).unwrap();
    for migration in [
        MIGRATION_1,
        MIGRATION_2,
        MIGRATION_3,
        MIGRATION_4,
        MIGRATION_5,
        MIGRATION_6,
        MIGRATION_7,
        MIGRATION_8,
        MIGRATION_9,
    ] {
        legacy.execute_batch(migration).unwrap();
    }
    legacy.execute("INSERT INTO tasks(source,save_dir,file_name,target_key,state) VALUES('https://example.test/file','downloads','file','file','paused')", []).unwrap();
    legacy.pragma_update(None, "user_version", 9).unwrap();
    drop(legacy);
    let store = TaskStore::open(&path).unwrap();
    assert!(store.get(1).unwrap().replacement.is_none());
    let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
    assert_eq!(
        backup
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        9
    );
}
