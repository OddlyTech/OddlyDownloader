use super::*;
use crate::creation::{ConflictKind, CreationChoice, NameConflict};
use crate::files::replacement::Replacement;

impl TaskStore {
    pub fn response_conflict(
        &self,
        id: TaskId,
        suggested: &str,
    ) -> anyhow::Result<Option<NameConflict>> {
        let task = self.get(id)?;
        if task.state != TaskState::Running
            || task.name_resolved
            || task.source_refreshed
            || task.done_bytes != 0
            || destination_occupied(&task.destination())?
        {
            return Ok(None);
        }
        self.creation_conflict_excluding(
            &name_request(&task, suggested),
            Some(id),
            task.has_request_headers,
        )
    }

    /// A stale or busy choice leaves both task records and their files unchanged.
    pub fn apply_response_choice(
        &mut self,
        id: TaskId,
        suggested: &str,
        choice: CreationChoice,
        now: i64,
    ) -> anyhow::Result<Option<(TaskRecord, Option<TaskRecord>)>> {
        check_time(now)?;
        let task = self.get(id)?;
        let Some(conflict) = self.response_conflict(id, suggested)? else {
            return Ok(Some((self.resolve_name(id, suggested, now)?, None)));
        };
        let destination = conflict.save_dir.join(&conflict.file_name);
        let _lease = match crate::files::DestinationLease::acquire(&destination) {
            Ok(lease) => lease,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let latest = self.response_conflict(id, suggested)?;
        if latest.as_ref() != Some(&conflict) {
            return Ok(None);
        }
        let (resume_only, replacement, previous) = match choice {
            CreationChoice::ContinuePartial
                if conflict.can_resume
                    && conflict.existing_task.is_none()
                    && conflict.kind == ConflictKind::Partial =>
            {
                (true, None, None)
            }
            CreationChoice::Overwrite { original, existing }
                if conflict.overwrite == Some(original) && conflict.existing_task == existing =>
            {
                (false, Some(Replacement::new(original)?), existing)
            }
            _ => return Ok(None),
        };
        let key = target_key(&destination)?;
        let transaction = self.connection.unchecked_transaction()?;
        if let Some(previous) = previous {
            if previous.state != TaskState::Completed {
                bail!("only completed task reservations can be replaced");
            }
            let changed = self.connection.execute(
                "UPDATE tasks SET state='removed',previous_state='completed',deleted_at=?1,updated_at=?1,revision=revision+1
                 WHERE id=?2 AND revision=?3 AND state='completed'",
                params![now, previous.id, previous.revision as i64],
            )?;
            if changed != 1 {
                bail!("the previous task changed before response naming");
            }
            self.clear_headers_inner(previous.id)?;
        }
        let changed = self.connection.execute(
            "UPDATE tasks SET file_name=?1,target_key=?2,
             category_id=CASE WHEN category_auto=1 THEN ?3 ELSE category_id END,
             name_resolved=1,resume_only=?4,replacement=?5,updated_at=?6,revision=revision+1
             WHERE id=?7 AND revision=?8 AND state='running' AND name_resolved=0 AND done_bytes=0",
            params![
                conflict.file_name,
                key,
                category_for_filename(&conflict.file_name),
                resume_only,
                replacement
                    .map(|value| serde_json::to_string(&value))
                    .transpose()?,
                now,
                id,
                task.revision as i64,
            ],
        )?;
        if changed != 1 {
            bail!("the task changed before response naming");
        }
        let task = self.get(id)?;
        let previous = previous.map(|previous| self.get(previous.id)).transpose()?;
        transaction.commit()?;
        Ok(Some((task, previous)))
    }
}

fn name_request(task: &TaskRecord, suggested: &str) -> NewTask {
    NewTask {
        interactive_name: task.interactive_name,
        source: task.source.clone(),
        save_dir: task.save_dir.clone(),
        file_name: Some(suggested.to_owned()),
        category_id: None,
        options: None,
        headers: Default::default(),
        start: true,
    }
}

#[cfg(test)]
mod tests;
