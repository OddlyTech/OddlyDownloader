//! Ciphertext and credential-reference transactions; the keychain is never called here.

use super::*;
use crate::secrets::{
    LoginReference, SealedHeaders, SecretId, SiteLogin, normalize_prefix, origin_key, scope_matches,
};

impl TaskStore {
    /// Journal a fresh reference before the asynchronous keychain write begins.
    pub fn register_secret(&mut self, key: &SecretId) -> anyhow::Result<()> {
        let pending: u32 =
            self.connection
                .query_row("SELECT count(*) FROM secret_cleanup", [], |row| row.get(0))?;
        if pending >= 4096 {
            bail!("credential cleanup is required before creating more secrets");
        }
        if self.secret_referenced(key)? {
            bail!("credential reference already exists");
        }
        self.connection.execute(
            "INSERT INTO secret_cleanup(key_ref) VALUES(?1)",
            [key.as_str()],
        )?;
        Ok(())
    }

    fn secret_referenced(&self, key: &SecretId) -> anyhow::Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM site_logins WHERE keychain_key=?1) OR EXISTS(SELECT 1 FROM task_requests WHERE key_ref=?1) OR EXISTS(SELECT 1 FROM proxy_logins WHERE keychain_key=?1)",
            [key.as_str()], |row| row.get(0),
        )?)
    }

    pub fn pending_secret_cleanup(&self) -> anyhow::Result<Vec<SecretId>> {
        let mut statement = self
            .connection
            .prepare("SELECT key_ref FROM secret_cleanup ORDER BY key_ref")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|value| Ok(SecretId::try_from(value?)?))
            .collect()
    }

    pub fn acknowledge_secret_cleanup(&mut self, key: &SecretId) -> anyhow::Result<()> {
        if self.secret_referenced(key)? {
            bail!("cannot remove an active credential reference");
        }
        self.connection.execute(
            "DELETE FROM secret_cleanup WHERE key_ref=?1",
            [key.as_str()],
        )?;
        Ok(())
    }

    pub fn site_logins(&self) -> anyhow::Result<Vec<SiteLogin>> {
        let mut statement = self.connection.prepare(
            "SELECT id,url_prefix,username,revision FROM site_logins ORDER BY url_prefix",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(SiteLogin {
                    id: row.get(0)?,
                    url_prefix: row.get(1)?,
                    username: row.get(2)?,
                    revision: unsigned(row, 3)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    pub fn matching_login(&self, source: &url::Url) -> anyhow::Result<Option<LoginReference>> {
        let login = self
            .site_logins()?
            .into_iter()
            .filter(|login| scope_matches(&login.url_prefix, source))
            .max_by_key(|login| login.url_prefix.len());
        login
            .map(|login| {
                let key: String = self.connection.query_row(
                    "SELECT keychain_key FROM site_logins WHERE id=?1",
                    [login.id],
                    |row| row.get(0),
                )?;
                Ok(LoginReference {
                    login,
                    key: SecretId::try_from(key)?,
                })
            })
            .transpose()
    }

    pub fn put_site_login(
        &mut self,
        prefix: &str,
        username: &str,
        key: &SecretId,
    ) -> anyhow::Result<SiteLogin> {
        let prefix = normalize_prefix(prefix)?;
        let transaction = self.connection.unchecked_transaction()?;
        let previous: Option<String> = transaction
            .query_row(
                "SELECT keychain_key FROM site_logins WHERE url_prefix=?1",
                [&prefix],
                |row| row.get(0),
            )
            .optional()?;
        let count: u32 =
            transaction.query_row("SELECT count(*) FROM site_logins", [], |row| row.get(0))?;
        if previous.is_none() && count >= 1024 {
            bail!("site login limit reached");
        }
        self.require_pending_secret(key)?;
        let revision = self.next_login_revision()?;
        if let Some(previous) = previous {
            let previous = SecretId::try_from(previous)?;
            transaction.execute(
                "INSERT OR IGNORE INTO secret_cleanup(key_ref) VALUES(?1)",
                [previous.as_str()],
            )?;
        }
        transaction.execute(
            "INSERT INTO site_logins(url_prefix,username,keychain_key,revision) VALUES(?1,?2,?3,?4) ON CONFLICT(url_prefix) DO UPDATE SET username=excluded.username,keychain_key=excluded.keychain_key,revision=excluded.revision",
            params![prefix, username, key.as_str(), i64::try_from(revision)?],
        )?;
        transaction.execute(
            "DELETE FROM secret_cleanup WHERE key_ref=?1",
            [key.as_str()],
        )?;
        let id: i64 = transaction.query_row(
            "SELECT id FROM site_logins WHERE url_prefix=?1",
            [&prefix],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(SiteLogin {
            id,
            url_prefix: prefix,
            username: username.to_owned(),
            revision,
        })
    }

    /// Shared across both account tables so delete/recreate cannot reuse a version.
    pub(super) fn next_login_revision(&self) -> rusqlite::Result<u64> {
        self.connection.query_row(
            "UPDATE credential_clock SET revision=revision+1 WHERE singleton=1 RETURNING revision",
            [],
            |row| unsigned(row, 0),
        )
    }

    pub fn remove_site_login(&mut self, id: i64) -> anyhow::Result<SecretId> {
        let transaction = self.connection.transaction()?;
        let key: String = transaction.query_row(
            "SELECT keychain_key FROM site_logins WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        let key = SecretId::try_from(key)?;
        transaction.execute(
            "INSERT OR IGNORE INTO secret_cleanup(key_ref) VALUES(?1)",
            [key.as_str()],
        )?;
        transaction.execute("DELETE FROM site_logins WHERE id=?1", [id])?;
        transaction.commit()?;
        Ok(key)
    }

    pub(super) fn require_pending_secret(&self, key: &SecretId) -> anyhow::Result<()> {
        let pending: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM secret_cleanup WHERE key_ref=?1)",
            [key.as_str()],
            |row| row.get(0),
        )?;
        if !pending || self.secret_referenced(key)? {
            bail!("credential write was not prepared");
        }
        Ok(())
    }

    pub fn request_headers(&self, id: TaskId) -> anyhow::Result<Option<SealedHeaders>> {
        let stored: Option<(String, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT key_ref,sealed FROM task_requests WHERE task_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        stored
            .map(|(key, bytes)| {
                if bytes.len() > 2 * 1024 * 1024 {
                    bail!("encrypted request exceeds size limit");
                }
                let sealed: SealedHeaders = serde_json::from_slice(&bytes)?;
                if sealed.key.as_str() != key {
                    bail!("credential reference mismatch");
                }
                Ok(sealed)
            })
            .transpose()
    }

    pub fn add_with_headers(
        &mut self,
        mut input: NewTask,
        sealed: &SealedHeaders,
        now: i64,
    ) -> anyhow::Result<TaskRecord> {
        input.headers.validate()?;
        input.headers = Default::default();
        let transaction = self.connection.unchecked_transaction()?;
        let task = self.insert_task(input, now)?;
        self.attach_headers_inner(&task, sealed)?;
        transaction.commit()?;
        self.get(task.id)
    }

    pub fn replace_headers(
        &mut self,
        id: TaskId,
        sealed: Option<&SealedHeaders>,
        now: i64,
    ) -> anyhow::Result<TaskRecord> {
        let task = self.get(id)?;
        if !matches!(
            task.state,
            TaskState::Paused | TaskState::Failed | TaskState::Queued
        ) {
            bail!("request data requires an inactive task");
        }
        let transaction = self.connection.unchecked_transaction()?;
        self.clear_headers_inner(id)?;
        if let Some(sealed) = sealed {
            self.attach_headers_inner(&task, sealed)?;
        }
        self.save(task, now)?;
        transaction.commit()?;
        self.get(id)
    }

    fn attach_headers_inner(
        &self,
        task: &TaskRecord,
        sealed: &SealedHeaders,
    ) -> anyhow::Result<()> {
        self.require_pending_secret(&sealed.key)?;
        let source = validate_source(&task.source)?;
        if !matches!(source.scheme(), "http" | "https") || sealed.origin != origin_key(&source)? {
            bail!("request data origin mismatch");
        }
        self.connection.execute(
            "INSERT INTO task_requests(task_id,key_ref,sealed) VALUES(?1,?2,?3)",
            params![task.id, sealed.key.as_str(), serde_json::to_vec(sealed)?],
        )?;
        self.connection.execute(
            "DELETE FROM secret_cleanup WHERE key_ref=?1",
            [sealed.key.as_str()],
        )?;
        Ok(())
    }

    pub(super) fn clear_headers_inner(&self, id: TaskId) -> anyhow::Result<()> {
        self.connection.execute("INSERT OR IGNORE INTO secret_cleanup(key_ref) SELECT key_ref FROM task_requests WHERE task_id=?1", [id])?;
        self.connection
            .execute("DELETE FROM task_requests WHERE task_id=?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{
        open_headers, seal_headers,
        tests::{MemorySecrets, headers},
    };

    #[test]
    fn version_four_migration_keeps_old_tasks_without_request_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let legacy = Connection::open(&path).unwrap();
        for migration in [MIGRATION_1, MIGRATION_2, MIGRATION_3, MIGRATION_4] {
            legacy.execute_batch(migration).unwrap();
        }
        legacy.execute_batch("INSERT INTO tasks(source,file_name,save_dir,target_key,state) VALUES('https://example.test/','old.bin','downloads','old','paused'); PRAGMA user_version=4;").unwrap();
        drop(legacy);
        let store = TaskStore::open(&path).unwrap();
        assert!(!store.get(1).unwrap().has_request_headers);
        assert!(store.site_logins().unwrap().is_empty());
        assert!(store.pending_secret_cleanup().unwrap().is_empty());
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            4
        );
    }

    #[test]
    fn request_ciphertext_survives_restart_and_completion_journals_key_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let mut store = TaskStore::open(&path).unwrap();
        let vault = MemorySecrets::default();
        let mut input = super::super::tests::input(directory.path());
        input.headers = headers();
        let key = SecretId::random().unwrap();
        store.register_secret(&key).unwrap();
        let sealed = seal_headers(
            &vault,
            key.clone(),
            &validate_source(&input.source).unwrap(),
            &input.headers,
        )
        .unwrap();
        let task = store.add_with_headers(input, &sealed, 1).unwrap();
        assert!(task.has_request_headers);
        assert!(store.pending_secret_cleanup().unwrap().is_empty());
        assert!(!format!("{task:?}").contains("fixture-secret"));
        drop(store);
        for file in std::fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_type().unwrap().is_file())
        {
            assert!(
                !String::from_utf8_lossy(&std::fs::read(file.path()).unwrap())
                    .contains("fixture-secret")
            );
        }
        let mut store = TaskStore::open(&path).unwrap();
        assert_eq!(
            open_headers(&vault, &store.request_headers(task.id).unwrap().unwrap()).unwrap(),
            headers()
        );
        store.transition(task.id, TaskState::Running, 2).unwrap();
        store.progress(task.id, 1, Some(1), 3).unwrap();
        let complete = store.transition(task.id, TaskState::Completed, 4).unwrap();
        assert!(!complete.has_request_headers);
        assert!(store.request_headers(task.id).unwrap().is_none());
        assert_eq!(store.pending_secret_cleanup().unwrap(), vec![key.clone()]);
        store.acknowledge_secret_cleanup(&key).unwrap();
        assert!(store.pending_secret_cleanup().unwrap().is_empty());
    }

    #[test]
    fn site_login_selection_replacement_and_deletion_do_not_store_passwords() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let first = SecretId::random().unwrap();
        store.register_secret(&first).unwrap();
        store
            .put_site_login("https://EXAMPLE.test/", "alice", &first)
            .unwrap();
        let second = SecretId::random().unwrap();
        store.register_secret(&second).unwrap();
        let specific = store
            .put_site_login("https://example.test/private", "bob", &second)
            .unwrap();
        let target = url::Url::parse("https://example.test/private/file").unwrap();
        assert_eq!(
            store.matching_login(&target).unwrap().unwrap().login.id,
            specific.id
        );
        let third = SecretId::random().unwrap();
        store.register_secret(&third).unwrap();
        assert_eq!(
            store
                .put_site_login(&specific.url_prefix, "new", &third)
                .unwrap()
                .id,
            specific.id
        );
        assert_eq!(store.pending_secret_cleanup().unwrap(), vec![second]);
        assert_eq!(store.remove_site_login(specific.id).unwrap(), third);
        assert_eq!(store.matching_login(&target).unwrap().unwrap().key, first);
    }

    #[test]
    fn cross_origin_refresh_and_removal_clear_headers_in_the_same_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let vault = MemorySecrets::default();
        for removed in [false, true] {
            let mut input = super::super::tests::input(directory.path());
            input.start = false;
            input.headers = headers();
            let key = SecretId::random().unwrap();
            store.register_secret(&key).unwrap();
            let sealed = seal_headers(
                &vault,
                key.clone(),
                &validate_source(&input.source).unwrap(),
                &input.headers,
            )
            .unwrap();
            let task = store.add_with_headers(input, &sealed, 1).unwrap();
            let same_origin = store
                .refresh_source(task.id, "https://example.test/renewed", false, 2)
                .unwrap();
            assert!(same_origin.has_request_headers);
            let changed = if removed {
                store.transition(task.id, TaskState::Removed, 3).unwrap()
            } else {
                store
                    .refresh_source(task.id, "https://other.test/renewed", false, 3)
                    .unwrap()
            };
            assert!(!changed.has_request_headers);
            assert!(store.pending_secret_cleanup().unwrap().contains(&key));
        }
    }
}
