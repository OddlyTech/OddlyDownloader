//! Task presentation state, independent of the renderer and transport runtime.

use std::collections::{BTreeMap, BTreeSet};

use od_core::model::{TaskId, TaskSnapshot, TaskState};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Filter {
    #[default]
    All,
    Downloads,
    Completed,
    Removed,
    Category(i64),
}

impl Filter {
    pub fn includes(self, task: &TaskSnapshot) -> bool {
        match self {
            Self::All => task.state != TaskState::Removed,
            Self::Downloads => !matches!(task.state, TaskState::Removed | TaskState::Completed),
            Self::Completed => task.state == TaskState::Completed,
            Self::Removed => task.state == TaskState::Removed,
            Self::Category(id) => task.state != TaskState::Removed && task.category_id == id,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sort {
    #[default]
    Newest,
    Name,
    Size,
    Progress,
}

impl Sort {
    pub fn next(self) -> Self {
        match self {
            Self::Newest => Self::Name,
            Self::Name => Self::Size,
            Self::Size => Self::Progress,
            Self::Progress => Self::Newest,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Newest => "sort-newest",
            Self::Name => "sort-name",
            Self::Size => "sort-size",
            Self::Progress => "sort-progress",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Selection {
    Replace,
    Toggle,
    Range { additive: bool },
    Focus,
}

pub(crate) struct Row {
    pub task: TaskSnapshot,
    name: String,
    search: String,
    sampled_at: u64,
    sampled_bytes: Option<u64>,
    speed: u64,
}

impl Row {
    fn new(task: TaskSnapshot, now: u64) -> Self {
        Self {
            name: task.file_name.to_lowercase(),
            search: format!("{}\n{}", task.file_name, task.source).to_lowercase(),
            sampled_bytes: (task.state == TaskState::Running && task.done_bytes > 0)
                .then_some(task.done_bytes),
            task,
            sampled_at: now,
            speed: 0,
        }
    }

    pub fn percent(&self) -> f32 {
        self.task
            .total_bytes
            .filter(|total| *total > 0)
            .map(|total| (self.task.done_bytes.min(total) as f64 / total as f64 * 100.0) as f32)
            .unwrap_or(if self.task.state == TaskState::Completed {
                100.0
            } else {
                0.0
            })
    }

    pub fn speed(&self, now: u64) -> u64 {
        if self.task.state == TaskState::Running && now.saturating_sub(self.sampled_at) < 2500 {
            self.speed
        } else {
            0
        }
    }

    pub fn remaining_seconds(&self, now: u64) -> Option<u64> {
        let speed = self.speed(now);
        if speed == 0 {
            return None;
        }
        self.task
            .total_bytes
            .map(|total| total.saturating_sub(self.task.done_bytes).div_ceil(speed))
    }
}

#[derive(Default)]
pub(crate) struct TaskList {
    pub rows: BTreeMap<TaskId, Row>,
    pub visible: Vec<TaskId>,
    pub selected: BTreeSet<TaskId>,
    pub focused: Option<TaskId>,
    anchor: Option<TaskId>,
    pub filter: Filter,
    pub sort: Sort,
    query: String,
}

impl TaskList {
    pub fn snapshot(&mut self, tasks: Vec<TaskSnapshot>, now: u64) {
        let present: BTreeSet<_> = tasks.iter().map(|task| task.id).collect();
        self.rows.retain(|id, _| present.contains(id));
        for task in tasks {
            match self.rows.get(&task.id) {
                Some(current) if current.task.revision > task.revision => {}
                _ => {
                    self.rows.insert(task.id, Row::new(task, now));
                }
            }
        }
        self.rebuild();
    }

    pub fn update(&mut self, task: TaskSnapshot, now: u64) {
        let mut next = Row::new(task, now);
        let mut reorder = true;
        if let Some(previous) = self.rows.get(&next.task.id) {
            if previous.task.revision >= next.task.revision {
                return;
            }
            let elapsed = now.saturating_sub(previous.sampled_at);
            if previous.task.state == TaskState::Running
                && next.task.state == TaskState::Running
                && next.task.done_bytes >= previous.task.done_bytes
                && let Some(sampled) = previous.sampled_bytes
            {
                if next.task.done_bytes == sampled || elapsed == 0 {
                    // Metadata events and same-tick replies must not shorten the sample.
                    next.sampled_at = previous.sampled_at;
                    next.sampled_bytes = previous.sampled_bytes;
                    next.speed = previous.speed;
                } else {
                    next.speed = (u128::from(next.task.done_bytes - sampled) * 1000
                        / u128::from(elapsed))
                    .min(u128::from(u64::MAX)) as u64;
                }
            }
            reorder = previous.task.state != next.task.state
                || previous.task.category_id != next.task.category_id
                || previous.search != next.search
                || matches!(self.sort, Sort::Progress | Sort::Size);
        }
        self.rows.insert(next.task.id, next);
        if reorder {
            self.rebuild();
        }
    }

    pub fn set_query(&mut self, query: &str) {
        self.query = query.trim().to_lowercase();
        self.rebuild();
    }

    pub fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
        self.rebuild();
    }

    pub fn cycle_sort(&mut self) {
        self.sort = self.sort.next();
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.visible = self
            .rows
            .iter()
            .filter(|(_, row)| self.filter.includes(&row.task) && row.search.contains(&self.query))
            .map(|(&id, _)| id)
            .collect();
        self.visible.sort_by(|a, b| {
            let a = &self.rows[a];
            let b = &self.rows[b];
            let order = match self.sort {
                Sort::Newest => b.task.created_at.cmp(&a.task.created_at),
                Sort::Name => a.name.cmp(&b.name),
                Sort::Size => b.task.total_bytes.cmp(&a.task.total_bytes),
                Sort::Progress => b.percent().total_cmp(&a.percent()),
            };
            order.then_with(|| b.task.id.cmp(&a.task.id))
        });
        let visible: BTreeSet<_> = self.visible.iter().copied().collect();
        self.selected.retain(|id| visible.contains(id));
        if self.focused.is_none_or(|id| !visible.contains(&id)) {
            self.focused = self.visible.first().copied();
        }
        if self.anchor.is_some_and(|id| !visible.contains(&id)) {
            self.anchor = self.focused;
        }
    }

    pub fn select(&mut self, index: usize, mode: Selection) {
        let Some(&id) = self.visible.get(index) else {
            return;
        };
        self.focused = Some(id);
        match mode {
            Selection::Replace => {
                self.selected.clear();
                self.selected.insert(id);
                self.anchor = Some(id);
            }
            Selection::Toggle => {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
            Selection::Range { additive } => {
                let anchor = self
                    .anchor
                    .and_then(|id| self.visible.iter().position(|other| *other == id))
                    .unwrap_or(index);
                if !additive {
                    self.selected.clear();
                }
                self.selected.extend(
                    self.visible[anchor.min(index)..=anchor.max(index)]
                        .iter()
                        .copied(),
                );
            }
            Selection::Focus => {}
        }
    }

    pub fn select_all(&mut self) {
        self.selected = self.visible.iter().copied().collect();
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.focused
            .and_then(|id| self.visible.iter().position(|value| *value == id))
    }

    pub fn count(&self, filter: Filter) -> usize {
        self.rows
            .values()
            .filter(|row| filter.includes(&row.task))
            .count()
    }

    pub fn active(&self) -> usize {
        self.rows
            .values()
            .filter(|row| row.task.state == TaskState::Running)
            .count()
    }

    pub fn total_speed(&self, now: u64) -> u64 {
        self.rows
            .values()
            .map(|row| row.speed(now))
            .fold(0, u64::saturating_add)
    }
}

pub(crate) fn display_path(path: &std::path::Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            std::path::Prefix::VerbatimDisk(_) => {
                if let Some(path) = value.strip_prefix(r"\\?\") {
                    return path.to_owned();
                }
            }
            std::path::Prefix::VerbatimUNC(_, _) => {
                if let Some(path) = value.strip_prefix(r"\\?\UNC\") {
                    return format!(r"\\{path}");
                }
            }
            _ => {}
        }
    }
    value.into_owned()
}

pub(crate) fn state_key(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "state-queued",
        TaskState::Running => "state-downloading",
        TaskState::Pausing => "state-pausing",
        TaskState::Paused => "state-paused",
        TaskState::Completed => "state-completed",
        TaskState::Failed => "state-failed",
        TaskState::Removed => "state-removed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(id: i64) -> TaskSnapshot {
        TaskSnapshot {
            id,
            source: "https://example.test/files/".into(),
            save_dir: "downloads".into(),
            file_name: format!("file-{id:05}.bin"),
            state: TaskState::Running,
            category_id: 6,
            queue_id: 1,
            total_bytes: Some(10000),
            done_bytes: 100,
            created_at: id,
            finished_at: None,
            error_code: None,
            revision: 1,
            options: Default::default(),
            has_request_headers: false,
        }
    }

    #[test]
    fn selection_tracks_ids_across_sorting_filtering_and_removal() {
        let mut list = TaskList::default();
        list.snapshot((1..=10_000).map(task).collect(), 0);
        list.select(0, Selection::Replace);
        list.select(3, Selection::Range { additive: false });
        assert_eq!(list.selected, BTreeSet::from([10000, 9999, 9998, 9997]));
        list.cycle_sort();
        assert_eq!(list.selected.len(), 4);
        assert_eq!(list.visible.first(), Some(&1));
        let mut removed = task(9998);
        removed.state = TaskState::Removed;
        removed.revision += 1;
        list.update(removed, 500);
        assert!(!list.selected.contains(&9998));
        list.set_query("FILE-09997");
        assert_eq!(list.visible, vec![9997]);
        list.set_filter(Filter::Removed);
        assert!(list.visible.is_empty() && list.selected.is_empty() && list.focused.is_none());
    }

    #[test]
    fn stale_replies_and_snapshots_never_regress_task_progress() {
        let mut list = TaskList::default();
        list.snapshot(vec![task(1)], 0);
        let mut progress = task(1);
        progress.revision = 2;
        progress.done_bytes = 1100;
        list.update(progress, 500);
        assert_eq!(list.rows[&1].speed(500), 2000);
        assert_eq!(list.rows[&1].remaining_seconds(500), Some(5));
        list.update(task(1), 700);
        list.snapshot(vec![task(1)], 800);
        assert_eq!(list.rows[&1].task.done_bytes, 1100);
        assert_eq!(list.rows[&1].speed(4000), 0);
        let mut reset = task(1);
        reset.revision = 3;
        reset.done_bytes = 0;
        list.update(reset, 4500);
        assert_eq!(list.rows[&1].speed(4500), 0);
    }

    #[test]
    fn resumed_checkpoint_bytes_are_not_counted_as_network_speed() {
        let mut list = TaskList::default();
        let mut download = task(1);
        download.state = TaskState::Paused;
        download.done_bytes = 27_525_120;
        download.total_bytes = Some(33_554_432);
        list.snapshot(vec![download.clone()], 0);
        download.state = TaskState::Queued;
        download.revision += 1;
        list.update(download.clone(), 500);
        download.state = TaskState::Running;
        download.done_bytes = 0;
        download.total_bytes = None;
        download.revision += 1;
        list.update(download.clone(), 600);
        // A name or length update may precede the restored checkpoint.
        download.total_bytes = Some(33_554_432);
        download.revision += 1;
        list.update(download.clone(), 700);
        download.done_bytes = 27_525_120;
        download.revision += 1;
        list.update(download.clone(), 800);
        assert_eq!(list.rows[&1].speed(800), 0);
        assert_eq!(list.rows[&1].remaining_seconds(800), None);
        download.done_bytes += 65_536;
        download.revision += 1;
        list.update(download, 1000);
        assert_eq!(list.rows[&1].speed(1000), 327_680);
    }

    #[test]
    fn speed_sampling_preserves_time_and_bytes_across_metadata_and_same_tick_events() {
        let mut list = TaskList::default();
        let mut download = task(1);
        list.snapshot(vec![download.clone()], 0);
        download.done_bytes = 1100;
        download.revision += 1;
        list.update(download.clone(), 500);
        download.file_name = "response-name.bin".into();
        download.revision += 1;
        list.update(download.clone(), 900);
        download.done_bytes = 2100;
        download.revision += 1;
        list.update(download.clone(), 1000);
        assert_eq!(list.rows[&1].speed(1000), 2000);
        download.done_bytes = 3100;
        download.revision += 1;
        list.update(download.clone(), 1000);
        download.done_bytes = 4100;
        download.revision += 1;
        list.update(download, 1500);
        assert_eq!(list.rows[&1].speed(1500), 4000);
        assert_eq!(list.rows[&1].speed(4000), 0);
    }

    #[test]
    #[cfg(windows)]
    fn display_paths_preserve_unc_and_special_namespace_meaning() {
        for (path, expected) in [
            (r"\\?\C:\downloads\file.bin", r"C:\downloads\file.bin"),
            (r"\\?\UNC\server\share\file.bin", r"\\server\share\file.bin"),
            (r"\\.\device", r"\\.\device"),
            (r"relative\file.bin", r"relative\file.bin"),
        ] {
            assert_eq!(display_path(std::path::Path::new(path)), expected);
        }
    }

    #[test]
    fn control_toggle_focus_and_ranges_never_select_hidden_tasks() {
        let mut list = TaskList::default();
        list.snapshot((1..=5).map(task).collect(), 0);
        list.select(0, Selection::Replace);
        list.select(2, Selection::Toggle);
        list.select(3, Selection::Focus);
        assert_eq!(list.selected, BTreeSet::from([5, 3]));
        list.select(4, Selection::Range { additive: true });
        assert_eq!(list.selected, BTreeSet::from([5, 3, 2, 1]));
        list.set_query("file-00001");
        list.select_all();
        assert_eq!(list.selected, BTreeSet::from([1]));
        list.snapshot(vec![], 100);
        list.select(0, Selection::Replace);
        assert!(list.selected.is_empty());
    }
}
