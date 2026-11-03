use super::*;
use crate::creation::{ConflictKind, ConflictTask, NameConflict};
use crate::files::replacement::{OriginalFile, Replacement};

impl TaskStore {
    /// Called only for an explicit create request, never during passive text entry.
    pub fn creation_conflict(&self, input: &NewTask) -> anyhow::Result<Option<NameConflict>> {
        self.creation_conflict_excluding(input, None, !input.headers.is_empty())
    }

    pub(super) fn creation_conflict_excluding(
        &self,
        input: &NewTask,
        excluded: Option<TaskId>,
        has_headers: bool,
    ) -> anyhow::Result<Option<NameConflict>> {
        let source = validate_source(&input.source)?;
        path_text(&input.save_dir)?;
        std::fs::create_dir_all(&input.save_dir)?;
        let save_dir = input.save_dir.canonicalize()?;
        let file_name = input
            .file_name
            .as_deref()
            .map(sanitize_filename)
            .unwrap_or_else(|| suggested_filename(None, &source, None));
        let path = save_dir.join(&file_name);
        let key = target_key(&path)?;
        let existing: Option<TaskRecord> = self
            .connection
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS} FROM tasks WHERE target_key=?1 AND state<>'removed' AND (?2 IS NULL OR id<>?2)"
                ),
                params![&key, excluded],
                read_task,
            )
            .optional()?;
        if let Some(task) = existing {
            return Ok(Some(NameConflict {
                save_dir,
                file_name,
                kind: ConflictKind::Task,
                can_resume: matches!(task.state, TaskState::Paused | TaskState::Failed)
                    && task.source == source.as_str()
                    && !has_headers,
                overwrite: if task.state == TaskState::Completed && !has_headers {
                    overwrite_candidate(&path)?
                } else {
                    None
                },
                existing_task: Some(ConflictTask {
                    id: task.id,
                    revision: task.revision,
                    state: task.state,
                }),
            }));
        }
        let mut kind = None;
        for suffix in [
            "",
            ".odpart",
            ".odpart.json",
            crate::files::RECEIPT_SUFFIX,
            crate::files::replacement::PROOF_SUFFIX,
        ] {
            match std::fs::symlink_metadata(crate::files::sibling(&path, suffix)) {
                Ok(metadata) => {
                    if !metadata.file_type().is_file() {
                        kind = Some(ConflictKind::Other);
                        break;
                    }
                    kind.get_or_insert(if suffix.is_empty() {
                        ConflictKind::File
                    } else {
                        ConflictKind::Partial
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let can_resume =
            kind == Some(ConflictKind::Partial) && !has_headers && standalone_partial(&path)?;
        let overwrite = if kind == Some(ConflictKind::File) && !has_headers {
            overwrite_candidate(&path)?
        } else {
            None
        };
        Ok(kind.map(|kind| NameConflict {
            save_dir,
            file_name,
            kind,
            existing_task: None,
            can_resume,
            overwrite,
        }))
    }

    pub fn adopt_partial(&mut self, input: NewTask, now: i64) -> anyhow::Result<TaskRecord> {
        if !input.headers.is_empty() {
            bail!("request data must not replace an adopted checkpoint's credentials");
        }
        self.insert_with_resume_mode(input, now, true, None)
    }

    pub fn replace_file(
        &mut self,
        input: NewTask,
        original: OriginalFile,
        existing: Option<ConflictTask>,
        now: i64,
    ) -> anyhow::Result<(TaskRecord, Option<TaskRecord>)> {
        if !input.headers.is_empty() {
            bail!("replacement requests must not replace credential associations");
        }
        let file_name = input
            .file_name
            .as_deref()
            .context("a replacement needs a fixed name")?;
        let destination = input.save_dir.join(sanitize_filename(file_name));
        let _lease = crate::files::DestinationLease::acquire(&destination)?;
        let conflict = self
            .creation_conflict(&input)?
            .context("the replacement target disappeared")?;
        if conflict.overwrite != Some(original) || conflict.existing_task != existing {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "the conflict changed",
            )
            .into());
        }
        let replacement = Replacement::new(original)?;
        let transaction = self.connection.unchecked_transaction()?;
        let previous = if let Some(existing) = existing {
            if existing.state != TaskState::Completed {
                bail!("only completed task reservations can be replaced");
            }
            let updated = self.connection.execute(
                "UPDATE tasks SET state='removed',previous_state='completed',deleted_at=?1,updated_at=?1,revision=revision+1
                 WHERE id=?2 AND revision=?3 AND state='completed'",
                params![now, existing.id, existing.revision as i64],
            )?;
            if updated != 1 {
                bail!("the existing task changed");
            }
            self.clear_headers_inner(existing.id)?;
            Some(existing.id)
        } else {
            None
        };
        let task = self.insert_with_resume_mode(input, now, false, Some(replacement))?;
        let previous = previous.map(|id| self.get(id)).transpose()?;
        transaction.commit()?;
        Ok((task, previous))
    }
}

pub(super) fn overwrite_candidate(path: &Path) -> std::io::Result<Option<OriginalFile>> {
    for suffix in [
        ".odpart",
        ".odpart.json",
        crate::files::RECEIPT_SUFFIX,
        crate::files::replacement::PROOF_SUFFIX,
    ] {
        match std::fs::symlink_metadata(crate::files::sibling(path, suffix)) {
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => OriginalFile::read(path).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn standalone_partial(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(crate::files::sibling(
        path,
        crate::files::replacement::PROOF_SUFFIX,
    )) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut part = false;
    let mut metadata = false;
    for suffix in ["", ".odpart", ".odpart.json", crate::files::RECEIPT_SUFFIX] {
        match std::fs::symlink_metadata(crate::files::sibling(path, suffix)) {
            Ok(value) => {
                if suffix.is_empty() || !value.file_type().is_file() {
                    return Ok(false);
                }
                part |= suffix == ".odpart";
                metadata |= suffix == ".odpart.json";
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(part && metadata)
}
