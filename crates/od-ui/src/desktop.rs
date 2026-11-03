//! Real task views; every mutation of GPUI state stays on its foreground executor.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, Theme, ThemeMode,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    progress::Progress,
    scroll::Scrollbar,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle,
    Focusable as _, Global, IntoElement, KeyBinding, ParentElement as _, Render, Role,
    ScrollStrategy, Styled as _, Subscription, TitlebarOptions, UniformListScrollHandle, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, rgb, size, uniform_list,
};
use od_core::frontend::{Frontend, FrontendEvent, FrontendRequest};
use od_core::model::{TaskId, TaskState};
use od_core::protocol::{Command, CommandError, CommandResult, Event, Response};
use od_core::settings::{Settings, Theme as ThemeSetting};

use crate::localization::{Language, Localizer};
use crate::model::{Filter, Selection, TaskList, state_key};

gpui_kit::actions!(desktop, [NewDownload, FocusSearch, OpenSettings, Quit]);

pub struct DesktopOptions {
    pub settings: Settings,
    /// Platform default, kept separately so clearing a custom directory takes effect.
    pub download_dir: Option<PathBuf>,
    pub tray: bool,
    pub show_window: bool,
    pub startup: Option<od_core::startup::StartupFrontend>,
}

pub(crate) struct DesktopState {
    pub controller: Entity<Controller>,
}
impl Global for DesktopState {}

pub(crate) struct Reply {
    pub id: u64,
    pub result: CommandResult,
}

struct Pending {
    task: Option<TaskId>,
    response_name: Option<(TaskId, [u8; 16])>,
    shutdown: bool,
    form_only: bool,
}

pub(crate) struct Controller {
    pub list: TaskList,
    pub response_names: BTreeMap<TaskId, od_core::creation::ResponseNamePrompt>,
    pub settings: Settings,
    pub strings: Rc<Localizer>,
    pub download_dir: Option<PathBuf>,
    pub connected: bool,
    pub error: Option<&'static str>,
    pub quitting: bool,
    pub startup: Entity<crate::startup::StartupControl>,
    pub(crate) notifications: crate::notifications::Notifications,
    pub(crate) requested_task: Option<TaskId>,
    default_download_dir: Option<PathBuf>,
    requests: async_channel::Sender<FrontendRequest>,
    next_request: u64,
    queued: VecDeque<FrontendRequest>,
    pending: BTreeMap<u64, Pending>,
    pending_tasks: BTreeSet<TaskId>,
    in_flight: usize,
    started: Instant,
}

impl EventEmitter<Reply> for Controller {}

impl Controller {
    pub(crate) fn new(frontend: Frontend, options: DesktopOptions, cx: &mut Context<Self>) -> Self {
        let strings = Rc::new(Localizer::new(Language::from_tag(&options.settings.locale)));
        cx.spawn(async move |view, cx| {
            while let Ok(event) = frontend.events.recv().await {
                if view.update(cx, |view, cx| view.observe(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if view
                    .update(cx, |view, cx| {
                        view.notifications.expire(view.now(), cx);
                        if view.list.active() > 0 {
                            view.refresh_tray(cx);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            list: TaskList::default(),
            response_names: BTreeMap::new(),
            download_dir: options
                .settings
                .download_dir
                .clone()
                .or(options.download_dir.clone()),
            settings: options.settings,
            strings,
            default_download_dir: options.download_dir,
            connected: false,
            error: None,
            quitting: false,
            startup: cx.new(|cx| crate::startup::StartupControl::new(options.startup, cx)),
            notifications: crate::notifications::Notifications::default(),
            requested_task: None,
            requests: frontend.requests,
            next_request: 1,
            queued: VecDeque::new(),
            pending: BTreeMap::new(),
            pending_tasks: BTreeSet::new(),
            in_flight: 0,
            started: Instant::now(),
        }
    }

    pub fn now(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    pub fn busy(&self, id: TaskId) -> bool {
        self.pending_tasks.contains(&id)
    }

    pub fn submit(&mut self, command: Command, cx: &mut Context<Self>) -> Option<u64> {
        if self.quitting && !matches!(command, Command::Shutdown) {
            return None;
        }
        if !self.connected {
            self.error = Some("error-engine-unavailable");
            cx.notify();
            return None;
        }
        if self.pending.len() >= 10_000 {
            self.error = Some("error-command-capacity");
            cx.notify();
            return None;
        }
        let task = match &command {
            Command::Start { id }
            | Command::Pause { id }
            | Command::Remove { id, .. }
            | Command::Restore { id }
            | Command::ChooseResponseName { id, .. }
            | Command::RefreshSource { id, .. } => Some(*id),
            _ => None,
        };
        if task.is_some_and(|id| self.busy(id)) {
            return None;
        }
        let id = self.next_request;
        self.next_request = self.next_request.wrapping_add(1).max(1);
        if let Some(task) = task {
            self.pending_tasks.insert(task);
        }
        self.pending.insert(
            id,
            Pending {
                task,
                response_name: match &command {
                    Command::ChooseResponseName { id, nonce, .. } => Some((*id, *nonce)),
                    _ => None,
                },
                shutdown: matches!(command, Command::Shutdown),
                form_only: matches!(
                    command,
                    Command::ProbeSource { .. }
                        | Command::CreateTask { .. }
                        | Command::UpdateSettingsIfUnchanged { .. }
                        | Command::ChooseResponseName { .. }
                        | Command::ListSiteLogins
                        | Command::ListProxyLogins
                        | Command::PutSiteLoginIfUnchanged { .. }
                        | Command::PutProxyLoginIfUnchanged { .. }
                        | Command::RemoveSiteLoginIfUnchanged { .. }
                        | Command::RemoveProxyLoginIfUnchanged { .. }
                        | Command::ResolveTaskFile { .. }
                ),
            },
        );
        self.queued.push_back(FrontendRequest { id, command });
        self.pump();
        cx.notify();
        Some(id)
    }

    fn pump(&mut self) {
        while self.in_flight < 16 {
            let Some(request) = self.queued.pop_front() else {
                break;
            };
            match self.requests.try_send(request) {
                Ok(()) => self.in_flight += 1,
                Err(error) => {
                    self.queued.push_front(error.into_inner());
                    self.error = Some("error-engine-unavailable");
                    break;
                }
            }
        }
    }

    fn observe(&mut self, event: FrontendEvent, cx: &mut Context<Self>) {
        let now = self.now();
        match event {
            FrontendEvent::Engine(Event::Snapshot { tasks, settings }) => {
                self.notifications.snapshot(&tasks, cx);
                self.response_names.clear();
                self.list.snapshot(tasks, now);
                self.set_settings(settings, cx);
                self.connected = true;
                if self.error == Some("error-engine-unavailable") {
                    self.error = None;
                }
            }
            FrontendEvent::Engine(Event::TaskAdded { task } | Event::TaskChanged { task }) => {
                self.notifications.observe(
                    &task,
                    self.settings.notifications && self.connected && !self.quitting,
                    now,
                    &self.strings,
                    cx,
                );
                if task.state != TaskState::Running {
                    self.response_names.remove(&task.id);
                }
                self.list.update(*task, now)
            }
            FrontendEvent::Engine(Event::ResponseNameRequested { prompt }) => {
                if self.connected {
                    self.response_names.insert(prompt.id, *prompt);
                }
            }
            FrontendEvent::Engine(Event::ResponseNameEnded { id, nonce }) => {
                if self
                    .response_names
                    .get(&id)
                    .is_some_and(|prompt| prompt.nonce == nonce)
                {
                    self.response_names.remove(&id);
                }
            }
            FrontendEvent::Engine(Event::SettingsChanged { settings }) => {
                self.set_settings(settings, cx)
            }
            FrontendEvent::Engine(Event::ShowWindow) => cx.defer(show_window),
            FrontendEvent::Engine(Event::EngineStopped { clean }) => {
                self.notifications.clear(cx);
                self.response_names.clear();
                self.connected = false;
                if clean {
                    cx.quit();
                } else {
                    self.error = Some("error-storage");
                    self.quitting = false;
                }
            }
            FrontendEvent::Disconnected => {
                self.notifications.clear(cx);
                self.response_names.clear();
                self.connected = false;
                self.error = Some("error-engine-unavailable");
            }
            FrontendEvent::Incompatible => {
                self.notifications.clear(cx);
                self.response_names.clear();
                self.connected = false;
                self.error = Some("error-version");
            }
            FrontendEvent::Reply { id, result } => {
                if let Some(pending) = self.pending.remove(&id) {
                    self.in_flight = self.in_flight.saturating_sub(1);
                    if let Some((task, nonce)) = pending.response_name
                        && matches!(&result, Ok(Response::Task { .. } | Response::Ack))
                        && self
                            .response_names
                            .get(&task)
                            .is_some_and(|prompt| prompt.nonce == nonce)
                    {
                        self.response_names.remove(&task);
                    }
                    if let Some(task) = pending.task {
                        self.pending_tasks.remove(&task);
                    }
                    match &result {
                        Ok(Response::Task { task }) => self.list.update(*task.clone(), now),
                        Ok(Response::Tasks { tasks }) => {
                            for task in tasks {
                                self.list.update(task.clone(), now);
                            }
                        }
                        // Settings follow the ordered subscription; an older command reply
                        // must not roll back a more recent settings event.
                        Err(error) => {
                            if !pending.form_only {
                                self.error = Some(command_error_key(*error));
                            }
                            if pending.shutdown {
                                self.quitting = false;
                            }
                        }
                        _ => {}
                    }
                    let quit = pending.shutdown && result.is_ok();
                    if let Some(activation) = self.notifications.pending.remove(&id)
                        && self.connected
                        && !self.quitting
                        && self.settings.notifications
                    {
                        let current = self.list.rows.get(&activation.task).map(|row| &row.task);
                        match activation.resolve(&result, current) {
                            Ok((crate::notifications::Action::Open, path)) => {
                                cx.open_with_system(&path)
                            }
                            Ok((crate::notifications::Action::Reveal, path)) => {
                                cx.reveal_path(&path)
                            }
                            Ok(_) => {}
                            Err(error) => self.error = Some(command_error_key(error)),
                        }
                    }
                    cx.emit(Reply { id, result });
                    self.pump();
                    if quit {
                        cx.quit();
                    }
                }
            }
        }
        self.refresh_tray(cx);
        cx.notify();
    }

    fn refresh_tray(&mut self, cx: &mut Context<Self>) {
        if crate::desktop_tray::update_status(self, cx).is_err() {
            self.error = Some("error-tray");
        }
    }

    fn set_settings(&mut self, settings: Settings, cx: &mut Context<Self>) {
        if !settings.notifications {
            self.notifications.clear(cx);
        }
        if settings.locale != self.settings.locale {
            self.strings = Rc::new(Localizer::new(Language::from_tag(&settings.locale)));
        }
        if settings.theme != self.settings.theme {
            apply_theme(settings.theme, None, cx);
        }
        self.download_dir = settings
            .download_dir
            .clone()
            .or(self.default_download_dir.clone());
        self.settings = settings;
    }

    pub fn quit(&mut self, cx: &mut Context<Self>) {
        self.notifications.clear(cx);
        if self.quitting {
            return;
        }
        if !self.connected {
            cx.quit();
            return;
        }
        self.quitting = true;
        for request in self.queued.drain(..) {
            if let Some(pending) = self.pending.remove(&request.id)
                && let Some(task) = pending.task
            {
                self.pending_tasks.remove(&task);
            }
        }
        self.submit(Command::Shutdown, cx);
    }

    pub fn bulk(&mut self, action: TaskAction, all: bool, cx: &mut Context<Self>) {
        let ids = if all {
            self.list.rows.keys().copied().collect::<Vec<_>>()
        } else {
            self.list.selected.iter().copied().collect()
        };
        for id in ids {
            let state = self.list.rows[&id].task.state;
            if action.accepts(state) && !self.busy(id) {
                self.submit(action.command(id), cx);
            }
        }
    }

    pub(crate) fn notification_response(
        &mut self,
        response: gpui_kit::SystemNotificationResponse,
        cx: &mut Context<Self>,
    ) {
        if !self.connected || self.quitting || !self.settings.notifications {
            return;
        }
        let Some(activation) = self.notifications.activate(&response, self.now(), cx) else {
            return;
        };
        let current = self.list.rows.get(&activation.task).map(|row| &row.task);
        if !current.is_some_and(|task| {
            task.revision == activation.revision && task.state != TaskState::Removed
        }) {
            self.error = Some("error-conflict");
            cx.notify();
            return;
        }
        if activation.action == crate::notifications::Action::Show {
            self.requested_task = Some(activation.task);
            cx.defer(show_window);
        } else if let Some(id) = self.submit(activation.command(), cx) {
            self.notifications.pending.insert(id, activation);
        }
        cx.notify();
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TaskAction {
    Start,
    Pause,
    Remove,
    Restore,
}

impl TaskAction {
    pub fn accepts(self, state: TaskState) -> bool {
        match self {
            Self::Start => matches!(state, TaskState::Paused | TaskState::Failed),
            Self::Pause => matches!(state, TaskState::Running | TaskState::Queued),
            Self::Remove => !matches!(state, TaskState::Removed | TaskState::Pausing),
            Self::Restore => state == TaskState::Removed,
        }
    }
    pub fn command(self, id: TaskId) -> Command {
        match self {
            Self::Start => Command::Start { id },
            Self::Pause => Command::Pause { id },
            Self::Remove => Command::Remove {
                id,
                delete_files: false,
            },
            Self::Restore => Command::Restore { id },
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Start => "action-start",
            Self::Pause => "action-pause",
            Self::Remove => "action-remove",
            Self::Restore => "action-restore",
        }
    }
}

pub(crate) fn command_error_key(error: CommandError) -> &'static str {
    match error {
        CommandError::Unavailable => "error-outcome-unknown",
        CommandError::InvalidRequest => "error-invalid-request",
        CommandError::ProbeFailed { failure } => failure_key(failure.as_str()),
        CommandError::NotFound => "error-task-not-found",
        CommandError::Conflict => "error-conflict",
        CommandError::Storage => "error-storage",
        CommandError::Credentials => "error-credentials",
        CommandError::Version => "error-version",
    }
}

pub fn run_desktop(options: DesktopOptions, frontend: Frontend) -> anyhow::Result<()> {
    let startup_error = Rc::new(RefCell::new(None));
    let error = startup_error.clone();
    gpui_kit::application()
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            cx.set_app_identity("com.oddlydownloader.app", "OddlyDownloader");
            apply_theme(options.settings.theme, None, cx);
            let tray = options.tray;
            let show = options.show_window;
            let controller = cx.new(|cx| Controller::new(frontend, options, cx));
            let notification_owner = controller.downgrade();
            cx.on_system_notification_response(move |response, cx| {
                let _ = notification_owner.update(cx, |controller, cx| {
                    controller.notification_response(response, cx)
                });
            });
            let quit_owner = controller.downgrade();
            cx.on_app_quit(move |cx| {
                let _ = quit_owner.update(cx, |controller, cx| controller.notifications.clear(cx));
                async {}
            })
            .detach();
            cx.set_global(DesktopState { controller });
            let shortcuts = if cfg!(target_os = "macos") {
                ["cmd-n", "cmd-f", "cmd-,", "cmd-q"]
            } else {
                ["ctrl-n", "ctrl-f", "ctrl-,", "ctrl-q"]
            };
            cx.bind_keys([
                KeyBinding::new(shortcuts[0], NewDownload, None),
                KeyBinding::new(shortcuts[1], FocusSearch, None),
                KeyBinding::new(shortcuts[2], OpenSettings, None),
                KeyBinding::new(shortcuts[3], Quit, None),
            ]);
            if tray && let Err(_failure) = crate::desktop_tray::init(cx) {
                let controller = cx.global::<DesktopState>().controller.clone();
                controller.update(cx, |controller, _| controller.error = Some("error-tray"));
            }
            if (show || !cx.has_global::<crate::desktop_tray::DesktopTray>())
                && let Err(failure) = open_window(cx)
            {
                *error.borrow_mut() = Some(failure);
                cx.quit();
            }
        });
    match startup_error.borrow_mut().take() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub(crate) fn show_window(cx: &mut App) {
    if open_window(cx).is_err() {
        cx.quit();
    }
}

fn open_window(cx: &mut App) -> anyhow::Result<()> {
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
        return Ok(());
    }
    let controller = cx.global::<DesktopState>().controller.clone();
    let title = controller.read(cx).strings.text("desktop-title");
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1240.), px(800.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        window_min_size: Some(size(px(900.), px(600.))),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        let owner = controller.clone();
        window.on_window_should_close(cx, move |_, cx| {
            if cx.has_global::<crate::desktop_tray::DesktopTray>() {
                return true;
            }
            owner.update(cx, |owner, cx| owner.quit(cx));
            false
        });
        cx.new(|cx| DesktopView::new(controller, window, cx))
    })?;
    cx.activate(true);
    Ok(())
}

fn apply_theme(theme: ThemeSetting, window: Option<&mut Window>, cx: &mut App) {
    match theme {
        ThemeSetting::System => Theme::sync_system_appearance(window, cx),
        ThemeSetting::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemeSetting::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
}

pub(crate) struct DesktopView {
    controller: Entity<Controller>,
    search: Entity<InputState>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    details: bool,
    locale: String,
    _subscriptions: Vec<Subscription>,
}

impl DesktopView {
    fn new(controller: Entity<Controller>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let strings = controller.read(cx).strings.clone();
        let search = cx
            .new(|cx| InputState::new(window, cx).placeholder(strings.text("search-placeholder")));
        let locale = controller.read(cx).settings.locale.clone();
        let observed = cx.observe_in(&controller, window, |view, controller, window, cx| {
            let data = controller.read(cx);
            if view.locale != data.settings.locale {
                view.locale = data.settings.locale.clone();
                let placeholder = data.strings.text("search-placeholder");
                window.set_window_title(&data.strings.text("desktop-title"));
                view.search.update(cx, |input, cx| {
                    input.set_placeholder(placeholder, window, cx)
                });
            }
            crate::forms::maybe_open_response_name(controller.clone(), window, cx);
            view.focus_requested_task(window, cx);
            cx.notify();
        });
        let appearance = cx.observe_window_appearance(window, |view, window, cx| {
            if view.controller.read(cx).settings.theme == ThemeSetting::System {
                apply_theme(ThemeSetting::System, Some(window), cx);
            }
        });
        let searched = cx.subscribe(&search, |view, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                view.controller.update(cx, |controller, cx| {
                    controller.list.set_query(&query);
                    cx.notify();
                });
            }
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut view = Self {
            controller,
            search,
            scroll: UniformListScrollHandle::new(),
            focus,
            details: true,
            locale,
            _subscriptions: vec![observed, searched, appearance],
        };
        view.focus_requested_task(window, cx);
        view
    }

    fn focus_requested_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self
            .controller
            .update(cx, |controller, _| controller.requested_task.take())
        else {
            return;
        };
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        let index = self.controller.update(cx, |controller, _| {
            controller.list.set_query("");
            controller.list.set_filter(Filter::All);
            let index = controller.list.visible.iter().position(|task| *task == id);
            if let Some(index) = index {
                controller.list.select(index, Selection::Replace);
            }
            index
        });
        if let Some(index) = index {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            self.details = true;
            window.focus(&self.focus, cx);
        }
    }

    fn select(
        &mut self,
        index: usize,
        selection: Selection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.controller.update(cx, |controller, cx| {
            controller.list.select(index, selection);
            cx.notify();
        });
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        window.focus(&self.focus, cx);
    }

    fn row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let controller = self.controller.read(cx);
        let id = controller.list.visible[index];
        let row = &controller.list.rows[&id];
        let strings = &controller.strings;
        let response_pending = controller.response_names.contains_key(&id);
        let state_label = if response_pending {
            "response-name-pending"
        } else {
            state_key(row.task.state)
        };
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("name", row.task.file_name.clone());
        args.set("state", strings.text(state_label));
        args.set("percent", format!("{:.0}", row.percent()));
        args.set("done", strings.bytes(row.task.done_bytes));
        args.set(
            "size",
            row.task
                .total_bytes
                .map(|total| strings.bytes(total))
                .unwrap_or_else(|| strings.text("size-unknown")),
        );
        args.set("speed", strings.bytes(row.speed(controller.now())));
        let selected = controller.list.selected.contains(&id);
        let action = if row.task.state == TaskState::Removed {
            TaskAction::Restore
        } else if matches!(row.task.state, TaskState::Running | TaskState::Queued) {
            TaskAction::Pause
        } else {
            TaskAction::Start
        };
        let actionable =
            action.accepts(row.task.state) && !controller.busy(id) && controller.connected;
        let task_name = row.task.file_name.clone();
        let state = strings.text(state_label);
        let progress = row.percent();
        let details = strings.format("row-details", Some(&args));
        let speed = if row.speed(controller.now()) > 0 {
            strings.format("transfer-speed", Some(&args))
        } else {
            state
        };
        let accessible = strings.format("task-accessible", Some(&args));
        let action_label = strings.text(action.label());
        div()
            .id(("download", id as u64))
            .role(Role::ListItem)
            .aria_label(accessible)
            .h(px(64.))
            .w_full()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(if selected {
                cx.theme().accent
            } else {
                cx.theme().background
            })
            .cursor_pointer()
            .on_click(
                cx.listener(move |view, event: &gpui_kit::ClickEvent, window, cx| {
                    let modifiers = event.modifiers();
                    let extend = modifiers.control || modifiers.platform;
                    let selection = if modifiers.shift {
                        Selection::Range { additive: extend }
                    } else if extend {
                        Selection::Toggle
                    } else {
                        Selection::Replace
                    };
                    view.select(index, selection, window, cx);
                }),
            )
            .child(
                div()
                    .w(px(4.))
                    .h(px(32.))
                    .rounded_full()
                    .bg(if progress >= 100. {
                        rgb(0x32a879)
                    } else {
                        rgb(0x3673e1)
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().child(task_name))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(details),
                    ),
            )
            .child(
                Progress::new(("download-progress", id as u64))
                    .value(progress)
                    .w(px(105.)),
            )
            .child(div().w(px(100.)).text_sm().text_right().child(speed))
            .when(response_pending, |view| {
                view.child(
                    Button::new(("response-name", id as u64))
                        .small()
                        .label(strings.text("response-name-choose"))
                        .disabled(!controller.connected || controller.busy(id))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            crate::forms::open_response_name(
                                view.controller.clone(),
                                id,
                                window,
                                cx,
                            );
                            cx.stop_propagation();
                        })),
                )
            })
            .child(
                Button::new(("download-action", id as u64))
                    .small()
                    .ghost()
                    .label(action_label)
                    .disabled(!actionable)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.controller.update(cx, |controller, cx| {
                            controller.submit(action.command(id), cx);
                        });
                        cx.stop_propagation();
                    })),
            )
            .into_any_element()
    }

    fn new_task(&mut self, _: &NewDownload, window: &mut Window, cx: &mut Context<Self>) {
        crate::forms::open_new(self.controller.clone(), window, cx);
    }
    fn settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        crate::forms::open_settings(self.controller.clone(), window, cx);
    }

    fn navigation(&self, cx: &mut Context<Self>) -> AnyElement {
        let controller = self.controller.read(cx);
        let strings = controller.strings.clone();
        let mut nav = div()
            .w(px(182.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_r_1()
            .border_color(cx.theme().border);
        for (index, filter, label) in [
            (0, Filter::All, "nav-all"),
            (1, Filter::Downloads, "nav-downloads"),
            (2, Filter::Completed, "nav-completed"),
            (3, Filter::Removed, "nav-removed"),
        ] {
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("count", controller.list.count(filter).to_string());
            nav = nav.child(
                Button::new(("nav", index as usize))
                    .ghost()
                    .selected(controller.list.filter == filter)
                    .label(strings.format(label, Some(&args)))
                    .w_full()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.controller.update(cx, |controller, cx| {
                            controller.list.set_filter(filter);
                            cx.notify();
                        });
                    })),
            );
        }
        nav = nav.child(
            div()
                .pt_5()
                .pb_1()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(strings.text("nav-categories")),
        );
        for (id, label) in [
            (1, "category-archives"),
            (2, "category-video"),
            (3, "category-audio"),
            (4, "category-documents"),
            (5, "category-programs"),
            (6, "category-other"),
        ] {
            nav = nav.child(
                Button::new(("category", id as u64))
                    .ghost()
                    .selected(controller.list.filter == Filter::Category(id))
                    .label(strings.text(label))
                    .w_full()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.controller.update(cx, |controller, cx| {
                            controller.list.set_filter(Filter::Category(id));
                            cx.notify();
                        });
                    })),
            );
        }
        nav.child(div().flex_1())
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(strings.text("desktop-local-note")),
            )
            .into_any_element()
    }

    fn details_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let controller = self.controller.read(cx);
        let strings = &controller.strings;
        let mut panel = div()
            .w(px(270.))
            .flex_shrink_0()
            .h_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_4()
            .border_l_1()
            .border_color(cx.theme().border)
            .child(div().text_lg().child(strings.text("details-title")));
        let Some(row) = controller
            .list
            .focused
            .and_then(|id| controller.list.rows.get(&id))
        else {
            return panel
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(strings.text("details-empty")),
                )
                .into_any_element();
        };
        for (key, value) in [
            ("details-name", row.task.file_name.clone()),
            ("details-state", strings.text(state_key(row.task.state))),
            ("details-source", row.task.source.clone()),
            (
                "details-directory",
                crate::model::display_path(&row.task.save_dir),
            ),
            (
                "details-size",
                row.task
                    .total_bytes
                    .map(|size| strings.bytes(size))
                    .unwrap_or_else(|| strings.text("size-unknown")),
            ),
            (
                "details-connections",
                row.task
                    .options
                    .connections
                    .map(|count| count.to_string())
                    .unwrap_or_else(|| strings.text("connections-auto")),
            ),
            (
                "details-remaining",
                row.remaining_seconds(controller.now())
                    .map(|seconds| {
                        let mut args = fluent_bundle::FluentArgs::new();
                        args.set("seconds", seconds.to_string());
                        strings.format("remaining-seconds", Some(&args))
                    })
                    .unwrap_or_else(|| strings.text("value-unavailable")),
            ),
        ] {
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(strings.text(key)),
                    )
                    .child(div().text_sm().child(value)),
            );
        }
        if let Some(error) = row.task.error_code.as_deref() {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(strings.text(failure_key(error))),
            );
        }
        panel.into_any_element()
    }
}

impl Render for DesktopView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let controller = self.controller.read(cx);
        let strings = controller.strings.clone();
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("count", controller.list.visible.len().to_string());
        args.set("selected", controller.list.selected.len().to_string());
        args.set("active", controller.list.active().to_string());
        args.set(
            "speed",
            strings.bytes(controller.list.total_speed(controller.now())),
        );
        let count = controller.list.visible.len();
        let connected = controller.connected;
        let status = if controller.quitting {
            strings.text("status-stopping")
        } else if !connected {
            strings.text("status-connecting")
        } else {
            strings.format("desktop-status", Some(&args))
        };
        let selection = strings.format("selection-count", Some(&args));
        let error = controller.error.map(|key| strings.text(key));
        let sort = controller.list.sort.label();
        let mut actions = div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border);
        for (index, action) in [
            TaskAction::Start,
            TaskAction::Pause,
            TaskAction::Remove,
            TaskAction::Restore,
        ]
        .into_iter()
        .enumerate()
        {
            let enabled = connected
                && controller.list.selected.iter().any(|id| {
                    action.accepts(controller.list.rows[id].task.state) && !controller.busy(*id)
                });
            actions = actions.child(
                Button::new(("bulk", index))
                    .small()
                    .ghost()
                    .label(strings.text(action.label()))
                    .disabled(!enabled)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.controller
                            .update(cx, |controller, cx| controller.bulk(action, false, cx))
                    })),
            );
        }
        actions = actions.child(div().flex_1()).child(
            Button::new("sort-tasks")
                .small()
                .ghost()
                .label(strings.text(sort))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.controller.update(cx, |controller, cx| {
                        controller.list.cycle_sort();
                        cx.notify();
                    })
                })),
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::new_task))
            .on_action(cx.listener(Self::settings))
            .on_action(cx.listener(|view, _: &FocusSearch, window, cx| {
                view.search.focus_handle(cx).focus(window, cx)
            }))
            .on_action(cx.listener(|view, _: &Quit, _, cx| {
                view.controller
                    .update(cx, |controller, cx| controller.quit(cx))
            }))
            .child(
                div()
                    .h(px(64.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .w(px(165.))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_base()
                            .text_color(rgb(0x3673e1))
                            .child(strings.text("desktop-brand")),
                    )
                    .child(
                        Input::new(&self.search)
                            .id("task-search")
                            .aria_label(strings.text("search-label"))
                            .flex_1(),
                    )
                    .child(
                        Button::new("new-download")
                            .primary()
                            .label(strings.text("action-new"))
                            .disabled(!connected)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.new_task(&NewDownload, window, cx)
                            })),
                    )
                    .child(
                        Button::new("settings")
                            .ghost()
                            .label(strings.text("action-settings"))
                            .disabled(!connected)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.settings(&OpenSettings, window, cx)
                            })),
                    )
                    .child(
                        Button::new("toggle-details")
                            .ghost()
                            .label(strings.text("action-details"))
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.details = !view.details;
                                cx.notify();
                            })),
                    ),
            )
            .when_some(error, |root, error| {
                root.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.navigation(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(actions)
                            .child(
                                div()
                                    .id("real-task-list")
                                    .debug_selector(|| "real-task-list".into())
                                    .role(Role::List)
                                    .aria_label(strings.text("real-task-list"))
                                    .track_focus(&self.focus)
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .on_key_down(cx.listener(
                                        |view, event: &gpui_kit::KeyDownEvent, window, cx| {
                                            let controller = view.controller.read(cx);
                                            let len = controller.list.visible.len();
                                            let current =
                                                controller.list.focused_index().unwrap_or(0);
                                            let modifiers = event.keystroke.modifiers;
                                            let extend = modifiers.control || modifiers.platform;
                                            if event.keystroke.key == "a" && extend {
                                                view.controller.update(cx, |controller, cx| {
                                                    controller.list.select_all();
                                                    cx.notify();
                                                });
                                                cx.stop_propagation();
                                                return;
                                            }
                                            let index = match event.keystroke.key.as_str() {
                                                "up" => current.saturating_sub(1),
                                                "down" => (current + 1).min(len.saturating_sub(1)),
                                                "home" => 0,
                                                "end" => len.saturating_sub(1),
                                                "pageup" => current.saturating_sub(8),
                                                "pagedown" => {
                                                    (current + 8).min(len.saturating_sub(1))
                                                }
                                                _ => return,
                                            };
                                            let mode = if modifiers.shift {
                                                Selection::Range { additive: extend }
                                            } else if extend {
                                                Selection::Focus
                                            } else {
                                                Selection::Replace
                                            };
                                            view.select(index, mode, window, cx);
                                            cx.stop_propagation();
                                        },
                                    ))
                                    .when(count == 0, |list| {
                                        list.child(
                                            div()
                                                .size_full()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(strings.text("tasks-empty")),
                                        )
                                    })
                                    .when(count > 0, |list| {
                                        list.child(
                                            uniform_list(
                                                "downloads",
                                                count,
                                                cx.processor(
                                                    |view, range: std::ops::Range<usize>, _, cx| {
                                                        range
                                                            .map(|index| view.row(index, cx))
                                                            .collect::<Vec<_>>()
                                                    },
                                                ),
                                            )
                                            .track_scroll(&self.scroll)
                                            .size_full(),
                                        )
                                        .child(
                                            Scrollbar::vertical(&self.scroll)
                                                .viewport_from_layout()
                                                .max_fps(60),
                                        )
                                    }),
                            ),
                    )
                    .when(self.details, |body| body.child(self.details_panel(cx))),
            )
            .child(
                div()
                    .h(px(36.))
                    .flex_shrink_0()
                    .px_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_sm()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(status)
                    .child(selection),
            )
    }
}

pub(crate) fn failure_key(code: &str) -> &'static str {
    match code {
        "destination_exists" => "failure-destination-exists",
        "destination_busy" => "failure-destination-busy",
        "insufficient_space" => "failure-space",
        "address_expired" => "failure-address-expired",
        "source_mismatch" => "failure-source-mismatch",
        "checksum_mismatch" => "failure-checksum",
        "origin_mark_failed" => "failure-origin",
        "credentials_unavailable" => "error-credentials",
        "authentication_failed" => "failure-authentication",
        "proxy_authentication_failed" => "failure-proxy-authentication",
        "proxy_unsupported" => "failure-proxy",
        "io_error" => "failure-io",
        "interrupted" => "failure-interrupted",
        _ => "failure-network",
    }
}

#[cfg(test)]
mod tests;
