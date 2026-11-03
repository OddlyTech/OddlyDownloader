//! Session-local notification identities and ordered task transitions.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::{App, SystemNotification, SystemNotificationAction, SystemNotificationResponse};
use od_core::model::{TaskId, TaskSnapshot, TaskState};
use od_core::protocol::{Command, CommandError, CommandResult, Response};

use crate::localization::Localizer;

const MAX_NOTICES: usize = 32;
const LIFETIME_MS: u64 = 5 * 60 * 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Seen {
    revision: u64,
    state: TaskState,
}

impl From<&TaskSnapshot> for Seen {
    fn from(task: &TaskSnapshot) -> Self {
        Self {
            revision: task.revision,
            state: task.state,
        }
    }
}

struct Notice {
    tag: String,
    task: TaskId,
    seen: Seen,
    created: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Show,
    Open,
    Reveal,
}

pub(crate) struct Activation {
    pub task: TaskId,
    pub revision: u64,
    pub action: Action,
}

impl Activation {
    pub fn command(&self) -> Command {
        Command::ResolveTaskFile {
            id: self.task,
            revision: self.revision,
        }
    }

    /// A matching reply cannot revive a click invalidated by disconnect or a task event.
    pub fn resolve(
        &self,
        result: &CommandResult,
        current: Option<&TaskSnapshot>,
    ) -> Result<(Action, PathBuf), CommandError> {
        let response = result.as_ref().map_err(|error| *error)?;
        let Response::TaskFile { id, revision, path } = response else {
            return Err(CommandError::InvalidRequest);
        };
        let Some(current) = current else {
            return Err(CommandError::NotFound);
        };
        if self.action == Action::Show
            || *id != self.task
            || *revision != self.revision
            || current.id != self.task
            || current.revision != self.revision
            || current.state != TaskState::Completed
            || path != &current.save_dir.join(&current.file_name)
        {
            return Err(CommandError::Conflict);
        }
        Ok((self.action, path.clone()))
    }
}

pub(crate) struct Notifications {
    session: String,
    seen: BTreeMap<TaskId, Seen>,
    issued: VecDeque<Notice>,
    pub pending: BTreeMap<u64, Activation>,
}

impl Default for Notifications {
    fn default() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            session: format!("od-{}-{time}", std::process::id()),
            seen: BTreeMap::new(),
            issued: VecDeque::new(),
            pending: BTreeMap::new(),
        }
    }
}

impl Notifications {
    pub fn snapshot(&mut self, tasks: &[TaskSnapshot], cx: &App) {
        self.clear(cx);
        self.seen = tasks
            .iter()
            .map(|task| (task.id, Seen::from(task)))
            .collect();
    }

    pub fn clear(&mut self, cx: &App) {
        for notice in self.issued.drain(..) {
            cx.dismiss_system_notification(&notice.tag);
        }
        self.pending.clear();
    }

    pub fn expire(&mut self, now: u64, cx: &App) {
        while self
            .issued
            .front()
            .is_some_and(|notice| now.saturating_sub(notice.created) >= LIFETIME_MS)
        {
            cx.dismiss_system_notification(&self.issued.pop_front().unwrap().tag);
        }
    }

    pub fn observe(
        &mut self,
        task: &TaskSnapshot,
        enabled: bool,
        now: u64,
        strings: &Localizer,
        cx: &App,
    ) {
        let seen = Seen::from(task);
        let previous = self.seen.get(&task.id).copied();
        if previous.is_some_and(|previous| previous.revision >= seen.revision) {
            return;
        }
        self.seen.insert(task.id, seen);
        self.issued.retain(|notice| {
            if notice.task == task.id {
                cx.dismiss_system_notification(&notice.tag);
                false
            } else {
                true
            }
        });
        self.expire(now, cx);
        if !enabled
            || !previous.is_some_and(|previous| {
                matches!(previous.state, TaskState::Running | TaskState::Pausing)
            })
            || !matches!(task.state, TaskState::Completed | TaskState::Failed)
        {
            return;
        }
        while self.issued.len() >= MAX_NOTICES {
            cx.dismiss_system_notification(&self.issued.pop_front().unwrap().tag);
        }
        let tag = format!("{}-{}-{}", self.session, task.id, task.revision);
        let completed = task.state == TaskState::Completed;
        let actions = if completed {
            [
                ("open", "notification-open"),
                ("reveal", "notification-reveal"),
            ]
            .map(|(id, key)| SystemNotificationAction {
                id: id.into(),
                label: strings.text(key).into(),
            })
            .to_vec()
        } else {
            Vec::new()
        };
        let name: String = task
            .file_name
            .chars()
            .filter(|character| !character.is_control())
            .take(180)
            .collect();
        // Linux notification bodies accept markup. Treat the filename as plain text there.
        #[cfg(target_os = "linux")]
        let name = name
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let body = if completed {
            name
        } else {
            let reason = strings.text(crate::desktop::failure_key(
                task.error_code.as_deref().unwrap_or("transfer_failed"),
            ));
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("name", name);
            args.set("reason", reason);
            strings.format("notification-failed-body", Some(&args))
        };
        cx.show_system_notification(SystemNotification {
            tag: tag.clone().into(),
            title: strings
                .text(if completed {
                    "notification-completed"
                } else {
                    "notification-failed"
                })
                .into(),
            body: body.into(),
            actions,
        });
        self.issued.push_back(Notice {
            tag,
            task: task.id,
            seen,
            created: now,
        });
    }

    pub fn activate(
        &mut self,
        response: &SystemNotificationResponse,
        now: u64,
        cx: &App,
    ) -> Option<Activation> {
        self.expire(now, cx);
        let index = self
            .issued
            .iter()
            .position(|notice| notice.tag == response.tag.as_ref())?;
        let notice = &self.issued[index];
        if self.seen.get(&notice.task) != Some(&notice.seen) {
            return None;
        }
        let action = match response.action_id.as_deref() {
            None => Action::Show,
            Some("open") if notice.seen.state == TaskState::Completed => Action::Open,
            Some("reveal") if notice.seen.state == TaskState::Completed => Action::Reveal,
            _ => return None,
        };
        let notice = self.issued.remove(index).unwrap();
        cx.dismiss_system_notification(&notice.tag);
        Some(Activation {
            task: notice.task,
            revision: notice.seen.revision,
            action,
        })
    }
}

#[cfg(test)]
mod tests;
