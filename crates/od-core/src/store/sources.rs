use super::*;

impl TaskStore {
    pub fn refresh_source(
        &mut self,
        id: TaskId,
        source: &str,
        start: bool,
        now: i64,
    ) -> anyhow::Result<TaskRecord> {
        check_time(now)?;
        let source = validate_source(source)?;
        let before = self.get(id)?;
        if !matches!(
            before.state,
            TaskState::Paused | TaskState::Failed | TaskState::Queued
        ) || (before.replacement.is_none() && before.destination().try_exists()?)
        {
            bail!("source refresh requires an inactive, unpublished task");
        }
        let state = if start {
            TaskState::Queued
        } else {
            TaskState::Paused
        };
        let transaction = self.connection.unchecked_transaction()?;
        if crate::secrets::origin_key(&source)?
            != crate::secrets::origin_key(&validate_source(&before.source)?)?
        {
            self.clear_headers_inner(id)?;
        }
        let updated = self.connection.execute(
            "UPDATE tasks SET source=?1,source_refreshed=1,state=?2,error_code=NULL,updated_at=?3,revision=revision+1,kind=?6
             WHERE id=?4 AND revision=?5",
            params![source.as_str(), state.as_str(), now, id, before.revision as i64,
                if matches!(source.scheme(), "ftp" | "ftps") { "ftp" } else { "http" }],
        )?;
        if updated != 1 {
            bail!("task changed before its source could be refreshed");
        }
        transaction.commit()?;
        self.get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_two_database_loads_with_refresh_disabled_and_has_a_backup() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let legacy = Connection::open(&path).unwrap();
        legacy.execute_batch(MIGRATION_1).unwrap();
        legacy.execute_batch(MIGRATION_2).unwrap();
        legacy
            .execute(
                "INSERT INTO tasks(source,save_dir,file_name,target_key,state)
            VALUES('https://example.test/old','downloads','old.bin','old.bin','paused')",
                [],
            )
            .unwrap();
        legacy.pragma_update(None, "user_version", 2).unwrap();
        drop(legacy);
        let store = TaskStore::open(&path).unwrap();
        assert!(!store.get(1).unwrap().source_refreshed);
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            backup
                .query_row("SELECT source FROM tasks WHERE id=1", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "https://example.test/old"
        );
    }

    #[test]
    fn refresh_intent_survives_reopen_and_invalid_requests_leave_the_source_intact() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let mut store = TaskStore::open(&path).unwrap();
        let task = store
            .add(
                NewTask {
                    interactive_name: false,
                    category_id: None,
                    source: "https://example.test/old?token=old-secret".into(),
                    save_dir: directory.path().join("downloads"),
                    file_name: None,
                    options: None,
                    headers: Default::default(),
                    start: false,
                },
                1,
            )
            .unwrap();
        assert!(
            store
                .refresh_source(task.id, "https://user:password@example.test/new", false, 2)
                .is_err()
        );
        assert_eq!(store.get(task.id).unwrap().source, task.source);
        let updated = store
            .refresh_source(
                task.id,
                "https://example.test/new?token=new-secret",
                false,
                3,
            )
            .unwrap();
        assert!(updated.source_refreshed);
        assert_eq!(updated.file_name, task.file_name);
        assert_eq!(updated.state, TaskState::Paused);
        assert!(!format!("{updated:?}").contains("new-secret"));
        drop(store);
        let mut store = TaskStore::open(&path).unwrap();
        assert!(store.get(task.id).unwrap().source_refreshed);
        store.transition(task.id, TaskState::Queued, 4).unwrap();
        store.transition(task.id, TaskState::Running, 5).unwrap();
        assert!(
            store
                .refresh_source(task.id, &task.source, true, 6)
                .is_err()
        );
        assert!(store.get(task.id).unwrap().source.contains("/new"));
    }
}
