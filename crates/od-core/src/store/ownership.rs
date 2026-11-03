use super::*;

impl TaskStore {
    /// Removed records keep history, but cannot regain a path claimed by a later task.
    pub fn owns_destination(&self, id: TaskId) -> anyhow::Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM destination_owners o JOIN tasks t ON t.id=o.task_id
             WHERE t.id=?1 AND t.target_key=o.target_key)",
            [id],
            |row| row.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_eight_migration_keeps_existing_tasks_in_normal_resume_mode() {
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
        ] {
            legacy.execute_batch(migration).unwrap();
        }
        legacy.execute("INSERT INTO tasks(source,save_dir,file_name,target_key,state) VALUES('https://example.test/file','downloads','file','file','paused')", []).unwrap();
        legacy.pragma_update(None, "user_version", 8).unwrap();
        drop(legacy);
        let store = TaskStore::open(&path).unwrap();
        assert!(!store.get(1).unwrap().resume_only);
        assert!(store.owns_destination(1).unwrap());
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            8
        );
    }

    #[test]
    fn legacy_migration_keeps_live_owners_and_refuses_ambiguous_removed_history() {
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
        ] {
            legacy.execute_batch(migration).unwrap();
        }
        for (id, key, state) in [
            (1, "live", "removed"),
            (2, "live", "paused"),
            (3, "live", "removed"),
            (4, "alone", "removed"),
            (5, "ambiguous", "removed"),
            (6, "ambiguous", "removed"),
        ] {
            legacy.execute(
                "INSERT INTO tasks(id,source,save_dir,file_name,target_key,state,deleted_at,previous_state)
                 VALUES(?1,'https://example.test/file','downloads',?2,?2,?3,?4,?5)",
                params![id, key, state, (state == "removed").then_some(1), (state == "removed").then_some("paused")],
            ).unwrap();
        }
        legacy.pragma_update(None, "user_version", 7).unwrap();
        drop(legacy);
        let mut store = TaskStore::open(&path).unwrap();
        assert_eq!(
            (1..=6)
                .map(|id| store.owns_destination(id).unwrap())
                .collect::<Vec<_>>(),
            vec![false, true, false, true, false, false]
        );
        assert!(store.transition(1, TaskState::Paused, 2).is_err());
        assert!(store.transition(5, TaskState::Paused, 2).is_err());
        assert!(store.transition(4, TaskState::Paused, 2).is_ok());
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            7
        );
    }

    #[test]
    fn response_names_release_the_previous_claim_and_replace_only_removed_claims() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let mut old_input = super::super::tests::input(directory.path());
        old_input.file_name = Some("server.bin".into());
        let old = store.add(old_input, 1).unwrap();
        store.transition(old.id, TaskState::Removed, 2).unwrap();
        let first = store
            .add(super::super::tests::input(directory.path()), 3)
            .unwrap();
        store.transition(first.id, TaskState::Running, 4).unwrap();
        let renamed = store.resolve_name(first.id, "server.bin", 5).unwrap();
        assert_eq!(renamed.file_name, "server.bin");
        assert!(!store.owns_destination(old.id).unwrap());
        assert!(store.owns_destination(first.id).unwrap());
        let second = store
            .add(super::super::tests::input(directory.path()), 6)
            .unwrap();
        assert_eq!(second.file_name, first.file_name);
        assert!(store.owns_destination(second.id).unwrap());
        assert!(store.owns_destination(first.id).unwrap());
    }
}
