//! Single-owner SQLite storage with transactional, backed-up migrations.

mod creation;
mod hosts;
mod names;
mod ownership;
mod proxies;
#[cfg(test)]
mod replace_tests;
mod secrets;
mod sources;

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

use anyhow::{Context as _, bail};
use rusqlite::{Connection, OptionalExtension as _, Row, params};

use crate::files::destination_occupied;

use crate::model::{
    NewTask, TaskFailure, TaskId, TaskOptions, TaskRecord, TaskState, path_text, validate_source,
};
use crate::naming::{
    category_for_filename, numbered_filename, sanitize_filename, suggested_filename,
};

pub const SCHEMA_VERSION: u32 = 12;

const MIGRATION_1: &str = r#"
CREATE TABLE categories (
    id INTEGER PRIMARY KEY, name TEXT NOT NULL, extensions TEXT NOT NULL DEFAULT '[]',
    save_dir TEXT, sort INTEGER NOT NULL DEFAULT 0
);
INSERT INTO categories(id, name, sort) VALUES
    (1,'category-archives',1),(2,'category-video',2),(3,'category-audio',3),
    (4,'category-documents',4),(5,'category-programs',5),(6,'category-other',6);
CREATE TABLE queues (
    id INTEGER PRIMARY KEY, name TEXT NOT NULL, max_parallel INTEGER NOT NULL DEFAULT 3
    CHECK(max_parallel BETWEEN 1 AND 32), schedule TEXT, after_action TEXT,
    sort INTEGER NOT NULL DEFAULT 0
);
INSERT INTO queues(id,name) VALUES(1,'queue-default');
CREATE TABLE tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL DEFAULT 'http' CHECK(kind IN ('http','ftp','bt','hls','dash','ytdlp')),
    source TEXT NOT NULL, final_url TEXT, referer TEXT,
    file_name TEXT NOT NULL, save_dir TEXT NOT NULL, target_key TEXT NOT NULL,
    total_bytes INTEGER CHECK(total_bytes IS NULL OR total_bytes >= 0),
    done_bytes INTEGER NOT NULL DEFAULT 0 CHECK(done_bytes >= 0),
    state TEXT NOT NULL CHECK(state IN ('queued','running','pausing','paused','completed','failed','removed')),
    category_id INTEGER NOT NULL DEFAULT 6 REFERENCES categories(id),
    queue_id INTEGER NOT NULL DEFAULT 1 REFERENCES queues(id),
    queue_pos INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0,
    finished_at INTEGER, error_code TEXT, options TEXT NOT NULL DEFAULT '{}',
    deleted_at INTEGER, previous_state TEXT,
    CHECK(total_bytes IS NULL OR done_bytes <= total_bytes),
    CHECK((state = 'removed') = (deleted_at IS NOT NULL))
);
CREATE UNIQUE INDEX live_task_targets ON tasks(target_key) WHERE state <> 'removed';
CREATE INDEX task_queue_order ON tasks(queue_id, queue_pos, id);
"#;

const MIGRATION_2: &str = r#"
ALTER TABLE tasks ADD COLUMN revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0);
CREATE INDEX task_scheduling ON tasks(state, queue_pos, id);
CREATE TABLE host_profiles (
    host TEXT PRIMARY KEY, best_connections INTEGER NOT NULL CHECK(best_connections BETWEEN 1 AND 32),
    cap_connections INTEGER CHECK(cap_connections BETWEEN 1 AND 32), cap_until INTEGER,
    ranges_supported INTEGER, updated_at INTEGER NOT NULL
);
CREATE TABLE site_logins (
    id INTEGER PRIMARY KEY, url_prefix TEXT NOT NULL UNIQUE,
    username TEXT NOT NULL, keychain_key TEXT NOT NULL
);
"#;

const MIGRATION_3: &str = r#"
ALTER TABLE tasks ADD COLUMN source_refreshed INTEGER NOT NULL DEFAULT 0 CHECK(source_refreshed IN (0,1));
"#;

const MIGRATION_4: &str = r#"
ALTER TABLE tasks ADD COLUMN name_resolved INTEGER NOT NULL DEFAULT 1 CHECK(name_resolved IN (0,1));
"#;

const MIGRATION_5: &str = r#"
CREATE TABLE task_requests (
    task_id INTEGER PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    key_ref TEXT NOT NULL UNIQUE, sealed BLOB NOT NULL
);
CREATE TABLE secret_cleanup (key_ref TEXT PRIMARY KEY);
"#;

const TASK_COLUMNS: &str = concat!(
    "id,source,save_dir,file_name,state,category_id,queue_id,queue_pos,",
    "total_bytes,done_bytes,created_at,updated_at,finished_at,deleted_at,previous_state,",
    "error_code,revision,options,source_refreshed,name_resolved,",
    "EXISTS(SELECT 1 FROM task_requests WHERE task_id=tasks.id),category_auto,resume_only,replacement,interactive_name"
);

const MIGRATION_6: &str = r#"
CREATE TABLE proxy_logins (
    id INTEGER PRIMARY KEY, endpoint TEXT NOT NULL UNIQUE,
    username TEXT NOT NULL, keychain_key TEXT NOT NULL UNIQUE
);
"#;

const MIGRATION_7: &str = r#"
ALTER TABLE tasks ADD COLUMN category_auto INTEGER NOT NULL DEFAULT 1 CHECK(category_auto IN (0,1));
"#;

const MIGRATION_8: &str = r#"
CREATE TABLE destination_owners (
    target_key TEXT PRIMARY KEY,
    task_id INTEGER NOT NULL UNIQUE REFERENCES tasks(id) ON DELETE CASCADE
);
INSERT INTO destination_owners(target_key,task_id)
    SELECT target_key,id FROM tasks WHERE state <> 'removed';
INSERT INTO destination_owners(target_key,task_id)
    SELECT target_key,MAX(id) FROM tasks
    GROUP BY target_key HAVING COUNT(*)=1 AND MAX(state)='removed';
CREATE TRIGGER claim_new_destination AFTER INSERT ON tasks BEGIN
    INSERT INTO destination_owners(target_key,task_id) VALUES(NEW.target_key,NEW.id)
    ON CONFLICT(target_key) DO UPDATE SET task_id=excluded.task_id;
END;
CREATE TRIGGER claim_renamed_destination AFTER UPDATE OF target_key ON tasks
WHEN OLD.target_key<>NEW.target_key BEGIN
    DELETE FROM destination_owners WHERE target_key=OLD.target_key AND task_id=NEW.id;
    INSERT INTO destination_owners(target_key,task_id) VALUES(NEW.target_key,NEW.id)
    ON CONFLICT(target_key) DO UPDATE SET task_id=excluded.task_id;
END;
"#;

const MIGRATION_9: &str = r#"
ALTER TABLE tasks ADD COLUMN resume_only INTEGER NOT NULL DEFAULT 0 CHECK(resume_only IN (0,1));
"#;

const MIGRATION_10: &str = r#"
ALTER TABLE tasks ADD COLUMN replacement TEXT;
"#;

const MIGRATION_11: &str = r#"
ALTER TABLE tasks ADD COLUMN interactive_name INTEGER NOT NULL DEFAULT 0 CHECK(interactive_name IN (0,1));
"#;

const MIGRATION_12: &str = r#"
ALTER TABLE site_logins ADD COLUMN revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>=1);
ALTER TABLE proxy_logins ADD COLUMN revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>=1);
CREATE TABLE credential_clock (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>=1)
);
INSERT INTO credential_clock(singleton,revision) VALUES(1,1);
"#;

pub struct TaskStore {
    connection: Connection,
    _owner_lock: File,
    backup: Option<PathBuf>,
}

impl TaskStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let owner_lock = options
            .open(PathBuf::from(lock_path))
            .context("opening database owner lock")?;
        owner_lock
            .try_lock()
            .context("another engine owns this data directory")?;
        // Create new databases with private permissions before SQLite opens them.
        drop(options.open(path).context("opening database file")?);
        let mut connection = Connection::open(path).context("opening task database")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            bail!("database was created by a newer application version");
        }
        if version == 0 {
            let tables: i64 = connection.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                [], |row| row.get(0),
            )?;
            if tables != 0 {
                bail!("unversioned database contains unknown tables");
            }
        }
        let backup = if version > 0 && version < SCHEMA_VERSION {
            let temporary = tempfile::Builder::new()
                .prefix(&format!("oddlydownloader-v{version}-"))
                .suffix(".sqlite3.bak")
                .tempfile_in(parent)?
                .into_temp_path();
            {
                let mut target = Connection::open(&temporary)?;
                rusqlite::backup::Backup::new(&connection, &mut target)?.run_to_completion(
                    128,
                    Duration::from_millis(10),
                    None,
                )?;
            }
            OpenOptions::new()
                .write(true)
                .open(&temporary)?
                .sync_all()?;
            Some(temporary.keep().map_err(|error| error.error)?)
        } else {
            None
        };
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        if version < SCHEMA_VERSION {
            let transaction =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if version < 1 {
                transaction.execute_batch(MIGRATION_1)?;
            }
            if version < 2 {
                transaction.execute_batch(MIGRATION_2)?;
            }
            if version < 3 {
                transaction.execute_batch(MIGRATION_3)?;
            }
            if version < 4 {
                transaction.execute_batch(MIGRATION_4)?;
            }
            if version < 5 {
                transaction.execute_batch(MIGRATION_5)?;
            }
            if version < 6 {
                transaction.execute_batch(MIGRATION_6)?;
            }
            if version < 7 {
                transaction.execute_batch(MIGRATION_7)?;
            }
            if version < 8 {
                transaction.execute_batch(MIGRATION_8)?;
            }
            if version < 9 {
                transaction.execute_batch(MIGRATION_9)?;
            }
            if version < 10 {
                transaction.execute_batch(MIGRATION_10)?;
            }
            if version < 11 {
                transaction.execute_batch(MIGRATION_11)?;
            }
            if version < 12 {
                transaction.execute_batch(MIGRATION_12)?;
            }
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
        }
        Ok(Self {
            connection,
            _owner_lock: owner_lock,
            backup,
        })
    }

    pub fn migration_backup(&self) -> Option<&Path> {
        self.backup.as_deref()
    }

    pub fn add(&mut self, input: NewTask, now: i64) -> anyhow::Result<TaskRecord> {
        if !input.headers.is_empty() {
            bail!("request data must be encrypted before task creation");
        }
        self.insert_task(input, now)
    }

    fn insert_task(&self, input: NewTask, now: i64) -> anyhow::Result<TaskRecord> {
        self.insert_with_resume_mode(input, now, false, None)
    }

    fn insert_with_resume_mode(
        &self,
        input: NewTask,
        now: i64,
        resume_only: bool,
        replacement: Option<crate::files::replacement::Replacement>,
    ) -> anyhow::Result<TaskRecord> {
        check_time(now)?;
        let url = validate_source(&input.source)?;
        let options = input.options.unwrap_or_default();
        options.validate()?;
        if let Some(category) = input.category_id
            && !self.category_exists(category)?
        {
            bail!("unknown task category");
        }
        path_text(&input.save_dir)?;
        std::fs::create_dir_all(&input.save_dir)?;
        let save_dir = input
            .save_dir
            .canonicalize()
            .context("resolving download directory")?;
        let directory = path_text(&save_dir)?;
        let base = input
            .file_name
            .as_deref()
            .map(sanitize_filename)
            .unwrap_or_else(|| suggested_filename(None, &url, None));
        let mut chosen = None;
        let _lease = if resume_only {
            Some(crate::files::DestinationLease::acquire(
                &save_dir.join(&base),
            )?)
        } else {
            None
        };
        for number in 0..if resume_only || replacement.is_some() {
            1
        } else {
            10_000
        } {
            let name = numbered_filename(&base, number);
            let destination = save_dir.join(&name);
            let key = target_key(&destination)?;
            let reserved: bool = self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE target_key=?1 AND state <> 'removed')",
                [&key],
                |row| row.get(0),
            )?;
            let available = if let Some(replacement) = replacement {
                creation::overwrite_candidate(&destination)? == Some(replacement.original)
            } else if resume_only {
                creation::standalone_partial(&destination)?
            } else {
                !destination_occupied(&destination)?
            };
            if !reserved && available {
                chosen = Some((name, key));
                break;
            }
        }
        let (name, key) = chosen.context("no available numbered filename")?;
        let state = if input.start {
            TaskState::Queued
        } else {
            TaskState::Paused
        };
        self.connection.execute(
            "INSERT INTO tasks(source,save_dir,file_name,target_key,state,category_id,queue_pos,created_at,updated_at,options,name_resolved,kind,category_auto,resume_only,replacement,interactive_name)
             VALUES(?1,?2,?3,?4,?5,?6,(SELECT COALESCE(MAX(queue_pos),0)+1 FROM tasks),?7,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![url.as_str(), directory, name, key, state.as_str(), input.category_id.unwrap_or_else(|| category_for_filename(&name)), now,
                serde_json::to_string(&options)?, input.file_name.is_some() || resume_only || replacement.is_some(),
                if matches!(url.scheme(), "ftp" | "ftps") { "ftp" } else { "http" },
                input.category_id.is_none(), resume_only, replacement.map(|value| serde_json::to_string(&value)).transpose()?, input.interactive_name],
        )?;
        self.get(self.connection.last_insert_rowid())
    }

    pub fn get(&self, id: TaskId) -> anyhow::Result<TaskRecord> {
        self.connection
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id=?1"),
                [id],
                read_task,
            )
            .optional()?
            .context("task not found")
    }

    pub fn list(&self, include_removed: bool) -> anyhow::Result<Vec<TaskRecord>> {
        let mut statement = self.connection.prepare(
            &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE (?1 OR state <> 'removed') ORDER BY queue_pos,id"),
        )?;
        Ok(statement
            .query_map([include_removed], read_task)?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn queued(&self, limit: usize) -> anyhow::Result<Vec<TaskRecord>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE state='queued' ORDER BY queue_pos,id LIMIT ?1"
        ))?;
        Ok(statement
            .query_map([limit.min(32) as i64], read_task)?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn transition(
        &mut self,
        id: TaskId,
        next: TaskState,
        now: i64,
    ) -> anyhow::Result<TaskRecord> {
        let mut task = self.get(id)?;
        if !task.state.can_transition_to(next) {
            bail!("invalid task state transition");
        }
        if next == TaskState::Completed
            && task
                .total_bytes
                .is_none_or(|total| total != task.done_bytes)
        {
            bail!("cannot complete a task with missing bytes");
        }
        if task.state == TaskState::Removed {
            if !self.owns_destination(id)? {
                bail!("the destination is no longer owned by this task");
            }
            let expected = if task.previous_state == Some(TaskState::Completed) {
                TaskState::Completed
            } else {
                TaskState::Paused
            };
            if next != expected {
                bail!("invalid restored task state");
            }
            task.deleted_at = None;
            task.previous_state = None;
        }
        match next {
            TaskState::Removed => {
                task.previous_state = Some(task.state);
                task.deleted_at = Some(now);
            }
            TaskState::Running => {
                task.done_bytes = 0;
                task.total_bytes = None;
                task.error_code = None;
                task.finished_at = None;
            }
            TaskState::Queued => task.error_code = None,
            TaskState::Completed => {
                task.source_refreshed = false;
                task.finished_at = Some(now);
                task.error_code = None;
            }
            _ => {}
        }
        task.state = next;
        if matches!(next, TaskState::Completed | TaskState::Removed) {
            let transaction = self.connection.unchecked_transaction()?;
            self.clear_headers_inner(task.id)?;
            task.has_request_headers = false;
            let task = self.save(task, now)?;
            transaction.commit()?;
            Ok(task)
        } else {
            self.save(task, now)
        }
    }

    pub fn category_exists(&self, id: i64) -> anyhow::Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM categories WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn queue_exists(&self, id: i64) -> anyhow::Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM queues WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Resume eligible entries as a single durable operation, preserving queue order.
    pub fn start_queue(&mut self, id: i64, now: i64) -> anyhow::Result<Vec<TaskRecord>> {
        check_time(now)?;
        if !self.queue_exists(id)? {
            bail!("queue not found");
        }
        let transaction = self.connection.transaction()?;
        let mut tasks = {
            let mut statement = transaction.prepare(&format!(
                "UPDATE tasks SET state='queued',error_code=NULL,updated_at=?2,revision=revision+1
                 WHERE queue_id=?1 AND state IN ('paused','failed') RETURNING {TASK_COLUMNS}"
            ))?;
            statement
                .query_map(params![id, now], read_task)?
                .collect::<Result<Vec<_>, _>>()?
        };
        transaction.commit()?;
        tasks.sort_by_key(|task| (task.queue_pos, task.id));
        Ok(tasks)
    }

    pub fn progress(
        &mut self,
        id: TaskId,
        done: u64,
        total: Option<u64>,
        now: i64,
    ) -> anyhow::Result<TaskRecord> {
        let mut task = self.get(id)?;
        if !matches!(task.state, TaskState::Running | TaskState::Pausing)
            || done < task.done_bytes
            || total.is_some_and(|total| done > total)
            || matches!((task.total_bytes, total), (Some(old), Some(new)) if old != new)
        {
            bail!("invalid task progress");
        }
        let total = total.or(task.total_bytes);
        if total.is_some_and(|total| done > total) {
            bail!("progress exceeds the resource length");
        }
        if task.done_bytes == done && task.total_bytes == total {
            return Ok(task);
        }
        task.done_bytes = done;
        task.total_bytes = total;
        self.save(task, now)
    }

    pub fn fail(&mut self, id: TaskId, code: TaskFailure, now: i64) -> anyhow::Result<TaskRecord> {
        let mut task = self.get(id)?;
        if !task.state.can_transition_to(TaskState::Failed) {
            bail!("invalid failure transition");
        }
        task.state = TaskState::Failed;
        task.error_code = Some(code.as_str().to_owned());
        self.save(task, now)
    }

    /// Checkpoints, not database progress, remain authoritative on restart.
    pub fn recover_interrupted(&mut self, now: i64) -> anyhow::Result<usize> {
        check_time(now)?;
        Ok(self.connection.execute(
            "UPDATE tasks SET state='paused',error_code=?1,updated_at=?2,revision=revision+1
             WHERE state IN ('running','pausing')",
            params![TaskFailure::Interrupted.as_str(), now],
        )?)
    }

    pub fn forget_removed_files(&mut self, id: TaskId, now: i64) -> anyhow::Result<TaskRecord> {
        let mut task = self.get(id)?;
        if task.state != TaskState::Removed {
            bail!("only removed tasks can forget their files");
        }
        if task.previous_state == Some(TaskState::Completed) || !task.destination().try_exists()? {
            task.replacement = None;
        }
        task.previous_state = Some(TaskState::Paused);
        task.done_bytes = 0;
        task.total_bytes = None;
        task.finished_at = None;
        task.resume_only = false;
        self.save(task, now)
    }

    fn save(&self, mut task: TaskRecord, now: i64) -> anyhow::Result<TaskRecord> {
        check_time(now)?;
        let done = i64::try_from(task.done_bytes).context("progress exceeds the database limit")?;
        let total = task
            .total_bytes
            .map(i64::try_from)
            .transpose()
            .context("resource exceeds the database limit")?;
        let expected =
            i64::try_from(task.revision).context("task revision exceeds the database limit")?;
        let updated = self.connection.execute(
            "UPDATE tasks SET state=?1,total_bytes=?2,done_bytes=?3,updated_at=?4,finished_at=?5,
                deleted_at=?6,previous_state=?7,error_code=?8,source_refreshed=?9,resume_only=?10,replacement=?11,revision=revision+1 WHERE id=?12 AND revision=?13",
            params![task.state.as_str(), total, done, now, task.finished_at, task.deleted_at,
                task.previous_state.map(TaskState::as_str), task.error_code, task.source_refreshed, task.resume_only,
                task.replacement.map(|value| serde_json::to_string(&value)).transpose()?, task.id, expected],
        )?;
        if updated != 1 {
            bail!("task changed before the update could be saved");
        }
        task.updated_at = now;
        task.revision += 1;
        Ok(task)
    }
}

fn check_time(now: i64) -> anyhow::Result<()> {
    if now < 0 {
        bail!("timestamp must not precede the Unix epoch");
    }
    Ok(())
}

fn target_key(path: &Path) -> anyhow::Result<String> {
    let text = path_text(path)?;
    #[cfg(windows)]
    return Ok(text.to_lowercase());
    #[cfg(not(windows))]
    Ok(text.to_owned())
}

fn unsigned(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

fn read_task(row: &Row<'_>) -> rusqlite::Result<TaskRecord> {
    fn optional_unsigned(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<u64>> {
        row.get::<_, Option<i64>>(column)?
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
            })
            .transpose()
    }
    fn state(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<TaskState>> {
        row.get::<_, Option<String>>(column)?
            .map(|text| {
                TaskState::from_str(&text).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        column,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()
    }
    let options: String = row.get(17)?;
    let options: TaskOptions = serde_json::from_str(&options).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(error))
    })?;
    options.validate().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(TaskRecord {
        id: row.get(0)?,
        source: row.get(1)?,
        save_dir: PathBuf::from(row.get::<_, String>(2)?),
        file_name: row.get(3)?,
        state: state(row, 4)?.ok_or(rusqlite::Error::InvalidQuery)?,
        category_id: row.get(5)?,
        queue_id: row.get(6)?,
        queue_pos: row.get(7)?,
        total_bytes: optional_unsigned(row, 8)?,
        done_bytes: unsigned(row, 9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        finished_at: row.get(12)?,
        deleted_at: row.get(13)?,
        previous_state: state(row, 14)?,
        error_code: row.get(15)?,
        revision: unsigned(row, 16)?,
        options,
        source_refreshed: row.get(18)?,
        name_resolved: row.get(19)?,
        has_request_headers: row.get(20)?,
        interactive_name: row.get(24)?,
        category_auto: row.get(21)?,
        resume_only: row.get(22)?,
        replacement: row
            .get::<_, Option<String>>(23)?
            .map(|text| {
                serde_json::from_str(&text).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        23,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
    })
}

#[cfg(test)]
mod credential_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn input(directory: &Path) -> NewTask {
        NewTask {
            interactive_name: false,
            category_id: None,
            source: "https://example.test/archive.zip?token=private".into(),
            save_dir: directory.join("downloads"),
            file_name: None,
            options: None,
            headers: Default::default(),
            start: true,
        }
    }

    #[test]
    fn persistence_recovers_active_tasks_and_redacts_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let mut store = TaskStore::open(&path).unwrap();
        let task = store.add(input(directory.path()), 1).unwrap();
        store.transition(task.id, TaskState::Running, 2).unwrap();
        store.progress(task.id, 4, Some(8), 3).unwrap();
        drop(store);
        let mut store = TaskStore::open(&path).unwrap();
        assert_eq!(store.recover_interrupted(4).unwrap(), 1);
        let task = store.get(task.id).unwrap();
        assert_eq!(task.state, TaskState::Paused);
        assert_eq!(task.done_bytes, 4);
        assert!(task.source.contains("private"));
        assert!(
            !serde_json::to_string(&task.snapshot())
                .unwrap()
                .contains("private")
        );
        assert!(!format!("{task:?}").contains("private"));
        assert_eq!(store.recover_interrupted(5).unwrap(), 0);
    }

    #[test]
    fn reservations_and_existing_partial_files_are_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let first = store.add(input(directory.path()), 1).unwrap();
        let second = store.add(input(directory.path()), 2).unwrap();
        assert_eq!(first.file_name, "archive.zip");
        assert_eq!(second.file_name, "archive (1).zip");
        std::fs::write(first.save_dir.join("archive (2).zip.odpart"), b"keep").unwrap();
        let third = store.add(input(directory.path()), 3).unwrap();
        assert_eq!(third.file_name, "archive (3).zip");
        assert_eq!(third.category_id, 1);
    }

    #[test]
    fn state_machine_rejects_regression_and_restores_completed_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let id = store.add(input(directory.path()), 1).unwrap().id;
        assert!(store.transition(id, TaskState::Completed, 2).is_err());
        store.transition(id, TaskState::Running, 3).unwrap();
        store.progress(id, 4, Some(8), 4).unwrap();
        assert!(store.progress(id, 3, Some(8), 5).is_err());
        assert!(store.progress(id, 9, Some(8), 5).is_err());
        assert!(store.transition(id, TaskState::Completed, 5).is_err());
        store.progress(id, 8, Some(8), 6).unwrap();
        store.transition(id, TaskState::Completed, 7).unwrap();
        store.transition(id, TaskState::Removed, 8).unwrap();
        assert!(store.list(false).unwrap().is_empty());
        assert!(store.transition(id, TaskState::Paused, 9).is_err());
        assert_eq!(
            store
                .transition(id, TaskState::Completed, 10)
                .unwrap()
                .state,
            TaskState::Completed
        );
        assert_eq!(store.list(false).unwrap().len(), 1);
    }

    #[test]
    fn only_one_engine_can_own_a_database() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let store = TaskStore::open(&path).unwrap();
        assert!(TaskStore::open(&path).is_err());
        drop(store);
        assert!(TaskStore::open(&path).is_ok());
    }

    #[test]
    fn migration_backup_includes_committed_wal_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let legacy = Connection::open(&path).unwrap();
        legacy.pragma_update(None, "journal_mode", "WAL").unwrap();
        legacy.execute_batch(MIGRATION_1).unwrap();
        legacy.pragma_update(None, "user_version", 1).unwrap();
        legacy.execute(
            "INSERT INTO tasks(source,file_name,save_dir,target_key,state) VALUES(?1,'kept.bin','downloads','kept','paused')",
            ["https://example.test/kept"],
        ).unwrap();
        let store = TaskStore::open(&path).unwrap();
        assert_eq!(store.list(false).unwrap()[0].revision, 0);
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            backup
                .query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(
            store
                .connection
                .prepare("SELECT revision FROM tasks")
                .is_ok()
        );
    }

    #[test]
    fn newer_or_unversioned_foreign_databases_are_left_intact() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("future.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE keep(value TEXT); INSERT INTO keep VALUES('original'); PRAGMA user_version=999;").unwrap();
        drop(connection);
        assert!(TaskStore::open(&path).is_err());
        let connection = Connection::open(&path).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT value FROM keep", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "original"
        );
        connection.pragma_update(None, "user_version", 0).unwrap();
        drop(connection);
        assert!(TaskStore::open(&path).is_err());
    }
}
