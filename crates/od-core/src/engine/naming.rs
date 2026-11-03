use ring::rand::{SecureRandom as _, SystemRandom};

use super::*;
use crate::creation::{CreationChoice, NameConflict, NameConflictDefault, ResponseNamePrompt};

pub(super) struct Subscriber {
    pub sender: async_channel::Sender<Event>,
    pub interactive: bool,
}

pub(super) struct PendingName {
    pub prompt: ResponseNamePrompt,
    request: DestinationRequest,
}

impl Controller {
    fn has_interactive_subscriber(&self) -> bool {
        self.subscribers
            .iter()
            .any(|subscriber| subscriber.interactive && !subscriber.sender.is_closed())
    }

    fn valid_name_request(&self, request: &DestinationRequest) -> bool {
        !self.stopping
            && !request.reply.is_closed()
            && self.active.get(&request.id).is_some_and(|active| {
                active.generation == request.generation && !active.cancel.is_cancelled()
            })
    }

    pub(super) fn maintain_names(&mut self) {
        self.subscribers
            .retain(|subscriber| !subscriber.sender.is_closed());
        let abandoned: Vec<_> = self
            .pending_names
            .iter()
            .filter(|(_, pending)| !self.valid_name_request(&pending.request))
            .map(|(&id, _)| id)
            .collect();
        for id in abandoned {
            self.end_name(id, Err(TransferFailure::Interrupted));
        }
        if !self.has_interactive_subscriber() {
            for id in self.pending_names.keys().copied().collect::<Vec<_>>() {
                if self.number_pending(id).is_err() {
                    self.end_name(id, Err(TransferFailure::Io));
                }
            }
        }
    }

    pub(super) fn resolve_destination(&mut self, request: DestinationRequest) {
        if !self.valid_name_request(&request) || self.pending_names.contains_key(&request.id) {
            let _ = request.reply.send(Err(TransferFailure::Interrupted));
            return;
        }
        let conflict = (|| -> anyhow::Result<_> {
            let task = self.store.get(request.id)?;
            if task.interactive_name
                && self.settings.name_conflict == NameConflictDefault::Ask
                && self.has_interactive_subscriber()
            {
                self.store.response_conflict(request.id, &request.suggested)
            } else {
                Ok(None)
            }
        })();
        let conflict = match conflict {
            Ok(conflict) => conflict,
            Err(_) => {
                let _ = request.reply.send(Err(TransferFailure::Io));
                return;
            }
        };
        if let Some(conflict) = conflict {
            let prompt = match new_prompt(request.id, conflict) {
                Ok(prompt) => prompt,
                Err(_) => {
                    let _ = request.reply.send(Err(TransferFailure::Io));
                    return;
                }
            };
            self.pending_names.insert(
                request.id,
                PendingName {
                    prompt: prompt.clone(),
                    request,
                },
            );
            self.emit(Event::ResponseNameRequested {
                prompt: Box::new(prompt),
            });
            return;
        }
        let result =
            self.store
                .resolve_name(request.id, &request.suggested, self.clock.unix_millis());
        let result = match result {
            Ok(task) => {
                self.changed(&task);
                Ok(ResolvedDestination::from(&task))
            }
            Err(_) => Err(TransferFailure::Io),
        };
        let _ = request.reply.send(result);
    }

    pub(super) fn end_name(
        &mut self,
        id: TaskId,
        result: Result<ResolvedDestination, TransferFailure>,
    ) {
        if let Some(pending) = self.pending_names.remove(&id) {
            self.emit(Event::ResponseNameEnded {
                id,
                nonce: pending.prompt.nonce,
            });
            let _ = pending.request.reply.send(result);
        }
    }

    fn finish_name(&mut self, task: &TaskRecord, previous: Option<&TaskRecord>) {
        if let Some(previous) = previous {
            self.changed(previous);
            self.secret_retry_at = std::time::Instant::now();
        }
        self.changed(task);
        self.end_name(task.id, Ok(ResolvedDestination::from(task)));
    }

    fn number_pending(&mut self, id: TaskId) -> Result<TaskRecord, CommandError> {
        let pending = self.pending_names.get(&id).ok_or(CommandError::Conflict)?;
        let task = self
            .store
            .resolve_name(id, &pending.request.suggested, self.clock.unix_millis())
            .map_err(|_| CommandError::Storage)?;
        self.finish_name(&task, None);
        Ok(task)
    }

    fn refresh_name_prompt(&mut self, id: TaskId) -> CommandResult {
        let pending = self.pending_names.get(&id).ok_or(CommandError::Conflict)?;
        let conflict = self
            .store
            .response_conflict(id, &pending.request.suggested)
            .map_err(|_| CommandError::Storage)?;
        let Some(conflict) = conflict else {
            return self.number_pending(id).map(|task| task_response(&task));
        };
        let prompt = new_prompt(id, conflict)?;
        self.pending_names
            .get_mut(&id)
            .ok_or(CommandError::Conflict)?
            .prompt = prompt.clone();
        self.emit(Event::ResponseNameRequested {
            prompt: Box::new(prompt.clone()),
        });
        Ok(Response::ResponseNamePending {
            prompt: Box::new(prompt),
        })
    }

    pub(super) fn choose_response_name(
        &mut self,
        id: TaskId,
        nonce: [u8; 16],
        choice: Option<CreationChoice>,
        remember_numbering: bool,
        reply: Reply,
    ) {
        let Some(pending) = self.pending_names.get(&id) else {
            let _ = reply.send(Err(CommandError::Conflict));
            return;
        };
        if pending.prompt.nonce != nonce
            || !self.valid_name_request(&pending.request)
            || self.secret_task_busy(id)
        {
            let _ = reply.send(Err(CommandError::Conflict));
            return;
        }
        if choice == Some(CreationChoice::Ask)
            || (remember_numbering && choice != Some(CreationChoice::Number))
        {
            let _ = reply.send(Err(CommandError::InvalidRequest));
            return;
        }
        let suggested = pending.request.suggested.clone();
        let Some(choice) = choice else {
            self.stop_task(id, StopAction::Pause, reply);
            return;
        };
        if let CreationChoice::Resume {
            id: previous_id,
            revision,
        } = choice
        {
            let conflict = self.store.response_conflict(id, &suggested);
            match conflict {
                Ok(Some(conflict))
                    if conflict.can_resume
                        && conflict.existing_task.is_some_and(|task| {
                            task.id == previous_id && task.revision == revision
                        }) =>
                {
                    if self.secret_task_busy(previous_id) {
                        let _ = reply.send(Err(CommandError::Conflict));
                        return;
                    }
                    if let Err(error) = self.execute(Command::Start { id: previous_id }) {
                        let _ = reply.send(Err(error));
                        return;
                    }
                    self.stop_task(
                        id,
                        StopAction::Remove {
                            delete_files: false,
                        },
                        reply,
                    );
                    return;
                }
                Err(_) => {
                    let _ = reply.send(Err(CommandError::Storage));
                }
                _ => {
                    let result = self.refresh_name_prompt(id);
                    let _ = reply.send(result);
                }
            }
            return;
        }
        let result = if choice == CreationChoice::Number {
            (|| {
                if remember_numbering {
                    let mut settings = self.settings.clone();
                    settings.name_conflict = NameConflictDefault::Number;
                    self.execute(Command::UpdateSettings { settings })?;
                }
                self.number_pending(id).map(|task| task_response(&task))
            })()
        } else if matches!(choice, CreationChoice::Overwrite { existing: Some(task), .. } if self.secret_task_busy(task.id))
        {
            Err(CommandError::Conflict)
        } else {
            match self
                .store
                .apply_response_choice(id, &suggested, choice, self.clock.unix_millis())
            {
                Ok(Some((task, previous))) => {
                    self.finish_name(&task, previous.as_ref());
                    Ok(task_response(&task))
                }
                Ok(None) => self.refresh_name_prompt(id),
                Err(_) => Err(CommandError::Storage),
            }
        };
        let _ = reply.send(result);
    }
}

fn new_prompt(id: TaskId, conflict: NameConflict) -> Result<ResponseNamePrompt, CommandError> {
    let mut nonce = [0; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| CommandError::Storage)?;
    Ok(ResponseNamePrompt {
        id,
        nonce,
        conflict,
    })
}
