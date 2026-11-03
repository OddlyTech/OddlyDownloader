use super::*;

mod response;

impl TaskStore {
    /// Reserve the response name before a driver can open any data file there.
    pub fn resolve_name(
        &mut self,
        id: TaskId,
        suggested: &str,
        now: i64,
    ) -> anyhow::Result<TaskRecord> {
        check_time(now)?;
        let task = self.get(id)?;
        if task.state != TaskState::Running {
            bail!("response naming requires a running task");
        }
        if task.name_resolved || task.source_refreshed || task.done_bytes != 0 {
            return Ok(task);
        }
        // This also protects legacy partial data with no database progress yet.
        if destination_occupied(&task.destination())? {
            return Ok(task);
        }
        let base = sanitize_filename(suggested);
        let mut chosen = None;
        for number in 0..10_000 {
            let name = numbered_filename(&base, number);
            let path = task.save_dir.join(&name);
            let key = target_key(&path)?;
            let reserved: bool = self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE target_key=?1 AND state <> 'removed' AND id<>?2)",
                params![key, id],
                |row| row.get(0),
            )?;
            if !reserved && !destination_occupied(&path)? {
                chosen = Some((name, key));
                break;
            }
        }
        let (name, key) = chosen.context("no available response filename")?;
        let updated = self.connection.execute(
            "UPDATE tasks SET file_name=?1,target_key=?2,
             category_id=CASE WHEN category_auto=1 THEN ?3 ELSE category_id END,name_resolved=1,
             updated_at=?4,revision=revision+1 WHERE id=?5 AND revision=?6",
            params![
                name,
                key,
                category_for_filename(&name),
                now,
                id,
                task.revision as i64
            ],
        )?;
        if updated != 1 {
            bail!("task changed before its name could be saved");
        }
        self.get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(store: &mut TaskStore, directory: &Path, name: Option<&str>) -> TaskRecord {
        let task = store
            .add(
                NewTask {
                    interactive_name: false,
                    category_id: None,
                    source: "https://example.test/download?token=private".into(),
                    save_dir: directory.to_owned(),
                    file_name: name.map(str::to_owned),
                    options: None,
                    headers: Default::default(),
                    start: true,
                },
                1,
            )
            .unwrap();
        store.transition(task.id, TaskState::Running, 2).unwrap()
    }

    #[test]
    fn response_names_are_reserved_numbered_and_stable_after_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let mut store = TaskStore::open(&path).unwrap();
        let one = add(&mut store, directory.path(), None);
        let two = add(&mut store, directory.path(), None);
        let explicit = add(&mut store, directory.path(), Some("manual.bin"));
        std::fs::write(directory.path().join("report.zip"), b"existing").unwrap();
        let one = store.resolve_name(one.id, "../../report.zip", 3).unwrap();
        let two = store.resolve_name(two.id, "report.zip", 4).unwrap();
        assert_eq!(one.file_name, "report (1).zip");
        assert_eq!(two.file_name, "report (2).zip");
        assert_eq!(one.category_id, 1);
        assert!(one.name_resolved);
        assert_eq!(
            store
                .resolve_name(explicit.id, "server.zip", 5)
                .unwrap()
                .file_name,
            "manual.bin"
        );
        drop(store);
        let mut store = TaskStore::open(&path).unwrap();
        assert_eq!(
            store
                .resolve_name(one.id, "changed.pdf", 6)
                .unwrap()
                .file_name,
            one.file_name
        );
        assert_eq!(
            std::fs::read(directory.path().join("report.zip")).unwrap(),
            b"existing"
        );
    }

    #[test]
    fn partial_files_and_refreshed_sources_keep_their_paths() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let task = add(&mut store, directory.path(), None);
        let part = crate::files::sibling(&task.destination(), ".odpart");
        std::fs::write(&part, b"partial").unwrap();
        assert_eq!(
            store.resolve_name(task.id, "new.zip", 3).unwrap().file_name,
            task.file_name
        );
        assert_eq!(std::fs::read(part).unwrap(), b"partial");
        let second = add(&mut store, directory.path(), None);
        store.fail(second.id, TaskFailure::Network, 4).unwrap();
        store
            .refresh_source(second.id, "https://example.test/renewed", true, 5)
            .unwrap();
        store.transition(second.id, TaskState::Running, 6).unwrap();
        assert_eq!(
            store
                .resolve_name(second.id, "renewed.zip", 7)
                .unwrap()
                .file_name,
            second.file_name
        );
    }

    #[test]
    fn version_three_migration_keeps_legacy_paths_and_backs_up() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let legacy = Connection::open(&path).unwrap();
        for migration in [MIGRATION_1, MIGRATION_2, MIGRATION_3] {
            legacy.execute_batch(migration).unwrap();
        }
        legacy
            .execute(
                "INSERT INTO tasks(source,save_dir,file_name,target_key,state)
             VALUES('https://example.test/file','downloads','manual.bin','manual.bin','paused')",
                [],
            )
            .unwrap();
        legacy.pragma_update(None, "user_version", 3).unwrap();
        drop(legacy);
        let store = TaskStore::open(&path).unwrap();
        assert!(store.get(1).unwrap().name_resolved);
        assert_eq!(store.get(1).unwrap().file_name, "manual.bin");
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            3
        );
    }

    #[test]
    fn explicit_categories_survive_response_names_and_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let mut store = TaskStore::open(&path).unwrap();
        let mut input = super::super::tests::input(directory.path());
        input.category_id = Some(4);
        let task = store.add(input, 1).unwrap();
        assert_eq!(task.category_id, 4);
        assert!(!task.category_auto);
        store.transition(task.id, TaskState::Running, 2).unwrap();
        let renamed = store.resolve_name(task.id, "server.zip", 3).unwrap();
        assert_eq!(renamed.file_name, "server.zip");
        assert_eq!(renamed.category_id, 4);
        drop(store);
        let store = TaskStore::open(&path).unwrap();
        let restored = store.get(task.id).unwrap();
        assert_eq!(restored.category_id, 4);
        assert!(!restored.category_auto);
    }

    #[test]
    fn version_six_migration_preserves_automatic_categories_and_rejects_unknown_ids() {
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
        ] {
            legacy.execute_batch(migration).unwrap();
        }
        legacy.execute(
            "INSERT INTO tasks(source,save_dir,file_name,target_key,state,category_id)
             VALUES('https://example.test/file','downloads','existing.zip','existing.zip','paused',1)",
            [],
        ).unwrap();
        legacy.pragma_update(None, "user_version", 6).unwrap();
        drop(legacy);
        let mut store = TaskStore::open(&path).unwrap();
        let task = store.get(1).unwrap();
        assert!(task.category_auto);
        assert_eq!(task.category_id, 1);
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            6
        );
        let output = directory.path().join("must-not-be-created");
        let mut input = super::super::tests::input(&output);
        input.category_id = Some(9999);
        assert!(store.add(input, 2).is_err());
        assert!(!output.exists());
        assert_eq!(store.list(true).unwrap().len(), 1);
    }
}
