use super::*;
use crate::creation::{CreationChoice, NameConflictDefault};
use crate::model::NewTask;

pub(super) enum PreparedCreation {
    New(Box<NewTask>),
    Reply(Box<Response>),
}

impl Controller {
    pub(super) fn prepare_creation(
        &mut self,
        task: NewTask,
        choice: CreationChoice,
        remember_numbering: bool,
    ) -> Result<PreparedCreation, CommandError> {
        validate_source(&task.source).map_err(|_| CommandError::InvalidRequest)?;
        crate::model::path_text(&task.save_dir).map_err(|_| CommandError::InvalidRequest)?;
        self.validate_category(task.category_id)?;
        task.headers
            .validate()
            .map_err(|_| CommandError::InvalidRequest)?;
        if let Some(options) = &task.options {
            options
                .validate()
                .map_err(|_| CommandError::InvalidRequest)?;
        }
        if remember_numbering && choice != CreationChoice::Number {
            return Err(CommandError::InvalidRequest);
        }
        if choice == CreationChoice::Number {
            if remember_numbering {
                let mut settings = self.settings.clone();
                settings.name_conflict = NameConflictDefault::Number;
                self.execute(Command::UpdateSettings { settings })?;
            }
            return Ok(PreparedCreation::New(Box::new(task)));
        }
        let conflict = self
            .store
            .creation_conflict(&task)
            .map_err(|_| CommandError::Storage)?;
        match (choice, conflict) {
            (CreationChoice::Ask, None) => Ok(PreparedCreation::New(Box::new(task))),
            (CreationChoice::Resume { id, revision }, Some(conflict))
                if conflict.can_resume
                    && conflict.existing_task.as_ref().is_some_and(|existing| {
                        existing.id == id && existing.revision == revision
                    }) =>
            {
                if self.secret_task_busy(id) {
                    return Err(CommandError::Conflict);
                }
                let response = if task.start {
                    self.execute(Command::Start { id })?
                } else {
                    task_response(&self.find(id)?)
                };
                Ok(PreparedCreation::Reply(Box::new(response)))
            }
            (CreationChoice::ContinuePartial, Some(conflict))
                if conflict.can_resume
                    && conflict.existing_task.is_none()
                    && conflict.kind == crate::creation::ConflictKind::Partial =>
            {
                let mut task = task;
                task.file_name = Some(conflict.file_name);
                task.save_dir = conflict.save_dir;
                task.options.get_or_insert(TaskOptions {
                    connections: self.settings.connections,
                    max_retries: self.settings.max_retries,
                    no_proxy: false,
                    proxy: self.settings.proxy.clone(),
                    allocation: self.settings.allocation,
                    checksum: None,
                });
                let task = self
                    .store
                    .adopt_partial(task, self.clock.unix_millis())
                    .map_err(|error| {
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
                        {
                            CommandError::Conflict
                        } else {
                            CommandError::Storage
                        }
                    })?;
                self.emit(Event::TaskAdded {
                    task: Box::new(task.snapshot()),
                });
                Ok(PreparedCreation::Reply(Box::new(task_response(&task))))
            }
            (CreationChoice::Overwrite { original, existing }, Some(conflict))
                if conflict.overwrite == Some(original) && conflict.existing_task == existing =>
            {
                if existing.is_some_and(|task| self.secret_task_busy(task.id)) {
                    return Err(CommandError::Conflict);
                }
                let mut task = task;
                task.file_name = Some(conflict.file_name);
                task.save_dir = conflict.save_dir;
                task.options.get_or_insert(TaskOptions {
                    connections: self.settings.connections,
                    max_retries: self.settings.max_retries,
                    no_proxy: false,
                    proxy: self.settings.proxy.clone(),
                    allocation: self.settings.allocation,
                    checksum: None,
                });
                let (task, previous) = self
                    .store
                    .replace_file(task, original, existing, self.clock.unix_millis())
                    .map_err(|error| {
                        if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::AlreadyExists
                            )
                        }) {
                            CommandError::Conflict
                        } else {
                            CommandError::Storage
                        }
                    })?;
                if let Some(previous) = previous {
                    self.changed(&previous);
                }
                self.emit(Event::TaskAdded {
                    task: Box::new(task.snapshot()),
                });
                Ok(PreparedCreation::Reply(Box::new(task_response(&task))))
            }
            (_, Some(conflict)) => Ok(PreparedCreation::Reply(Box::new(Response::NameConflict {
                conflict,
            }))),
            _ => Err(CommandError::Conflict),
        }
    }
}
