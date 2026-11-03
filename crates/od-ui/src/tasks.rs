//! Deterministic data for the P0 virtual-list and progress-update experiment.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Downloading,
    Queued,
    Paused,
    Completed,
}

impl State {
    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::Downloading => "state-downloading",
            Self::Queued => "state-queued",
            Self::Paused => "state-paused",
            Self::Completed => "state-completed",
        }
    }
}

pub(crate) struct TaskRow {
    pub id: usize,
    pub name: String,
    pub size: u64,
    pub done: u64,
    pub speed: u64,
    pub state: State,
}

impl TaskRow {
    pub(crate) fn percent(&self) -> f32 {
        (self.done as f64 / self.size.max(1) as f64 * 100.0) as f32
    }
}

pub(crate) struct SyntheticTasks {
    pub rows: Vec<TaskRow>,
}

impl SyntheticTasks {
    pub(crate) fn new(count: usize) -> Self {
        let rows = (0..count)
            .map(|id| {
                let size = (16 + id as u64 % 4096) * 1024 * 1024;
                let state = match id % 5 {
                    0 | 1 => State::Downloading,
                    2 => State::Queued,
                    3 => State::Paused,
                    _ => State::Completed,
                };
                TaskRow {
                    id,
                    name: format!("fixture-{id:05}.bin"),
                    size,
                    done: match state {
                        State::Completed => size,
                        State::Queued => 0,
                        _ => size * (id as u64 % 100) / 100,
                    },
                    speed: if state == State::Downloading {
                        (1 + id as u64 % 24) * 1024 * 1024
                    } else {
                        0
                    },
                    state,
                }
            })
            .collect();
        Self { rows }
    }

    pub(crate) fn tick(&mut self) {
        for row in &mut self.rows {
            if row.state == State::Downloading {
                row.done = row.done.saturating_add(row.speed / 2).min(row.size);
                if row.done == row.size {
                    row.state = State::Completed;
                    row.speed = 0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simulation_never_overshoots_or_advances_inactive_tasks() {
        let mut tasks = SyntheticTasks::new(10_000);
        let paused: Vec<_> = tasks
            .rows
            .iter()
            .filter(|row| row.state == State::Paused)
            .map(|row| (row.id, row.done))
            .collect();
        for row in &mut tasks.rows {
            if row.state == State::Downloading {
                row.done = row.size.saturating_sub(row.speed / 4);
            }
        }
        tasks.tick();
        assert_eq!(tasks.rows.len(), 10_000);
        assert!(
            tasks
                .rows
                .iter()
                .all(|row| row.done <= row.size && row.state != State::Downloading)
        );
        assert!(
            tasks
                .rows
                .iter()
                .filter(|row| row.state == State::Completed)
                .all(|row| row.speed == 0)
        );
        for (id, done) in paused {
            assert_eq!(tasks.rows[id].done, done);
        }
    }
}
