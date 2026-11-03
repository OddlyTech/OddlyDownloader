use super::*;

#[test]
fn response_overwrite_rechecks_the_target_and_transfers_ownership_on_the_same_task() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tasks.sqlite3");
    let mut store = TaskStore::open(&path).unwrap();
    let mut old = crate::store::tests::input(directory.path());
    old.file_name = Some("reply.zip".into());
    let old = store.add(old, 1).unwrap();
    store.transition(old.id, TaskState::Running, 2).unwrap();
    store.progress(old.id, 3, Some(3), 3).unwrap();
    store.transition(old.id, TaskState::Completed, 4).unwrap();
    std::fs::write(old.destination(), b"old").unwrap();
    let mut input = crate::store::tests::input(directory.path());
    input.interactive_name = true;
    input.category_id = Some(4);
    let current = store.add(input, 5).unwrap();
    store.transition(current.id, TaskState::Running, 6).unwrap();
    let first = store
        .response_conflict(current.id, "reply.zip")
        .unwrap()
        .unwrap();
    let stale = CreationChoice::Overwrite {
        original: first.overwrite.unwrap(),
        existing: first.existing_task,
    };
    let held = crate::files::DestinationLease::acquire(&old.destination()).unwrap();
    assert!(
        store
            .apply_response_choice(current.id, "reply.zip", stale, 7)
            .unwrap()
            .is_none()
    );
    assert_eq!(store.get(old.id).unwrap().state, TaskState::Completed);
    drop(held);
    std::fs::write(old.destination(), b"changed original").unwrap();
    assert!(
        store
            .apply_response_choice(current.id, "reply.zip", stale, 8)
            .unwrap()
            .is_none()
    );
    let latest = store
        .response_conflict(current.id, "reply.zip")
        .unwrap()
        .unwrap();
    let (renamed, previous) = store
        .apply_response_choice(
            current.id,
            "reply.zip",
            CreationChoice::Overwrite {
                original: latest.overwrite.unwrap(),
                existing: latest.existing_task,
            },
            9,
        )
        .unwrap()
        .unwrap();
    assert_eq!(renamed.id, current.id);
    assert_eq!(renamed.file_name, "reply.zip");
    assert_eq!(renamed.category_id, 4);
    assert!(renamed.name_resolved && renamed.replacement.is_some() && !renamed.resume_only);
    assert_eq!(previous.unwrap().state, TaskState::Removed);
    assert!(store.owns_destination(current.id).unwrap());
    assert!(!store.owns_destination(old.id).unwrap());
    assert_eq!(
        std::fs::read(old.destination()).unwrap(),
        b"changed original"
    );
    drop(store);
    let store = TaskStore::open(&path).unwrap();
    let restored = store.get(current.id).unwrap();
    assert!(restored.interactive_name && restored.name_resolved);
    assert_eq!(restored.replacement, renamed.replacement);
}

#[test]
fn version_ten_migration_leaves_existing_tasks_noninteractive_and_backs_up() {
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
        MIGRATION_10,
    ] {
        legacy.execute_batch(migration).unwrap();
    }
    legacy.execute("INSERT INTO tasks(source,save_dir,file_name,target_key,state,name_resolved) VALUES('https://example.test/file','downloads','file','file','paused',0)", []).unwrap();
    legacy.pragma_update(None, "user_version", 10).unwrap();
    drop(legacy);
    let store = TaskStore::open(&path).unwrap();
    let task = store.get(1).unwrap();
    assert!(!task.interactive_name && !task.name_resolved);
    let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
    assert_eq!(
        backup
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        10
    );
}
